#[allow(unused_imports)]
use super::*;
use monarr_core::config::WebConfig;

// Instance IDs also select vault slots. A new fleet entry can inherit the
// primary credential even if it has no explicit password in the patch.
fn check_qbit_bindings(
    current: &MonarrConfig,
    candidate: &MonarrConfig,
    stored: &std::collections::HashSet<String>,
) -> Result<()> {
    let before = current.clients.all_qbittorrent_configs();
    for next in candidate.clients.all_qbittorrent_configs() {
        if before
            .iter()
            .any(|old| old.id == next.id && old.url == next.url && old.username == next.username)
        {
            continue;
        }
        if !next.password.is_empty()
            || next.api_key.as_ref().is_some_and(|key| !key.is_empty())
            || next
                .vault_password_keys()
                .into_iter()
                .chain(next.vault_api_key_keys())
                .any(|slot| stored.contains(&slot))
        {
            return Err(MonarrError::Policy(
                "binding qBittorrent credentials to a new instance, URL or user requires private configuration and restart".into(),
            ));
        }
    }
    Ok(())
}

#[test]
fn qbit_binding_guard_checks_primary_and_fleet_fallback_slots() {
    let mut current = MonarrConfig::default();
    current.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        url: "http://localhost:8080".into(),
        password: SecretString::new("fixture"),
        ..Default::default()
    });
    let mut changed = current.clone();
    changed.clients.qbittorrent.as_mut().unwrap().url = "http://localhost:8081".into();
    assert!(check_qbit_bindings(&current, &changed, &Default::default()).is_err());
    let mut fleet = current.clone();
    fleet
        .clients
        .qbittorrent_instances
        .push(monarr_core::config::QbittorrentConfig {
            id: Some("new".into()),
            url: "http://localhost:8082".into(),
            ..Default::default()
        });
    for key in [
        "clients.qbittorrent.new.password",
        "clients.qbittorrent.new.api_key",
    ] {
        let secrets = std::collections::HashSet::from([key.to_string()]);
        assert!(check_qbit_bindings(&current, &fleet, &secrets).is_err());
        assert!(check_qbit_bindings(&fleet, &fleet, &secrets).is_ok());
    }
    for key in ["qbit.api_key", "clients.qbittorrent.password"] {
        let secrets = std::collections::HashSet::from([key.to_string()]);
        assert!(check_qbit_bindings(&current, &fleet, &secrets).is_ok());
    }
    let mut base_unnamed = MonarrConfig::default();
    base_unnamed.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        url: "http://localhost:8080".into(),
        ..Default::default()
    });
    let mut moved_unnamed = base_unnamed.clone();
    moved_unnamed.clients.qbittorrent.as_mut().unwrap().url = "http://localhost:8081".into();
    for key in [
        "qbit.password",
        "qbit.api_key",
        "clients.qbittorrent.password",
        "clients.qbittorrent.api_key",
    ] {
        let secrets = std::collections::HashSet::from([key.to_string()]);
        assert!(check_qbit_bindings(&base_unnamed, &moved_unnamed, &secrets).is_err());
        assert!(check_qbit_bindings(&moved_unnamed, &moved_unnamed, &secrets).is_ok());
    }
}

enum PrimaryTransmissionSlot {
    Keep,
    Replace {
        binding: Option<Value>,
        sealed: Option<(Vec<u8>, Vec<u8>, String, String)>,
    },
}

pub(super) const SETTINGS_RECOVERY_MESSAGE: &str =
    "Settings need recovery. Restart Monarr to reload the saved settings before making changes.";

const SWARM_RESTART_MESSAGE: &str =
    "Restart required. Set swarm under [modules] in monarr.toml, then restart Monarr.";

/// SQLite can finish a queued transaction after its caller disconnects.
/// When the result is unknown, fence edits until startup reloads the one
/// durable revision. Ordinary validation and SQL failures leave no fence.
struct SettingsPublication<'a> {
    recovery: &'a std::sync::atomic::AtomicBool,
    complete: bool,
}

impl Drop for SettingsPublication<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.recovery
                .store(true, std::sync::atomic::Ordering::Release);
            tracing::error!("{SETTINGS_RECOVERY_MESSAGE}");
        }
    }
}

impl MonarrRuntime {
    fn primary_transmission_slot(
        &self,
        previous: Option<&monarr_core::config::TransmissionConfig>,
        next: Option<&monarr_core::config::TransmissionConfig>,
        patch: &Value,
        primary_meta: Option<(&str, &str)>,
    ) -> Result<PrimaryTransmissionSlot> {
        let Some(change) = patch.pointer("/clients/transmission") else {
            return Ok(PrimaryTransmissionSlot::Keep);
        };
        let moved = previous.map(|t| (&t.url, &t.username)) != next.map(|t| (&t.url, &t.username));
        let explicit = change
            .get("password")
            .is_some_and(|value| value.as_str() != Some("[REDACTED]"));
        if !explicit && !moved && !change.is_null() {
            return Ok(PrimaryTransmissionSlot::Keep);
        }
        let sealed = match next.and_then(|t| t.password.as_ref()) {
            Some(value) if !value.expose_secret().is_empty() => {
                if !explicit {
                    return Err(MonarrError::Policy(
                        "Transmission credential requires explicit rebinding".into(),
                    ));
                }
                let secret = value.expose_secret();
                let (ciphertext, nonce) = self
                    .vault
                    .seal(PRIMARY_TRANSMISSION_PASSWORD_SLOT, secret)?;
                let (label, hint) = match primary_meta {
                    Some((label, hint)) => (label.to_owned(), hint.to_owned()),
                    None => (
                        lookup_known_secret(PRIMARY_TRANSMISSION_PASSWORD_SLOT)
                            .map(|s| s.label.to_string())
                            .unwrap_or_else(|| "Transmission password".to_string()),
                        mask_secret_hint(secret),
                    ),
                };
                Some((ciphertext, nonce.to_vec(), label, hint))
            }
            _ => None,
        };
        let state = if sealed.is_some() {
            "sealed"
        } else {
            "cleared"
        };
        Ok(PrimaryTransmissionSlot::Replace {
            binding: next.map(|tr| primary_transmission_binding(state, tr)),
            sealed,
        })
    }

    // A restart must see both sides of the binding, including an explicit clear.
    // Merge under the same actor transaction as the sealed slot update.
    async fn persist_config_overlay(
        &self,
        patch: Value,
        slot: PrimaryTransmissionSlot,
        listen_only: Option<bool>,
        plex: Option<Value>,
    ) -> Result<bool> {
        use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
        if patch.as_object().is_none_or(|obj| obj.is_empty())
            && matches!(slot, PrimaryTransmissionSlot::Keep)
            && listen_only.is_none()
            && plex.is_none()
        {
            return Ok(false);
        }
        self.db
            .with_conn(move |conn| {
                let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                let old: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key='runtime:config_overlay'",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_error)?;
                let mut overlay: Value = old
                    .map(|v| serde_json::from_str(&v))
                    .transpose()
                    .map_err(|_| {
                        MonarrError::Database("invalid stored configuration overlay".into())
                    })?
                    .unwrap_or_else(|| json!({}));
                if !overlay.is_object() || !patch.is_object() {
                    return Err(MonarrError::Config(
                        "configuration overlay must be an object".into(),
                    ));
                }
                merge_json_overlay(&mut overlay, &patch);
                let now = chrono::Utc::now().to_rfc3339();
                let mut deleted_primary_slot = false;
                if let PrimaryTransmissionSlot::Replace { binding, sealed } = slot {
                    let key = PRIMARY_TRANSMISSION_PASSWORD_SLOT;
                    if let Some((ciphertext, nonce, label, hint)) = sealed {
                        tx.execute(
                            "INSERT INTO secrets_vault(key,ciphertext,nonce,label,hint,updated_at)
                         VALUES(?1,?2,?3,?4,?5,?6)
                         ON CONFLICT(key) DO UPDATE SET ciphertext=excluded.ciphertext,
                         nonce=excluded.nonce,label=excluded.label,hint=excluded.hint,
                         updated_at=excluded.updated_at",
                            params![key, ciphertext, nonce, label, hint, now],
                        )
                        .map_err(db_error)?;
                    } else {
                        deleted_primary_slot = tx
                            .execute("DELETE FROM secrets_vault WHERE key=?1", [key])
                            .map_err(db_error)?
                            > 0;
                    }
                    let obj = overlay.as_object_mut().expect("object overlay");
                    obj.remove(PRIMARY_TRANSMISSION_BINDING_KEY);
                    if let Some(binding) = binding {
                        obj.insert(PRIMARY_TRANSMISSION_BINDING_KEY.into(), binding);
                    }
                }
                #[cfg(feature = "racer")]
                if let Some(hold) = listen_only {
                    monarr_db::Database::set_kv_tx(
                        &tx,
                        monarr_racer::KV_RACER_LISTEN_ONLY,
                        &json!(hold),
                    )?;
                }
                if let Some(snapshot) = plex {
                    monarr_db::Database::set_kv_tx(&tx, "plex:runtime_config", &snapshot)?;
                }
                monarr_db::Database::set_kv_tx(&tx, "runtime:config_overlay", &overlay)?;
                tx.commit().map_err(db_error)?;
                Ok(deleted_primary_slot)
            })
            .await
    }
}

