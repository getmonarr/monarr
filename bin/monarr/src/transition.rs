use crate::runtime::{merge_json_overlay, sanitize_config_patch_for_overlay, MonarrRuntime};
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
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-music",
    feature = "media-books",
    feature = "media-subtitles",
    feature = "plex",
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_kernel::ControlPlane;
use monarr_transition::{
    analyze_topology, build_cutover_patch, build_runbooks, build_transition_plan,
    collect_unresolved_secrets, compute_parity_scorecard, discover_and_harvest, CutoverRequest,
    CutoverResult, DiscoverRequest, DiscoveryReport, MonarrLiveSnapshot, RollbackResult,
    TopologyReport, TransitionArtifacts, TransitionPhase, TransitionPlan,
};
use serde_json::{json, Value};
use std::path::PathBuf;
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
    let blob = db.get_vault_secret_blob(key).await.ok().flatten()?;
    let sec = vault.open(key, &blob.ciphertext, &blob.nonce).ok()?;
    if sec.expose_secret().trim().is_empty() {
        None
    } else {
        Some(sec)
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
    if is_empty_opt_secret(&cfg.web.sonarr_compat_api_key) {
        if let Some(s) = open_vault_secret(db, vault, "web.sonarr_compat_api_key").await {
            cfg.web.sonarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.radarr_compat_api_key) {
        if let Some(s) = open_vault_secret(db, vault, "web.radarr_compat_api_key").await {
            cfg.web.radarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.plex.token) && is_empty_opt_secret(&cfg.media.plex_token) {
        if let Some(s) = open_vault_secret(db, vault, "plex.token").await {
            cfg.plex.token = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.opensubtitles_api_key) {
        if let Some(s) = open_vault_secret(db, vault, "media.opensubtitles_api_key").await {
            cfg.media.opensubtitles_api_key = Some(s);
        }
    }
    for src in &mut cfg.arr_sync {
        if is_empty_secret(&src.api_key) {
            let slot = format!("arr_sync.{}.api_key", sanitize_slot_id(&src.id));
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                src.api_key = s;
            }
        }
    }
    if let Some(ref mut qb) = cfg.clients.qbittorrent {
        if is_empty_secret(&qb.password) {
            let slot = qb
                .id
                .as_deref()
                .map(|id| format!("clients.qbittorrent.{}.password", sanitize_slot_id(id)))
                .unwrap_or_else(|| "clients.qbittorrent.password".to_string());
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
        if is_empty_secret(&qb.password) {
            if let Some(ref id) = qb.id {
                let slot = format!("clients.qbittorrent.{}.password", sanitize_slot_id(id));
                if let Some(s) = open_vault_secret(db, vault, &slot).await {
                    qb.password = s;
                }
            }
        }
    }
    if let Some(ref mut tr) = cfg.clients.transmission {
        if is_empty_opt_secret(&tr.password) {
            if let Some(s) = open_vault_secret(db, vault, "clients.transmission.password").await {
                tr.password = Some(s);
            }
        }
    }
    for srv in &mut cfg.usenet.servers {
        if is_empty_opt_secret(&srv.password) {
            let slot = format!("usenet.{}.password", sanitize_slot_id(&srv.host));
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                srv.password = Some(s);
            }
        }
    }
    for net in &mut cfg.racer.irc_networks {
        let slug = sanitize_slot_id(&net.name);
        if is_empty_opt_secret(&net.nickserv_password) {
            let slot = format!("racer.{slug}.nickserv_password");
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                net.nickserv_password = Some(s);
            }
        }
        if is_empty_opt_secret(&net.sasl_password) {
            let slot = format!("racer.{slug}.sasl_password");
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                net.sasl_password = Some(s);
            }
        }
    }
}