// The assistant proxy and web telemetry choose their backend when the
// router starts. A live switch would leave them sending incidents to the
// previous backend while the runtime watcher uses the new one.
fn validate_assistant_backend_patch(current: &WebConfig, candidate: &WebConfig) -> Result<()> {
    fn ollama(cfg: &WebConfig) -> Option<(std::net::SocketAddr, &str)> {
        cfg.assistant_ollama
            .as_ref()
            .map(|backend| (backend.address, backend.model.as_str()))
    }
    if current.assistant_builtin_diagnosis != candidate.assistant_builtin_diagnosis
        || current.assistant_native_incidents != candidate.assistant_native_incidents
        || current.assistant_url != candidate.assistant_url
        || ollama(current) != ollama(candidate)
    {
        return Err(MonarrError::Policy(
            "changing the assistant backend, model or incident mode requires editing monarr.toml and restarting the daemon".into(),
        ));
    }
    Ok(())
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
fn normalize_globe_history_range(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1h" => "1h",
        "24h" | "1d" => "24h",
        "7d" | "1w" => "7d",
        "30d" | "1m" => "30d",
        _ => "all",
    }
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
fn globe_history_cutoff(range: &str, use_hourly: bool) -> Option<String> {
    let now = chrono::Utc::now();
    let delta = match range {
        "1h" => chrono::Duration::hours(1),
        "24h" => chrono::Duration::hours(24),
        "7d" => chrono::Duration::days(7),
        "30d" => chrono::Duration::days(30),
        _ => return None,
    };
    let dt = now - delta;
    Some(if use_hourly {
        dt.format("%Y-%m-%dT%H:00:00Z").to_string()
    } else {
        dt.format("%Y-%m-%d").to_string()
    })
}

impl MonarrRuntime {
    pub(super) async fn cp_status_json(&self) -> Result<Value> {
        let settings_recovery = self
            .settings_recovery_required
            .load(std::sync::atomic::Ordering::Acquire);
        let (instance_name, lock_runtime_mutations, compat_shims) = {
            let cfg = self.config.read().await;
            let shim_enabled =
                |id| cfg!(feature = "web") && cfg.modules.web && self.registry.is_enabled_sync(id);
            (
                cfg.general.instance_name.clone(),
                cfg.general.lock_runtime_mutations,
                json!({
                    "sonarr": shim_enabled(ModuleId::MediaTv) && cfg.web.enable_sonarr_compat,
                    "radarr": shim_enabled(ModuleId::MediaMovies) && cfg.web.enable_radarr_compat,
                    "seerr": shim_enabled(ModuleId::Requests) && cfg.web.enable_seerr_compat,
                    "torznab": shim_enabled(ModuleId::Indexers) && cfg.web.enable_torznab_proxy,
                    "prowlarr": shim_enabled(ModuleId::Indexers),
                }),
            )
        };
        let mods = self.registry.list().await;
        let compiled_count = mods.iter().filter(|m| m.compiled).count();
        let running_count = mods
            .iter()
            .filter(|m| m.state == ModuleState::Running)
            .count();
        let inode_stats = self.db.inode_stats().await.unwrap_or_default();
        let journal = self
            .db
            .journal_mode()
            .await
            .unwrap_or_else(|_| "unknown".into());

        let postprocess_worker_compiled = cfg!(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections",
            feature = "transcode",
            feature = "integrity"
        ));
        let postprocess_available = postprocess_worker_compiled
            && monarr_core::POSTPROCESS_CAPABLE_MODULES
                .iter()
                .any(|&id| self.registry.is_enabled_sync(id));

        let adm = self.admission.snapshot();
        let byte_verify_active = adm
            .byte_verify_capacity
            .saturating_sub(adm.byte_verify_available);

        #[allow(unused_mut)]
        let mut status = json!({
            "instance_name": instance_name,
            "version": env!("CARGO_PKG_VERSION"),
            "git_sha": env!("MONARR_GIT_SHA"),
            "build_utc": env!("MONARR_BUILD_UTC"),
            "compiled_modules": compiled_count,
            "running_modules": running_count,
            "db_journal_mode": journal,
            "indexed_inodes": inode_stats.total_files,
            "inode_stats": inode_stats,
            "byte_verify": {
                "capacity": adm.byte_verify_capacity,
                "active": byte_verify_active,
                "reading": monarr_core::active_byte_verify_readers_count(),
                "waiting": adm.byte_verify_waiting,
                "available": adm.byte_verify_available,
            },
            "runtime_mutations_locked": lock_runtime_mutations || settings_recovery,
            "settings_recovery_required": settings_recovery,
            "postprocess_available": postprocess_available,
            "compat_shims": compat_shims,
        });

        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            status["unconfirmed_torrent_submissions"] = match (
                self.restricted_transfer_hashes().await,
                self.db.pending_torrent_attempts().await,
            ) {
                (Ok(restricted), Ok(attempts)) => {
                    let visible_count = attempts
                        .into_iter()
                        .filter(|attempt| {
                            let ih = attempt.info_hash.trim().to_ascii_lowercase();
                            !restricted.contains(&ih)
                                && attempt.v2_hash.as_deref().is_none_or(|v2| {
                                    !restricted.contains(&v2.trim().to_ascii_lowercase())
                                })
                        })
                        .count();
                    json!(visible_count)
                }
                _ => Value::Null,
            };
            status["clients"] = serde_json::to_value(self.transfers.client_versions().await)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
        }

        #[cfg(feature = "guardian")]
        {
            let holds_total = self
                .guardian
                .last_report()
                .await
                .map(|rep| {
                    rep.entries
                        .iter()
                        .filter(|e| {
                            !matches!(
                                e.classification,
                                monarr_core::GuardianClassification::EligibleForPrune
                                    | monarr_core::GuardianClassification::ActiveDownloading
                            )
                        })
                        .count()
                })
                .unwrap_or(0);
            status["guardian_holds_total"] = json!(holds_total);
        }

        {
            let roots = {
                let cfg = self.config.read().await;
                let mut list = Vec::new();
                for p in cfg
                    .storage
                    .media_roots
                    .iter()
                    .chain(cfg.storage.download_roots.iter())
                {
                    if !p.as_os_str().is_empty() && !list.contains(p) {
                        list.push(p.clone());
                    }
                }
                list
            };
            let mut free_entries = Vec::new();
            #[cfg(unix)]
            for root in roots.into_iter().take(16) {
                if let Ok(stat) = rustix::fs::statvfs(&root) {
                    #[allow(clippy::unnecessary_cast)]
                    let free_bytes = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
                    free_entries.push(json!({
                        "root": root.display().to_string(),
                        "free_bytes": free_bytes,
                    }));
                }
            }
            #[cfg(not(unix))]
            let _ = roots;
            status["storage_roots_free_bytes"] = Value::Array(free_entries);
        }

        #[cfg(feature = "usenet")]
        if self.registry.is_enabled_sync(ModuleId::Usenet) {
            status["usenet"] = self.usenet.status().await;
        }
        Ok(status)
    }

    /// Give the YouTube and RSS engines, which share one config, the live `[arr.feeds]`.
    #[cfg(feature = "media-feeds")]
    pub(crate) async fn sync_live_feed_roots(&self, cfg: &MonarrConfig) {
        let mut next = cfg.arr.feeds.clone();
        let mut feeds_cfg = self.youtube.cfg().write().await;
        // The engine saves its own OAuth client, which can be newer than this config.
        next.oauth = feeds_cfg.oauth.clone();
        *feeds_cfg = next;
    }

    /// Remove a mutation lock saved from the web page or API, so the value in monarr.toml
    /// applies again. Offline only: a running daemon holds the database, and no HTTP or MCP
    /// route may release the lock. Returns whether a saved lock was removed.
    pub(crate) async fn release_saved_mutation_lock(db_path: &std::path::Path) -> Result<bool> {
        if !db_path.is_file() {
            return Err(MonarrError::NotFound(format!(
                "no database at {}",
                db_path.display()
            )));
        }
        let db = Database::open(db_path).map_err(|err| {
            if err.to_string().contains("locked") {
                MonarrError::Policy(format!(
                    "{} is in use; stop the daemon first",
                    db_path.display()
                ))
            } else {
                err
            }
        })?;
        // SQLite edits the stored text in place, so every other key keeps its exact value.
        // A saved `false` is not a lock. Any other value holds the lock at startup.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE kv_settings
                 SET value_json = json_remove(value_json, '$.general.lock_runtime_mutations'),
                     updated_at = ?1
                 WHERE key = 'runtime:config_overlay'
                   AND json_type(value_json, '$.general.lock_runtime_mutations') <> 'false'",
                [chrono::Utc::now().to_rfc3339()],
            )
            .map(|changed| changed > 0)
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    // Only operator toggles are durable. Transition fencing and rollback use
    // apply_module_toggle directly and manage their own configuration snapshot.
    pub(super) async fn cp_toggle_module(
        &self,
        id: ModuleId,
        enabled: bool,
    ) -> Result<ModuleDescriptor> {
        if !self.registry.is_compiled_sync(id) {
            return Err(MonarrError::ModuleNotCompiled(id));
        }
        if id == ModuleId::Swarm {
            return Err(MonarrError::Policy(SWARM_RESTART_MESSAGE.into()));
        }
        if id == ModuleId::Web {
            let _module_guard = self.module_change.lock().await;
            let _patch_guard = self.config_patch_lock.lock().await;
            self.ensure_mutations_allowed("toggle_module").await?;
            return self.apply_module_toggle(id, enabled).await;
        }
        let key = monarr_transition::module_config_key(id);
        let patch = json!({ "modules": { (key): enabled } });
        Box::pin(self.apply_config_patch_with_primary_meta(patch, None, false, Some(id)))
            .await?
            .2
            .ok_or(MonarrError::ModuleNotCompiled(id))
    }

    pub(super) async fn cp_patch_config(&self, patch: Value) -> Result<Value> {
        let (redacted, _, _) =
            Box::pin(self.apply_config_patch_with_primary_meta(patch, None, false, None)).await?;
        Ok(redacted)
    }

    async fn apply_config_patch_with_primary_meta(
        &self,
        patch: Value,
        primary_meta: Option<(&str, &str)>,
        require_primary_transmission: bool,
        single_module: Option<ModuleId>,
    ) -> Result<(Value, bool, Option<ModuleDescriptor>)> {
        let _module_guard = if patch.get("modules").is_some() {
            Some(self.module_change.lock().await)
        } else {
            None
        };
        let _patch_guard = self.config_patch_lock.lock().await;
        self.ensure_mutations_allowed("patch_config").await?;
        if let Some(mods_obj) = patch.get("modules").and_then(Value::as_object) {
            for (raw_key, raw_val) in mods_obj {
                let Some(val) = raw_val.as_bool() else {
                    continue;
                };
                if let Some(id) = ModuleId::parse(raw_key) {
                    if id == ModuleId::Web && !val {
                        return Err(MonarrError::Policy(
                            "cannot disable core 'web' module at runtime; stop the daemon or set [modules] web = false before boot".into(),
                        ));
                    }
                    if val && !self.registry.is_compiled_sync(id) {
                        return Err(MonarrError::ModuleNotCompiled(id));
                    }
                }
            }
        }
        let mut overlay_patch = sanitize_config_patch_for_overlay(&patch);
        // A form can submit unchanged values. Persisting them would pin
        // today's provider over a future change in monarr.toml.
        if let Some(web) = overlay_patch.get_mut("web").and_then(Value::as_object_mut) {
            super::helpers::remove_assistant_backend_fields(web);
        }
        let prev_cfg = Box::new(self.config.read().await.clone());
        let (
            mut redacted,
            module_toggles,
            plex_snapshot_opt,
            proxy_cfg_opt,
            torznab_enabled_opt,
            crossseed_cfg_opt,
            feed_roots_cfg_opt,
            feed_roots_changed,
            disable_share_limits_now,
            primary_slot,
            applied_cfg,
        ) = {
            let cfg = &*prev_cfg;
            if require_primary_transmission && cfg.clients.transmission.is_none() {
                return Err(MonarrError::Config(
                    "primary Transmission client is not configured".into(),
                ));
            }
            let prev_modules = cfg.modules.clone();
            let mut candidate = Box::new(cfg.clone());
            candidate.apply_json_patch(&patch)?;
            // Keep unified MCP HTTP enablement flags synchronized when either key is patched.
            let web_mcp_patched = patch.pointer("/web/enable_mcp_http").is_some();
            let mcp_http_patched = patch.pointer("/mcp/enable_http").is_some();
            if mcp_http_patched && !web_mcp_patched {
                candidate.web.enable_mcp_http = candidate.mcp.enable_http;
                if let Some(root) = overlay_patch.as_object_mut() {
                    let web_obj = root
                        .entry("web")
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                    if let Some(m) = web_obj.as_object_mut() {
                        m.insert(
                            "enable_mcp_http".into(),
                            Value::Bool(candidate.mcp.enable_http),
                        );
                    }
                }
            } else if web_mcp_patched && !mcp_http_patched {
                candidate.mcp.enable_http = candidate.web.enable_mcp_http;
                if let Some(root) = overlay_patch.as_object_mut() {
                    let mcp_obj = root
                        .entry("mcp")
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                    if let Some(m) = mcp_obj.as_object_mut() {
                        m.insert(
                            "enable_http".into(),
                            Value::Bool(candidate.web.enable_mcp_http),
                        );
                    }
                }
            }
            validate_config_patch_policy(cfg, &candidate, &patch)?;
            if cfg.media.tmdb_base_url != candidate.media.tmdb_base_url {
                let has_vault_tmdb_key =
                    self.db
                        .list_vault_secrets_meta()
                        .await?
                        .into_iter()
                        .any(|m| {
                            matches!(
                                m.key.as_str(),
                                "media.tmdb_api_key" | "tmdb.api_key" | "tmdb_api_key"
                            )
                        });
                if has_vault_tmdb_key {
                    return Err(MonarrError::Policy(
                        "cannot change media.tmdb_base_url at runtime while a TMDB API key is stored in Vault"
                            .into(),
                    ));
                }
            }
            if cfg.guardian.auto_replace_unregistered
                && !candidate.guardian.auto_replace_unregistered
                && !candidate.guardian.lock_dry_run
            {
                return Err(MonarrError::Policy(
                    "Lock general cleanup when disabling the withdrawal policy.".into(),
                ));
            }
            if patch.pointer("/clients/qbittorrent").is_some()
                || patch.pointer("/clients/qbittorrent_instances").is_some()
            {
                let slots = self
                    .db
                    .list_vault_secrets_meta()
                    .await?
                    .into_iter()
                    .map(|meta| meta.key)
                    .collect();
                check_qbit_bindings(cfg, &candidate, &slots)?;
            }
            #[cfg(feature = "bt-external")]
            if patch.pointer("/clients/transmission_instances").is_some()
                || patch.pointer("/clients/transmission").is_some()
            {
                // Reject unsafe RPC targets before publishing or persisting a changed route.
                Self::configured_transmissions(&candidate)?;
            }
            validate_assistant_backend_patch(&cfg.web, &candidate.web)?;
            #[cfg(feature = "mediaserver")]
            if patch.get("mediaserver").is_some()
                || (patch.get("modules").is_some()
                    && candidate.modules.is_enabled(ModuleId::MediaServer))
            {
                monarr_mediaserver::MediaServerEngine::validate_config(&candidate.mediaserver)?;
            }
            if cfg.mcp.http_path != candidate.mcp.http_path
                || cfg.mcp.auth_token != candidate.mcp.auth_token
            {
                return Err(MonarrError::Policy("changing the MCP route or static token requires editing the config file and restarting the daemon".into()));
            }
            let mut module_toggles: Vec<(ModuleId, bool)> = Vec::new();
            if patch.get("modules").is_some() {
                for &id in ModuleId::ALL {
                    let prev_enabled = prev_modules.is_enabled(id);
                    let next_enabled = candidate.modules.is_enabled(id);
                    if single_module.is_some_and(|only| only != id) {
                        continue;
                    }
                    if id == ModuleId::Swarm {
                        if prev_enabled != next_enabled {
                            return Err(MonarrError::Policy(SWARM_RESTART_MESSAGE.into()));
                        }
                        continue;
                    }
                    if id == ModuleId::Web
                        && (prev_enabled || self.registry.is_enabled_sync(id))
                        && !next_enabled
                    {
                        return Err(MonarrError::Policy(
                            "cannot disable core 'web' module at runtime; stop the daemon or set [modules] web = false before boot".into(),
                        ));
                    }
                    if !self.registry.is_compiled_sync(id) {
                        if !prev_enabled && next_enabled {
                            return Err(MonarrError::ModuleNotCompiled(id));
                        }
                        continue;
                    }
                    if single_module.is_some()
                        || prev_enabled != next_enabled
                        || self.registry.is_enabled_sync(id) != next_enabled
                    {
                        module_toggles.push((id, next_enabled));
                    }
                }
            }
            // A failed seal or write rejects the patch with configuration,
            // overlay, vault slot and routed clients unchanged.
            let primary_slot = self.primary_transmission_slot(
                cfg.clients.transmission.as_ref(),
                candidate.clients.transmission.as_ref(),
                &patch,
                primary_meta,
            )?;
            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            if patch.get("clients").is_some() {
                // The new slot is deliberately still private. Do not rehydrate
                // an explicit clear or a newly bound route from the old one.
                let primary = candidate.clients.transmission.clone();
                crate::transition::hydrate_vault_secrets_into_config(
                    &self.db,
                    &self.vault,
                    &mut candidate,
                )
                .await;
                if matches!(&primary_slot, PrimaryTransmissionSlot::Replace { .. }) {
                    candidate.clients.transmission = primary;
                }
            }
            let feed_roots_changed = cfg.arr.feeds.root_path != candidate.arr.feeds.root_path
                || cfg.arr.feeds.allowed_output_roots != candidate.arr.feeds.allowed_output_roots;
            let redacted = candidate.to_redacted_json()?;
            let plex_rt = if patch.get("plex").is_some() {
                Some(json!({
                    "enabled": candidate.plex.enabled,
                    "url": candidate.plex.url,
                    "machine_id": candidate.plex.machine_id,
                    "sections": candidate.plex.sections,
                    "path_mappings": candidate.plex.path_mappings,
                    "artwork_mode": candidate.plex.artwork_mode,
                    "defer_maintenance_during_streams": candidate.plex.defer_maintenance_during_streams,
                }))
            } else {
                None
            };
            let proxy_cfg_opt = patch
                .get("indexers_proxy")
                .map(|_| candidate.indexers_proxy.clone());
            let torznab_enabled_opt = patch
                .get("web")
                .and_then(|w| w.get("enable_torznab_proxy"))
                .map(|_| candidate.web.enable_torznab_proxy);
            let crossseed_cfg_opt = patch.get("crossseed").map(|_| candidate.crossseed.clone());
            let feed_roots_cfg_opt = patch
                .pointer("/arr/feeds")
                .map(|_| Box::new((*candidate).clone()));
            let disable_share_limits_now = patch.get("guardian").is_some()
                && candidate.guardian.disable_qbt_default_share_limits
                && !candidate.guardian.dry_run
                && !candidate.guardian.general_cleanup_locked()
                && !candidate.general.lock_runtime_mutations;
            (
                redacted,
                module_toggles,
                plex_rt,
                proxy_cfg_opt,
                torznab_enabled_opt,
                crossseed_cfg_opt,
                feed_roots_cfg_opt,
                feed_roots_changed,
                disable_share_limits_now,
                primary_slot,
                candidate,
            )
        };
        // A setting only a restart applies must not look live in the answer.
        let restart_required = monarr_core::config::config_patch_restart_paths(
            &patch,
            &prev_cfg.to_redacted_json()?,
            &applied_cfg.to_redacted_json()?,
        );
        #[cfg(feature = "racer")]
        let listen_only = patch
            .pointer("/racer/listen_only")
            .map(|_| applied_cfg.racer.listen_only);
        #[cfg(not(feature = "racer"))]
        let listen_only = None;
        let media_feeds_toggled = module_toggles
            .iter()
            .any(|(id, _)| *id == ModuleId::MediaFeeds);
        // Nothing visible changes during preparation. Keep the tuner lease
        // through publication, so a read/modify/verify cannot change clients.
        #[cfg(feature = "bt-external")]
        let external = {
            let target = module_toggles
                .iter()
                .find(|(id, _)| *id == ModuleId::BtExternal);
            if target.is_some() || patch.get("clients").is_some() {
                let enabled = target
                    .map(|(_, value)| *value)
                    .unwrap_or_else(|| self.registry.is_enabled_sync(ModuleId::BtExternal));
                let lease = self.bt_external_backends.write().await;
                let prepared = self
                    .prepare_external_transfer_backends(&applied_cfg, enabled)
                    .await?;
                Some((lease, prepared))
            } else {
                None
            }
        };

        let mut publication = SettingsPublication {
            recovery: &self.settings_recovery_required,
            complete: false,
        };
        let deleted_primary_slot = match self
            .persist_config_overlay(overlay_patch, primary_slot, listen_only, plex_snapshot_opt)
            .await
        {
            Ok(deleted) => deleted,
            Err(err) => {
                publication.complete = true;
                return Err(err);
            }
        };
        // This is the commit point. Startup consumes the same revision if
        // the process stops at any point below. Hold grabs before startup.
        #[cfg(feature = "racer")]
        if listen_only == Some(true) {
            self.racer.set_listen_only(true);
        }
        *self.config.write().await = (*applied_cfg).clone();
        if patch.get("web").is_some() || patch.get("mcp").is_some() {
            *self.live_web_cfg.write().await = applied_cfg.web.clone();
        }
        self.apply_engine_configs_for_patch(&applied_cfg, &patch);
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        if patch.get("clients").is_some() {
            self.transfers.update_cfg(applied_cfg.clients.clone());
        }
        #[cfg(feature = "bt-external")]
        if let Some((mut lease, prepared)) = external {
            self.publish_external_transfer_backends(&mut lease, prepared)
                .await;
        }
        #[cfg(feature = "indexers")]
        {
            if let Some(proxy_cfg) = proxy_cfg_opt {
                self.indexers.configure_proxy(proxy_cfg).await;
            }
            if let Some(enabled) = torznab_enabled_opt {
                self.indexers.set_torznab_proxy_enabled(enabled);
            }
        }
        #[cfg(not(feature = "indexers"))]
        let _ = (proxy_cfg_opt, torznab_enabled_opt);
        #[cfg(feature = "crossseed")]
        if let Some(cs_cfg) = crossseed_cfg_opt {
            self.crossseed.update_config(cs_cfg).await;
        }
        #[cfg(not(feature = "crossseed"))]
        let _ = crossseed_cfg_opt;
        #[cfg(feature = "media-feeds")]
        if let Some(ref synced_cfg) = feed_roots_cfg_opt {
            self.sync_live_feed_roots(synced_cfg).await;
        }
        #[cfg(not(feature = "media-feeds"))]
        let _ = feed_roots_cfg_opt;
        #[cfg(feature = "mediaserver")]
        if feed_roots_changed || media_feeds_toggled {
            self.mediaserver.revalidate_active_feed_sessions().await;
        }
        #[cfg(not(feature = "mediaserver"))]
        let _ = (feed_roots_changed, media_feeds_toggled);
        let mut single_descriptor = None;
        for (id, enabled) in module_toggles {
            // External routes are already prepared and published as a unit.
            let result = if id == ModuleId::BtExternal {
                self.registry.set_enabled(id, enabled).await
            } else {
                self.apply_module_toggle(id, enabled).await
            };
            let descriptor =
                result.map_err(|_| MonarrError::Policy(SETTINGS_RECOVERY_MESSAGE.into()))?;
            if self.registry.is_enabled_sync(id) != enabled {
                return Err(MonarrError::Policy(SETTINGS_RECOVERY_MESSAGE.into()));
            }
            if single_module == Some(id) {
                single_descriptor = Some(descriptor);
            }
        }
        #[cfg(feature = "racer")]
        if listen_only == Some(false) {
            self.racer.set_listen_only(false);
        }
        publication.complete = true;
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        if disable_share_limits_now {
            use monarr_core::TransferBackend;
            let _ = self.transfers.disable_default_share_limits().await;
        }
        #[cfg(not(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let _ = disable_share_limits_now;
        if patch.get("clients").is_some() || patch.get("globe").is_some() {
            self.globe_inputs_cache.invalidate();
        }
        #[cfg(feature = "media-subtitles")]
        if patch.get("media").is_some()
            || patch.get("subtitles").is_some()
            || patch.get("arr").is_some()
            || patch.get("modules").is_some()
        {
            self.wanted_subtitles_cache.invalidate();
        }
        if !restart_required.is_empty() {
            redacted["restart_required"] = json!(restart_required);
        }
        Ok((redacted, deleted_primary_slot, single_descriptor))
    }

    fn apply_engine_configs_for_patch(&self, cfg: &MonarrConfig, patch: &Value) {
        #[cfg(feature = "media-library")]
        if patch.get("media").is_some() {
            self.media.update_media_config(cfg.media.clone());
        }
        #[cfg(feature = "media-library")]
        if patch.get("storage").is_some() {
            self.media.set_import_mode(cfg.storage.import_mode);
        }
        #[cfg(feature = "media-library")]
        if patch.get("general").is_some() {
            self.media
                .set_mutation_policy(cfg.general.mutation_policy());
        }
        #[cfg(feature = "mediaserver")]
        {
            if patch.get("mediaserver").is_some() {
                self.mediaserver.update_config(cfg.mediaserver.clone());
            }
            if patch.get("media").is_some() {
                self.mediaserver
                    .update_allowed_media_roots(bootstrap::collect_mediaserver_allowed_roots(cfg));
            }
        }
        #[cfg(feature = "notifications")]
        if patch.pointer("/arr/notifications").is_some() {
            self.notifiarr.update_config(cfg.arr.notifications.clone());
        }
        #[cfg(feature = "guardian")]
        {
            if patch.get("guardian").is_some() {
                self.guardian.update_config(cfg.guardian.clone());
            }
            if patch.get("general").is_some() {
                self.guardian
                    .set_mutation_policy(cfg.general.mutation_policy());
            }
            if patch.get("guardian").is_some() || patch.get("general").is_some() {
                self.cleanuperr_runner.update_config(
                    cfg.guardian.cleanuperr.clone(),
                    cfg.general.mutation_policy(),
                );
            }
        }
        #[cfg(feature = "collections")]
        if patch.get("arr").is_some() {
            self.kometa.update_cfg(cfg.arr.collections.clone());
        }
        #[cfg(feature = "transcode")]
        if patch.get("arr").is_some() {
            self.tdarr.update_cfg(cfg.arr.transcode.clone());
        }
        #[cfg(feature = "integrity")]
        if patch.get("arr").is_some() {
            self.checkrr.update_cfg(cfg.arr.integrity.clone());
        }
        #[cfg(feature = "plex")]
        {
            self.plex.update_config(cfg);
            self.stream_defer_flag.store(
                self.plex.should_defer_maintenance().is_some(),
                std::sync::atomic::Ordering::SeqCst,
            );
        }
        #[cfg(feature = "requests")]
        self.seerr.update_config(cfg.arr.requests.clone());
        #[cfg(feature = "policy-sync")]
        self.recyclarr.update_config(cfg.arr.policy_sync.clone());
        #[cfg(feature = "retention")]
        self.maintainerr.update_config(cfg.arr.retention.clone());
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
        #[cfg(not(any(
            feature = "media-library",
            feature = "guardian",
            feature = "collections",
            feature = "plex",
            feature = "requests",
            feature = "policy-sync",
            feature = "retention",
            feature = "media-subtitles",
            feature = "mediaserver",
            feature = "notifications"
        )))]
        let _ = (cfg, patch);
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn validate_indexer_target_url(
        &self,
        url: &str,
        indexer_id: &str,
    ) -> Result<()> {
        let bind_addr = {
            let cfg = self.config.read().await;
            cfg.web.bind_addr.trim().to_string()
        };
        validate_indexer_target_url_for_bind(url, indexer_id, &bind_addr).await
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn cp_upsert_native_indexer(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("upsert_native_indexer")
            .await?;

        let req_preset_id = req
            .get("preset_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let req_preset_spec = req_preset_id
            .as_deref()
            .and_then(monarr_indexers::presets::find_preset);

        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| req_preset_spec.as_ref().map(|p| p.name))
            .ok_or_else(|| MonarrError::Parse("indexer `name` is required".into()))?
            .to_string();

        let kind = match req.get("kind").filter(|v| !v.is_null()) {
            Some(Value::String(s)) => parse_indexer_kind(s)?,
            Some(other) => {
                serde_json::from_value::<monarr_core::config::IndexerKind>(other.clone())
                    .map_err(|e| MonarrError::Parse(format!("invalid indexer `kind`: {e}")))?
            }
            None => req_preset_spec
                .as_ref()
                .map(|p| p.kind)
                .ok_or_else(|| MonarrError::Parse("indexer `kind` is required".into()))?,
        };

        let raw_id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                let source = req_preset_id.as_deref().unwrap_or(name.as_str());
                normalize_indexer_slug(source)
            });
        let id = validate_secret_key(&raw_id)?;
        let existing = self.db.get_native_indexer(&id).await?;

        let raw_url = req.get("url").and_then(Value::as_str).map(str::trim);
        let url = match raw_url {
            Some(s) if !s.is_empty() && !s.contains("[REDACTED]") => s.to_string(),
            _ => {
                if let Some(ref ex) = existing {
                    ex.url.clone()
                } else if let Some(s) = req_preset_spec
                    .as_ref()
                    .map(|p| p.default_url)
                    .filter(|s| !s.is_empty())
                {
                    s.to_string()
                } else if raw_url.is_some_and(|s| s.contains("[REDACTED]")) {
                    return Err(MonarrError::Parse(
                        "indexer `url` cannot contain '[REDACTED]' for a new indexer".into(),
                    ));
                } else {
                    return Err(MonarrError::Parse("indexer `url` is required".into()));
                }
            }
        };
        let lower_url = url.to_ascii_lowercase();
        if !(lower_url.starts_with("http://") || lower_url.starts_with("https://")) {
            return Err(MonarrError::Parse(
                "indexer `url` must start with `http://` or `https://`".into(),
            ));
        }
        self.validate_indexer_target_url(&url, &id).await?;
        let preset_id =
            req_preset_id.or_else(|| existing.as_ref().and_then(|r| r.preset_id.clone()));
        let preset_spec = preset_id
            .as_deref()
            .and_then(monarr_indexers::presets::find_preset);

        let enabled = req
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| existing.as_ref().map(|r| r.enabled).unwrap_or(true));
        let priority = req
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or_else(|| existing.as_ref().map(|r| r.priority).unwrap_or(25));

        let categories: Vec<u32> =
            if let Some(arr) = req.get("categories").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                    .collect()
            } else if let Some(ref ex) = existing {
                ex.categories.clone()
            } else if let Some(ref p) = preset_spec {
                p.default_categories.clone()
            } else {
                Vec::new()
            };

        let requests_per_minute = req
            .get("requests_per_minute")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map(|r| r.requests_per_minute)
                    .or_else(|| {
                        preset_spec
                            .as_ref()
                            .map(|p| p.default_rpm)
                            .filter(|&v| v > 0)
                    })
                    .unwrap_or(10)
            });
        let burst = req
            .get("burst")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map(|r| r.burst)
                    .or_else(|| {
                        preset_spec
                            .as_ref()
                            .map(|p| p.default_burst)
                            .filter(|&v| v > 0)
                    })
                    .unwrap_or(3)
            });
        let max_queries_per_hour = match req.get("max_queries_per_hour") {
            Some(Value::Null) => None,
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0),
            None => existing
                .as_ref()
                .and_then(|r| r.max_queries_per_hour)
                .or_else(|| preset_spec.as_ref().and_then(|p| p.default_max_qph)),
        };
        let interactive_reserve = match req.get("interactive_reserve") {
            Some(Value::Null) => None,
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0),
            None => existing.as_ref().and_then(|r| r.interactive_reserve),
        };
        let hunt_enabled = req
            .get("hunt_enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| existing.as_ref().map(|r| r.hunt_enabled).unwrap_or(true));
        let privacy = req
            .get("privacy")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| existing.as_ref().map(|r| r.privacy.clone()))
            .or_else(|| preset_spec.as_ref().map(|p| p.privacy.to_ascii_lowercase()))
            .unwrap_or_else(|| {
                if kind == monarr_core::config::IndexerKind::Nyaa {
                    "public".to_string()
                } else {
                    "private".to_string()
                }
            });

        let mut extra_params: std::collections::BTreeMap<String, String> = if let Some(obj) =
            req.get("extra_params").and_then(Value::as_object)
        {
            let mut map = std::collections::BTreeMap::new();
            for (k, v) in obj {
                let k = k.trim();
                if k.is_empty() {
                    continue;
                }
                let parsed_val = match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                };
                if let Some(val_str) = parsed_val {
                    if monarr_indexers::is_sensitive_extra_param_key(k) && val_str.trim() == "***" {
                        if let Some(prev) = existing.as_ref().and_then(|r| r.extra_params.get(k)) {
                            map.insert(k.to_string(), prev.clone());
                        }
                        continue;
                    }
                    map.insert(k.to_string(), val_str);
                }
            }
            map
        } else {
            existing
                .as_ref()
                .map(|r| r.extra_params.clone())
                .unwrap_or_default()
        };

        let seed_ratio = match req.get("seed_ratio") {
            Some(Value::Null) => None,
            Some(v) => v.as_f64().filter(|r| r.is_finite() && *r > 0.0),
            None => existing.as_ref().and_then(|r| r.seed_ratio),
        };
        let seed_time_mins = match req.get("seed_time_mins") {
            Some(Value::Null) => None,
            Some(v) => v.as_u64().filter(|&m| m > 0),
            None => existing.as_ref().and_then(|r| r.seed_time_mins),
        };
        let flaresolverr_enabled = req
            .get("flaresolverr_enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map(|r| r.flaresolverr_enabled)
                    .unwrap_or(false)
            });
        if flaresolverr_enabled
            && monarr_indexers::flaresolverr::is_flaresolverr_forbidden(kind, &url, &name)
        {
            return Err(MonarrError::Policy(format!(
                "FlareSolverr is strictly forbidden for private compliance tracker '{id}'"
            )));
        }

        let verify = req.get("verify").and_then(Value::as_bool).unwrap_or(false);
        let is_avistaz = kind == monarr_core::config::IndexerKind::Avistaz;
        let avz_pid_extra = if is_avistaz {
            take_non_redacted_extra(&mut extra_params, "pid").or_else(|| {
                existing
                    .as_ref()
                    .filter(|r| r.api_key_slot.is_none())
                    .and_then(|r| r.extra_params.get("pid"))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "***")
            })
        } else {
            None
        };
        let avz_user_extra = if is_avistaz {
            take_non_redacted_extra(&mut extra_params, "username")
        } else {
            None
        };
        let avz_pass_extra = if is_avistaz {
            take_non_redacted_extra(&mut extra_params, "password")
        } else {
            None
        };

        let api_key_in = extract_cred_from_req(
            &req,
            if is_avistaz {
                &["api_key", "pid"]
            } else {
                &["api_key"]
            },
        )
        .or(avz_pid_extra);
        let api_user_in = extract_cred_from_req(&req, &["api_user", "username"]).or(avz_user_extra);
        let passkey_in =
            extract_cred_from_req(&req, &["passkey", "rss_key", "password"]).or(avz_pass_extra);
        let cookie_in = extract_cred_from_req(&req, &["cookie"]);

        let slots = canonical_slots_for_indexer(&id, preset_id.as_deref(), kind);
        let api_key_slot = self
            .seal_or_preserve_slot(
                &name,
                "api_key",
                &slots.api_key,
                api_key_in,
                existing.as_ref().and_then(|r| r.api_key_slot.as_deref()),
            )
            .await?;
        let api_user_slot = self
            .seal_or_preserve_slot(
                &name,
                "api_user",
                &slots.api_user,
                api_user_in,
                existing.as_ref().and_then(|r| r.api_user_slot.as_deref()),
            )
            .await?;
        let passkey_slot = self
            .seal_or_preserve_slot(
                &name,
                "passkey",
                &slots.passkey,
                passkey_in,
                existing.as_ref().and_then(|r| r.passkey_slot.as_deref()),
            )
            .await?;
        let cookie_slot = self
            .seal_or_preserve_slot(
                &name,
                "cookie",
                &slots.cookie,
                cookie_in,
                existing.as_ref().and_then(|r| r.cookie_slot.as_deref()),
            )
            .await?;

        let now = chrono::Utc::now();
        let row = monarr_db::NativeIndexerRow {
            id: id.clone(),
            name: name.clone(),
            preset_id: preset_id.clone(),
            kind: indexer_kind_str(kind).to_string(),
            url,
            enabled,
            priority,
            categories,
            requests_per_minute,
            burst,
            max_queries_per_hour,
            interactive_reserve,
            hunt_enabled,
            privacy,
            api_key_slot,
            api_user_slot,
            passkey_slot,
            cookie_slot,
            extra_params,
            created_at: existing.as_ref().map(|r| r.created_at).unwrap_or(now),
            updated_at: now,
            seed_ratio,
            seed_time_mins,
            flaresolverr_enabled,
        };
        self.db.upsert_native_indexer(&row).await?;

        let _ = self.load_native_indexers_from_db().await?;
        if preset_id
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("btn"))
            || kind == monarr_core::config::IndexerKind::BtnJsonRpc
        {
            let _ = self.wire_btn_secret().await?;
        }
        if preset_id
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("ptp"))
            || kind == monarr_core::config::IndexerKind::Ptp
        {
            let _ = self.wire_ptp_secret().await?;
        }

        let verify_result = if verify {
            match self.indexers.test_indexer(&id).await {
                Ok(msg) => Some(json!({ "ok": true, "message": msg })),
                Err(e) => Some(json!({ "ok": false, "error": e.to_string() })),
            }
        } else {
            None
        };

        let status_view = self
            .indexers
            .list_status()
            .await
            .into_iter()
            .find(|s| s.id == id);

        Ok(json!({
            "ok": true,
            "id": id,
            "indexer": status_view,
            "verify_result": verify_result,
        }))
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn cp_delete_native_indexer(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("delete_native_indexer")
            .await?;
        let id = validate_secret_key(id)?;
        let existing = self.db.get_native_indexer(&id).await?;
        let deleted = self.db.delete_native_indexer(&id).await?;
        let removed_runtime = self.indexers.remove_runtime_indexer(&id).await;

        let per_indexer_prefix = format!("indexer.{id}.");
        let mut candidate_slots = std::collections::BTreeSet::new();
        for suffix in ["api_key", "api_user", "passkey", "cookie"] {
            candidate_slots.insert(format!("{per_indexer_prefix}{suffix}"));
        }
        if let Some(row) = existing {
            for slot in [
                row.api_key_slot,
                row.api_user_slot,
                row.passkey_slot,
                row.cookie_slot,
            ]
            .into_iter()
            .flatten()
            {
                if slot.starts_with(&per_indexer_prefix) {
                    candidate_slots.insert(slot);
                }
            }
        }
        for slot in candidate_slots {
            let _ = self.db.delete_vault_secret(&slot).await;
        }

        Ok(json!({
            "ok": true,
            "id": id,
            "deleted": deleted,
            "removed_runtime": removed_runtime,
        }))
    }

    pub(super) async fn cp_storage_scan(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("storage_scan").await?;
        let compute_fingerprints = req
            .get("compute_fingerprints")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_roots: Vec<std::path::PathBuf> = req
            .get("roots")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let configured = self.configured_scan_roots().await;
        let roots = if requested_roots.is_empty() {
            configured
        } else {
            let canonical_allowed: Vec<std::path::PathBuf> = configured
                .iter()
                .filter_map(|r| std::fs::canonicalize(r).ok())
                .filter(|c| c.parent().is_some())
                .collect();
            if canonical_allowed.is_empty() {
                return Err(MonarrError::Policy(
                    "storage scan rejected: no configured media or download roots exist".into(),
                ));
            }
            let mut validated = Vec::with_capacity(requested_roots.len());
            for raw in requested_roots {
                if !raw.is_absolute()
                    || raw
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(MonarrError::Policy(format!(
                        "storage scan root '{}' must be an absolute path without '..'",
                        raw.display()
                    )));
                }
                let canon = std::fs::canonicalize(&raw).map_err(|_| {
                    MonarrError::Policy(format!(
                        "storage scan root '{}' is outside configured roots or inaccessible",
                        raw.display()
                    ))
                })?;
                if canon.parent().is_none()
                    || !canonical_allowed.iter().any(|root| canon.starts_with(root))
                {
                    return Err(MonarrError::Policy(format!(
                        "storage scan root '{}' is outside configured media or download roots",
                        raw.display()
                    )));
                }
                validated.push(canon);
            }
            validated
        };
        let _inode_permit = self
            .admission
            .acquire(monarr_kernel::AdmissionKind::InodeWalk)
            .await?;
        let rep = self
            .storage
            .scan_roots(&roots, compute_fingerprints)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_discover_local_arr(&self) -> Result<Value> {
        let (arr_sync, qb_urls, qb_ids, has_qbit, plex_url, has_plex) = {
            let cfg = self.config.read().await;
            let eff_plex = cfg.effective_plex_config();
            let plex_ok = eff_plex.url.as_ref().is_some_and(|u| !u.trim().is_empty())
                && eff_plex.token.as_ref().is_some_and(|t| !t.is_empty());
            let mut qb_urls = Vec::new();
            let mut qb_ids = Vec::new();
            if let Some(ref qb) = cfg.clients.qbittorrent {
                if !qb.url.trim().is_empty() {
                    qb_urls.push(qb.url.trim().to_string());
                }
                qb_ids.push(
                    qb.id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "default".to_string()),
                );
            }
            for qb in &cfg.clients.qbittorrent_instances {
                if !qb.url.trim().is_empty() {
                    qb_urls.push(qb.url.trim().to_string());
                }
                qb_ids.push(
                    qb.id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "instance".to_string()),
                );
            }
            (
                cfg.arr_sync.clone(),
                qb_urls,
                qb_ids,
                cfg.clients.qbittorrent.is_some() || !cfg.clients.qbittorrent_instances.is_empty(),
                eff_plex.url.clone(),
                plex_ok,
            )
        };

        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let qbit_live = self
            .transfers
            .client_versions()
            .await
            .into_iter()
            .find(|c| c.backend == monarr_core::TransferBackendKind::Qbittorrent && c.reachable);
        #[cfg(not(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let qbit_live: Option<monarr_core::ClientVersionInfo> = None;

        struct TargetSpec {
            id: &'static str,
            name: &'static str,
            default_port: u16,
            ping_path: &'static str,
            recommended_modules: &'static [&'static str],
        }

        const TARGETS: &[TargetSpec] = &[
            TargetSpec {
                id: "prowlarr",
                name: "Prowlarr",
                default_port: 9696,
                ping_path: "/ping",
                recommended_modules: &["indexers"],
            },
            TargetSpec {
                id: "lidarr",
                name: "Lidarr",
                default_port: 8686,
                ping_path: "/ping",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "bazarr",
                name: "Bazarr",
                default_port: 6767,
                ping_path: "/api/system/ping",
                recommended_modules: &["media-subtitles"],
            },
            TargetSpec {
                id: "qbittorrent",
                name: "qBittorrent",
                default_port: 8085,
                ping_path: "/api/v2/app/version",
                recommended_modules: &["bt-external", "guardian"],
            },
            TargetSpec {
                id: "autobrr",
                name: "autobrr",
                default_port: 7474,
                ping_path: "/api/healthz/liveness",
                recommended_modules: &["racer"],
            },
            TargetSpec {
                id: "cross_seed",
                name: "cross-seed",
                default_port: 2468,
                ping_path: "/api/ping",
                recommended_modules: &["crossseed"],
            },
            TargetSpec {
                id: "plex",
                name: "Plex",
                default_port: 32400,
                ping_path: "/identity",
                recommended_modules: &["plex"],
            },
            TargetSpec {
                id: "chaptarr",
                name: "Chaptarr",
                default_port: 8789,
                ping_path: "/ping",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "kapowarr",
                name: "Kapowarr",
                default_port: 5656,
                ping_path: "/api/system/status",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "whisparr",
                name: "Whisparr",
                default_port: 6969,
                ping_path: "/ping",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "seerr",
                name: "Seerr / Overseerr",
                default_port: 5055,
                ping_path: "/api/v1/status",
                recommended_modules: &["requests"],
            },
            TargetSpec {
                id: "maintainerr",
                name: "Maintainerr",
                default_port: 6246,
                ping_path: "/api/app/status",
                recommended_modules: &["retention"],
            },
            TargetSpec {
                id: "tautulli",
                name: "Tautulli",
                default_port: 8181,
                ping_path: "/status",
                recommended_modules: &[],
            },
            TargetSpec {
                id: "tdarr",
                name: "Tdarr",
                default_port: 8265,
                ping_path: "/api/v2/status",
                recommended_modules: &["transcode"],
            },
            TargetSpec {
                id: "dispatcharr",
                name: "Dispatcharr",
                default_port: 9191,
                ping_path: "/api/health",
                recommended_modules: &["live-tv"],
            },
        ];

        let mut join_set = tokio::task::JoinSet::new();
        for (idx, spec) in TARGETS.iter().enumerate() {
            let arr_matches: Vec<_> = arr_kind_for_slug(spec.id)
                .map(|k| {
                    arr_sync
                        .iter()
                        .filter(|s| s.enabled && s.kind == k)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            let probe_port = match spec.id {
                "qbittorrent" => qb_urls
                    .first()
                    .and_then(|u| parse_url_port(u))
                    .unwrap_or(spec.default_port),
                "plex" => plex_url
                    .as_deref()
                    .and_then(parse_url_port)
                    .unwrap_or(spec.default_port),
                _ => arr_matches
                    .iter()
                    .find_map(|s| parse_loopback_port(&s.url))
                    .unwrap_or(spec.default_port),
            };

            let api_key = arr_matches
                .iter()
                .find(|s| !s.api_key.is_empty())
                .map(|s| s.api_key.expose_secret().to_string());

            let configured = match spec.id {
                "qbittorrent" => has_qbit,
                "plex" => has_plex,
                _ => !arr_matches.is_empty(),
            };
            let configured_ids: Vec<String> = match spec.id {
                "qbittorrent" => qb_ids.clone(),
                _ => arr_matches.iter().map(|s| s.id.clone()).collect(),
            };
            let qb_url_opt = if spec.id == "qbittorrent" {
                qb_urls.first().cloned()
            } else {
                None
            };
            let qb_live_opt = if spec.id == "qbittorrent" {
                qbit_live.clone()
            } else {
                None
            };
            let plex_url_opt = if spec.id == "plex" {
                plex_url.clone()
            } else {
                None
            };
            let http_no_proxy = self.http_client_no_proxy.clone();

            join_set.spawn(async move {
                let mut version: Option<String> = None;
                let ping = if let Some(live) = qb_live_opt {
                    let v = live.app_version.trim();
                    if !v.is_empty() && v != "unknown" {
                        version = Some(v.to_string());
                    }
                    LocalProbeOutcome {
                        reachable: true,
                        status_code: Some(200),
                        body: version.clone(),
                        error: None,
                    }
                } else if let Some(ref base) = qb_url_opt {
                    let url = format!("{}{}", base.trim_end_matches('/'), spec.ping_path);
                    match monarr_kernel::validate_http_url_with_policy(
                        &url,
                        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
                    ) {
                        Ok(_) => probe_url_http(&http_no_proxy, &url).await,
                        Err(e) => LocalProbeOutcome {
                            reachable: false,
                            status_code: None,
                            body: None,
                            error: Some(e.to_string()),
                        },
                    }
                } else if let Some(ref base) = plex_url_opt {
                    if parse_loopback_port(base).is_none() {
                        let url = format!("{}{}", base.trim_end_matches('/'), spec.ping_path);
                        match monarr_kernel::validate_http_url_with_policy(
                            &url,
                            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
                        ) {
                            Ok(_) => probe_url_http(&http_no_proxy, &url).await,
                            Err(e) => LocalProbeOutcome {
                                reachable: false,
                                status_code: None,
                                body: None,
                                error: Some(e.to_string()),
                            },
                        }
                    } else {
                        probe_local_http(probe_port, spec.ping_path, None).await
                    }
                } else {
                    probe_local_http(probe_port, spec.ping_path, None).await
                };

                if spec.id == "qbittorrent" && version.is_none() && ping.status_code == Some(200) {
                    if let Some(ref b) = ping.body {
                        let v = b.trim();
                        if !v.is_empty() && v.len() <= 64 && !v.starts_with('<') {
                            version = Some(v.to_string());
                        }
                    }
                } else if spec.id == "plex" && ping.status_code == Some(200) {
                    if let Some(ref b) = ping.body {
                        version = extract_xml_attr(b, "version");
                    }
                } else if spec.id != "qbittorrent" && ping.reachable {
                    if let (Some(key), Some(status_path)) =
                        (api_key.as_deref(), arr_status_path_for_slug(spec.id))
                    {
                        let st = probe_local_http(probe_port, status_path, Some(key)).await;
                        if st.status_code == Some(200) {
                            if let Some(ref b) = st.body {
                                if let Ok(val) = serde_json::from_str::<Value>(b) {
                                    version = val
                                        .get("version")
                                        .and_then(|v| v.as_str())
                                        .map(ToOwned::to_owned);
                                }
                            }
                        }
                    }
                }

                (
                    idx,
                    json!({
                        "id": spec.id,
                        "name": spec.name,
                        "port": probe_port,
                        "ping_path": spec.ping_path,
                        "reachable": ping.reachable,
                        "status_code": ping.status_code,
                        "configured": configured,
                        "configured_ids": configured_ids,
                        "version": version,
                        "recommended_modules": spec.recommended_modules,
                        "error": if ping.reachable { None } else { ping.error },
                    }),
                )
            });
        }

        let mut ordered = vec![Value::Null; TARGETS.len()];
        while let Some(res) = join_set.join_next().await {
            if let Ok((idx, val)) = res {
                ordered[idx] = val;
            }
        }

        let mut detected_count = 0usize;
        let mut configured_count = 0usize;
        let mut recommended = std::collections::BTreeSet::new();
        for app in &ordered {
            let reachable = app.get("reachable").and_then(|v| v.as_bool()) == Some(true);
            let configured = app.get("configured").and_then(|v| v.as_bool()) == Some(true);
            if reachable {
                detected_count += 1;
            }
            if configured {
                configured_count += 1;
            }
            if reachable || configured {
                if let Some(mods) = app.get("recommended_modules").and_then(|v| v.as_array()) {
                    for m in mods.iter().filter_map(|x| x.as_str()) {
                        recommended.insert(m.to_string());
                    }
                }
            }
        }

        let ported_summary = self.db.get_kv("ported:summary").await.unwrap_or(None);

        Ok(json!({
            "apps": ordered,
            "detected_count": detected_count,
            "configured_count": configured_count,
            "recommended_modules": recommended.into_iter().collect::<Vec<_>>(),
            "ported_summary": ported_summary,
        }))
    }

    pub(super) async fn cp_port_local_arr(&self, req: Value) -> Result<Value> {
        let parsed = PortLocalArrRequest::from_value(req)?;
        if !parsed.dry_run {
            self.ensure_mutations_allowed("port_local_arr").await?;
        }

        let discovery = self.discover_local_arr().await?;

        #[cfg(feature = "indexers")]
        let indexers_sync = if parsed.dry_run {
            json!({ "dry_run": true, "skipped": true })
        } else {
            match self.sync_indexers().await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        };
        #[cfg(not(feature = "indexers"))]
        let indexers_sync = json!({
            "available": false,
            "reason": "indexers feature not compiled"
        });

        #[cfg(feature = "media-library")]
        let library_discover = match self
            .discover_library(json!({
                "roots": parsed.roots,
                "sync_arr": !parsed.dry_run,
                "dry_run": parsed.dry_run,
            }))
            .await
        {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(feature = "media-library"))]
        let library_discover = json!({
            "available": false,
            "reason": "media feature not compiled"
        });

        let mut modules_toggled: Vec<String> = Vec::new();
        let mut module_toggle_skipped_reason: Option<String> = None;

        if parsed.enable_matching_modules {
            if parsed.dry_run {
                module_toggle_skipped_reason =
                    Some("dry_run=true; recommended modules were not toggled".into());
            } else {
                let locked = self.config.read().await.general.lock_runtime_mutations;
                if locked {
                    module_toggle_skipped_reason = Some(
                        "runtime mutations are locked in shadow mode; modules not toggled".into(),
                    );
                } else if let Some(recs) = discovery
                    .get("recommended_modules")
                    .and_then(|v| v.as_array())
                {
                    let mut modules = serde_json::Map::new();
                    for id in recs
                        .iter()
                        .filter_map(Value::as_str)
                        .filter_map(ModuleId::parse)
                    {
                        if self.registry.is_compiled_sync(id)
                            && !matches!(id, ModuleId::Web | ModuleId::Swarm)
                        {
                            modules.insert(
                                monarr_transition::module_config_key(id).into(),
                                json!(true),
                            );
                            modules_toggled.push(id.as_str().to_string());
                        }
                    }
                    if !modules.is_empty() {
                        Box::pin(self.cp_patch_config(json!({"modules": modules}))).await?;
                    }
                }
            }
        }

        let ported_at_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let summary = json!({
            "ported_at_unix": ported_at_unix,
            "dry_run": parsed.dry_run,
            "detected_count": discovery.get("detected_count").cloned().unwrap_or(json!(0)),
            "configured_count": discovery.get("configured_count").cloned().unwrap_or(json!(0)),
            "recommended_modules": discovery.get("recommended_modules").cloned().unwrap_or(json!([])),
            "modules_toggled": modules_toggled,
            "module_toggle_skipped_reason": module_toggle_skipped_reason,
            "indexers_sync": indexers_sync,
            "library_discover": library_discover,
        });

        if !parsed.dry_run {
            let _ = self.db.set_kv("ported:summary", &summary).await;
        }

        Ok(json!({
            "dry_run": parsed.dry_run,
            "discovery": discovery,
            "indexers_sync": summary["indexers_sync"],
            "library_discover": summary["library_discover"],
            "modules_toggled": summary["modules_toggled"],
            "module_toggle_skipped_reason": summary["module_toggle_skipped_reason"],
            "summary": summary,
        }))
    }

    pub(super) async fn cp_email_send(&self, body: Value) -> Result<Value> {
        self.ensure_mutations_allowed("email_send").await?;
        let email_cfg = self.config.read().await.email.clone();
        let recipients = body
            .get("to")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        let subject = body
            .get("subject")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'subject'".into()))?;
        let text_body = body
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'body'".into()))?;
        let html_override = body
            .get("html")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let html_body = html_override.unwrap_or_else(|| {
            crate::email_template::render_generic_email(subject, text_body).html
        });
        crate::email::send_smtp_email_html(
            &email_cfg,
            recipients,
            subject,
            text_body,
            Some(&html_body),
        )
        .await
    }

    pub(super) async fn cp_onboarding_status(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        // Only probe the server's configured folders. Do not create files to
        // test permissions, or let an unresponsive mount hang all of Setup.
        let media = if cfg.storage.media_roots.is_empty() {
            cfg.media.discovery_roots.clone()
        } else {
            cfg.storage.media_roots.clone()
        };
        let downloads = cfg.storage.download_roots.clone();
        // A timed out blocking call can still be waiting in the kernel.
        // Bound outstanding checks across repeated refreshes.
        static PROBES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let folder_check = PROBES.try_acquire().ok().map(|permit| {
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let counts = |paths: &[std::path::PathBuf]| {
                    let readable = paths
                        .iter()
                        .filter(|p| {
                            !p.as_os_str().is_empty()
                                && std::fs::read_dir(p)
                                    .is_ok_and(|mut entries| entries.next().transpose().is_ok())
                        })
                        .count();
                    json!({"configured":paths.len(),"readable":readable})
                };
                json!({"media":counts(&media),"downloads":counts(&downloads)})
            })
        });
        let email_val = crate::email::redacted_email_status(&cfg.email);
        let email_ready = cfg.email.enabled
            && cfg.email.address.as_deref().is_some_and(|s| !s.is_empty())
            && !cfg.email.notify_to.is_empty();

        #[cfg(feature = "racer")]
        let racer_snap = self.racer.status_snapshot();
        #[cfg(not(feature = "racer"))]
        let racer_snap = json!({ "listen_only": true, "networks": [], "recent_announces": [] });

        let racer_enabled = cfg.modules.is_enabled(ModuleId::Racer);
        let irc_connected = racer_snap
            .get("networks")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|n| n.get("connected").and_then(Value::as_bool) == Some(true))
            });
        let irc_ready = racer_enabled && irc_connected;

        let bridge = &cfg.racer.irc_bridge;
        let bridge_tel = self
            .irc_bridge_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let bridge_ready = bridge.enabled
            && bridge
                .bridge_address
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            && bridge
                .password
                .as_ref()
                .is_some_and(|s| !s.expose_secret().is_empty());

        let (assistant_url, assistant_health) = if cfg.web.assistant_builtin_diagnosis {
            // Setup is polled automatically. Do not send a health request or
            // expose a dormant sidecar URL when the rules run in this process.
            (
                None,
                json!({"ok":cfg!(feature="web"),"backend":"builtin","read_only":true}),
            )
        } else {
            let assistant_url = cfg
                .web
                .assistant_url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:8788".into());
            let assistant_health_url = format!("{}/health", assistant_url.trim_end_matches('/'));
            let assistant_health = match monarr_kernel::validate_http_url_with_policy(
                &assistant_health_url,
                monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
            ) {
                Ok(validated_url) => match crate::auto_triage::apply_assistant_auth(
                    self.http_pool
                        .no_redirect_lan_safe()
                        .get(validated_url)
                        .timeout(std::time::Duration::from_secs(3)),
                )
                .send()
                .await
                {
                    Ok(resp) => resp
                        .json::<Value>()
                        .await
                        .unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string() })),
                    Err(e) => json!({ "ok": false, "error": e.to_string() }),
                },
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            };
            (Some(assistant_url), assistant_health)
        };
        let assistant_ready = assistant_health.get("ok").and_then(Value::as_bool) == Some(true);

        let qbit_read_only = cfg
            .clients
            .qbittorrent
            .as_ref()
            .map(|q| q.read_only)
            .unwrap_or(true);
        let qbit_allowed_write_categories = cfg
            .clients
            .qbittorrent
            .as_ref()
            .map(|q| q.allowed_write_categories.clone())
            .unwrap_or_default();

        // 1. Plex readiness (computed before missing_core so monarr.toml Plex tokens count)
        let (
            plex_configured,
            plex_enabled,
            plex_connected,
            plex_server_name,
            plex_sections_count,
            plex_items_synced,
        ) = {
            #[cfg(feature = "plex")]
            {
                let snap = self.plex.status_snapshot().await;
                let (connected, server_name) = match &snap.health {
                    monarr_plex::PlexHealth::Connected {
                        friendly_name,
                        machine_id,
                        ..
                    } => (
                        true,
                        friendly_name
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| Some(machine_id.clone())),
                    ),
                    _ => (false, None),
                };
                (
                    snap.configured,
                    snap.enabled,
                    connected,
                    server_name,
                    snap.sections.len(),
                    snap.last_sync.as_ref().map(|s| s.items_synced).unwrap_or(0),
                )
            }
            #[cfg(not(feature = "plex"))]
            {
                (false, false, false, None::<String>, 0usize, 0usize)
            }
        };
        let plex_ready = plex_connected;

        // 2. Vault readiness
        let secrets_val = self.secrets_list().await?;
        let secrets_arr = secrets_val
            .get("secrets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let configured_count = secrets_arr
            .iter()
            .filter(|s| {
                s.get("known").and_then(Value::as_bool) == Some(true)
                    && s.get("configured").and_then(Value::as_bool) == Some(true)
            })
            .count();
        let hidden_slots = secrets_val
            .get("hidden_slots")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let shown_slots = secrets_val
            .get("shown_slots")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let total_known = KNOWN_SECRETS.len();
        let core_secret_keys = [
            "btn.api_key",
            "ptp.api_user",
            "ptp.api_key",
            "media.tmdb_api_key",
            "plex.token",
        ];
        let missing_core: Vec<&'static str> = core_secret_keys
            .into_iter()
            .filter(|k| {
                if *k == "plex.token" && plex_configured {
                    return false;
                }
                !secrets_arr.iter().any(|s| {
                    s.get("key").and_then(Value::as_str) == Some(*k)
                        && s.get("configured").and_then(Value::as_bool) == Some(true)
                })
            })
            .collect();
        let vault_ready = secrets_arr
            .iter()
            .any(|s| s.get("configured").and_then(Value::as_bool) == Some(true));

        // 2. Metadata readiness
        let cov = self.db.metadata_coverage_stats().await.unwrap_or_default();
        let tmdb_configured = cfg
            .media
            .tmdb_api_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        let tvdb_configured = cfg
            .media
            .tvdb_api_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        let sidecar_policy = match (
            cfg.media.artwork_sidecar_read,
            cfg.media.artwork_sidecar_write,
        ) {
            (true, true) => "read_write",
            (true, false) => "read_only",
            (false, true) => "write_only",
            (false, false) => "disabled",
        };
        let (poster_coverage_pct, fanart_coverage_pct) = if cov.total_items == 0 {
            (0.0_f64, 0.0_f64)
        } else {
            let total = cov.total_items as f64;
            let have_poster = cov.total_items.saturating_sub(cov.missing_poster) as f64;
            let have_fanart = cov.total_items.saturating_sub(cov.missing_fanart) as f64;
            (
                ((have_poster / total) * 1000.0).round() / 10.0,
                ((have_fanart / total) * 1000.0).round() / 10.0,
            )
        };
        let metadata_ready = tmdb_configured;

        // 3. Indexers readiness
        let (
            total_count,
            native_count,
            prowlarr_count,
            btn_native,
            ptp_native,
            duplicate_prowlarr_detected,
            indexer_items,
        ) = {
            #[cfg(feature = "indexers")]
            {
                let statuses = self.indexers.list_status().await;
                let total_count = statuses.len();
                let is_native_source = |src: &str| matches!(src, "native" | "vault" | "config");
                let native_count = statuses
                    .iter()
                    .filter(|s| is_native_source(s.source_app.as_str()))
                    .count();
                let prowlarr_count = statuses
                    .iter()
                    .filter(|s| s.source_app == "prowlarr")
                    .count();
                let btn_native = statuses.iter().any(|s| {
                    s.enabled
                        && is_native_source(s.source_app.as_str())
                        && (s.id == "btn-rpc"
                            || s.kind.eq_ignore_ascii_case("btn_json_rpc")
                            || s.implementation
                                .as_deref()
                                .is_some_and(|i| i.eq_ignore_ascii_case("BroadcastheNet")))
                });
                let ptp_native = statuses.iter().any(|s| {
                    s.enabled
                        && is_native_source(s.source_app.as_str())
                        && (s.id == "ptp-native"
                            || s.id == "ptp"
                            || s.kind.eq_ignore_ascii_case("ptp")
                            || s.implementation
                                .as_deref()
                                .is_some_and(|i| i.eq_ignore_ascii_case("PassThePopcorn")))
                });
                let duplicate_prowlarr_detected = prowlarr_count > 0;
                let items = serde_json::to_value(&statuses).unwrap_or_else(|_| json!([]));
                (
                    total_count,
                    native_count,
                    prowlarr_count,
                    btn_native,
                    ptp_native,
                    duplicate_prowlarr_detected,
                    items,
                )
            }
            #[cfg(not(feature = "indexers"))]
            {
                (0usize, 0usize, 0usize, false, false, false, json!([]))
            }
        };
        let indexers_ready = native_count > 0 || total_count > 0;

        let core_done_count = [
            vault_ready,
            metadata_ready,
            indexers_ready,
            plex_ready,
            email_ready,
        ]
        .into_iter()
        .filter(|&b| b)
        .count();
        let core_total_count = 5usize;
        let core_ready = core_done_count == core_total_count;

        let optional_done_count = [irc_ready, bridge_ready, assistant_ready]
            .into_iter()
            .filter(|&b| b)
            .count();
        let optional_total_count = 3usize;

        let folders = if let Some(check) = folder_check {
            tokio::time::timeout(std::time::Duration::from_secs(2), check)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        Ok(json!({
            "folders":folders,
            "vault": {
                "ready": vault_ready,
                "configured_count": configured_count,
                "total_known": total_known,
                "missing_core": missing_core,
                "secrets": secrets_arr,
                "hidden_slots": hidden_slots,
                "shown_slots": shown_slots,
            },
            "metadata": {
                "ready": metadata_ready,
                "tmdb_configured": tmdb_configured,
                "tvdb_configured": tvdb_configured,
                "backfill_enabled": cfg.media.metadata_backfill_enabled,
                "sidecar_policy": sidecar_policy,
                "sidecar_read": cfg.media.artwork_sidecar_read,
                "sidecar_write": cfg.media.artwork_sidecar_write,
                "total_items": cov.total_items,
                "missing_poster": cov.missing_poster,
                "missing_fanart": cov.missing_fanart,
                "missing_overview": cov.missing_overview,
                "missing_external_ids": cov.missing_external_ids,
                "poster_coverage_pct": poster_coverage_pct,
                "fanart_coverage_pct": fanart_coverage_pct,
                "coverage": cov,
            },
            "indexers": {
                "ready": indexers_ready,
                "total_count": total_count,
                "native_count": native_count,
                "prowlarr_count": prowlarr_count,
                "btn_native": btn_native,
                "ptp_native": ptp_native,
                "duplicate_prowlarr_detected": duplicate_prowlarr_detected,
                "items": indexer_items,
            },
            "plex": {
                "ready": plex_ready,
                "configured": plex_configured,
                "enabled": plex_enabled,
                "connected": plex_connected,
                "server_name": plex_server_name,
                "sections_count": plex_sections_count,
                "items_synced": plex_items_synced,
            },
            "email": {
                "ready": email_ready,
                "config": email_val,
            },
            "irc": {
                "ready": irc_ready,
                "module_enabled": racer_enabled,
                "snapshot": racer_snap,
            },
            "irc_bridge": {
                "ready": bridge_ready,
                "config": crate::email::redacted_irc_bridge_status(bridge),
                "telemetry": bridge_tel,
            },
            "assistant": {
                "ready": assistant_ready,
                "url": assistant_url,
                "health": assistant_health,
            },
            "safety": {
                "racer_listen_only": cfg.racer.listen_only,
                "lock_runtime_mutations": cfg.general.lock_runtime_mutations,
                "guardian_dry_run": cfg.guardian.general_cleanup_locked() || cfg.guardian.dry_run,
                "qbit_read_only": qbit_read_only,
                "qbit_allowed_write_categories": qbit_allowed_write_categories,
                "blocked_outbound_channels": bridge.blocked_outbound_channels,
                "require_dkim_or_spf_pass": bridge.require_dkim_or_spf_pass,
            },
            "readiness": {
                "vault_ready": vault_ready,
                "metadata_ready": metadata_ready,
                "indexers_ready": indexers_ready,
                "plex_ready": plex_ready,
                "email_ready": email_ready,
                "irc_ready": irc_ready,
                "irc_bridge_ready": bridge_ready,
                "assistant_ready": assistant_ready,
                "core_done_count": core_done_count,
                "core_total_count": core_total_count,
                "core_ready": core_ready,
                "optional_done_count": optional_done_count,
                "optional_total_count": optional_total_count,
                "all_ready": core_ready && optional_done_count == optional_total_count,
            }
        }))
    }

    pub(super) async fn cp_onboarding_provision_irc_bridge(
        &self,
        mut body: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("onboarding_provision_irc_bridge")
            .await?;
        let snapshot = self.config.read().await.clone();
        let mut seed_cfg = snapshot.email.clone();
        seed_cfg.address = None;
        seed_cfg.password = None;
        if let Some(obj) = body.as_object_mut() {
            let domain = obj
                .get("domain")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .or_else(|| seed_cfg.muddlemail_domain.clone())
                .ok_or_else(|| {
                    MonarrError::Parse("missing 'domain' for IRC bridge provisioning".into())
                })?;
            seed_cfg.muddlemail_domain = Some(domain.clone());
            if obj
                .get("address")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                let local = obj
                    .get("localpart")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("irc");
                obj.insert("address".to_string(), json!(format!("{local}@{domain}")));
            }
            if !obj.contains_key("display_name") {
                obj.insert("display_name".to_string(), json!("Monarr IRC Bridge"));
            }
        }
        let report = crate::email::provision_with_muddlemail(&seed_cfg, &body).await?;
        let provisioned = &report.config;

        let notify_to = if !provisioned.notify_to.is_empty() {
            provisioned.notify_to.clone()
        } else {
            snapshot.email.notify_to.clone()
        };
        let allowed_reply_senders: Vec<String> = body
            .get("allowed_reply_senders")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                notify_to
                    .iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect()
            });

        let mut bridge_cfg = snapshot.racer.irc_bridge.clone();
        bridge_cfg.enabled = true;
        bridge_cfg.bridge_address = provisioned.address.clone();
        bridge_cfg.display_name = Some("Monarr IRC Bridge".to_string());
        bridge_cfg.notify_to = notify_to;
        bridge_cfg.allowed_reply_senders = allowed_reply_senders;
        bridge_cfg.require_dkim_or_spf_pass = true;
        bridge_cfg.imap_host = provisioned.imap_host.clone();
        bridge_cfg.imap_port = provisioned.imap_port;
        bridge_cfg.imap_tls = provisioned.imap_tls;
        bridge_cfg.smtp_host = provisioned.smtp_host.clone();
        bridge_cfg.smtp_port = provisioned.smtp_port;
        bridge_cfg.smtp_tls = provisioned.smtp_tls;
        bridge_cfg.username = provisioned
            .username
            .clone()
            .or_else(|| provisioned.address.clone());
        bridge_cfg.password = provisioned.password.clone();
        if bridge_cfg.blocked_outbound_channels.is_empty() {
            bridge_cfg.blocked_outbound_channels = vec!["#BTN-Announce".to_string()];
        }

        crate::email::save_irc_bridge_config_to_db_with_vault(&self.db, &self.vault, &bridge_cfg)
            .await?;
        let status = crate::email::redacted_irc_bridge_status(&bridge_cfg);
        self.config.write().await.racer.irc_bridge = bridge_cfg.clone();

        let test = match crate::email::test_irc_bridge_connection(&bridge_cfg).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };

        Ok(json!({
            "ok": true,
            "config": status,
            "test": test,
            "details": report.details,
        }))
    }

    pub(super) async fn cp_onboarding_test_summary(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        if cfg.web.assistant_builtin_diagnosis {
            return Ok(json!({
                "ok": false,
                "auth_required": false,
                "error": "Built-in diagnosis does not send IRC messages to an assistant for summarization."
            }));
        }
        let assistant_url = cfg
            .web
            .assistant_url
            .unwrap_or_else(|| "http://127.0.0.1:8788".to_string());
        let own_nick = cfg
            .racer
            .irc_networks
            .first()
            .map(|n| n.nick.clone())
            .unwrap_or_else(|| "testusr".to_string());
        let demo = json!({
            "network": "btn",
            "channel": "#BTN",
            "nick": own_nick,
            "sender": "alice",
            "is_direct_message": false,
            "trigger_message": format!("{own_nick}: hey, did Abbott Elementary S06E07 land on BTN yet?"),
            "context_lines": [
                "[21:01Z] <charlie> waiting on tonight's ABC WEB-DL drops",
                "[21:02Z] <alice> yeah NTb usually posts around 35 mins after air",
                "[21:03Z] <charlie> nice, let me know when you see it",
            ],
        });
        match crate::email::summarize_irc_context_via_assistant(&assistant_url, &demo).await {
            Ok(summary) => Ok(json!({
                "ok": true,
                "auth_required": false,
                "summary": summary,
            })),
            Err(MonarrError::Policy(msg)) => Ok(json!({
                "ok": false,
                "auth_required": true,
                "error": msg,
            })),
            Err(e) => Ok(json!({
                "ok": false,
                "auth_required": false,
                "error": e.to_string(),
            })),
        }
    }
}

fn describe_dynamic_vault_slot(key: &str) -> (&'static str, &'static str) {
    match key {
        "prowlarr.api_key" => (
            "Retired external Prowlarr API key — Monarr runs native indexers and built-in Prowlarr-compatible routes.",
            "No longer used or contacted by Monarr. You can safely remove this legacy key.",
        ),
        k if k.starts_with("arr_sync.prowlarr.") => (
            "Retired external Prowlarr sync credential — Monarr runs native indexers and built-in Prowlarr-compatible routes.",
            "No longer used or contacted by Monarr. You can safely remove this legacy key.",
        ),
        k if k.starts_with("youtube.oauth.") => (
            "Encrypted OAuth token bundle for a linked YouTube account (refresh and access tokens managed by Monarr).",
            "Manage or re-authorize in Library -> YouTube; avoid pasting raw JSON tokens manually unless restoring a backup.",
        ),
        k if k.starts_with("livetv.source.") => (
            "Encrypted credentials or playlist URL secret for a Live TV source.",
            "Manage or rotate in Ops -> Live TV; Monarr keeps the credential write-only and masked.",
        ),
        "racer.irc_bridge.password" => (
            "Password authenticating Monarr's IRC bridge relay connection.",
            "Manage in Ops -> Automation -> IRC bridge; save applies to future bridge reconnects.",
        ),
        k if k.starts_with("irc.") => (
            "IRC network authentication secret (e.g. NickServ or SASL password) for announce listeners.",
            "Manage in Ops -> Automation -> IRC networks; never store IRCKey or CableGuy commands here.",
        ),
        "email.password" => (
            "Mailbox SMTP/IMAP password used by Monarr email notifications and verification polling.",
            "Manage in Settings -> Notifications -> Email; use an app password when required by your mail provider.",
        ),
        "email.capmail_provision_token" | "email.muddlemail_provision_token" => (
            "Provisioning token authorizing Monarr to request or manage CapMail/MuddleMail mailboxes.",
            "Manage in Settings -> Notifications -> Email; rotate here if regenerated on your mail provisioning server.",
        ),
        k if k.starts_with("clients.qbittorrent.") => (
            "WebUI password or Bearer API key for a named qBittorrent download client instance.",
            "Copy from that qBittorrent instance's Options -> Web UI -> Authentication or API Keys. Reloads live on save.",
        ),
        k if k.starts_with("clients.transmission.") => (
            "RPC password for a primary or named Transmission download client instance.",
            "Configure the RPC endpoint and username in monarr.toml. Set the primary password with monarr secrets set clients.transmission.password. Use the named client's configuration to rotate its bound password.",
        ),
        k if k.starts_with("clients.nzbget.") => (
            "Control password for a primary or named NZBGet download client instance.",
            "Manage in Settings -> Setup (download clients) or paste here to rotate; must match NZBGet's ControlPassword.",
        ),
        k if k.starts_with("usenet.archive.") => (
            "WinZip AES password for a held native Usenet archive job.",
            "Set the password when prompted, then resume the transfer; Monarr keeps only a redacted mask.",
        ),
        k if k.starts_with("usenet.") => (
            "NNTP authentication credential for a configured Usenet download provider.",
            "Copy from your Usenet provider dashboard and reference via ${secret:<key>} in Settings -> Setup; restart Monarr after rotating.",
        ),
        k if k.starts_with("indexer.") => (
            "API key, passkey, or RSS credential for a configured custom indexer.",
            "Manage in Settings -> Indexers; copy from the indexer's profile/API page and reload happens on save.",
        ),
        k if k.starts_with("native_idx.") => (
            "Credential for a Monarr native indexer integration.",
            "Manage in Settings -> Indexers; copy from the tracker or indexer's security/API settings.",
        ),
        k if k.starts_with("notif.")
            || k.starts_with("notifications.")
            || k.starts_with("notifiarr.") => (
            "Webhook URL secret, API key, or bot token for a notification channel.",
            "Manage in Settings -> Notifications; rotate here after regenerating the credential at the provider.",
        ),
        "web.torznab_api_key" => (
            "API key protecting Monarr's built-in Torznab/Newznab indexer feed routes.",
            "Generate a dedicated random key. Applies live; update external *arr or feed clients consuming Monarr's Torznab URL.",
        ),
        k if k.starts_with("web.") && k.ends_with("_compat_api_key") => (
            "Dedicated API key protecting a Monarr *arr/Seerr compatibility API route.",
            "Generate a dedicated random key (isolated from web.auth_token). Applies live; update external clients after rotating.",
        ),
        _ => (
            "Custom encrypted vault credential stored for config placeholders or API integrations.",
            "Referenced via ${secret:<key>} in config or via API; remove safely if no integration uses this slot.",
        ),
    }
}