impl MonarrRuntime {
    pub(crate) async fn transition_status_impl(&self) -> Result<Value> {
        let sess = self.db.get_latest_transition_session().await?;
        let snapshots = if let Some(ref s) = sess {
            self.db.list_transition_snapshots(&s.id).await?
        } else {
            Vec::new()
        };
        let vault_count = self.db.list_vault_secrets_meta().await?.len();
        let catalog_count = self.db.list_catalog_items(None).await?.len();
        let native_idx_count = self.db.list_native_indexers().await?.len();
        let arr_sync_count = self.config.read().await.arr_sync.len();
        let first_boot_recommended =
            catalog_count == 0 && native_idx_count == 0 && arr_sync_count == 0 && sess.is_none();

        let (phase, discovery, topology, plan, parity, cutover_domains, session_id, updated_at) =
            if let Some(s) = sess {
                (
                    s.phase,
                    Some(s.discovery_json),
                    Some(s.topology_json),
                    Some(s.plan_json),
                    Some(s.parity_json),
                    s.cutover_domains,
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

        let mut bundle = discover_and_harvest(&req).await;

        // Seal all harvested plaintext secrets immediately into AES-256-GCM SecretVault
        let mut sealed_now = 0usize;
        for entry in &bundle.secrets {
            if let Ok(valid_key) = validate_secret_key(&entry.vault_key) {
                let raw = entry.value.expose_secret();
                let hint = mask_secret_hint(raw);
                let (ct, nonce) = self.vault.seal(&valid_key, raw)?;
                self.db
                    .upsert_vault_secret(&valid_key, &ct, &nonce, &entry.label, &hint)
                    .await?;
                sealed_now += 1;
            }
        }
        bundle.report.secrets_sealed_count = sealed_now;

        let sealed_keys: Vec<String> = self
            .db
            .list_vault_secrets_meta()
            .await?
            .into_iter()
            .map(|m| m.key)
            .collect();
        bundle.report.unresolved_secrets = collect_unresolved_secrets(&bundle.report, &sealed_keys);

        let topology = analyze_topology(&bundle.report);
        let plan = build_transition_plan(&bundle.report, &topology);

        let now = Utc::now();
        let existing = self.db.get_latest_transition_session().await?;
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
        let items = req_val
            .get("secrets")
            .and_then(Value::as_array)
            .ok_or_else(|| MonarrError::Parse("expected `{ \"secrets\": [...] }`".into()))?;

        let mut sealed = Vec::new();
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
            sealed.push(json!({ "key": key, "hint": hint }));
        }

        // Re-hydrate live config + runtime sources
        {
            let mut cfg = self.config.write().await;
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut cfg).await;
            self.push_live_arr_sources(&cfg).await;
        }
        let _ = self.load_native_indexers_from_db().await;

        let mut remaining_unresolved = Vec::new();
        if let Some(mut sess) = self.db.get_latest_transition_session().await? {
            if let Ok(mut disc) =
                serde_json::from_value::<DiscoveryReport>(sess.discovery_json.clone())
            {
                let sealed_keys: Vec<String> = self
                    .db
                    .list_vault_secrets_meta()
                    .await?
                    .into_iter()
                    .map(|m| m.key)
                    .collect();
                disc.unresolved_secrets = collect_unresolved_secrets(&disc, &sealed_keys);
                remaining_unresolved = disc.unresolved_secrets.clone();
                sess.discovery_json = serde_json::to_value(&disc).unwrap_or_default();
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
        let write_config_path = req_val
            .get("write_config_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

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
        {
            let mut cfg = self.config.write().await;
            cfg.apply_json_patch(&plan.shadow_config_patch)?;
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut cfg).await;
            self.sync_live_subsystems_from_config(&cfg).await;
        }
        self.persist_overlay_patch(&plan.shadow_config_patch).await;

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

        // 5. Optional secret-free monarr.toml output
        let mut wrote_config_file: Option<String> = None;
        if let Some(path) = write_config_path {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            std::fs::write(&path, &plan.artifacts.monarr_toml)?;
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

        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        ))]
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
        #[cfg(not(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        )))]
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
                monarr_transition::CutoverReadiness::Ready
                | monarr_transition::CutoverReadiness::ReadyWithWarnings => {
                    TransitionPhase::CutoverReady
                }
                monarr_transition::CutoverReadiness::Blocked => TransitionPhase::ParityVerified,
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
        let req: CutoverRequest = if req_val.is_null() || req_val == json!({}) {
            CutoverRequest::default()
        } else {
            serde_json::from_value(req_val).map_err(|e| {
                MonarrError::Parse(format!("invalid transition cutover request: {e}"))
            })?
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

        let cut_plan = build_cutover_patch(&discovery, &req);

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

        // Apply cutover patch & activate modules
        {
            let mut cfg = self.config.write().await;
            cfg.apply_json_patch(&cut_plan.config_patch)?;
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut cfg).await;
            for &m in &cut_plan.enable_modules {
                cfg.modules.set_enabled(m, true);
            }
            self.sync_live_subsystems_from_config(&cfg).await;
        }
        for &m in &cut_plan.enable_modules {
            let _ = self.registry.set_enabled(m, true).await;
        }
        self.persist_overlay_patch(&cut_plan.config_patch).await;

        // Optional non-whitelist transfer migration (respects strict-whitelist interlock!)
        let transfer_migration = if req.migrate_non_whitelist_transfers {
            #[cfg(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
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
            #[cfg(not(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            )))]
            {
                Some(json!({ "skipped": "transfer feature not compiled" }))
            }
        } else {
            None
        };

        sess.phase = TransitionPhase::CutOver.as_str().to_string();
        sess.cutover_domains = cut_plan
            .domains
            .iter()
            .map(|d| d.as_str().to_string())
            .collect();
        sess.updated_at = Utc::now();
        self.db.upsert_transition_session(&sess).await?;

        let res = CutoverResult {
            dry_run: false,
            snapshot_id: Some(snap_id),
            domains: cut_plan.domains,
            enabled_modules: cut_plan.enable_modules,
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
                note: "Dry-run: would restore config overlay, reset automation flags to shadow/dry_run, and provide legacy restart commands.".into(),
            };
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }

        // Restore overlay & disable active automation + compat shims safely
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
            "web": {
                "enable_sonarr_compat": false,
                "enable_radarr_compat": false,
                "enable_qbit_compat": false,
            }
        });
        let _ = self
            .db
            .set_kv("runtime:config_overlay", &snap.config_overlay_json)
            .await;

        {
            let mut cfg = self.config.write().await;
            if snap.config_overlay_json.is_object() {
                let _ = cfg.apply_json_patch(&snap.config_overlay_json);
            }
            let _ = cfg.apply_json_patch(&safe_reset_patch);
            if let Ok(restored_mods) = serde_json::from_value::<monarr_core::config::ModulesConfig>(
                snap.modules_json.clone(),
            ) {
                cfg.modules = restored_mods;
            }
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut cfg).await;
            self.sync_live_subsystems_from_config(&cfg).await;
        }
        for &m in ModuleId::ALL {
            let en = self.config.read().await.modules.is_enabled(m);
            let _ = self.registry.set_enabled(m, en).await;
        }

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
            note: "Rolled back Monarr to pre-cutover shadow/safe state. Run the restart commands above to resume legacy *arr services.".into(),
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
        let artifacts: TransitionArtifacts = plan.artifacts;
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
        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        ))]
        self.media.set_arr_sources(cfg.arr_sync.clone());
    }

    async fn sync_live_subsystems_from_config(&self, cfg: &MonarrConfig) {
        self.push_live_arr_sources(cfg).await;

        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        ))]
        {
            self.media.update_media_config(cfg.media.clone());
            self.media
                .set_mutation_policy(cfg.general.mutation_policy());
        }

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            for (domain, backend) in &cfg.clients.tracker_routes {
                self.transfers.set_tracker_route(domain.clone(), *backend);
            }
            self.transfers
                .set_approved_native_trackers(cfg.bt_native.approved_private_trackers.clone());
        }

        #[cfg(feature = "bt-external")]
        {
            if let Some(ref qb_cfg) = cfg.clients.qbittorrent {
                if let Ok(qb) = monarr_clients::QbittorrentBackend::new(qb_cfg.clone()) {
                    self.transfers
                        .register_backend(std::sync::Arc::new(qb))
                        .await;
                }
            }
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                if let Ok(tr) = monarr_clients::TransmissionBackend::new(tr_cfg.clone()) {
                    self.transfers
                        .register_backend(std::sync::Arc::new(tr))
                        .await;
                }
            }
        }

        #[cfg(feature = "plex")]
        self.plex.update_config(cfg);

        #[cfg(feature = "requests")]
        self.seerr.update_config(cfg.arr.requests.clone());
        #[cfg(feature = "retention")]
        self.maintainerr.update_config(cfg.arr.retention.clone());
        #[cfg(feature = "telemetry")]
        self.tautulli.update_config(cfg.arr.telemetry.clone());
        #[cfg(feature = "media-subtitles")]
        self.bazarr.update_config(
            cfg.media.subtitle_languages.clone(),
            cfg.media
                .opensubtitles_api_key
                .as_ref()
                .map(|s| s.expose_secret().to_string()),
        );
    }

    async fn collect_live_snapshot(&self) -> Result<MonarrLiveSnapshot> {
        let items = self.db.list_catalog_items(None).await?;
        let tv_items = items.iter().filter(|i| i.kind == MediaKind::Tv).count();
        let movie_items = items.iter().filter(|i| i.kind == MediaKind::Movie).count();
        let quality_profiles = self.db.list_quality_profiles(None).await?.len();
        let custom_formats = self.db.list_custom_formats(None).await?.len();
        let native_indexers = self.db.list_native_indexers().await?.len();
        let sealed_vault_keys: Vec<String> = self
            .db
            .list_vault_secrets_meta()
            .await?
            .into_iter()
            .map(|m| m.key)
            .collect();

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
        let plex_connected = matches!(
            self.plex.status_snapshot().await.health,
            monarr_plex::PlexHealth::Connected { .. }
        );
        #[cfg(not(feature = "plex"))]
        let plex_connected = false;

        let tracker_routes = self.config.read().await.clients.tracker_routes.clone();

        Ok(MonarrLiveSnapshot {
            catalog_items: items.len(),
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

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = data_dir.clone();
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
        let gen_toml = base_tmp.join("monarr.generated.toml");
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
}