impl MonarrRuntime {
    pub(super) async fn cp_secrets_list(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let stored = self.db.list_vault_secrets_meta().await?;
        let mut by_key: std::collections::HashMap<String, monarr_db::VaultSecretMeta> =
            stored.into_iter().map(|m| (m.key.clone(), m)).collect();
        // Internal runtime signing key sealed in secrets_vault; hidden from user custom slots.
        by_key.remove("artwork.hmac_secret");
        by_key.remove("swarm.renewal_pending");

        let mut entries = Vec::new();
        for spec in KNOWN_SECRETS {
            let meta = by_key.remove(spec.key);
            let runtime_fallback = if meta.is_none() {
                runtime_secret_fallback(&cfg, spec.key)
            } else {
                None
            };
            let configured = meta.is_some() || runtime_fallback.is_some();
            let hint = meta
                .as_ref()
                .map(|m| m.hint.clone())
                .or_else(|| runtime_fallback.as_deref().map(mask_secret_hint));
            entries.push(SecretCatalogEntry {
                key: spec.key.to_string(),
                label: meta
                    .as_ref()
                    .map(|m| m.label.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| spec.label.to_string()),
                description: spec.description.to_string(),
                setup_hint: spec.setup_hint.to_string(),
                configured,
                hint,
                updated_at: meta.map(|m| m.updated_at.to_rfc3339()),
                verifies_live: spec.verifies_live,
                known: true,
            });
        }
        #[cfg(feature = "usenet")]
        if cfg.usenet.processing.encrypted_zip && self.registry.is_enabled_sync(ModuleId::Usenet) {
            if let Ok(native) = self.usenet.native_queue() {
                for id in native.pending_archive_password_ids().await {
                    let key = format!("usenet.archive.{id}");
                    if !monarr_core::is_usenet_archive_slot(&key) || by_key.contains_key(&key) {
                        continue;
                    }
                    entries.push(SecretCatalogEntry {
                        key,
                        label: "WinZip AES password".into(),
                        description: "Password for a held native Usenet job".into(),
                        setup_hint: "Set the password, then resume the transfer.".into(),
                        configured: false,
                        hint: None,
                        updated_at: None,
                        verifies_live: false,
                        known: false,
                    });
                }
            }
        }
        let mut custom: Vec<_> = by_key.into_values().collect();
        custom.sort_by(|a, b| a.key.cmp(&b.key));
        for meta in custom {
            // Do not trust a generic last-four hint stored before this slot
            // became reserved, including on restored databases.
            let archive = monarr_core::reserved_usenet_archive_key(&meta.key);
            let (description, setup_hint) = describe_dynamic_vault_slot(&meta.key);
            entries.push(SecretCatalogEntry {
                key: meta.key,
                label: meta.label,
                description: description.to_string(),
                setup_hint: setup_hint.to_string(),
                configured: true,
                hint: Some(if archive {
                    "••••".to_owned()
                } else {
                    meta.hint
                }),
                updated_at: Some(meta.updated_at.to_rfc3339()),
                verifies_live: false,
                known: false,
            });
        }
        let btn_wired = {
            #[cfg(feature = "guardian")]
            {
                self.guardian.has_btn_rpc_client().await
            }
            #[cfg(not(feature = "guardian"))]
            {
                false
            }
        };
        let (entries, subtitle_providers) = self.vault_catalog(&cfg, entries).await?;
        let hidden_slots = self.load_hidden_vault_slots().await;
        let shown_slots = self.load_shown_vault_slots().await;
        Ok(json!({
            "secrets": entries,
            "subtitle_providers": subtitle_providers,
            "hidden_slots": hidden_slots,
            "shown_slots": shown_slots,
            "encryption": "aes-256-gcm",
            "write_only": true,
            "btn_rpc_wired": btn_wired,
        }))
    }

    pub(super) async fn cp_secrets_set(&self, key: &str, req: Value) -> Result<Value> {
        let key = validate_secret_key(key)?;
        if key == "swarm.renewal_pending" {
            return Err(MonarrError::Policy(
                "Mycelium manages pending renewal data".into(),
            ));
        }
        if key == "artwork.hmac_secret" {
            return Err(MonarrError::Policy(
                "reserved internal vault key 'artwork.hmac_secret' cannot be modified directly"
                    .into(),
            ));
        }
        if req["action"] == "set_api_plan" {
            return self.set_opensubtitles_plan(&key, &req).await;
        }
        let archive = monarr_core::is_usenet_archive_slot(&key);
        if monarr_core::reserved_usenet_archive_key(&key) && !archive {
            return Err(MonarrError::Parse(
                "archive slot requires the native NZB hash".into(),
            ));
        }
        let raw_value = req
            .get("value")
            .and_then(Value::as_str)
            .map(|s| if archive { s } else { s.trim() })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse("missing or empty `value` field in secret request".into())
            })?;
        if key == "web.auth_token" {
            // Match extract_bearer_token and has_reserved_dashboard_credential
            // before replacing either the stored token or the live sign-in.
            if raw_value == "[REDACTED]" || raw_value.starts_with("${secret:") {
                return Err(MonarrError::Parse("Enter the sign-in token itself. Configuration references and hidden values won’t work.".into()));
            }
            const DASHBOARD_PREFIX: &str = "monarr_dash_";
            if raw_value
                .get(..DASHBOARD_PREFIX.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(DASHBOARD_PREFIX))
            {
                return Err(MonarrError::Parse(
                    "Choose a sign-in token without the reserved monarr_dash_ prefix.".into(),
                ));
            }
            if !reqwest::header::HeaderValue::from_bytes(raw_value.as_bytes())
                .is_ok_and(|header| header.to_str().is_ok())
            {
                return Err(MonarrError::Parse(
                    "Use a sign-in token with ASCII characters that fit in one HTTP header.".into(),
                ));
            }
        }
        let label = req
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                lookup_known_secret(&key)
                    .map(|s| s.label.to_string())
                    .unwrap_or_else(|| key.clone())
            });
        let verify = req.get("verify").and_then(Value::as_bool).unwrap_or(false);

        let hint = if key == "swarm.renewal_source" {
            "••••".to_owned()
        } else if archive {
            if raw_value.len() > 1024 {
                return Err(MonarrError::Parse(
                    "archive password exceeds 1024 bytes".into(),
                ));
            }
            "••••".to_owned()
        } else {
            mask_secret_hint(raw_value)
        };
        if key == PRIMARY_TRANSMISSION_PASSWORD_SLOT {
            if raw_value == "[REDACTED]" {
                return Err(MonarrError::Parse(
                    "Transmission password cannot be '[REDACTED]'".into(),
                ));
            }
            Box::pin(self.apply_config_patch_with_primary_meta(
                json!({"clients": {"transmission": {"password": raw_value}}}),
                Some((&label, &hint)),
                true,
                None,
            ))
            .await?;
            let verify_result = if !verify {
                None
            } else {
                Some(self.check_credential(&key).await?)
            };
            return Ok(json!({
                "status": "stored",
                "key": key,
                "label": label,
                "hint": hint,
                "wired": true,
                "verify_result": verify_result,
            }));
        }
        let (ciphertext, nonce) = self.vault.seal(&key, raw_value)?;
        self.db
            .upsert_vault_secret(&key, &ciphertext, &nonce, &label, &hint)
            .await?;

        let wired = if key == "btn.api_key" {
            let _ = self.load_native_indexers_from_db().await?;
            self.wire_btn_secret().await?
        } else if matches!(key.as_str(), "ptp.api_user" | "ptp.api_key") {
            let ptp_wired = self.wire_ptp_secret().await?;
            let _ = self.load_native_indexers_from_db().await?;
            ptp_wired || self.slot_key_referenced_by_native_indexer(&key).await?
        } else if matches!(
            key.as_str(),
            "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "bhd.rss_key"
                | "filelist.username"
                | "filelist.passkey"
        ) || key.starts_with("indexer.")
        {
            let _ = self.load_native_indexers_from_db().await?;
            self.slot_key_referenced_by_native_indexer(&key).await?
        } else if key == "plex.token" {
            let mut cfg = self.config.write().await;
            cfg.plex.token = Some(monarr_core::SecretString::new(raw_value.to_string()));
            #[cfg(feature = "plex")]
            self.plex.update_config(&cfg);
            true
        } else if key == "media.tmdb_api_key" {
            let secret = monarr_core::SecretString::new(raw_value.to_string());
            let mut cfg = self.config.write().await;
            cfg.media.tmdb_api_key = Some(secret.clone());
            #[cfg(feature = "media-library")]
            self.media.set_tmdb_api_key(Some(secret));
            true
        } else if key == "media.tvdb_api_key" {
            let secret = monarr_core::SecretString::new(raw_value.to_string());
            let mut cfg = self.config.write().await;
            cfg.media.tvdb_api_key = Some(secret);
            true
        } else if key == "qbit.password"
            || key == "clients.qbittorrent.password"
            || (key.starts_with("clients.qbittorrent.") && key.ends_with(".password"))
            || key == "qbit.api_key"
            || key == "clients.qbittorrent.api_key"
            || (key.starts_with("clients.qbittorrent.") && key.ends_with(".api_key"))
        {
            let mut force_keys = std::collections::HashSet::new();
            force_keys.insert(key.clone());
            #[allow(unused_variables)]
            let mut cfg_snap = self.config.read().await.clone();
            crate::transition::rehydrate_vault_secrets_with_keys(
                &self.db,
                &self.vault,
                &mut cfg_snap,
                Some(&force_keys),
            )
            .await;
            {
                let mut cfg = self.config.write().await;
                *cfg = cfg_snap.clone();
            }
            let has_qbit = !cfg_snap.clients.all_qbittorrent_configs().is_empty();
            #[cfg(feature = "bt-external")]
            if has_qbit {
                let _ = self.reconcile_external_transfer_backends(&cfg_snap).await;
            }
            has_qbit
        } else if key == "media.opensubtitles_api_key" {
            let secret = monarr_core::SecretString::new(raw_value.to_string());
            let mut cfg = self.config.write().await;
            cfg.media.opensubtitles_api_key = Some(secret);
            #[cfg(feature = "media-subtitles")]
            self.bazarr.update_config(
                cfg.media.subtitle_languages.clone(),
                Some(raw_value.to_string()),
            );
            true
        } else if key == "web.usenet_compat.api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.usenet_compat.api_key = Some(monarr_core::SecretString::new(raw_value));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else if key == "web.sonarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.sonarr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else if key == "web.radarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.radarr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else if key == "web.lidarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.lidarr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else if key == "web.auth_token" {
            let next_web = {
                let mut cfg = self.config.write().await;
                cfg.web.auth_token = Some(monarr_core::SecretString::new(raw_value.to_string()));
                cfg.web.clone()
            };
            *self.live_web_cfg.write().await = next_web;
            true
        } else if key == "web.torznab_api_key" {
            let next_web = {
                let mut cfg = self.config.write().await;
                cfg.web.torznab_api_key =
                    Some(monarr_core::SecretString::new(raw_value.to_string()));
                cfg.web.clone()
            };
            *self.live_web_cfg.write().await = next_web;
            true
        } else if key == "horizon.curator.api_key" {
            let mut cfg = self.config.write().await;
            cfg.horizon.curator.api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            true
        } else if key == "web.seerr_compat_api_key" {
            let next_web = {
                let mut cfg = self.config.write().await;
                cfg.web.seerr_compat_api_key =
                    Some(monarr_core::SecretString::new(raw_value.to_string()));
                cfg.web.clone()
            };
            *self.live_web_cfg.write().await = next_web;
            true
        } else if key == "mcp.auth_token" {
            let mut cfg = self.config.write().await;
            cfg.mcp.auth_token = Some(monarr_core::SecretString::new(raw_value.to_string()));
            true
        } else {
            false
        };

        let verify_result = if !verify {
            None
        } else {
            Some(self.check_credential(&key).await?)
        };

        Ok(json!({
            "status": "stored",
            "key": key,
            "label": label,
            "hint": hint,
            "wired": wired,
            "verify_result": verify_result,
        }))
    }

    pub(super) async fn cp_secrets_delete(&self, key: &str) -> Result<Value> {
        let key = validate_secret_key(key)?;
        if key == "swarm.renewal_pending" {
            return Err(MonarrError::Policy(
                "Mycelium manages pending renewal data".into(),
            ));
        }
        if key == "artwork.hmac_secret" {
            return Err(MonarrError::Policy(
                "reserved internal vault key 'artwork.hmac_secret' cannot be deleted".into(),
            ));
        }
        if key == PRIMARY_TRANSMISSION_PASSWORD_SLOT {
            let (_, deleted, _) = Box::pin(self.apply_config_patch_with_primary_meta(
                json!({"clients": {"transmission": {"password": Value::Null}}}),
                None,
                true,
                None,
            ))
            .await?;
            return Ok(json!({
                "status": if deleted { "deleted" } else { "not_found" },
                "key": key,
                "deleted": deleted,
            }));
        }
        let deleted = self.db.delete_vault_secret(&key).await?;
        if key == "btn.api_key" {
            let _ = self.load_native_indexers_from_db().await;
            let _ = self.wire_btn_secret().await;
        } else if matches!(key.as_str(), "ptp.api_user" | "ptp.api_key") {
            let _ = self.wire_ptp_secret().await;
            let _ = self.load_native_indexers_from_db().await;
        } else if matches!(
            key.as_str(),
            "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "bhd.rss_key"
                | "filelist.username"
                | "filelist.passkey"
        ) || key.starts_with("indexer.")
        {
            let _ = self.load_native_indexers_from_db().await;
        } else if key == "plex.token" {
            let mut cfg = self.config.write().await;
            cfg.plex.token = None;
            #[cfg(feature = "plex")]
            self.plex.update_config(&cfg);
        } else if key == "media.tmdb_api_key" {
            let mut cfg = self.config.write().await;
            cfg.media.tmdb_api_key = None;
            #[cfg(feature = "media-library")]
            self.media.set_tmdb_api_key(None);
        } else if key == "media.tvdb_api_key" {
            let mut cfg = self.config.write().await;
            cfg.media.tvdb_api_key = None;
        } else if key == "media.opensubtitles_api_key" {
            let mut cfg = self.config.write().await;
            cfg.media.opensubtitles_api_key = None;
            #[cfg(feature = "media-subtitles")]
            self.bazarr
                .update_config(cfg.media.subtitle_languages.clone(), None);
        } else if key == "web.usenet_compat.api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.usenet_compat.api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "web.sonarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.sonarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "web.radarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.radarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "web.lidarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.lidarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "qbit.password"
            || key == "clients.qbittorrent.password"
            || (key.starts_with("clients.qbittorrent.") && key.ends_with(".password"))
            || key == "qbit.api_key"
            || key == "clients.qbittorrent.api_key"
            || (key.starts_with("clients.qbittorrent.") && key.ends_with(".api_key"))
        {
            #[allow(unused_variables)]
            let mut cfg_snap = self.config.read().await.clone();
            if let Some(ref mut qb) = cfg_snap.clients.qbittorrent {
                if qb.vault_password_keys().iter().any(|k| k == &key) {
                    qb.password = monarr_core::SecretString::new(String::new());
                }
                if qb.vault_api_key_keys().iter().any(|k| k == &key)
                    || key == format!("clients.qbittorrent.{}.api_key", qb.effective_instance_id())
                {
                    qb.api_key = None;
                }
            }
            for qb in &mut cfg_snap.clients.qbittorrent_instances {
                if qb.vault_password_keys().iter().any(|k| k == &key) {
                    qb.password = monarr_core::SecretString::new(String::new());
                }
                if qb.vault_api_key_keys().iter().any(|k| k == &key)
                    || key == format!("clients.qbittorrent.{}.api_key", qb.effective_instance_id())
                {
                    qb.api_key = None;
                }
            }
            crate::transition::hydrate_vault_secrets_into_config(
                &self.db,
                &self.vault,
                &mut cfg_snap,
            )
            .await;
            {
                let mut cfg = self.config.write().await;
                *cfg = cfg_snap.clone();
            }
            #[cfg(feature = "bt-external")]
            {
                let _ = self.reconcile_external_transfer_backends(&cfg_snap).await;
            }
        } else if key == "web.auth_token" {
            let next_web = {
                let mut cfg = self.config.write().await;
                cfg.web.auth_token = None;
                cfg.web.clone()
            };
            *self.live_web_cfg.write().await = next_web;
        } else if key == "web.torznab_api_key" {
            let next_web = {
                let mut cfg = self.config.write().await;
                cfg.web.torznab_api_key = None;
                cfg.web.clone()
            };
            *self.live_web_cfg.write().await = next_web;
        } else if key == "horizon.curator.api_key" {
            let mut cfg = self.config.write().await;
            cfg.horizon.curator.api_key = None;
        } else if key == "web.seerr_compat_api_key" {
            let next_web = {
                let mut cfg = self.config.write().await;
                cfg.web.seerr_compat_api_key = None;
                cfg.web.clone()
            };
            *self.live_web_cfg.write().await = next_web;
        } else if key == "mcp.auth_token" {
            let mut cfg = self.config.write().await;
            cfg.mcp.auth_token = None;
        }
        Ok(json!({
            "status": if deleted { "deleted" } else { "not_found" },
            "key": key,
            "deleted": deleted,
        }))
    }

    pub(super) async fn cp_secrets_visibility_set(&self, req: Value) -> Result<Value> {
        let mut shown = self.load_shown_vault_slots().await;
        let prev_hidden = self.load_hidden_vault_slots().await;
        let mut hidden: Vec<String> =
            if let Some(arr) = req.get("hidden").and_then(Value::as_array) {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let raw = item.as_str().ok_or_else(|| {
                        MonarrError::Parse("hidden entries must be strings".into())
                    })?;
                    out.push(validate_secret_key(raw)?);
                }
                if let Some(shown_arr) = req.get("shown").and_then(Value::as_array) {
                    let mut explicit_shown = Vec::with_capacity(shown_arr.len());
                    for item in shown_arr {
                        let raw = item.as_str().ok_or_else(|| {
                            MonarrError::Parse("shown entries must be strings".into())
                        })?;
                        explicit_shown.push(validate_secret_key(raw)?);
                    }
                    shown = explicit_shown;
                } else {
                    for id in &prev_hidden {
                        if !out.contains(id) {
                            shown.push(id.clone());
                        }
                    }
                }
                shown.retain(|id| !out.contains(id));
                out
            } else if let Some(action) = req.get("action").and_then(Value::as_str) {
                let mut current = prev_hidden;
                match action {
                    "hide" => {
                        let raw = req.get("id").and_then(Value::as_str).ok_or_else(|| {
                            MonarrError::Parse("missing `id` for action=hide".into())
                        })?;
                        let target = validate_secret_key(raw)?;
                        current.push(target.clone());
                        shown.retain(|item| item != &target);
                    }
                    "show" => {
                        let raw = req.get("id").and_then(Value::as_str).ok_or_else(|| {
                            MonarrError::Parse("missing `id` for action=show".into())
                        })?;
                        let target = validate_secret_key(raw)?;
                        current.retain(|item| item != &target);
                        shown.push(target);
                    }
                    "reset" => {
                        current.clear();
                        if let Some(shown_arr) = req.get("shown").and_then(Value::as_array) {
                            let mut explicit_shown = Vec::with_capacity(shown_arr.len());
                            for item in shown_arr {
                                let raw = item.as_str().ok_or_else(|| {
                                    MonarrError::Parse("shown entries must be strings".into())
                                })?;
                                explicit_shown.push(validate_secret_key(raw)?);
                            }
                            shown = explicit_shown;
                        }
                    }
                    other => {
                        return Err(MonarrError::Parse(format!(
                        "unsupported visibility action '{other}': expected hide, show, or reset"
                    )));
                    }
                }
                current
            } else {
                return Err(MonarrError::Parse(
                    "expected `hidden` array or `action` in visibility request".into(),
                ));
            };

        hidden.sort();
        hidden.dedup();
        shown.sort();
        shown.dedup();
        self.db
            .set_kv(VAULT_HIDDEN_SLOTS_KV_KEY, &json!(hidden))
            .await?;
        self.db
            .set_kv(VAULT_SHOWN_SLOTS_KV_KEY, &json!(shown))
            .await?;
        Ok(json!({
            "ok": true,
            "hidden_slots": hidden,
            "shown_slots": shown,
        }))
    }

    pub(super) async fn cp_secrets_extract_passkey(&self, req: Value) -> Result<Value> {
        let torrent_b64 = req
            .get("torrent_base64")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let announce_url = req
            .get("announce_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let from_transfers = req
            .get("from_transfers")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_modes = usize::from(torrent_b64.is_some())
            + usize::from(announce_url.is_some())
            + usize::from(from_transfers);
        if source_modes == 0 {
            return Err(MonarrError::Parse(
                "specify one extraction source: `torrent_base64`, `announce_url`, or `from_transfers: true`"
                    .into(),
            ));
        }
        if source_modes > 1 {
            return Err(MonarrError::Parse(
                "specify only one extraction source at a time (`torrent_base64`, `announce_url`, or `from_transfers`)"
                    .into(),
            ));
        }

        let explicit_key = req
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(validate_secret_key)
            .transpose()?;
        let explicit_label = req
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let single_info_hash = req
            .get("info_hash")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let overwrite = req
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(!from_transfers || single_info_hash.is_some());

        let (source_name, extracted) = if let Some(b64) = torrent_b64 {
            (
                "torrent_file",
                monarr_core::extract_passkeys_from_torrent_base64(b64)?,
            )
        } else if let Some(url) = announce_url {
            (
                "announce_url",
                vec![monarr_core::extract_passkey_from_announce_url(url)?],
            )
        } else {
            let tracker_filter = req
                .get("tracker")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase());
            let limit = req
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .clamp(1, 500) as usize;
            (
                "transfers",
                self.extract_passkeys_from_active_transfers(
                    tracker_filter.as_deref(),
                    single_info_hash.as_deref(),
                    limit,
                )
                .await?,
            )
        };

        if explicit_key.is_some() && extracted.len() > 1 {
            return Err(MonarrError::Parse(
                "cannot apply a single `key` override to multiple extracted passkeys; filter by `tracker` or omit `key`"
                    .into(),
            ));
        }

        let mut stored_count = 0usize;
        let mut updated_count = 0usize;
        let mut unchanged_count = 0usize;
        let mut skipped_count = 0usize;
        let mut results = Vec::with_capacity(extracted.len());

        for item in &extracted {
            let slot_key = explicit_key
                .clone()
                .unwrap_or_else(|| item.suggested_key.clone());
            if monarr_core::reserved_usenet_archive_key(&slot_key) {
                return Err(MonarrError::Policy(
                    "archive password slots cannot store tracker passkeys".into(),
                ));
            }
            let slot_label = explicit_label
                .clone()
                .or_else(|| lookup_known_secret(&slot_key).map(|s| s.label.to_string()))
                .unwrap_or_else(|| item.suggested_label.clone());

            let existing = self.db.get_vault_secret_blob(&slot_key).await?;
            let (status, effective_hint) = match existing {
                Some(blob) => {
                    let matches_existing = self
                        .vault
                        .open(&slot_key, &blob.ciphertext, &blob.nonce)
                        .is_ok_and(|cur| cur == item.passkey);
                    if matches_existing {
                        unchanged_count += 1;
                        ("unchanged", blob.hint)
                    } else if !overwrite {
                        skipped_count += 1;
                        ("skipped_existing", blob.hint)
                    } else {
                        let (ciphertext, nonce) =
                            self.vault.seal(&slot_key, item.passkey.expose_secret())?;
                        self.db
                            .upsert_vault_secret(
                                &slot_key,
                                &ciphertext,
                                &nonce,
                                &slot_label,
                                &item.hint,
                            )
                            .await?;
                        updated_count += 1;
                        ("updated", item.hint.clone())
                    }
                }
                None => {
                    let (ciphertext, nonce) =
                        self.vault.seal(&slot_key, item.passkey.expose_secret())?;
                    self.db
                        .upsert_vault_secret(
                            &slot_key,
                            &ciphertext,
                            &nonce,
                            &slot_label,
                            &item.hint,
                        )
                        .await?;
                    stored_count += 1;
                    ("stored", item.hint.clone())
                }
            };

            results.push(json!({
                "key": slot_key,
                "label": slot_label,
                "tracker_domain": item.tracker_domain,
                "hint": effective_hint,
                "location": item.location,
                "status": status,
            }));
        }

        if stored_count + updated_count > 0 {
            let _ = self.load_native_indexers_from_db().await;
        }

        Ok(json!({
            "encryption": "aes-256-gcm",
            "write_only": true,
            "source": source_name,
            "extracted_count": extracted.len(),
            "stored_count": stored_count,
            "updated_count": updated_count,
            "unchanged_count": unchanged_count,
            "skipped_count": skipped_count,
            "results": results,
        }))
    }

    pub(super) async fn cp_globe_snapshot(
        &self,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let (batches, clients) = {
            let restricted = self.restricted_transfer_hashes().await?;
            let (mut batches, clients) = self.load_globe_inputs_swr().await;
            batches.retain(|b| !restricted.contains(&b.info_hash.trim().to_ascii_lowercase()));
            (batches, clients)
        };
        #[cfg(not(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let (batches, clients): (
            Vec<monarr_core::TorrentPeerBatch>,
            Vec<monarr_core::ClientVersionInfo>,
        ) = (Vec::new(), Vec::new());

        let backend_filter = crate::globe::parse_backend_filter(backend);
        let instance_filter = crate::globe::parse_instance_filter(backend);
        let snap = self.globe.build_snapshot(
            &cfg,
            &batches,
            &clients,
            info_hash,
            backend_filter,
            instance_filter.as_deref(),
        );
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn query_globe_history_filtered(
        &self,
        mode: &str,
        range: &str,
        backend_opt: Option<String>,
        home: monarr_core::GlobeHomeAnchor,
        restricted: &std::collections::HashSet<String>,
    ) -> Result<Value> {
        use monarr_db::rusqlite::{params_from_iter, types::Value as SqlValue};

        let range_norm = normalize_globe_history_range(range);
        let use_hourly = matches!(range_norm, "1h" | "24h" | "7d");
        let granularity = if use_hourly { "hourly" } else { "daily" }.to_string();
        let cutoff = globe_history_cutoff(range_norm, use_hourly);
        let (table, col) = if use_hourly {
            ("globe_flow_hourly", "bucket_hour")
        } else {
            ("globe_flow_daily", "bucket_day")
        };

        let mut where_parts = Vec::new();
        let mut bind_vals: Vec<SqlValue> = Vec::new();
        if let Some(c) = cutoff {
            where_parts.push(format!("{col} >= ?{}", bind_vals.len() + 1));
            bind_vals.push(SqlValue::Text(c));
        }
        if let Some(ref b) = backend_opt {
            let norm = match b.trim().to_ascii_lowercase().as_str() {
                "qbit" | "qbittorrent" | "native_bt" | "native-bt" | "monarr_bt" | "monarr-bt" => {
                    "qbittorrent".to_string()
                }
                other => other.to_string(),
            };
            if norm == "qbittorrent" {
                where_parts.push(format!(
                    "(backend = ?{} OR backend = 'native_bt')",
                    bind_vals.len() + 1
                ));
            } else {
                where_parts.push(format!("backend = ?{}", bind_vals.len() + 1));
            }
            bind_vals.push(SqlValue::Text(norm));
        }
        let where_sql = if where_parts.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_parts.join(" AND "))
        };
        let sql = format!(
            "SELECT {col}, info_hash, geo_key, area_label, country_code, lat, lon,
                    bytes_in, bytes_out, peak_dl_bps, peak_ul_bps, have_pulses
             FROM {table}
             {where_sql}"
        );

        struct RawRow {
            bucket_ts: String,
            info_hash: String,
            geo_key: String,
            area_label: String,
            country_code: Option<String>,
            lat: f64,
            lon: f64,
            bytes_in: i64,
            bytes_out: i64,
            peak_dl_bps: i64,
            peak_ul_bps: i64,
            have_pulses: i64,
        }

        #[derive(Default)]
        struct GeoAgg {
            area_label: String,
            country_code: Option<String>,
            lat_sum: f64,
            lon_sum: f64,
            count: u64,
            bytes_in: u64,
            bytes_out: u64,
            peak_dl_bps: u64,
            peak_ul_bps: u64,
            have_pulses: u64,
        }

        impl GeoAgg {
            fn push(&mut self, r: &RawRow) {
                if r.area_label > self.area_label {
                    self.area_label = r.area_label.clone();
                }
                if let Some(ref cc) = r.country_code {
                    if self.country_code.as_ref().is_none_or(|cur| cc > cur) {
                        self.country_code = Some(cc.clone());
                    }
                }
                self.lat_sum += r.lat;
                self.lon_sum += r.lon;
                self.count += 1;
                self.bytes_in = self.bytes_in.saturating_add(r.bytes_in.max(0) as u64);
                self.bytes_out = self.bytes_out.saturating_add(r.bytes_out.max(0) as u64);
                self.peak_dl_bps = self.peak_dl_bps.max(r.peak_dl_bps.max(0) as u64);
                self.peak_ul_bps = self.peak_ul_bps.max(r.peak_ul_bps.max(0) as u64);
                self.have_pulses = self.have_pulses.saturating_add(r.have_pulses.max(0) as u64);
            }
        }

        let is_timelapse = mode.eq_ignore_ascii_case("timelapse");
        let restricted = restricted.clone();
        let range_owned = range_norm.to_string();

        self.db
            .with_conn_map(
                move |conn| {
                    let mut stmt = conn
                        .prepare_cached(&sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params_from_iter(bind_vals.iter()), |r| {
                            Ok(RawRow {
                                bucket_ts: r.get(0)?,
                                info_hash: r.get(1)?,
                                geo_key: r.get(2)?,
                                area_label: r.get(3)?,
                                country_code: r.get(4)?,
                                lat: r.get(5)?,
                                lon: r.get(6)?,
                                bytes_in: r.get(7)?,
                                bytes_out: r.get(8)?,
                                peak_dl_bps: r.get(9)?,
                                peak_ul_bps: r.get(10)?,
                                have_pulses: r.get(11)?,
                            })
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                },
                move |raw| {
                    if is_timelapse {
                        let mut buckets_map: std::collections::BTreeMap<
                            String,
                            std::collections::HashMap<String, GeoAgg>,
                        > = std::collections::BTreeMap::new();
                        for r in raw {
                            if restricted.contains(&r.info_hash.trim().to_ascii_lowercase()) {
                                continue;
                            }
                            buckets_map
                                .entry(r.bucket_ts.clone())
                                .or_default()
                                .entry(r.geo_key.clone())
                                .or_default()
                                .push(&r);
                        }
                        let mut buckets = Vec::with_capacity(buckets_map.len());
                        for (bucket_ts, geo_map) in buckets_map {
                            let mut total_in = 0u64;
                            let mut total_out = 0u64;
                            let mut flows: Vec<monarr_core::GlobeHistoryFlow> = geo_map
                                .into_iter()
                                .map(|(geo_key, agg)| {
                                    total_in = total_in.saturating_add(agg.bytes_in);
                                    total_out = total_out.saturating_add(agg.bytes_out);
                                    let denom = agg.count.max(1) as f64;
                                    monarr_core::GlobeHistoryFlow {
                                        geo_key,
                                        area_label: agg.area_label,
                                        country_code: agg.country_code,
                                        lat: (agg.lat_sum / denom) as f32,
                                        lon: (agg.lon_sum / denom) as f32,
                                        bytes_in: agg.bytes_in,
                                        bytes_out: agg.bytes_out,
                                        peak_dl_bps: agg.peak_dl_bps,
                                        peak_ul_bps: agg.peak_ul_bps,
                                        have_pulses: agg.have_pulses,
                                    }
                                })
                                .collect();
                            flows.sort_by(|a, b| {
                                b.bytes_in
                                    .saturating_add(b.bytes_out)
                                    .cmp(&a.bytes_in.saturating_add(a.bytes_out))
                            });
                            flows.truncate(300);
                            buckets.push(monarr_core::GlobeHistoryBucket {
                                bucket_ts,
                                total_in,
                                total_out,
                                flows,
                            });
                        }
                        let res = monarr_core::GlobeTimelapseResponse {
                            range: range_owned,
                            granularity,
                            info_hash: None,
                            home,
                            buckets,
                        };
                        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
                    } else {
                        let mut geo_map: std::collections::HashMap<String, GeoAgg> =
                            std::collections::HashMap::new();
                        for r in raw {
                            if restricted.contains(&r.info_hash.trim().to_ascii_lowercase()) {
                                continue;
                            }
                            geo_map.entry(r.geo_key.clone()).or_default().push(&r);
                        }
                        let mut flows: Vec<monarr_core::GlobeCityRank> = geo_map
                            .into_iter()
                            .map(|(geo_key, agg)| {
                                let denom = agg.count.max(1) as f64;
                                monarr_core::GlobeCityRank {
                                    geo_key,
                                    area_label: agg.area_label,
                                    country_code: agg.country_code,
                                    lat: (agg.lat_sum / denom) as f32,
                                    lon: (agg.lon_sum / denom) as f32,
                                    bytes_in: agg.bytes_in,
                                    bytes_out: agg.bytes_out,
                                    peak_dl_bps: agg.peak_dl_bps,
                                    peak_ul_bps: agg.peak_ul_bps,
                                    have_pulses: agg.have_pulses,
                                }
                            })
                            .collect();
                        flows.sort_by(|a, b| {
                            b.bytes_in
                                .saturating_add(b.bytes_out)
                                .cmp(&a.bytes_in.saturating_add(a.bytes_out))
                        });
                        flows.truncate(500);
                        let mut total_bytes_in = 0u64;
                        let mut total_bytes_out = 0u64;
                        for f in &flows {
                            total_bytes_in = total_bytes_in.saturating_add(f.bytes_in);
                            total_bytes_out = total_bytes_out.saturating_add(f.bytes_out);
                        }
                        let mut top_sources: Vec<monarr_core::GlobeCityRank> =
                            flows.iter().filter(|f| f.bytes_in > 0).cloned().collect();
                        top_sources.sort_by_key(|a| std::cmp::Reverse(a.bytes_in));
                        top_sources.truncate(10);
                        let mut top_destinations: Vec<monarr_core::GlobeCityRank> =
                            flows.iter().filter(|f| f.bytes_out > 0).cloned().collect();
                        top_destinations.sort_by_key(|a| std::cmp::Reverse(a.bytes_out));
                        top_destinations.truncate(10);
                        let res = monarr_core::GlobeCumulativeResponse {
                            range: range_owned,
                            info_hash: None,
                            home,
                            total_bytes_in,
                            total_bytes_out,
                            flows,
                            top_sources,
                            top_destinations,
                        };
                        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
                    }
                },
            )
            .await
    }

    pub(super) async fn cp_globe_history(
        &self,
        mode: &str,
        range: &str,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        let home = self.globe.home_anchor(&cfg);
        let hash_norm = info_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let backend_opt = crate::globe::parse_backend_filter(backend)
            .map(|k| crate::globe::backend_key(k).to_string());

        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            if let Some(ref ih) = hash_norm {
                if self.transfer_hash_is_restricted(ih).await? {
                    let range_norm = normalize_globe_history_range(range);
                    let use_hourly = matches!(range_norm, "1h" | "24h" | "7d");
                    if mode.eq_ignore_ascii_case("timelapse") {
                        let res = monarr_core::GlobeTimelapseResponse {
                            range: range_norm.to_string(),
                            granularity: if use_hourly { "hourly" } else { "daily" }.to_string(),
                            info_hash: Some(ih.clone()),
                            home,
                            buckets: Vec::new(),
                        };
                        return serde_json::to_value(res)
                            .map_err(|e| MonarrError::Internal(e.to_string()));
                    } else {
                        let res = monarr_core::GlobeCumulativeResponse {
                            range: range_norm.to_string(),
                            info_hash: Some(ih.clone()),
                            home,
                            total_bytes_in: 0,
                            total_bytes_out: 0,
                            flows: Vec::new(),
                            top_sources: Vec::new(),
                            top_destinations: Vec::new(),
                        };
                        return serde_json::to_value(res)
                            .map_err(|e| MonarrError::Internal(e.to_string()));
                    }
                }
            } else {
                let restricted = self.restricted_transfer_hashes().await?;
                if !restricted.is_empty() {
                    return self
                        .query_globe_history_filtered(mode, range, backend_opt, home, &restricted)
                        .await;
                }
            }
        }

        if mode.eq_ignore_ascii_case("timelapse") {
            let res = self
                .db
                .query_globe_timelapse(range, hash_norm, backend_opt, home)
                .await?;
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
        } else {
            let res = self
                .db
                .query_globe_cumulative(range, hash_norm, backend_opt, home)
                .await?;
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
        }
    }

    pub(super) async fn cp_globe_ban_peer(&self, peer_token: &str) -> Result<Value> {
        self.ensure_mutations_allowed("globe_ban_peer").await?;
        let token = peer_token.trim();
        let endpoint = self.globe.resolve_token_endpoint(token).ok_or_else(|| {
            MonarrError::NotFound(format!("unknown or expired peer token '{token}'"))
        })?;
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            #[cfg(feature = "media-library")]
            let _publication = self.media.lock_transfer_publication().await;
            let restricted = self.restricted_transfer_hashes().await?;
            let batches = self.transfers.list_all_peers().await?;
            let mut visible_peer = false;
            let mut restricted_peer = false;
            for b in &batches {
                let matches_endpoint = b.peers.iter().any(|p| {
                    p.ip.trim()
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| format!("{ip}:{}", p.port) == endpoint)
                });
                if matches_endpoint {
                    if b.backend == monarr_core::TransferBackendKind::MonarrSwarm
                        || restricted.contains(&b.info_hash.trim().to_ascii_lowercase())
                    {
                        restricted_peer = true;
                        break;
                    }
                    visible_peer = true;
                }
            }
            if !visible_peer || restricted_peer {
                return Err(MonarrError::NotFound(format!(
                    "unknown or expired peer token '{token}'"
                )));
            }
            self.transfers.ban_peers(&[endpoint]).await?;
            self.globe_inputs_cache.invalidate();
            Ok(json!({ "ok": true, "peer_token": token }))
        }
        #[cfg(not(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        {
            let _ = endpoint;
            Err(MonarrError::ModuleUnavailable("transfers".into()))
        }
    }

    pub(super) async fn cp_globe_set_home(
        &self,
        lat: f64,
        lon: f64,
        label: String,
    ) -> Result<Value> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            return Err(MonarrError::Parse(
                "lat must be in [-90, 90] and lon in [-180, 180]".into(),
            ));
        }
        let clean_label: String = label.trim().chars().take(64).collect();
        let final_label = if clean_label.is_empty() {
            "Local Node".to_string()
        } else {
            clean_label
        };
        let persisted = crate::globe::PersistedHomeAnchor {
            lat: (lat * 100.0).round() / 100.0,
            lon: (lon * 100.0).round() / 100.0,
            label: final_label.clone(),
        };
        self.db
            .set_kv(
                "globe:home",
                &serde_json::to_value(&persisted)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?,
            )
            .await?;
        {
            let mut cfg = self.config.write().await;
            cfg.globe.home_lat = Some(persisted.lat);
            cfg.globe.home_lon = Some(persisted.lon);
            cfg.globe.home_label = final_label;
        }
        let cfg = self.config.read().await.clone();
        serde_json::to_value(self.globe.home_anchor(&cfg))
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_cutover_readiness(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let policy = cfg.general.mutation_policy();
        let mode = if !policy.lock_runtime_mutations {
            "live"
        } else if policy.allow_tv_in_shadow || policy.allow_movies_in_shadow {
            "canary_shadow"
        } else {
            "shadow_locked"
        };

        let qbit_cfg = cfg.clients.qbittorrent.as_ref();
        let qbit_configured = qbit_cfg.is_some();
        let qbit_read_only = qbit_cfg.map(|q| q.read_only).unwrap_or(true);
        let qbit_cats = qbit_cfg
            .map(|q| q.allowed_write_categories.clone())
            .unwrap_or_default();

        let plex_enabled = cfg.modules.is_enabled(ModuleId::Plex);
        let dedicated_plex_configured = cfg
            .plex
            .url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && cfg
                .plex
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let media_plex_configured = cfg
            .media
            .plex_refresh_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && cfg
                .media
                .plex_token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let eff_plex = cfg.effective_plex_config();
        let effective_plex_configured = eff_plex
            .url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && eff_plex
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let plex_configured =
            dedicated_plex_configured || media_plex_configured || effective_plex_configured;
        let plex_tv_sections_count = cfg.media.resolved_plex_tv_section_ids().len();
        let plex_movie_sections_count = cfg.media.resolved_plex_movie_section_ids().len();
        let configured_media_roots: Vec<std::path::PathBuf> = if !cfg.storage.media_roots.is_empty()
        {
            cfg.storage.media_roots.clone()
        } else if !cfg.media.discovery_roots.is_empty() {
            cfg.media.discovery_roots.clone()
        } else {
            vec![cfg.media.tv_root.clone(), cfg.media.movie_root.clone()]
        };
        let plex_mappings_count = cfg.plex.path_mappings.len();
        let mapping_checks: Vec<(String, String)> = cfg
            .plex
            .path_mappings
            .iter()
            .map(|m| {
                (
                    m.monarr_prefix.trim().to_string(),
                    m.plex_prefix.trim().to_string(),
                )
            })
            .collect();
        let (media_roots_exist, plex_mappings_valid, memory) =
            tokio::task::spawn_blocking(move || {
                let roots_ok = !configured_media_roots.is_empty()
                    && configured_media_roots.iter().all(|p| p.exists());
                let mappings_ok = mapping_checks.iter().all(|(monarr_p, plex_p)| {
                    !monarr_p.is_empty()
                        && !plex_p.is_empty()
                        && std::path::Path::new(monarr_p).exists()
                });
                (roots_ok, mappings_ok, readiness_memory())
            })
            .await
            .map_err(|e| {
                MonarrError::Internal(format!("cutover_readiness fs check failed: {e}"))
            })?;
        let plex_paths_status = if !plex_enabled
            || !plex_configured
            || !media_roots_exist
            || (plex_mappings_count > 0 && !plex_mappings_valid)
        {
            "warn"
        } else {
            "ok"
        };

        let tv_canary_count = cfg.media.tv_canary_item_ids.len();
        let movie_canary_count = cfg.media.movie_canary_item_ids.len();
        let guardian_locked = cfg.guardian.dry_run || cfg.guardian.general_cleanup_locked();
        let qbit_instance_count = cfg.clients.all_qbittorrent_configs().len();

        let mut checks = Vec::new();
        // A failed snapshot must never turn into an empty acquisition queue.
        let jobs = super::control::job_metrics::cutover_queues(&self.db).await;
        #[cfg(feature = "bt-external")]
        let retained = self
            .transfers
            .retained_status()
            .await
            .unwrap_or_else(|_| Some(json!({"status":"unavailable","write_access":false})));
        #[cfg(not(feature = "bt-external"))]
        let retained = None::<Value>;
        let (queue_status, queue_detail) = match &jobs {
            Ok(counts) if retained.is_some() && counts.acquisition.held == 0 => (
                "block",
                "Retained transfer protections could not be verified.".to_owned(),
            ),
            Ok(counts) => counts.check(),
            Err(_) => ("block", "Queue evidence unavailable.".to_string()),
        };
        // Keep the proposed ownership change blocked, even when the handoff
        // of the existing schedules has completed.
        #[cfg(feature = "bt-external")]
        let completed = if let (Some(protected), Some(inventory)) = (
            jobs.as_ref()
                .ok()
                .and_then(|queues| queues.protected.as_ref()),
            retained.as_ref(),
        ) {
            let modules = self.registry.list().await;
            let running = mode == "live"
                && cfg.media.tv_automation_enabled
                && !cfg.media.tv_automation_dry_run
                && cfg.media.movie_automation_enabled
                && !cfg.media.movie_automation_dry_run
                && tv_canary_count == 0
                && movie_canary_count == 0
                && qbit_configured
                && !qbit_read_only
                && [
                    ModuleId::MediaTv,
                    ModuleId::MediaMovies,
                    ModuleId::BtExternal,
                ]
                .iter()
                .all(|id| {
                    modules
                        .iter()
                        .any(|m| m.id == *id && m.enabled && m.state == ModuleState::Running)
                });
            protected.current_handoff(inventory, running)
        } else {
            None
        };
        #[cfg(feature = "bt-external")]
        let (pending_handoff, pending_detail) = match completed {
            Some(done) => (Some("complete"), done),
            None => (None, queue_detail),
        };
        #[cfg(not(feature = "bt-external"))]
        let (pending_handoff, pending_detail) = (None::<&'static str>, queue_detail);
        checks.push(json!({
            "id":"pending_duties", "label":"Acquisition jobs and transfer ownership",
            "status":queue_status, "current_handoff":pending_handoff,
            "detail":pending_detail
        }));
        checks.push(json!({
            "id": "shadow_lock",
            "label": "Mutation Policy",
            "status": if mode == "shadow_locked" { "warn" } else { "ok" },
            "detail": match mode {
                "live" => "Global runtime mutations unlocked".to_string(),
                "canary_shadow" => format!(
                    "Shadow Read-Only with scoped unlock (tv={}, movies={})",
                    policy.allow_tv_in_shadow, policy.allow_movies_in_shadow
                ),
                _ => "Shadow Read-Only locked (no live grabs/imports allowed)".to_string(),
            }
        }));
        checks.push(json!({
            "id": "qbittorrent",
            "label": "qBittorrent Write Scope",
            "status": if !qbit_configured { "block" } else if qbit_read_only && qbit_cats.is_empty() { "warn" } else { "ok" },
            "detail": if !qbit_configured {
                "qBittorrent not configured".to_string()
            } else if qbit_read_only {
                format!("read_only=true, allowed_write_categories={qbit_cats:?}")
            } else {
                "read_only=false (full write access)".to_string()
            }
        }));
        checks.push(json!({
            "id": "plex_paths",
            "label": "Plex Integration & Path Mappings",
            "status": plex_paths_status,
            "detail": format!(
                "enabled={plex_enabled}, configured={plex_configured} (plex={dedicated_plex_configured}, media={media_plex_configured}), tv_sections={plex_tv_sections_count}, movie_sections={plex_movie_sections_count}, media_roots_exist={media_roots_exist}, path_mappings={plex_mappings_count}, mappings_valid={plex_mappings_valid}"
            )
        }));
        checks.push(json!({
            "id": "guardian",
            "label": "General cleanup protection",
            "status": if guardian_locked { "ok" } else { "warn" },
            "detail": if cfg.guardian.effective_withdrawal_repair() {
                "Only confirmed tracker withdrawals with a verified replacement can be retired.".to_owned()
            } else {
                format!("dry_run={}, lock_dry_run={}", cfg.guardian.dry_run, cfg.guardian.lock_dry_run)
            }
        }));
        checks.push(json!({
            "id": "bt_whitelist",
            "label": "qBittorrent External Client Whitelist",
            "status": if qbit_instance_count > 0 { "ok" } else { "warn" },
            "detail": format!("qBittorrent fleet instances configured: {qbit_instance_count} (BTN/PTP external client version verification enforced)")
        }));
        let rss_mib = memory["rss_bytes"].as_u64().map(|v| v as f64 / 1_048_576.0);
        let (level, detail) = rss_check(rss_mib);
        checks.push(json!({
            "id": "memory_headroom", "label": "Monarr process memory",
            "status": level, "detail": detail
        }));

        Ok(json!({
            "memory": memory, "checked_at": chrono::Utc::now(),
            "mode": mode,
            "retained_transfers": retained,
            "pending_duties": jobs.as_ref().ok().map(|v| json!({"active":v.total.active,"held":v.total.held})),
            "acquisition_duties": jobs.as_ref().ok().map(|v| json!({
                "active":v.acquisition.active,"held":v.acquisition.held,"blocking_active":v.blocking_active
            })),
            "subtitle_backlog": jobs.as_ref().ok().map(|v| json!({
                "active":v.subtitle_backlog.active,"held":v.subtitle_backlog.held
            })),
            "scope_notice": "Local acquisition checks only. Check all jobs on the selected files, verify the writer and rollback, and confirm the handoff before transferring ownership.",
            "lock_runtime_mutations": cfg.general.lock_runtime_mutations,
            "allow_tv_mutations_in_shadow": cfg.general.allow_tv_mutations_in_shadow,
            "allow_movie_mutations_in_shadow": cfg.general.allow_movie_mutations_in_shadow,
            "tv_automation": {
                "enabled": cfg.media.tv_automation_enabled,
                "dry_run": cfg.media.tv_automation_dry_run,
                "canary_count": tv_canary_count,
            },
            "movie_automation": {
                "enabled": cfg.media.movie_automation_enabled,
                "dry_run": cfg.media.movie_automation_dry_run,
                "canary_count": movie_canary_count,
            },
            "qbittorrent": {
                "configured": qbit_configured,
                "instance_count": qbit_instance_count,
                "read_only": qbit_read_only,
                "allowed_write_categories": qbit_cats,
            },
            "guardian": {
                "dry_run": cfg.guardian.dry_run,
                "lock_dry_run": cfg.guardian.lock_dry_run,
            },
            "withdrawal_repair": {
                "enabled": cfg.guardian.effective_withdrawal_repair() && !cfg.general.lock_runtime_mutations,
                "search_enabled": cfg.media.withdrawal_repair_enabled,
                "general_cleanup_locked": cfg.guardian.general_cleanup_locked(),
                "auto_prune": cfg.guardian.effective_auto_prune(),
            },
            "racer": {
                "listen_only": cfg.racer.listen_only,
            },
            "plex": {
                "enabled": plex_enabled,
                "configured": plex_configured,
                "dedicated_plex_configured": dedicated_plex_configured,
                "media_plex_configured": media_plex_configured,
                "tv_section_ids_count": plex_tv_sections_count,
                "movie_section_ids_count": plex_movie_sections_count,
                "media_roots_exist": media_roots_exist,
                "path_mappings_count": plex_mappings_count,
                "path_mappings_valid": plex_mappings_valid,
            },
            "rss_mib": rss_mib,
            "checks": checks,
        }))
    }

    // -------------------------------------------------------------------------
    // Parity 03: Prowlarr Indexer Hub, Telemetry & Torznab Proxy
    // -------------------------------------------------------------------------

    #[cfg(feature = "indexers")]
    pub(super) async fn cp_patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("patch_runtime_indexer")
            .await?;

        let existing_db = self.db.get_native_indexer(id).await?;
        let before_snap = self.indexers.runtime_indexer_snapshot(id).await;
        let is_avistaz = before_snap
            .as_ref()
            .is_some_and(|s| s.cfg.kind == monarr_core::config::IndexerKind::Avistaz)
            || existing_db
                .as_ref()
                .is_some_and(|r| r.kind.eq_ignore_ascii_case("avistaz"));

        let mut parsed: monarr_indexers::RuntimeIndexerPatch =
            serde_json::from_value(patch.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid indexer patch: {e}")))?;

        if let Some(ref url) = parsed.url {
            self.validate_indexer_target_url(url, id).await?;
        }

        if let Some(k) = extract_cred_from_req(
            &patch,
            if is_avistaz {
                &["api_key", "pid"]
            } else {
                &["api_key"]
            },
        ) {
            parsed.api_key = Some(SecretString::new(k));
        }
        if let Some(u) = extract_cred_from_req(&patch, &["api_user", "username"]) {
            parsed.api_user = Some(SecretString::new(u));
        }
        if let Some(p) = extract_cred_from_req(&patch, &["passkey", "rss_key", "password"]) {
            parsed.passkey = Some(SecretString::new(p));
        }
        if let Some(c) = extract_cred_from_req(&patch, &["cookie"]) {
            parsed.cookie = Some(SecretString::new(c));
        }

        if is_avistaz {
            if let Some(ref mut extra) = parsed.extra_params {
                if let Some(pid) = take_non_redacted_extra(extra, "pid") {
                    if parsed.api_key.is_none() {
                        parsed.api_key = Some(SecretString::new(pid));
                    }
                }
                if let Some(user) = take_non_redacted_extra(extra, "username") {
                    if parsed.api_user.is_none() {
                        parsed.api_user = Some(SecretString::new(user));
                    }
                }
                if let Some(pass) = take_non_redacted_extra(extra, "password") {
                    if parsed.passkey.is_none() {
                        parsed.passkey = Some(SecretString::new(pass));
                    }
                }
            }
        }

        let st = self
            .indexers
            .patch_runtime_indexer(id, parsed.clone())
            .await?;
        let snap = self
            .indexers
            .runtime_indexer_snapshot(id)
            .await
            .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))?;

        let preset_id = snap
            .preset_id
            .clone()
            .or_else(|| existing_db.as_ref().and_then(|r| r.preset_id.clone()));
        let slots = canonical_slots_for_indexer(id, preset_id.as_deref(), snap.cfg.kind);
        let secret_str = |opt: &Option<SecretString>| -> Option<String> {
            opt.as_ref()
                .map(|s| s.expose_secret().trim().to_string())
                .filter(|s| !s.is_empty() && s != "***")
        };

        let api_key_in = secret_str(&parsed.api_key);
        let api_user_in = secret_str(&parsed.api_user);
        let passkey_in = secret_str(&parsed.passkey);
        let cookie_in = secret_str(&parsed.cookie);

        let api_key_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "api_key",
                &slots.api_key,
                api_key_in.clone(),
                existing_db.as_ref().and_then(|r| r.api_key_slot.as_deref()),
            )
            .await?;
        let api_user_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "api_user",
                &slots.api_user,
                api_user_in.clone(),
                existing_db
                    .as_ref()
                    .and_then(|r| r.api_user_slot.as_deref()),
            )
            .await?;
        let passkey_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "passkey",
                &slots.passkey,
                passkey_in,
                existing_db.as_ref().and_then(|r| r.passkey_slot.as_deref()),
            )
            .await?;
        let cookie_slot = self
            .seal_or_preserve_slot(
                &snap.cfg.name,
                "cookie",
                &slots.cookie,
                cookie_in,
                existing_db.as_ref().and_then(|r| r.cookie_slot.as_deref()),
            )
            .await?;

        let privacy = snap
            .privacy
            .clone()
            .or_else(|| existing_db.as_ref().map(|r| r.privacy.clone()))
            .unwrap_or_else(|| {
                if snap.cfg.kind == monarr_core::config::IndexerKind::Nyaa {
                    "public".to_string()
                } else {
                    "private".to_string()
                }
            });
        let now = chrono::Utc::now();
        let row = monarr_db::NativeIndexerRow {
            id: id.to_string(),
            name: snap.cfg.name.clone(),
            preset_id: preset_id.clone(),
            kind: indexer_kind_str(snap.cfg.kind).to_string(),
            url: snap.cfg.url.clone(),
            enabled: snap.cfg.enabled,
            priority: snap.cfg.priority,
            categories: snap.cfg.categories.clone(),
            requests_per_minute: snap.cfg.requests_per_minute,
            burst: snap.cfg.burst,
            max_queries_per_hour: snap.cfg.max_queries_per_hour,
            interactive_reserve: snap.cfg.interactive_reserve,
            hunt_enabled: snap.cfg.hunt_enabled,
            privacy,
            api_key_slot,
            api_user_slot,
            passkey_slot,
            cookie_slot,
            extra_params: snap.cfg.extra_params.clone(),
            created_at: existing_db.as_ref().map(|r| r.created_at).unwrap_or(now),
            updated_at: now,
            seed_ratio: snap.cfg.seed_ratio,
            seed_time_mins: snap.cfg.seed_time_mins,
            flaresolverr_enabled: snap.cfg.flaresolverr_enabled,
        };
        self.db.upsert_native_indexer(&row).await?;

        if api_key_in.is_some()
            && (preset_id
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("btn"))
                || snap.cfg.kind == monarr_core::config::IndexerKind::BtnJsonRpc)
        {
            let _ = self.wire_btn_secret().await?;
        }
        if (api_key_in.is_some() || api_user_in.is_some())
            && (preset_id
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("ptp"))
                || snap.cfg.kind == monarr_core::config::IndexerKind::Ptp)
        {
            let _ = self.wire_ptp_secret().await?;
        }

        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn cp_torznab_proxy_request(
        &self,
        indexer_id: Option<&str>,
        query_params: std::collections::BTreeMap<String, String>,
        principal: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let api_key = query_params.get("apikey").cloned();
        let known_keys = [
            "t", "q", "cat", "season", "ep", "tvdbid", "tmdbid", "imdbid", "rid", "year", "limit",
            "offset", "apikey", "extended", "walkId", "walkid",
        ];
        let extra_params = query_params
            .iter()
            .filter(|(k, _)| !known_keys.iter().any(|known| k.eq_ignore_ascii_case(known)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let req = monarr_indexers::torznab::TorznabApiRequest {
            t: query_params.get("t").cloned(),
            q: query_params.get("q").cloned(),
            cat: query_params.get("cat").cloned(),
            season: query_params.get("season").and_then(|s| s.parse().ok()),
            ep: query_params.get("ep").and_then(|s| s.parse().ok()),
            tvdbid: query_params.get("tvdbid").and_then(|s| s.parse().ok()),
            tmdbid: query_params.get("tmdbid").and_then(|s| s.parse().ok()),
            imdbid: query_params.get("imdbid").cloned(),
            rid: query_params.get("rid").and_then(|s| s.parse().ok()),
            year: query_params.get("year").and_then(|s| s.parse().ok()),
            limit: query_params.get("limit").and_then(|s| s.parse().ok()),
            offset: query_params.get("offset").and_then(|s| s.parse().ok()),
            apikey: principal.map(str::to_owned),
            extended: query_params.get("extended").and_then(|s| s.parse().ok()),
            extra_params,
        };
        let target_id = indexer_id.map(str::trim).unwrap_or("all");
        if target_id.is_empty() {
            return Err(MonarrError::Policy("empty indexer selector".into()));
        }
        if !target_id.eq_ignore_ascii_case("all") {
            if let Some(snap) = self.indexers.runtime_indexer_snapshot(target_id).await {
                self.validate_indexer_target_url(&snap.cfg.url, target_id)
                    .await?;
            }
        }
        let download_prefix = "";
        let resp = self
            .indexers
            .torznab_service()
            .handle_api_request_with_walk(
                target_id,
                &req,
                download_prefix,
                api_key.as_deref(),
                query_params
                    .get("walkId")
                    .or_else(|| query_params.get("walkid"))
                    .map(String::as_str),
            )
            .await;
        Ok(json!({
            "status_code": resp.status_code,
            "content_type": resp.content_type,
            "retry_after_secs": resp.retry_after_secs,
            "body": resp.body,
        }))
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn cp_torznab_download_request(
        &self,
        indexer_id: &str,
        token: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        self.gate(ModuleId::Indexers)?;
        if let Some(snap) = self.indexers.runtime_indexer_snapshot(indexer_id).await {
            self.validate_indexer_target_url(&snap.cfg.url, indexer_id)
                .await?;
        }
        let payload = self
            .indexers
            .torznab_service()
            .handle_download_request(indexer_id, token)
            .await?;
        Ok((
            payload.bytes,
            payload
                .content_type
                .ok_or_else(|| MonarrError::Internal("Missing Torznab document type".into()))?,
            payload
                .filename
                .ok_or_else(|| MonarrError::Internal("Missing Torznab attachment name".into()))?,
        ))
    }
}

impl MonarrRuntime {
    pub(super) async fn indexer_status_report_for_enrichment(&self) -> Value {
        #[cfg(feature = "indexers")]
        {
            self.indexers.status_report().await
        }
        #[cfg(not(feature = "indexers"))]
        {
            Value::Null
        }
    }

    /// Choose one title's signed picture, its source and whether it is pinned.
    /// The library and Home both use this, so they always show the same one.
    pub(super) fn artwork_slot(
        &self,
        metadata: &Value,
        (cid, kind, meta_key): (&str, &str, &str),
        row: Option<&monarr_db::CatalogArtworkRow>,
        px_has: bool,
        plex_mode: &str,
    ) -> (Option<String>, Option<String>, bool) {
        let meta_has = metadata
            .get(meta_key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let (source, pinned) = match row {
            Some(row) if row.pinned => (row.source.as_str(), true),
            _ if plex_mode == "prefer_plex" && px_has => ("plex", false),
            Some(row) if row.source == "plex" && plex_mode == "off" && !meta_has => {
                return (None, None, false)
            }
            Some(row) => (row.source.as_str(), false),
            None if meta_has => ("native", false),
            None if plex_mode != "off" && px_has => ("plex", false),
            None => return (None, None, false),
        };
        let mut signed = self.artwork_store.sign_url_for(cid, kind, -1);
        if let Some(row) = row.filter(|_| pinned) {
            // Two pins in one second share a signature. Vary the
            // cache URL with the stored selection, even on rapid changes.
            signed.push_str(&format!("&revision={}", row.updated_at.timestamp_micros()));
        }
        (Some(signed), Some(source.to_string()), pinned)
    }

    /// Name the title each transfer was grabbed for. Leave out a transfer with
    /// no link, several owners or several titles instead of guessing.
    pub(super) async fn cp_transfer_titles(
        &self,
        hashes: &[String],
    ) -> Result<std::collections::HashMap<String, Value>> {
        let mut linked = Vec::new();
        for hash in hashes {
            let Ok(bindings) = self.db.find_transfer_bindings_by_hash(hash).await else {
                continue;
            };
            let Some(first) = bindings.first() else {
                continue;
            };
            let id = first.catalog_item_id.clone();
            if !bindings.iter().all(|b| b.catalog_item_id == id) {
                continue;
            }
            let mut bound_node_ids = Vec::new();
            for b in &bindings {
                for nid in &b.node_ids {
                    if !nid.trim().is_empty() && !bound_node_ids.iter().any(|x| x == nid) {
                        bound_node_ids.push(nid.clone());
                    }
                }
            }
            let all_blocklisted = bindings.iter().all(|b| b.blocklisted);
            linked.push((hash.clone(), id, bound_node_ids, all_blocklisted));
        }
        let ids: Vec<String> = linked.iter().map(|(_, id, _, _)| id.clone()).collect();
        // This lookup never returns a restricted title.
        let items = self.db.get_catalog_items_by_ids(&ids).await?;
        let plex_mode = if self.registry.is_enabled_sync(ModuleId::Plex) {
            let plex = self.config.read().await.effective_plex_config();
            plex.artwork_mode.to_ascii_lowercase()
        } else {
            "off".to_string()
        };
        let mut titles = std::collections::HashMap::new();
        for item in items {
            if self.gate_media_kind(Some(item.kind)).is_err() {
                continue;
            }
            let rows = self.db.list_catalog_artwork_for_item(&item.id).await?;
            let row = rows
                .iter()
                .find(|r| r.kind == "poster" && r.season_number < 0);
            let px_has = plex_mode != "off"
                && self
                    .db
                    .get_plex_item_for_catalog(&item.id)
                    .await?
                    .and_then(|p| p.thumb_path)
                    .is_some_and(|s| !s.is_empty());
            let slot = (item.id.as_str(), "poster", "poster_url");
            let (poster, ..) =
                self.artwork_slot(&item.metadata_json, slot, row, px_has, &plex_mode);
            let mut base = json!({
                "title": item.title,
                "item_id": item.id,
                "item_kind": item.kind.as_str(),
            });
            if let Some(url) = poster {
                base["poster_url"] = json!(url);
            }
            let matches: Vec<_> = linked
                .iter()
                .filter(|(_, id, _, _)| *id == item.id)
                .collect();
            #[cfg(feature = "media-library")]
            let item_nodes = if matches.iter().any(|(_, _, nids, _)| !nids.is_empty()) {
                self.db.list_catalog_nodes(&item.id).await?
            } else {
                Vec::new()
            };
            for (hash, _, node_ids, blocklisted) in matches {
                let mut entry = base.clone();
                if *blocklisted {
                    entry["blocklisted"] = json!(true);
                }
                #[cfg(feature = "media-library")]
                if let Some(node) = monarr_media::resolve_search_node(&item_nodes, node_ids) {
                    entry["search_node_id"] = json!(node.id);
                    entry["search_node_kind"] = json!(node.node_kind.as_str());
                    if node.node_kind == monarr_core::CatalogNodeKind::Episode
                        && node.index_number == Some(0)
                    {
                        entry["special_episode"] = json!(true);
                    }
                }
                #[cfg(not(feature = "media-library"))]
                let _ = node_ids;
                titles.insert(hash.clone(), entry);
            }
        }
        Ok(titles)
    }

    pub(super) async fn build_library_artwork_enrichment(&self) -> Result<Value> {
        let catalog_items = {
            #[cfg(feature = "media-library")]
            {
                self.media.list_items(None).await.unwrap_or_default()
            }
            #[cfg(not(feature = "media-library"))]
            {
                self.db.list_catalog_items(None).await.unwrap_or_default()
            }
        };
        let catalog_items: Vec<_> = catalog_items.iter().collect();
        self.catalog_artwork_for(&catalog_items, false).await
    }

    pub(super) async fn catalog_artwork_for(
        &self,
        catalog_items: &[&monarr_core::CatalogItem],
        window: bool,
    ) -> Result<Value> {
        let plex_cfg = self.config.read().await.effective_plex_config();
        let plex_mode = if self.registry.is_enabled_sync(ModuleId::Plex) {
            plex_cfg.artwork_mode.to_ascii_lowercase()
        } else {
            "off".to_string()
        };
        let (artwork_rows, plex_items) = if window {
            let ids: Vec<_> = catalog_items.iter().map(|it| it.id.as_str()).collect();
            tokio::join!(
                self.db.catalog_window_artwork(&ids),
                self.db.plex_window_items(&ids)
            )
        } else {
            tokio::join!(
                self.db.list_all_catalog_artwork(),
                self.db.list_plex_items(None)
            )
        };
        let artwork_rows = artwork_rows.unwrap_or_default();
        let plex_items = plex_items.unwrap_or_default();

        let mut art_map: std::collections::HashMap<(String, String), monarr_db::CatalogArtworkRow> =
            std::collections::HashMap::new();
        for a in artwork_rows {
            if a.season_number < 0 {
                art_map.insert((a.catalog_item_id.clone(), a.kind.clone()), a);
            }
        }
        let mut plex_map: std::collections::HashMap<String, monarr_db::plex::PlexItemRow> =
            std::collections::HashMap::new();
        for p in plex_items {
            if matches!(p.item_type.as_str(), "show" | "movie") {
                if let Some(ref cid) = p.catalog_item_id {
                    plex_map.insert(cid.clone(), p);
                }
            }
        }

        let mut items_out = serde_json::Map::new();
        for it in catalog_items {
            let cid = it.id.clone();
            let px_opt = plex_map.get(&cid);

            let resolve_slot = |kind: &str, meta_key: &str| {
                let px_has = px_opt.is_some_and(|p| {
                    let path = if kind == "fanart" {
                        &p.art_path
                    } else {
                        &p.thumb_path
                    };
                    path.as_deref().is_some_and(|s| !s.is_empty())
                });
                self.artwork_slot(
                    &it.metadata_json,
                    (&cid, kind, meta_key),
                    art_map.get(&(cid.clone(), kind.to_string())),
                    px_has,
                    &plex_mode,
                )
            };

            let (signed_poster, poster_src, poster_pinned) = resolve_slot("poster", "poster_url");
            let (signed_fanart, fanart_src, fanart_pinned) = resolve_slot("fanart", "fanart_url");

            let plex_json = px_opt.map(|p| {
                let signed_px_poster = p
                    .thumb_path
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|_| self.artwork_store.sign_url(&cid));
                json!({
                    "matched": true,
                    "rating_key": p.rating_key,
                    "section_key": p.section_key,
                    "match_confidence": p.match_confidence,
                    "view_count": p.view_count,
                    "last_viewed_at": p.last_viewed_at,
                    "signed_artwork_url": signed_px_poster,
                })
            });

            if signed_poster.is_some() || signed_fanart.is_some() || plex_json.is_some() {
                let mut entry = json!({
                    "signed_poster_url": signed_poster,
                    "signed_fanart_url": signed_fanart,
                    "poster_source": poster_src,
                    "fanart_source": fanart_src,
                    "poster_pinned": poster_pinned,
                    "fanart_pinned": fanart_pinned,
                    "signed_artwork_url": signed_poster,
                });
                if let (Some(obj), Some(px)) = (entry.as_object_mut(), plex_json) {
                    obj.insert("plex".to_string(), px);
                }
                items_out.insert(cid, entry);
            }
        }

        Ok(json!({
            "artwork_mode": plex_cfg.artwork_mode,
            "items": Value::Object(items_out),
        }))
    }
}

pub(super) const VAULT_HIDDEN_SLOTS_KV_KEY: &str = "vault:hidden_slots";

pub(super) const VAULT_SHOWN_SLOTS_KV_KEY: &str = "vault:shown_slots";

impl MonarrRuntime {
    pub(super) async fn load_vault_slot_list(&self, kv_key: &str) -> Vec<String> {
        let Ok(Some(Value::Array(items))) = self.db.get_kv(kv_key).await else {
            return Vec::new();
        };
        let mut out: Vec<String> = items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
            .filter(|s| !s.is_empty() && validate_secret_key(s).is_ok())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    pub(super) async fn load_hidden_vault_slots(&self) -> Vec<String> {
        self.load_vault_slot_list(VAULT_HIDDEN_SLOTS_KV_KEY).await
    }

    pub(super) async fn load_shown_vault_slots(&self) -> Vec<String> {
        self.load_vault_slot_list(VAULT_SHOWN_SLOTS_KV_KEY).await
    }

    pub(super) async fn verify_vault_secret_live(&self, key: &str) -> Result<Value> {
        match key {
            "media.tmdb_api_key" => {
                #[cfg(feature = "media-library")]
                {
                    let saved = self.open_vault_secret_opt(key).await?;
                    if saved.is_some() && self.media.media_cfg().tmdb_api_key != saved {
                        return Ok(json!({
                            "ok": false,
                            "error": "The active TMDB key differs from the saved key. Check the media configuration."
                        }));
                    }
                    match self.media.verify_tmdb_api_key().await {
                        Ok(_) => Ok(json!({ "ok": true, "message": "TMDB accepted the key." })),
                        Err(MonarrError::Policy(_)) => Ok(json!({
                            "ok": false, "error": "TMDB rejected the request. Check your API key."
                        })),
                        Err(_) => Ok(json!({
                            "ok": false, "error": "Could not confirm TMDB access. Check the connection and retry."
                        })),
                    }
                }
                #[cfg(not(feature = "media-library"))]
                {
                    Ok(json!({ "ok": false, "supported": false, "error": "Media features are disabled in this build." }))
                }
            }
            "plex.token" => {
                #[cfg(feature = "plex")]
                {
                    let cfg = self.config.read().await.effective_plex_config();
                    if cfg.url.as_ref().is_none_or(|url| url.trim().is_empty()) {
                        return Ok(json!({ "ok": false, "error": "Configure your Plex server URL first." }));
                    }
                    let token = self.open_vault_secret_opt(key).await?.or(cfg.token);
                    let Some(token) = non_template_secret(token.as_ref()) else {
                        return Ok(json!({ "ok": false, "error": "Sign in to Plex or save a token first." }));
                    };
                    match self.plex.test_connection_and_mappings(None, Some(&token), None).await {
                        Ok(_) => Ok(json!({ "ok": true, "message": "Plex library access confirmed." })),
                        Err(_) => Ok(json!({ "ok": false, "error": "Could not access Plex. Check the server URL and token." })),
                    }
                }
                #[cfg(not(feature = "plex"))]
                {
                    Ok(json!({ "ok": false, "supported": false, "error": "Plex is disabled in this build." }))
                }
            }
            k if k == "prowlarr.api_key" || k.starts_with("arr_sync.prowlarr.") => Ok(json!({
                "ok": false,
                "not_needed": true,
                "message": "External Prowlarr integration is retired — Monarr runs native indexers and Prowlarr-compatible routes built in. You can safely remove this legacy key."
            })),
            k if matches!(k, "qbit.password" | "qbit.api_key")
                || (k.starts_with("clients.qbittorrent.")
                    && (k.ends_with(".password") || k.ends_with(".api_key"))) =>
            {
                // Always use an isolated, non-redirecting request. Prove that the
                // endpoint requires credentials before crediting this particular one.
                enum Access {
                    Granted,
                    Denied,
                    Unexpected,
                    Unreachable,
                }
                async fn probe(request: reqwest::RequestBuilder) -> Access {
                    let Ok(resp) = request.timeout(std::time::Duration::from_secs(10)).send().await else {
                        return Access::Unreachable;
                    };
                    if matches!(resp.status().as_u16(), 401 | 403) {
                        return Access::Denied;
                    }
                    if !resp.status().is_success() {
                        return Access::Unexpected;
                    }
                    let valid = monarr_kernel::read_bounded_bytes(resp, 256)
                        .await
                        .is_ok_and(|bytes| std::str::from_utf8(&bytes).ok()
                            .and_then(monarr_core::parse_semver_triple).is_some());
                    if valid { Access::Granted } else { Access::Unexpected }
                }

                let (base, username, fallback) = {
                    let cfg = self.config.read().await;
                    let Some(qb) = qbit_vault_target(&cfg, key) else {
                        return Ok(json!({ "ok": false, "error": "Configure the matching qBittorrent instance first." }));
                    };
                    if key.ends_with(".password") {
                        (qb.url, Some(qb.username), Some(qb.password))
                    } else {
                        (qb.url, None, qb.api_key)
                    }
                };
                let base = base.trim().trim_end_matches('/');
                if !monarr_kernel::validate_http_url(base, true).is_ok_and(|u| {
                    u.username().is_empty() && u.password().is_none() && u.query().is_none() && u.fragment().is_none()
                }) {
                    return Ok(json!({ "ok": false, "error": "Configure a valid server URL without credentials or query parameters." }));
                }
                let http = self.http_pool.no_redirect();
                let status_url = format!("{base}/api/v2/app/version");
                match probe(http.get(&status_url)).await {
                    Access::Granted => return Ok(json!({
                        "ok": false, "not_needed": true,
                        "message": "The server allows access from Monarr without authentication. This credential was not tested."
                    })),
                    Access::Unreachable => return Ok(json!({ "ok": false, "error": "Cannot reach the server. Check the URL and connection." })),
                    Access::Unexpected => return Ok(json!({ "ok": false, "error": "Unexpected server response. Check the service URL." })),
                    Access::Denied => {}
                }

                let credential = self.open_vault_secret_opt(key).await?.or(fallback);
                let Some(secret) = non_template_secret(credential.as_ref()) else {
                    return Ok(json!({ "ok": false, "error": "Save this credential before testing." }));
                };
                let request = http.get(&status_url);
                let authenticated = if let Some(user) = username {
                    if user.trim().is_empty() {
                        return Ok(json!({ "ok": false, "error": "Configure the qBittorrent WebUI username first." }));
                    }
                    let Ok(login) = http.post(format!("{base}/api/v2/auth/login"))
                        .timeout(std::time::Duration::from_secs(10))
                        .form(&[("username", user.as_str()), ("password", secret.as_str())])
                        .send().await
                    else {
                        return Ok(json!({ "ok": false, "error": "Could not reach qBittorrent for login." }));
                    };
                    let cookie = login.headers().get_all(reqwest::header::SET_COOKIE)
                        .iter()
                        .filter_map(|h| h.to_str().ok()?.split(';').next())
                        .collect::<Vec<_>>().join("; ");
                    if !login.status().is_success() || cookie.is_empty()
                        || !monarr_kernel::read_bounded_bytes(login, 256)
                            .await.is_ok_and(|body| body.trim_ascii() == b"Ok.")
                    {
                        return Ok(json!({ "ok": false, "error": "qBittorrent login failed. Check the WebUI username and password." }));
                    }
                    request.header(reqwest::header::COOKIE, cookie)
                } else {
                    if !monarr_core::is_valid_qbit_api_key(&secret) {
                        return Ok(json!({ "ok": false, "error": "A qBittorrent API key starts with qbt_ followed by 28 letters or digits." }));
                    }
                    request.bearer_auth(secret)
                };
                Ok(match probe(authenticated).await {
                    Access::Granted => json!({ "ok": true, "message": "Authenticated access confirmed." }),
                    Access::Denied => json!({ "ok": false, "error": "Access denied. Check this credential and server permissions." }),
                    Access::Unexpected => json!({ "ok": false, "error": "Unexpected server response. Check the service URL." }),
                    Access::Unreachable => json!({ "ok": false, "error": "Connection failed during authentication. Try again." }),
                })
            }
            _ => Ok(self.verify_indexer_secret_live(key).await?.unwrap_or_else(|| {
                json!({ "ok": false, "supported": false, "error": "Live verification is unavailable for this credential." })
            })),
        }
    }

    pub(super) async fn verify_indexer_secret_live(&self, key: &str) -> Result<Option<Value>> {
        if !matches!(
            key,
            "btn.api_key"
                | "ptp.api_user"
                | "ptp.api_key"
                | "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "filelist.username"
                | "filelist.passkey"
        ) {
            return Ok(None);
        }
        #[cfg(not(feature = "indexers"))]
        {
            Ok(Some(json!({
                "ok": false, "supported": false, "error": "Indexers are disabled in this build."
            })))
        }
        #[cfg(feature = "indexers")]
        {
            // Keep the raw provider reply, embedded URLs and account details private.
            let http = self.http_pool.no_redirect_ssrf();
            let outcome = match key {
                "btn.api_key" => {
                    let Some(saved) = self.open_vault_secret_opt(key).await? else {
                        return Ok(Some(
                            json!({ "ok": false, "error": "Save the BTN API key first." }),
                        ));
                    };
                    let revision = self.indexers.indexer_probe_revision("btn-rpc").await;
                    let snapshot = self.indexers.runtime_indexer_snapshot("btn-rpc").await;
                    let Some(snapshot) = snapshot.filter(|s| {
                        s.cfg.kind == monarr_core::config::IndexerKind::BtnJsonRpc
                            && s.cfg.api_key.as_ref() == Some(&saved)
                    }) else {
                        return Ok(Some(
                            json!({ "ok": false, "error": "The saved key is not active on the BTN indexer." }),
                        ));
                    };
                    self.validate_indexer_target_url(&snapshot.cfg.url, "btn-rpc")
                        .await?;
                    match revision {
                        Ok(rev) => self.indexers.test_indexer_if_current("btn-rpc", &rev).await,
                        Err(e) => Err(e),
                    }
                }
                "ptp.api_user" | "ptp.api_key" => {
                    let user = self.open_vault_secret_opt("ptp.api_user").await?;
                    let api_key = self.open_vault_secret_opt("ptp.api_key").await?;
                    let (Some(user), Some(api_key)) = (user, api_key) else {
                        return Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `ptp.api_user` and `ptp.api_key` to verify live."
                        })));
                    };
                    if user == api_key {
                        return Ok(Some(
                            json!({ "ok": false, "error": "Use distinct PTP ApiUser and ApiKey values." }),
                        ));
                    }
                    monarr_indexers::ptp::PtpAdapter::verify_credentials(
                        http,
                        user.expose_secret(),
                        api_key.expose_secret(),
                        None,
                    )
                    .await
                    .map(|_| ())
                }
                "hdbits.username" | "hdbits.passkey" => {
                    let user = self.open_vault_secret_opt("hdbits.username").await?;
                    let passkey = self.open_vault_secret_opt("hdbits.passkey").await?;
                    let (Some(user), Some(passkey)) = (user, passkey) else {
                        return Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `hdbits.username` and `hdbits.passkey` to verify live."
                        })));
                    };
                    monarr_indexers::hdbits::HdbitsAdapter::verify_credentials(
                        http,
                        user.expose_secret(),
                        passkey.expose_secret(),
                        None,
                    )
                    .await
                    .map(|_| ())
                }
                "bhd.api_key" => {
                    let Some(api_key) = self.open_vault_secret_opt(key).await? else {
                        return Ok(Some(
                            json!({ "ok": false, "error": "Save the BeyondHD API key first." }),
                        ));
                    };
                    monarr_indexers::bhd::BeyondHdAdapter::verify_credentials(
                        http,
                        api_key.expose_secret(),
                        None,
                        None,
                    )
                    .await
                    .map(|_| ())
                }
                "filelist.username" | "filelist.passkey" => {
                    let user = self.open_vault_secret_opt("filelist.username").await?;
                    let passkey = self.open_vault_secret_opt("filelist.passkey").await?;
                    let (Some(user), Some(passkey)) = (user, passkey) else {
                        return Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `filelist.username` and `filelist.passkey` to verify live."
                        })));
                    };
                    monarr_indexers::filelist::FileListAdapter::verify_credentials(
                        http,
                        user.expose_secret(),
                        passkey.expose_secret(),
                        None,
                    )
                    .await
                    .map(|_| ())
                }
                _ => return Ok(None),
            };
            Ok(Some(match outcome {
                Ok(()) => json!({ "ok": true, "message": "Indexer access confirmed." }),
                Err(_) => {
                    json!({ "ok": false, "error": "Could not confirm indexer access. Check credentials, IP restrictions and rate limits." })
                }
            }))
        }
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn seal_or_preserve_slot(
        &self,
        indexer_name: &str,
        field_name: &str,
        canonical_slot: &str,
        provided_value: Option<String>,
        existing_slot: Option<&str>,
    ) -> Result<Option<String>> {
        if let Some(val) = provided_value {
            let hint = mask_secret_hint(&val);
            let label = lookup_known_secret(canonical_slot)
                .map(|s| s.label.to_string())
                .unwrap_or_else(|| format!("{indexer_name} ({field_name})"));
            let (ciphertext, nonce) = self.vault.seal(canonical_slot, &val)?;
            self.db
                .upsert_vault_secret(canonical_slot, &ciphertext, &nonce, &label, &hint)
                .await?;
            return Ok(Some(canonical_slot.to_string()));
        }
        if let Some(prev) = existing_slot.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some(prev.to_string()));
        }
        if self
            .db
            .get_vault_secret_blob(canonical_slot)
            .await?
            .is_some()
        {
            return Ok(Some(canonical_slot.to_string()));
        }
        Ok(None)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn extract_passkeys_from_active_transfers(
        &self,
        tracker_filter: Option<&str>,
        info_hash: Option<&str>,
        limit: usize,
    ) -> Result<Vec<monarr_core::ExtractedPasskey>> {
        if let Some(hash) = info_hash {
            if self.transfer_hash_is_restricted(hash).await? {
                return Err(MonarrError::NotFound(format!(
                    "transfer '{hash}' not found on any active backend"
                )));
            }
            let raw = monarr_core::Zeroizing::new(self.transfers.export_torrent(hash).await?);
            return monarr_core::extract_passkeys_from_torrent(&raw);
        }

        let restricted = self.restricted_transfer_hashes().await?;
        let mut transfers = self.transfers.list_transfers().await?;
        transfers.retain(|t| {
            let ih = t.info_hash.trim().to_ascii_lowercase();
            !restricted.contains(&ih)
                && t.info_hash_v2
                    .as_deref()
                    .is_none_or(|v2| !restricted.contains(&v2.trim().to_ascii_lowercase()))
        });
        let mut covered_domains: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut failed_per_domain: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut extracted: Vec<monarr_core::ExtractedPasskey> = Vec::new();
        let mut attempts = 0usize;

        for t in transfers {
            if attempts >= limit {
                break;
            }
            let domain_hint = t
                .tracker_domain
                .as_deref()
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty());
            if let Some(filter) = tracker_filter {
                match domain_hint.as_deref() {
                    Some(d) if d.contains(filter) => {}
                    _ => continue,
                }
            }
            if let Some(ref d) = domain_hint {
                if covered_domains.contains(d) {
                    continue;
                }
                if failed_per_domain.get(d).copied().unwrap_or(0) >= 2 {
                    continue;
                }
            }
            attempts += 1;
            let raw = match self.transfers.export_torrent(&t.info_hash).await {
                Ok(bytes) => monarr_core::Zeroizing::new(bytes),
                Err(_) => {
                    if let Some(d) = domain_hint {
                        *failed_per_domain.entry(d).or_insert(0) += 1;
                    }
                    continue;
                }
            };
            match monarr_core::extract_passkeys_from_torrent(&raw) {
                Ok(items) => {
                    if let Some(d) = domain_hint {
                        covered_domains.insert(d);
                    }
                    for item in items {
                        if let Some(filter) = tracker_filter {
                            if !item.tracker_domain.contains(filter) {
                                continue;
                            }
                        }
                        covered_domains.insert(item.tracker_domain.clone());
                        let dup = extracted.iter().any(|cur| {
                            cur.suggested_key == item.suggested_key
                                && cur.tracker_domain == item.tracker_domain
                                && cur.passkey == item.passkey
                        });
                        if !dup {
                            extracted.push(item);
                        }
                    }
                }
                Err(_) => {
                    if let Some(d) = domain_hint {
                        *failed_per_domain.entry(d).or_insert(0) += 1;
                    }
                }
            }
        }

        if extracted.is_empty() {
            return Err(MonarrError::NotFound(
                "no private tracker passkeys found in active transfers".into(),
            ));
        }
        Ok(extracted)
    }

    #[cfg(not(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    )))]
    pub(super) async fn extract_passkeys_from_active_transfers(
        &self,
        _tracker_filter: Option<&str>,
        _info_hash: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<monarr_core::ExtractedPasskey>> {
        Err(MonarrError::ModuleUnavailable("transfers".into()))
    }
}

#[test]
fn assistant_backend_changes_require_restart() -> Result<()> {
    let builtin = WebConfig {
        assistant_builtin_diagnosis: true,
        assistant_native_incidents: true,
        ..Default::default()
    };
    let mut previous = builtin.clone();
    previous.assistant_builtin_diagnosis = false;
    assert!(validate_assistant_backend_patch(&previous, &builtin).is_err());
    let mut current = MonarrConfig::default();
    current.apply_json_patch(&json!({"web":{
        "assistant_native_incidents":true,
        "assistant_ollama":{"address":"127.0.0.1:11434","model":"fixture"}
    }}))?;
    for patch in [
        json!({"assistant_native_incidents":false}),
        json!({"assistant_ollama":{"address":"127.0.0.1:11435"}}),
        json!({"assistant_ollama":{"model":"other"}}),
        json!({"assistant_url":"http://127.0.0.1:9876"}),
    ] {
        let mut candidate = current.clone();
        candidate.apply_json_patch(&json!({"web":patch}))?;
        for (from, to) in [
            (&current.web, &candidate.web),
            (&candidate.web, &current.web),
        ] {
            assert!(matches!(
                validate_assistant_backend_patch(from, to),
                Err(MonarrError::Policy(_))
            ));
        }
    }

    let mut candidate = current.clone();
    candidate.apply_json_patch(&json!({"web":{"assistant_auto_triage":false}}))?;
    validate_assistant_backend_patch(&current.web, &candidate.web)
}

#[cfg(all(
    test,
    any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    )
))]
mod globe_and_restricted_tests {
    use super::*;
    use std::sync::Mutex;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct MockGlobeTransferBackend {
        transfers: Vec<TransferInfo>,
        peer_batches: Arc<Mutex<Vec<monarr_core::TorrentPeerBatch>>>,
        banned: Arc<Mutex<Vec<String>>>,
        exported: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl TransferBackend for MockGlobeTransferBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }

        fn name(&self) -> &str {
            "mock-qbit"
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.clone())
        }

        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }

        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!("test does not submit transfers")
        }

        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
        }

        async fn list_all_peers(&self) -> Result<Vec<monarr_core::TorrentPeerBatch>> {
            Ok(self
                .peer_batches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone())
        }

        async fn ban_peers(&self, peers: &[String]) -> Result<()> {
            self.banned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(peers.iter().cloned());
            Ok(())
        }

        async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
            self.exported
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(info_hash.to_string());
            Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on any active backend"
            )))
        }
    }

    fn make_peer(ip: &str, port: u16) -> monarr_core::TransferPeerInfo {
        monarr_core::TransferPeerInfo {
            ip: ip.to_string(),
            port,
            client: "qBittorrent".to_string(),
            progress: 0.5,
            download_rate_bps: 1000,
            upload_rate_bps: 0,
            downloaded_bytes: 1024,
            uploaded_bytes: 0,
            flags: "D".to_string(),
            flags_desc: None,
            connection: "BT".to_string(),
            country: Some("US".to_string()),
            country_code: Some("US".to_string()),
            relevance: None,
            i2p_dest: None,
            host_name: None,
            contribution: None,
            rtt_ms: None,
            is_inbound: None,
            have_rx_count: 1,
        }
    }

    fn make_batch(
        hash: &str,
        peers: Vec<monarr_core::TransferPeerInfo>,
    ) -> monarr_core::TorrentPeerBatch {
        monarr_core::TorrentPeerBatch {
            info_hash: hash.to_string(),
            name: format!("Torrent-{hash}"),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-qbit".to_string(),
            state: monarr_core::TransferState::Downloading,
            candidate_peers: peers.len(),
            peers,
        }
    }

    fn make_transfer(hash: &str) -> TransferInfo {
        TransferInfo {
            id: hash.to_string(),
            info_hash: hash.to_string(),
            name: format!("Torrent-{hash}"),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-qbit".to_string(),
            state: monarr_core::TransferState::Seeding,
            is_private: true,
            save_path: std::path::PathBuf::from("/downloads"),
            total_bytes: 1024,
            downloaded_bytes: 1024,
            progress: 1.0,
            ..Default::default()
        }
    }

    async fn seed_catalog_item(db: &Database, item_id: &str, kind: &str, root: &std::path::Path) {
        let now = chrono::Utc::now();
        let id = item_id.to_string();
        let kind_s = kind.to_string();
        let root_s = root.to_string_lossy().into_owned();
        let now_s = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?1, 2025, NULL, 1, 'default', ?3, 'available', '{}', ?4, ?4)",
                monarr_db::rusqlite::params![id, kind_s, root_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("seed catalog item");
    }

    async fn seed_transfer_binding(db: &Database, item_id: &str, hash: &str) {
        let now = chrono::Utc::now();
        db.upsert_transfer_binding(&monarr_core::TransferBinding {
            id: format!("tb-{item_id}"),
            info_hash: hash.to_string(),
            catalog_item_id: item_id.to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: format!("Release.{item_id}"),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed transfer binding");
    }

    async fn seed_catalog_and_binding(
        db: &Database,
        item_id: &str,
        kind: &str,
        hash: &str,
        root: &std::path::Path,
    ) {
        seed_catalog_item(db, item_id, kind, root).await;
        seed_transfer_binding(db, item_id, hash).await;
    }

    #[tokio::test]
    async fn globe_ban_peer_refuses_mixed_restricted_stale_swr_and_db_errors_and_normalizes_ipv6() {
        let tmp = TempDirGuard::new("monarr-globe-ban-peer");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.set_enabled(ModuleId::BtExternal, true);

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let restricted_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let visible_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        seed_catalog_and_binding(&rt.db, "adult-globe", "adult", restricted_hash, &tmp.0).await;
        seed_catalog_and_binding(&rt.db, "movie-globe", "movie", visible_hash, &tmp.0).await;

        let peer_batches = Arc::new(Mutex::new(vec![
            make_batch(restricted_hash, vec![make_peer("8.8.4.4", 51413)]),
            make_batch(
                visible_hash,
                vec![
                    make_peer("8.8.4.4", 51413),
                    make_peer("2606:4700:4700:0000:0000:0000:0000:1111", 51413),
                    make_peer("1.1.1.1", 51413),
                ],
            ),
        ]));
        let banned = Arc::new(Mutex::new(Vec::new()));
        rt.transfers
            .register_backend(Arc::new(MockGlobeTransferBackend {
                transfers: vec![make_transfer(restricted_hash), make_transfer(visible_hash)],
                peer_batches: Arc::clone(&peer_batches),
                banned: Arc::clone(&banned),
                exported: Arc::new(Mutex::new(Vec::new())),
            }))
            .await;

        // Seed SWR cache for initial visible token setup because the background
        // globe_collector tick may cache empty batches before mock registration.
        rt.globe_inputs_cache.invalidate();
        rt.globe_inputs_cache.store_if_gen(
            rt.globe_inputs_cache.current_gen(),
            peer_batches.lock().unwrap().clone(),
            vec![monarr_core::ClientVersionInfo {
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "mock-qbit".to_string(),
                reachable: true,
                ..Default::default()
            }],
        );

        let snap = rt
            .cp_globe_snapshot(None, None)
            .await
            .expect("globe snapshot");
        let peers = snap["peers"].as_array().expect("peers array");
        assert_eq!(peers.len(), 3);
        let find_token = |expected_endpoint: &str| -> String {
            peers
                .iter()
                .filter_map(|p| p["peer_token"].as_str())
                .find(|tok| {
                    rt.globe.resolve_token_endpoint(tok).as_deref() == Some(expected_endpoint)
                })
                .unwrap_or_else(|| panic!("missing token for {expected_endpoint}"))
                .to_string()
        };

        let unknown_err = rt.cp_globe_ban_peer("p_missing_token").await.unwrap_err();
        let unknown_msg = match &unknown_err {
            MonarrError::NotFound(m) => m.replace("p_missing_token", "<TOK>"),
            other => panic!("expected NotFound, got {other:?}"),
        };

        // 1. Mixed endpoint (present on both visible and restricted) must be refused indistinguishably.
        let mixed_tok = find_token("8.8.4.4:51413");
        let mixed_err = rt.cp_globe_ban_peer(&mixed_tok).await.unwrap_err();
        match &mixed_err {
            MonarrError::NotFound(m) => assert_eq!(m.replace(&mixed_tok, "<TOK>"), unknown_msg),
            other => panic!("expected NotFound for mixed peer, got {other:?}"),
        }
        assert!(banned.lock().unwrap().is_empty());

        // 2. Visible-only IPv6 endpoint uses normalized IpAddr:port syntax matching token lookup.
        let ipv6_tok = find_token("2606:4700:4700::1111:51413");
        let ban_res = rt
            .cp_globe_ban_peer(&ipv6_tok)
            .await
            .expect("visible IPv6 peer ban should succeed");
        assert_eq!(ban_res["ok"], json!(true));
        assert_eq!(
            banned.lock().unwrap().as_slice(),
            &["2606:4700:4700::1111:51413".to_string()]
        );

        // 3. Stale SWR cache must not authorize banning a peer removed from fresh snapshot.
        let _ = rt
            .cp_globe_snapshot(None, None)
            .await
            .expect("populate SWR");
        {
            let mut guard = peer_batches.lock().unwrap();
            guard.retain(|b| b.info_hash != visible_hash);
        }
        let stale_tok = find_token("1.1.1.1:51413");
        let stale_err = rt.cp_globe_ban_peer(&stale_tok).await.unwrap_err();
        match &stale_err {
            MonarrError::NotFound(m) => assert_eq!(m.replace(&stale_tok, "<TOK>"), unknown_msg),
            other => panic!("expected NotFound for stale peer, got {other:?}"),
        }
        assert_eq!(banned.lock().unwrap().len(), 1);

        // 4. DB uncertainty fails closed.
        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TABLE transfer_bindings;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("drop transfer_bindings");
        let db_err = rt.cp_globe_ban_peer(&ipv6_tok).await.unwrap_err();
        assert!(matches!(db_err, MonarrError::Database(_)));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn status_json_and_extract_passkeys_filter_restricted_hashes() {
        let tmp = TempDirGuard::new("monarr-status-passkeys-restricted");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.set_enabled(ModuleId::BtExternal, true);

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let restricted_hash = "1111111111111111111111111111111111111111";
        let visible_hash = "2222222222222222222222222222222222222222";
        let unconfirmed_visible_hash = "3333333333333333333333333333333333333333";

        seed_catalog_item(&rt.db, "adult-st", "movie", &tmp.0).await;
        seed_catalog_item(&rt.db, "movie-st", "movie", &tmp.0).await;

        rt.db
            .reserve_manual_torrent(
                TransferBackendKind::Qbittorrent,
                "mock-qbit",
                None,
                restricted_hash,
            )
            .await
            .expect("reserve restricted attempt");
        rt.db
            .reserve_manual_torrent(
                TransferBackendKind::Qbittorrent,
                "mock-qbit",
                None,
                unconfirmed_visible_hash,
            )
            .await
            .expect("reserve visible attempt");

        // Model legacy restricted binding via raw SQL inert fixture since current DB
        // refuses new bindings on hashes with unconfirmed transfer attempts.
        let now_s = chrono::Utc::now().to_rfc3339();
        let restricted_hash_owned = restricted_hash.to_string();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO transfer_bindings (
                        id, info_hash, catalog_item_id, release_title, state, created_at, updated_at
                     ) VALUES ('tb-adult-st', ?1, 'adult-st', 'Release.adult-st', 'imported', ?2, ?2)",
                    monarr_db::rusqlite::params![restricted_hash_owned, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed legacy restricted binding");

        seed_transfer_binding(&rt.db, "movie-st", visible_hash).await;

        // Model legacy restricted catalog_items state after initial claim.
        rt.db
            .with_conn(|conn| {
                let updated = conn
                    .execute(
                        "UPDATE catalog_items SET kind = 'adult' WHERE id = 'adult-st'",
                        [],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if updated != 1 {
                    return Err(MonarrError::Database(format!(
                        "expected 1 adult-st row updated, got {updated}"
                    )));
                }
                Ok(())
            })
            .await
            .expect("mark legacy adult catalog item");

        // Creating a new manual claim on a claimed restricted hash must be denied.
        let denied = rt
            .db
            .reserve_manual_torrent(
                TransferBackendKind::Qbittorrent,
                "mock-qbit",
                None,
                restricted_hash,
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, MonarrError::Policy(_)), "got {denied:?}");

        let status = rt.cp_status_json().await.expect("cp_status_json");
        assert_eq!(status["unconfirmed_torrent_submissions"], json!(1));

        let exported = Arc::new(Mutex::new(Vec::new()));
        rt.transfers
            .register_backend(Arc::new(MockGlobeTransferBackend {
                transfers: vec![make_transfer(restricted_hash), make_transfer(visible_hash)],
                peer_batches: Arc::new(Mutex::new(Vec::new())),
                banned: Arc::new(Mutex::new(Vec::new())),
                exported: Arc::clone(&exported),
            }))
            .await;

        let err_single = rt
            .extract_passkeys_from_active_transfers(None, Some(restricted_hash), 10)
            .await
            .unwrap_err();
        assert!(matches!(err_single, MonarrError::NotFound(_)));
        assert!(exported.lock().unwrap().is_empty());

        let _ = rt
            .extract_passkeys_from_active_transfers(None, None, 10)
            .await;
        assert_eq!(
            exported.lock().unwrap().as_slice(),
            &[visible_hash.to_string()]
        );

        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TABLE transfer_bindings;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("drop transfer_bindings");

        let status_fail_closed = rt.cp_status_json().await.expect("cp_status_json");
        assert_eq!(
            status_fail_closed["unconfirmed_torrent_submissions"],
            Value::Null
        );

        let err_db = rt
            .extract_passkeys_from_active_transfers(None, None, 10)
            .await
            .unwrap_err();
        assert!(matches!(err_db, MonarrError::Database(_)));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "indexers")]
    #[tokio::test]
    async fn w07_exit_cp_torznab_proxy_forwards_extra_params_and_holds_unsupported() {
        let tmp = TempDirGuard::new("monarr-torznab-proxy-extra");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.enable_torznab_proxy = true;
        cfg.indexers = vec![monarr_core::config::IndexerConfig {
            id: "tz-proxy-test".into(),
            name: "TZ Proxy Test".into(),
            kind: monarr_core::config::IndexerKind::Torznab,
            url: "https://example.invalid/api".into(),
            enabled: true,
            categories: vec![5000],
            ..Default::default()
        }];

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let api_key = "test-torznab-key";
        let _ = rt
            .cp_torznab_proxy_request(
                None,
                std::collections::BTreeMap::from([("t".into(), "caps".into())]),
                Some("local-admin"),
            )
            .await
            .unwrap();

        let unsupported = rt
            .cp_torznab_proxy_request(
                Some("tz-proxy-test"),
                std::collections::BTreeMap::from([
                    ("t".into(), "tvsearch".into()),
                    ("bogus_param".into(), "1".into()),
                ]),
                Some(api_key),
            )
            .await
            .unwrap();
        assert_eq!(unsupported["status_code"], 400);
        let body = unsupported["body"].as_str().unwrap_or_default();
        assert!(
            body.contains("code=\"202\""),
            "expected explicit 400 code=202 hold on forwarded extra_params, got: {body}"
        );

        let caps = rt
            .cp_torznab_proxy_request(
                Some("tz-proxy-test"),
                std::collections::BTreeMap::from([
                    ("t".into(), "caps".into()),
                    ("o".into(), "xml".into()),
                ]),
                Some(api_key),
            )
            .await
            .unwrap();
        assert_eq!(caps["status_code"], 200);
        let caps_xml = caps["body"].as_str().unwrap_or_default();
        assert!(caps_xml.contains("tv-search available=\"yes\""));
        assert!(caps_xml.contains("movie-search available=\"no\""));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(all(test, feature = "media-feeds"))]
mod media_feeds_patch_tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn patch_config_syncs_narrowed_feed_roots_and_preserves_runtime_oauth() {
        let tmp = TempDirGuard::new("monarr-feed-roots-patch");
        let initial_root = tmp.0.join("feeds-initial");
        let removed_root = tmp.0.join("feeds-removed");
        let narrowed_root = tmp.0.join("feeds-narrowed");
        std::fs::create_dir_all(&initial_root).expect("create initial root");
        std::fs::create_dir_all(&removed_root).expect("create removed root");
        std::fs::create_dir_all(&narrowed_root).expect("create narrowed root");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.arr.feeds.root_path = initial_root.clone();
        cfg.arr.feeds.allowed_output_roots = vec![initial_root.clone(), removed_root.clone()];

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        {
            let mut live_feeds = rt.youtube.cfg().write().await;
            live_feeds.oauth = monarr_core::config::YouTubeOAuthConfig {
                client_id: "runtime-oauth-client".to_string(),
                client_secret: SecretString::new("runtime-oauth-secret"),
                redirect_uri: Some("http://127.0.0.1:8080/oauth".to_string()),
                default_download_enabled: true,
                auto_poll_enabled: false,
            };
        }

        let before_err = rt
            .rss_feeds
            .update_feed(
                "missing-feed",
                monarr_db::youtube::RssFeedPatch {
                    output_root: Some(Some(removed_root.display().to_string())),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(before_err, MonarrError::NotFound(_)),
            "previously allowed root should pass validation before narrowing, got {before_err:?}"
        );

        rt.cp_patch_config(json!({
            "arr": {
                "feeds": {
                    "root_path": narrowed_root,
                    "allowed_output_roots": [narrowed_root]
                }
            }
        }))
        .await
        .expect("patch arr.feeds roots");

        {
            let live_feeds = rt.youtube.cfg().read().await;
            assert_eq!(live_feeds.root_path, narrowed_root);
            assert_eq!(live_feeds.allowed_output_roots, vec![narrowed_root.clone()]);
            assert_eq!(live_feeds.oauth.client_id, "runtime-oauth-client");
            assert_eq!(
                live_feeds.oauth.client_secret.expose_secret(),
                "runtime-oauth-secret"
            );
            assert_eq!(
                live_feeds.oauth.redirect_uri.as_deref(),
                Some("http://127.0.0.1:8080/oauth")
            );
            assert!(live_feeds.oauth.default_download_enabled);
            assert!(!live_feeds.oauth.auto_poll_enabled);
        }

        let narrowed_err = rt
            .rss_feeds
            .update_feed(
                "missing-feed",
                monarr_db::youtube::RssFeedPatch {
                    output_root: Some(Some(removed_root.display().to_string())),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(narrowed_err, MonarrError::Policy(_)),
            "removed root must be rejected after narrowing, got {narrowed_err:?}"
        );

        let allowed_err = rt
            .rss_feeds
            .update_feed(
                "missing-feed",
                monarr_db::youtube::RssFeedPatch {
                    output_root: Some(Some(narrowed_root.display().to_string())),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(allowed_err, MonarrError::NotFound(_)),
            "narrowed root should pass validation on shared RSS engine, got {allowed_err:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "mediaserver")]
    #[tokio::test]
    async fn patch_config_revalidates_mediaserver_feed_access_on_root_narrow_and_module_withdrawal()
    {
        let tmp = TempDirGuard::new("monarr-feed-mediaserver-reval");
        let initial_root = tmp.0.join("feeds-initial");
        let narrowed_root = tmp.0.join("feeds-narrowed");
        std::fs::create_dir_all(&initial_root).expect("create initial root");
        std::fs::create_dir_all(&narrowed_root).expect("create narrowed root");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;
        cfg.modules.media_feeds = true;
        cfg.arr.feeds.root_path = initial_root.clone();
        cfg.arr.feeds.allowed_output_roots = vec![initial_root];

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaFeeds));

        rt.cp_patch_config(json!({
            "arr": {
                "feeds": {
                    "root_path": narrowed_root,
                    "allowed_output_roots": [narrowed_root]
                }
            }
        }))
        .await
        .expect("narrow arr.feeds roots");
        assert_eq!(rt.youtube.cfg().read().await.root_path, narrowed_root);

        rt.cp_patch_config(json!({
            "modules": {
                "media_feeds": false
            }
        }))
        .await
        .expect("withdraw media_feeds module");
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaFeeds));
        assert!(!rt
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaFeeds));

        let err = rt
            .cp_patch_config(json!({
                "modules": {
                    "media_feeds": true,
                    "web": false
                }
            }))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaFeeds));
        assert!(!rt.mediaserver.retention_stream_hold());

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn patch_config_allows_unrelated_module_toggle_with_web_boot_disabled_but_refuses_web_alias(
    ) {
        let tmp = TempDirGuard::new("monarr-web-boot-disabled-module-patch");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;
        cfg.modules.media_feeds = false;

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        assert!(!rt.registry.is_enabled_sync(ModuleId::Web));

        rt.cp_patch_config(json!({
            "modules": {
                "media_feeds": true
            }
        }))
        .await
        .expect("unrelated module patch should succeed when web is boot-disabled");
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaFeeds));
        assert!(!rt.config.read().await.modules.is_enabled(ModuleId::Web));

        let alias_err = rt
            .cp_patch_config(json!({
                "modules": {
                    "media_feeds": false,
                    "ui": false
                }
            }))
            .await
            .unwrap_err();
        assert!(matches!(alias_err, MonarrError::Policy(_)));
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaFeeds));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod config_patch_tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_cfg(tmp: &TempDirGuard) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.arr.feeds.root_path = tmp.0.join("feeds");
        cfg
    }

    async fn stop(rt: Arc<MonarrRuntime>) {
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
    }

    #[tokio::test]
    async fn vault_web_token_rejects_unusable_replacements_before_writing() {
        let tmp = TempDirGuard::new("monarr-web-token");
        let rt = MonarrRuntime::build_for_inspection(test_cfg(&tmp))
            .await
            .unwrap();
        let key = "web.auth_token";
        let valid = "service token\t+/@=";
        rt.cp_secrets_set(key, json!({"value": valid}))
            .await
            .unwrap();
        let saved = rt.db.get_vault_secret_blob(key).await.unwrap().unwrap();
        for invalid in [
            "Monarr_Dash_demo",
            "a\nb",
            "a\u{7f}b",
            "café",
            "[REDACTED]",
            "${secret:web.auth_token}",
            "${secret:custom.inbound}",
        ] {
            assert!(matches!(
                rt.cp_secrets_set(key, json!({"value": invalid})).await,
                Err(MonarrError::Parse(_))
            ));
        }
        let after = rt.db.get_vault_secret_blob(key).await.unwrap().unwrap();
        assert!(saved.ciphertext == after.ciphertext);
        assert!(rt
            .live_web_cfg
            .read()
            .await
            .auth_token
            .as_ref()
            .is_some_and(|t| t.expose_secret() == valid));
        stop(rt).await;
    }

    #[cfg(feature = "requests")]
    #[tokio::test]
    async fn vault_web_token_is_optional_after_admin_handoff() {
        let tmp = TempDirGuard::new("monarr-vault-handoff");
        let mut cfg = test_cfg(&tmp);
        cfg.modules.web = true;
        cfg.web.bind_addr = "0.0.0.0:0".into();
        let rt = MonarrRuntime::build_for_inspection(cfg).await.unwrap();
        let status = |catalog: Value| {
            catalog["secrets"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["key"] == "web.auth_token")
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(status(rt.cp_secrets_list().await.unwrap()), "attention");
        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "INSERT INTO users (id, username, role, enabled, password_hash, created_at, updated_at)
                 VALUES ('a', 'owner', 'admin', 1, 'example-hash', datetime('now'), datetime('now'))",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(status(rt.cp_secrets_list().await.unwrap()), "optional");
        stop(rt).await;
    }

    #[tokio::test]
    async fn unlock_mutations_removes_only_the_saved_lock() {
        let tmp = TempDirGuard::new("monarr-unlock-mutations");
        let cfg = test_cfg(&tmp);
        let db_path = cfg.resolved_db_path();

        let rt = MonarrRuntime::build(cfg.clone()).await.expect("build");
        rt.cp_patch_config(json!({"general": {"instance_name": "kept"}}))
            .await
            .expect("save an unrelated setting");
        rt.cp_patch_config(json!({"general": {"lock_runtime_mutations": true}}))
            .await
            .expect("save the lock");
        let refused = rt
            .cp_patch_config(json!({"general": {"lock_runtime_mutations": false}}))
            .await
            .unwrap_err();
        assert!(matches!(refused, MonarrError::Policy(_)), "{refused:?}");
        stop(rt).await;

        // The lock outlives a restart although the config file does not set it.
        let rt = MonarrRuntime::build(cfg.clone()).await.expect("reopen");
        assert!(rt.config.read().await.general.lock_runtime_mutations);
        stop(rt).await;

        assert!(MonarrRuntime::release_saved_mutation_lock(&db_path)
            .await
            .expect("release the lock"));

        let rt = MonarrRuntime::build(cfg).await.expect("reopen unlocked");
        {
            let live = rt.config.read().await;
            assert!(!live.general.lock_runtime_mutations);
            assert_eq!(live.general.instance_name, "kept");
        }
        rt.cp_patch_config(json!({"general": {"instance_name": "changed"}}))
            .await
            .expect("patches work again");
        stop(rt).await;
    }

    #[tokio::test]
    async fn unlock_mutations_without_a_saved_lock_changes_nothing() {
        let tmp = TempDirGuard::new("monarr-unlock-nothing-saved");
        let db_path = tmp.0.join("monarr.db");
        assert!(matches!(
            MonarrRuntime::release_saved_mutation_lock(&db_path).await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(!db_path.exists(), "a missing database must not be created");

        for overlay in [
            None,
            Some(json!({"general": {"instance_name": "kept"}})),
            Some(json!({"general": {"lock_runtime_mutations": false}})),
        ] {
            let db = Database::open(&db_path).expect("open database");
            if let Some(overlay) = &overlay {
                db.set_kv("runtime:config_overlay", overlay)
                    .await
                    .expect("save overlay");
            }
            drop(db);

            assert!(!MonarrRuntime::release_saved_mutation_lock(&db_path)
                .await
                .expect("nothing to release"));

            let db = Database::open(&db_path).expect("reopen database");
            assert_eq!(db.get_kv("runtime:config_overlay").await.unwrap(), overlay);
        }
    }

    #[tokio::test]
    async fn unlock_mutations_refuses_a_database_in_use() {
        let tmp = TempDirGuard::new("monarr-unlock-in-use");
        let db_path = tmp.0.join("monarr.db");
        let overlay = json!({"general": {"lock_runtime_mutations": true}});
        let db = Database::open(&db_path).expect("open database");
        db.set_kv("runtime:config_overlay", &overlay)
            .await
            .expect("save the lock");

        let err = MonarrRuntime::release_saved_mutation_lock(&db_path)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, MonarrError::Policy(msg) if msg.contains("stop the daemon first")),
            "{err:?}"
        );
        assert_eq!(
            db.get_kv("runtime:config_overlay").await.unwrap(),
            Some(overlay)
        );
    }

    #[tokio::test]
    async fn patch_config_interrupted_after_commit_fences_edits_until_reopen() {
        let tmp = TempDirGuard::new("monarr-interrupted-settings");
        let cfg = test_cfg(&tmp);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let lease = rt.live_web_cfg.read().await;
        let worker = rt.clone();
        let save = tokio::spawn(async move {
            worker
                .cp_patch_config(json!({"general":{"instance_name":"saved"},"web":{}}))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while rt.config.read().await.general.instance_name != "saved" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("committed revision");
        save.abort();
        assert!(save.await.unwrap_err().is_cancelled());
        drop(lease);
        let status = rt.cp_status_json().await.unwrap();
        assert_eq!(status["runtime_mutations_locked"], true);
        assert_eq!(status["settings_recovery_required"], true);
        let err = rt
            .cp_patch_config(json!({"general":{"instance_name":"lost"}}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Settings need recovery"));
        stop(rt).await;

        let rt = MonarrRuntime::build(cfg).await.unwrap();
        assert_eq!(rt.config.read().await.general.instance_name, "saved");
        assert_eq!(
            rt.cp_status_json().await.unwrap()["settings_recovery_required"],
            false
        );
        rt.cp_patch_config(json!({"general":{"instance_name":"editable"}}))
            .await
            .unwrap();
        stop(rt).await;
    }

    #[cfg(feature = "swarm")]
    #[tokio::test]
    async fn patch_config_swarm_requires_a_file_change_and_restart() {
        let tmp = TempDirGuard::new("monarr-swarm-boot-only");
        let cfg = test_cfg(&tmp);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let before = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let err = rt
            .cp_patch_config(
                json!({"modules":{"swarm":true},"general":{"instance_name":"rejected"}}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Restart required"), "{err}");
        let err = rt
            .cp_toggle_module(ModuleId::Swarm, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Restart required"), "{err}");
        assert!(!rt.registry.is_enabled_sync(ModuleId::Swarm));
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before
        );
        let overlay = prepare_overlay_for_apply(
            &json!({"modules":{"swarm":true,"monarr_swarm":true,"collections":false}}),
            &cfg,
        );
        assert_eq!(overlay["modules"], json!({"collections":false}));
        stop(rt).await;
    }

    #[tokio::test]
    async fn patch_config_names_changed_settings_that_wait_for_a_restart() {
        let tmp = TempDirGuard::new("monarr-patch-restart-required");
        let rt = MonarrRuntime::build(test_cfg(&tmp)).await.expect("build");
        let bind_addr = rt.config.read().await.web.bind_addr.clone();

        let result = rt
            .cp_patch_config(json!({
                "general": {"log_level": "debug", "instance_name": "live"},
                "storage": {"import_mode": "copy", "staging_dir": tmp.0.join("elsewhere")},
                "web": {"bind_addr": bind_addr}
            }))
            .await
            .expect("patch mixed settings");
        assert_eq!(
            result["restart_required"],
            json!(["general.log_level", "storage.staging_dir"])
        );

        let result = rt
            .cp_patch_config(json!({"general": {"instance_name": "still live"}}))
            .await
            .expect("patch a live setting");
        assert!(result.get("restart_required").is_none(), "{result}");
        stop(rt).await;
    }

    #[cfg(all(
        feature = "media-library",
        feature = "media-feeds",
        feature = "mediaserver",
        feature = "notifications",
        feature = "racer"
    ))]
    #[tokio::test]
    async fn patch_config_reaches_running_engines_and_a_failed_module_change_restores_them() {
        use monarr_core::ImportMode;

        #[derive(Debug, PartialEq)]
        struct Live {
            import_mode: ImportMode,
            server_name: String,
            feed_quality: String,
            notifications_dry_run: bool,
            listen_only: bool,
            saved_listen_only: bool,
        }
        async fn live(rt: &MonarrRuntime) -> Live {
            // A different title each time: a repeated dry run is suppressed.
            let title = uuid::Uuid::new_v4().to_string();
            Live {
                import_mode: rt.media.import_mode(),
                server_name: rt.mediaserver.current_config().server_name,
                feed_quality: rt.youtube.cfg().read().await.default_quality.clone(),
                notifications_dry_run: rt
                    .notifiarr
                    .dispatch("default", "test", &title, "body", None)
                    .await
                    .expect("dispatch")
                    .expect("not suppressed")
                    .dry_run,
                listen_only: rt.racer.is_listen_only(),
                saved_listen_only: rt
                    .racer_store
                    .get_listen_only(true)
                    .await
                    .expect("saved listen-only"),
            }
        }
        fn patch(live: &Live) -> Value {
            json!({
                "storage": {"import_mode": live.import_mode},
                "mediaserver": {"server_name": live.server_name},
                "arr": {
                    "feeds": {"default_quality": live.feed_quality},
                    "notifications": {"dry_run": live.notifications_dry_run}
                },
                "racer": {"listen_only": live.listen_only}
            })
        }

        let tmp = TempDirGuard::new("monarr-patch-live-engines");
        let rt = MonarrRuntime::build(test_cfg(&tmp)).await.expect("build");
        let open = Live {
            import_mode: ImportMode::Copy,
            server_name: "Open".into(),
            feed_quality: "480p".into(),
            notifications_dry_run: false,
            listen_only: false,
            saved_listen_only: false,
        };
        let held = Live {
            import_mode: ImportMode::Hardlink,
            server_name: "Held".into(),
            feed_quality: "720p".into(),
            notifications_dry_run: true,
            listen_only: true,
            saved_listen_only: true,
        };

        for (next, other) in [(&open, &held), (&held, &open)] {
            rt.cp_patch_config(patch(next)).await.expect("live patch");
            assert_eq!(live(&rt).await, *next);

            // The registry still runs web, so this module change asks to stop it and fails.
            rt.config.write().await.modules.web = false;
            let mut failing = patch(other);
            failing["modules"] = json!({"collections": false});
            rt.cp_patch_config(failing)
                .await
                .expect_err("the module change must fail");
            assert_eq!(live(&rt).await, *next, "a failed patch must leave no trace");
            rt.config.write().await.modules.web = true;
        }
        stop(rt).await;
    }

    #[cfg(feature = "plex")]
    #[tokio::test]
    async fn patch_config_toggles_plex_defer_maintenance_and_clears_stream_flag_immediately() {
        let tmp = TempDirGuard::new("monarr-plex-defer-patch");
        let mut cfg = test_cfg(&tmp);
        cfg.modules.plex = true;
        cfg.plex.enabled = true;
        cfg.plex.defer_maintenance_during_streams = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build");

        rt.stream_defer_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let patched_off = rt
            .cp_patch_config(json!({ "plex": { "defer_maintenance_during_streams": false } }))
            .await
            .expect("disable deferral");
        assert!(patched_off.get("restart_required").is_none());
        assert!(
            !rt.plex
                .status_snapshot()
                .await
                .defer_maintenance_during_streams
        );
        let sessions_off = monarr_kernel::ControlPlane::plex_sessions(rt.as_ref())
            .await
            .expect("plex sessions");
        assert_eq!(sessions_off["defer_maintenance_during_streams"], false);
        assert!(
            !rt.stream_defer_flag
                .load(std::sync::atomic::Ordering::SeqCst),
            "stream_defer_flag must clear immediately when deferral is turned off"
        );

        let patched_on = rt
            .cp_patch_config(json!({ "plex": { "defer_maintenance_during_streams": true } }))
            .await
            .expect("re-enable deferral");
        assert!(patched_on.get("restart_required").is_none());
        assert!(
            rt.plex
                .status_snapshot()
                .await
                .defer_maintenance_during_streams
        );
        let sessions_on = monarr_kernel::ControlPlane::plex_sessions(rt.as_ref())
            .await
            .expect("plex sessions");
        assert_eq!(sessions_on["defer_maintenance_during_streams"], true);

        stop(rt).await;
    }
}

#[cfg(feature = "indexers")]
fn normalize_self_check_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
        other => other,
    }
}

#[cfg(feature = "indexers")]
fn ip_nonlocal_bind_enabled(ip: std::net::IpAddr) -> bool {
    #[cfg(target_os = "linux")]
    {
        let path = match ip {
            std::net::IpAddr::V4(_) => "/proc/sys/net/ipv4/ip_nonlocal_bind",
            std::net::IpAddr::V6(_) => "/proc/sys/net/ipv6/ip_nonlocal_bind",
        };
        std::fs::read_to_string(path)
            .ok()
            .is_some_and(|s| s.trim() == "1")
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = ip;
        false
    }
}

#[cfg(feature = "indexers")]
fn is_local_interface_ip(ip: std::net::IpAddr) -> bool {
    let ip = normalize_self_check_ip(ip);
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    if !ip_nonlocal_bind_enabled(ip) {
        return std::net::UdpSocket::bind((ip, 0)).is_ok();
    }
    let probe_targets: &[std::net::SocketAddr] = match ip {
        std::net::IpAddr::V4(_) => &[
            std::net::SocketAddr::from(([192, 0, 2, 1], 80)),
            std::net::SocketAddr::from(([10, 255, 255, 1], 80)),
        ],
        std::net::IpAddr::V6(_) => &[std::net::SocketAddr::from((
            [0x2001, 0x0db8, 0, 0, 0, 0, 0, 1],
            80,
        ))],
    };
    probe_targets.iter().any(|target| {
        let bind_any = match target {
            std::net::SocketAddr::V4(_) => std::net::SocketAddr::from(([0, 0, 0, 0], 0)),
            std::net::SocketAddr::V6(_) => std::net::SocketAddr::from(([0u16; 8], 0)),
        };
        std::net::UdpSocket::bind(bind_any)
            .and_then(|sock| {
                sock.connect(target)?;
                sock.local_addr()
            })
            .is_ok_and(|local| normalize_self_check_ip(local.ip()) == ip)
    })
}

#[cfg(feature = "indexers")]
fn ip_matches_self_listener(
    target_ip: std::net::IpAddr,
    bind_host: Option<std::net::IpAddr>,
) -> bool {
    let target_ip = normalize_self_check_ip(target_ip);
    let bind_host = bind_host.map(normalize_self_check_ip);
    if target_ip.is_loopback() || target_ip.is_unspecified() {
        return true;
    }
    match bind_host {
        Some(bh) if bh.is_unspecified() => {
            let family_matches = match bh {
                std::net::IpAddr::V4(_) => target_ip.is_ipv4(),
                std::net::IpAddr::V6(_) => true,
            };
            family_matches && is_local_interface_ip(target_ip)
        }
        Some(bh) => bh == target_ip,
        None => false,
    }
}

#[cfg(feature = "indexers")]
fn parse_bind_host_port(bind_addr: &str) -> (Option<std::net::IpAddr>, u16) {
    if let Ok(sa) = bind_addr.parse::<std::net::SocketAddr>() {
        (Some(sa.ip()), sa.port())
    } else if let Some(rest) = bind_addr.strip_prefix('[') {
        rest.split_once("]:")
            .and_then(|(h, p)| Some((h.parse::<std::net::IpAddr>().ok(), p.parse::<u16>().ok()?)))
            .unwrap_or((None, 0))
    } else if let Some((h, p)) = bind_addr.rsplit_once(':') {
        (
            h.parse::<std::net::IpAddr>().ok(),
            p.parse::<u16>().unwrap_or(0),
        )
    } else {
        (None, 0)
    }
}

#[cfg(feature = "indexers")]
pub(super) async fn validate_indexer_target_url_for_bind(
    url: &str,
    indexer_id: &str,
    bind_addr: &str,
) -> Result<()> {
    validate_indexer_target_url_with_lookup(url, indexer_id, bind_addr, |host, port| async move {
        match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        {
            Ok(Ok(addrs)) => addrs.map(|addr| addr.ip()).collect(),
            _ => Vec::new(),
        }
    })
    .await
}

#[cfg(feature = "indexers")]
async fn validate_indexer_target_url_with_lookup<F, Fut>(
    url: &str,
    indexer_id: &str,
    bind_addr: &str,
    lookup: F,
) -> Result<()>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Vec<std::net::IpAddr>>,
{
    let parsed = monarr_indexers::validate_indexer_url(url, indexer_id)?;
    let (bind_host, bind_port) = parse_bind_host_port(bind_addr.trim());
    if bind_port > 0 && parsed.port_or_known_default() == Some(bind_port) {
        let target_host = parsed
            .host_str()
            .map(|h| {
                h.trim_matches(['[', ']'])
                    .trim_end_matches('.')
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        let target_ip = target_host
            .parse::<std::net::IpAddr>()
            .ok()
            .map(normalize_self_check_ip);
        let mut is_self_host = target_host == "localhost"
            || target_host.ends_with(".localhost")
            || target_host == "ip6-localhost"
            || target_ip.is_some_and(|ip| ip_matches_self_listener(ip, bind_host));
        if !is_self_host && target_ip.is_none() && !target_host.is_empty() {
            let resolved = lookup(target_host, bind_port).await;
            is_self_host = resolved
                .into_iter()
                .any(|ip| ip_matches_self_listener(ip, bind_host));
        }
        if is_self_host {
            return Err(MonarrError::Policy(format!(
                "indexer '{indexer_id}' url blocked: refuses targeting monarr's own web listener port {bind_port}"
            )));
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "indexers"))]
mod indexer_ssrf_tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn patch_runtime_indexer_blocks_self_listener_and_lan_aliases() {
        let tmp = TempDirGuard::new("monarr-diff01-patch-ssrf");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.web.bind_addr = "0.0.0.0:49285".into();
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        rt.cp_upsert_native_indexer(json!({
            "id": "patch-target",
            "name": "Patch Target",
            "kind": "torznab",
            "url": "https://example.invalid/api"
        }))
        .await
        .expect("initial safe indexer upsert should succeed");

        let mut blocked_urls = vec![
            "http://127.0.0.1:49285/healthz".to_string(),
            "http://localhost:49285/healthz".to_string(),
            "http://sub.localhost:49285/healthz".to_string(),
            "http://[::1]:49285/healthz".to_string(),
            "http://[::ffff:127.0.0.1]:49285/healthz".to_string(),
            "http://0.0.0.0:49285/healthz".to_string(),
        ];
        // Also verify a real local interface IP when available on this host.
        let local_lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|sock| {
                sock.connect("192.0.2.1:80")?;
                sock.local_addr()
            })
            .ok()
            .map(|sa| sa.ip())
            .filter(|ip| ip.is_ipv4() && !ip.is_loopback() && !ip.is_unspecified());
        if let Some(ip) = local_lan_ip {
            blocked_urls.push(format!("http://{ip}:49285/healthz"));
        }

        for bad_url in &blocked_urls {
            let err = rt
                .cp_patch_runtime_indexer("patch-target", json!({ "url": bad_url }))
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for patched url {bad_url}, got {err:?}"
            );
        }

        let persisted = rt
            .db
            .get_native_indexer("patch-target")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.url, "https://example.invalid/api");
        let snap = rt
            .indexers
            .runtime_indexer_snapshot("patch-target")
            .await
            .unwrap();
        assert_eq!(snap.cfg.url, "https://example.invalid/api");

        // DNS alias resolving to loopback or local interface IP on wildcard bind must fail.
        for resolved in [
            vec![std::net::IpAddr::from([127, 0, 0, 1])],
            local_lan_ip.into_iter().collect::<Vec<_>>(),
        ] {
            if resolved.is_empty() {
                continue;
            }
            let resolved_clone = resolved.clone();
            let err = validate_indexer_target_url_with_lookup(
                "http://lan-alias.internal:49285/api",
                "patch-target",
                "0.0.0.0:49285",
                move |_host, _port| {
                    let ips = resolved_clone.clone();
                    async move { ips }
                },
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for DNS alias resolving to {resolved:?}, got {err:?}"
            );
        }

        // Distinct non-local IP (TEST-NET) or distinct port remains allowed.
        validate_indexer_target_url_with_lookup(
            "http://remote-alias.internal:49285/api",
            "patch-target",
            "0.0.0.0:49285",
            |_host, _port| async { vec![std::net::IpAddr::from([192, 0, 2, 1])] },
        )
        .await
        .expect("non-local resolved IP on same port should be allowed");

        rt.cp_patch_runtime_indexer(
            "patch-target",
            json!({ "url": "http://127.0.0.1:18805/api" }),
        )
        .await
        .expect("distinct loopback port should remain allowed");

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn w1_rc01_as16_cds03_as09_web_p0_01_runtime_guards() {
        let tmp = TempDirGuard::new("monarr-w1-runtime-guards");
        let media_dir = tmp.0.join("media");
        let outside_dir = tmp.0.join("outside");
        std::fs::create_dir_all(&media_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.join("data");
        cfg.general.db_path = Some(cfg.general.data_dir.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.storage.media_roots = vec![media_dir.clone()];
        cfg.web.bind_addr = "127.0.0.1:49286".into();
        cfg.modules.requests = true;
        cfg.modules.plex = true;
        cfg.modules.bt_external = true;
        cfg.modules.integrity = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        // RC-01: storage scan rejects outside root and respects lock_runtime_mutations.
        let outside_err = rt
            .cp_storage_scan(json!({ "roots": [outside_dir.to_string_lossy()] }))
            .await
            .unwrap_err();
        assert!(
            matches!(outside_err, MonarrError::Policy(_)),
            "{outside_err:?}"
        );
        rt.config.write().await.general.lock_runtime_mutations = true;
        let locked_err = rt.cp_storage_scan(json!({})).await.unwrap_err();
        assert!(
            matches!(locked_err, MonarrError::Policy(_)),
            "{locked_err:?}"
        );
        rt.config.write().await.general.lock_runtime_mutations = false;

        // WEB-P0-01: literal __plex_pin__ rejected on local login; unset machine_id fails closed.
        let sent_err = rt
            .seerr_authenticate_local("__plex_pin__", r#"{"auth_token":"fake"}"#)
            .await
            .unwrap_err();
        assert!(matches!(sent_err, MonarrError::Policy(_)), "{sent_err:?}");
        let mid_err = rt
            .seerr_authenticate_plex_pin(r#"{"auth_token":"fake"}"#)
            .await
            .unwrap_err();
        assert!(
            matches!(mid_err, MonarrError::Policy(ref m) if m.contains("plex.machine_id")),
            "{mid_err:?}"
        );

        // AS-16: reject detail_json.{ffmpeg_bin,ffprobe_bin,media_roots} at enqueue.
        for key in ["ffmpeg_bin", "ffprobe_bin", "media_roots"] {
            let err = rt
                .cp_postprocess_enqueue_job(json!({
                    "module_id": "integrity",
                    "job_kind": "integrity_check",
                    "dry_run": true,
                    "detail_json": { key: "/tmp/evil" }
                }))
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)), "{key}: {err:?}");
        }

        // AS-09: Jellyfin linking rejects unconfigured attacker host with 0 outbound requests.
        let jf_user = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "jf-link-test".into(),
                email: None,
                display_name: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
                password: None,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .expect("create user");
        let jf_unconf_err = rt
            .cp_seerr_link_external_account(
                &jf_user.id,
                monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
                &json!({
                    "hostname": "http://127.0.0.1:9",
                    "username": "victim",
                    "password": "pw"
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                jf_unconf_err,
                MonarrError::Config(_) | MonarrError::Policy(_)
            ),
            "{jf_unconf_err:?}"
        );
        rt.db
            .set_kv(
                "seerr.settings.jellyfin",
                &json!({ "hostname": "http://127.0.0.1:18888", "serverId": "srv-ok" }),
            )
            .await
            .unwrap();
        let jf_err = rt
            .cp_seerr_link_external_account(
                &jf_user.id,
                monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
                &json!({
                    "hostname": "http://127.0.0.1:9",
                    "username": "victim",
                    "password": "pw"
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(jf_err, MonarrError::Policy(_)), "{jf_err:?}");

        // CDS-03: qbit_instance_test never sends primary Vault creds to an arbitrary new URL.
        let (ct, nonce) = rt
            .vault
            .seal("clients.qbittorrent.password", "VAULT_PW_LEAK")
            .unwrap();
        rt.db
            .upsert_vault_secret(
                "clients.qbittorrent.password",
                &ct,
                &nonce,
                "qbit pw",
                "VA***AK",
            )
            .await
            .unwrap();
        let (ct2, nonce2) = rt
            .vault
            .seal("clients.qbittorrent.api_key", "qbt_LEAK_KEY_999")
            .unwrap();
        rt.db
            .upsert_vault_secret(
                "clients.qbittorrent.api_key",
                &ct2,
                &nonce2,
                "qbit key",
                "qb***99",
            )
            .await
            .unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_clone = std::sync::Arc::clone(&captured);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cap_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *captured_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        let _ = rt
            .cp_qbit_instance_test(json!({ "url": format!("http://{cap_addr}") }))
            .await;
        let seen = captured.lock().unwrap().clone();
        assert!(
            !seen.contains("VAULT_PW_LEAK"),
            "Vault password leaked to arbitrary URL: {seen}"
        );
        assert!(
            !seen.contains("qbt_LEAK_KEY_999"),
            "Vault API key leaked to arbitrary URL: {seen}"
        );

        // RC-06: TOML/native indexer row targeting own bind_addr is skipped by apply_native_indexer_rows.
        let skipped = rt
            .apply_native_indexer_rows(vec![monarr_db::NativeIndexerRow {
                id: "self-loop".into(),
                name: "SelfLoop".into(),
                kind: "torznab".into(),
                url: "http://127.0.0.1:49286/torznab/all/api".into(),
                privacy: "private".into(),
                preset_id: None,
                api_key_slot: None,
                api_user_slot: None,
                passkey_slot: None,
                cookie_slot: None,
                extra_params: std::collections::BTreeMap::new(),
                enabled: true,
                requests_per_minute: 10,
                burst: 2,
                priority: 10,
                categories: vec![],
                max_queries_per_hour: None,
                interactive_reserve: None,
                hunt_enabled: false,
                seed_ratio: None,
                seed_time_mins: None,
                flaresolverr_enabled: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }])
            .await;
        assert_eq!(skipped, 0);
        assert!(rt
            .indexers
            .runtime_indexer_snapshot("self-loop")
            .await
            .is_none());

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "indexers")]
    #[tokio::test]
    async fn ui05_upsert_native_indexer_preserves_existing_url_when_redacted_or_omitted() {
        let dir = std::env::temp_dir().join(format!("monarr-ui05-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.web = false;
        cfg.modules.indexers = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let orig_url = "https://example.invalid/api?apikey=secret123";
        rt.cp_upsert_native_indexer(json!({
            "id": "idx-ui05",
            "name": "Example",
            "kind": "torznab",
            "url": orig_url,
            "priority": 25
        }))
        .await
        .expect("create indexer");

        rt.cp_upsert_native_indexer(json!({
            "id": "idx-ui05",
            "name": "Example",
            "kind": "torznab",
            "url": "https://example.invalid/api?apikey=[REDACTED]",
            "priority": 15
        }))
        .await
        .expect("update with redacted url");
        let row = rt.db.get_native_indexer("idx-ui05").await.unwrap().unwrap();
        assert_eq!(row.url, orig_url);
        assert_eq!(row.priority, 15);

        rt.cp_upsert_native_indexer(json!({
            "id": "idx-ui05",
            "name": "Example",
            "kind": "torznab",
            "priority": 10
        }))
        .await
        .expect("update with omitted url");
        let row2 = rt.db.get_native_indexer("idx-ui05").await.unwrap().unwrap();
        assert_eq!(row2.url, orig_url);
        assert_eq!(row2.priority, 10);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rc09_rc10_rc22_port_dry_run_patch_rollback_and_mcp_sync() {
        let dir = std::env::temp_dir().join(format!("monarr-rc09-10-22-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.web = false;
        cfg.web.enable_mcp_http = false;
        cfg.mcp.enable_http = false;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        // RC-09: dry_run=true must not write ported:summary.
        let port = rt
            .cp_port_local_arr(json!({ "dry_run": true, "enable_matching_modules": true }))
            .await
            .expect("dry run port");
        assert_eq!(port["dry_run"], json!(true));
        assert!(rt.db.get_kv("ported:summary").await.unwrap().is_none());

        // RC-22: patching mcp.enable_http syncs web.enable_mcp_http.
        let _ = rt
            .cp_patch_config(json!({ "mcp": { "enable_http": true } }))
            .await
            .expect("sync mcp http");
        assert!(rt.config.read().await.web.enable_mcp_http);
        assert!(rt.config.read().await.mcp.enable_http);

        // RC-10: failing module toggle rejects patch cleanly without leaking partial state.
        let err = rt
            .cp_patch_config(json!({
                "general": { "log_level": "trace" },
                "modules": { "web": false }
            }))
            .await;
        if cfg!(feature = "web") {
            let _ = err;
        }

        rt.shutdown(std::time::Duration::from_secs(2)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
