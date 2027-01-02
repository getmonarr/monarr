#[allow(unused_imports)]
use super::*;
#[allow(unused_imports)]
use chrono::Utc;

#[path = "control_seerr_ext.rs"]
mod control_seerr_ext;
pub(super) mod job_metrics;
#[cfg(feature = "requests")]
mod tracking;

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
fn is_valid_selection_revision(rev: &str) -> bool {
    rev.len() == 64 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(feature = "media-feeds")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FeedActionGate {
    ReadOnly,
    Preview,
    Mutating,
}

#[cfg(feature = "media-feeds")]
fn classify_feed_action_gate(raw: &str) -> FeedActionGate {
    let trimmed = raw.trim();
    let action = if trimmed.starts_with('{') {
        serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| v.get("action").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default()
    } else {
        trimmed.to_string()
    };
    match action.trim().to_ascii_lowercase().as_str() {
        "provenance" => FeedActionGate::ReadOnly,
        "restore_preview" => FeedActionGate::Preview,
        _ => FeedActionGate::Mutating,
    }
}

#[cfg(feature = "requests")]
fn is_requester_suggestions_consent_disable(action: Option<&Value>) -> bool {
    let Some(Value::Object(obj)) = action else {
        return false;
    };
    obj.len() == 2
        && obj.get("op").and_then(Value::as_str) == Some("consent")
        && obj.get("enabled").and_then(Value::as_bool) == Some(false)
}

#[cfg(all(feature = "media-library", feature = "media-feeds"))]
fn should_lookup_interactive_youtube_fallback(
    media_feeds_enabled: bool,
    include_youtube: bool,
    kind: MediaKind,
    target_node_kind: Option<monarr_core::CatalogNodeKind>,
) -> bool {
    media_feeds_enabled
        && include_youtube
        && !kind.is_restricted()
        && !monarr_db::CatalogCoverage::supports(kind)
        && matches!(kind, MediaKind::Tv | MediaKind::Movie)
        && !matches!(target_node_kind, Some(monarr_core::CatalogNodeKind::Event))
}

#[cfg(feature = "guardian")]
fn filter_guardian_audit_report(
    mut rep: monarr_guardian::GuardianAuditReport,
    restricted: &std::collections::HashSet<String>,
) -> monarr_guardian::GuardianAuditReport {
    rep.entries.retain(|e| {
        let ih = e.info_hash.trim().to_ascii_lowercase();
        !restricted.contains(&ih)
    });
    rep.total_transfers = rep.entries.len();
    rep.protected_hnr_count = 0;
    rep.protected_tag_count = 0;
    rep.protected_hardlink_count = 0;
    rep.protected_bonus_count = 0;
    rep.pending_reannounce_count = 0;
    rep.unregistered_count = 0;
    rep.eligible_prune_count = 0;
    rep.active_downloading_count = 0;
    rep.missing_file_count = 0;
    for e in &rep.entries {
        rep.missing_file_count += e.missing_files;
        match e.classification {
            monarr_core::GuardianClassification::ProtectedHnR => rep.protected_hnr_count += 1,
            monarr_core::GuardianClassification::ProtectedTag => rep.protected_tag_count += 1,
            monarr_core::GuardianClassification::ProtectedHardlink => {
                rep.protected_hardlink_count += 1
            }
            monarr_core::GuardianClassification::ProtectedBonus => rep.protected_bonus_count += 1,
            monarr_core::GuardianClassification::PendingReannounce => {
                rep.pending_reannounce_count += 1
            }
            monarr_core::GuardianClassification::Unregistered => rep.unregistered_count += 1,
            monarr_core::GuardianClassification::EligibleForPrune => rep.eligible_prune_count += 1,
            monarr_core::GuardianClassification::ActiveDownloading => {
                rep.active_downloading_count += 1
            }
        }
    }
    rep
}

#[cfg(all(feature = "plex", feature = "mediaserver"))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedPlexHistoryLink {
    machine_id: String,
    section_key: String,
    section_uuid: String,
    account_id: String,
    local_profile: String,
    principal_id: String,
}

#[cfg(all(feature = "plex", feature = "mediaserver"))]
fn require_pinned_plex_machine(cfg: &monarr_core::PlexConfig) -> Result<String> {
    cfg.machine_id
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            MonarrError::Policy(
                "Plex server machine_id must be pinned for scoped combined history".into(),
            )
        })
}

#[cfg(all(feature = "plex", feature = "mediaserver"))]
fn is_plex_section_allowed(cfg: &monarr_core::PlexConfig, clean_section: &str) -> bool {
    cfg.sections.is_empty()
        || clean_section
            .parse::<u32>()
            .is_ok_and(|k| cfg.sections.contains(&k))
}

#[cfg(all(feature = "plex", feature = "mediaserver"))]
fn resolve_exact_plex_history_link(
    cfg: &monarr_core::PlexConfig,
    expected_machine: &str,
    clean_principal: &str,
    clean_account: &str,
    clean_section: &str,
) -> Result<NormalizedPlexHistoryLink> {
    let mut uuid_by_key: std::collections::HashMap<(String, String), String> =
        std::collections::HashMap::new();
    let mut key_by_uuid: std::collections::HashMap<(String, String), String> =
        std::collections::HashMap::new();
    let mut seen_account_links: std::collections::HashSet<(String, String, String)> =
        std::collections::HashSet::new();
    let mut seen_profile_links: std::collections::HashSet<(String, String, String)> =
        std::collections::HashSet::new();
    let mut matched: Option<NormalizedPlexHistoryLink> = None;

    for raw in &cfg.history_links {
        let machine_id = raw.machine_id.trim();
        let section_key = raw.section_key.trim();
        let section_uuid = raw.section_uuid.trim();
        let account_id = raw.account_id.trim();
        let local_profile = raw.local_profile.trim();
        let principal_id = raw.principal_id.trim();
        if machine_id.is_empty()
            || section_key.is_empty()
            || section_uuid.is_empty()
            || account_id.is_empty()
            || local_profile.is_empty()
            || principal_id.is_empty()
        {
            return Err(MonarrError::Policy(
                "malformed Plex history link configuration".into(),
            ));
        }

        let link = NormalizedPlexHistoryLink {
            machine_id: machine_id.to_string(),
            section_key: section_key.to_string(),
            section_uuid: section_uuid.to_string(),
            account_id: account_id.to_string(),
            local_profile: local_profile.to_string(),
            principal_id: principal_id.to_string(),
        };

        if let Some(prev_uuid) = uuid_by_key.insert(
            (link.machine_id.clone(), link.section_key.clone()),
            link.section_uuid.clone(),
        ) {
            if prev_uuid != link.section_uuid {
                return Err(MonarrError::Policy(
                    "conflicting Plex history links for section_key".into(),
                ));
            }
        }
        if let Some(prev_key) = key_by_uuid.insert(
            (link.machine_id.clone(), link.section_uuid.clone()),
            link.section_key.clone(),
        ) {
            if prev_key != link.section_key {
                return Err(MonarrError::Policy(
                    "conflicting Plex history links for section_uuid".into(),
                ));
            }
        }
        if !seen_account_links.insert((
            link.machine_id.clone(),
            link.section_key.clone(),
            link.account_id.clone(),
        )) {
            return Err(MonarrError::Policy(
                "duplicate or conflicting Plex history links for account".into(),
            ));
        }
        if !seen_profile_links.insert((
            link.machine_id.clone(),
            link.section_uuid.clone(),
            link.local_profile.clone(),
        )) {
            return Err(MonarrError::Policy(
                "duplicate or conflicting Plex history links for local profile".into(),
            ));
        }

        if link.machine_id == expected_machine
            && link.section_key == clean_section
            && link.account_id == clean_account
            && link.principal_id == clean_principal
        {
            if matched.is_some() {
                return Err(MonarrError::Policy(
                    "ambiguous duplicate Plex history links".into(),
                ));
            }
            matched = Some(link);
        }
    }

    matched.ok_or_else(|| {
        MonarrError::Policy("no active authorized history link for scoped combined history".into())
    })
}

#[cfg(all(feature = "plex", feature = "mediaserver"))]
fn validate_plex_combined_history_cfg(
    record_playback_history: bool,
    plex: &monarr_core::PlexConfig,
    clean_principal: &str,
    clean_account: &str,
    clean_section: &str,
) -> Result<(String, NormalizedPlexHistoryLink)> {
    if !record_playback_history {
        return Err(MonarrError::Policy(
            "local playback history recording is disabled".into(),
        ));
    }
    if !plex.enabled {
        return Err(MonarrError::Config("Plex server is not configured".into()));
    }
    let expected_machine = require_pinned_plex_machine(plex)?;
    if !is_plex_section_allowed(plex, clean_section) {
        return Err(MonarrError::Policy(
            "unauthorized library section for scoped combined history".into(),
        ));
    }
    let link = resolve_exact_plex_history_link(
        plex,
        &expected_machine,
        clean_principal,
        clean_account,
        clean_section,
    )?;
    Ok((expected_machine, link))
}

#[cfg(feature = "bt-external")]
impl MonarrRuntime {
    /// Ensure batch removal checks visibility and existence for every requested
    /// hash before per-transfer HnR/policy checks can distinguish restricted
    /// targets from absent ones.
    async fn preflight_batch_remove_visibility(&self, req: &Value) -> Result<()> {
        self.gate(ModuleId::BtExternal)?;
        let Some(action_val) = req.get("action").cloned() else {
            return Ok(());
        };
        let Ok(monarr_core::QbitBatchTransferAction::Remove { delete_policy }) =
            serde_json::from_value::<monarr_core::QbitBatchTransferAction>(action_val)
        else {
            return Ok(());
        };
        let hashes: Vec<String> = req
            .get("hashes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if hashes.is_empty() {
            return Ok(());
        }
        let dry_run = match req.get("dry_run") {
            None => true,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return Ok(()),
            },
        };
        if !dry_run {
            self.ensure_mutations_allowed("transfer_batch_control")
                .await?;
        }
        let instance_id = req
            .get("instance_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let check = self.check_remove_targets(&hashes, instance_id, dry_run, delete_policy);
        if !dry_run {
            return check.await;
        }
        // Only the read-only preflight can be cancelled. A successful
        // preflight still needs exclusive review before issuing a receipt.
        tokio::time::timeout(std::time::Duration::from_secs(15), check)
            .await
            .map_err(|_| {
                MonarrError::Policy(
                    "Transfer safety checks are busy. Try the removal preview again.".into(),
                )
            })?
    }

    async fn check_remove_targets(
        &self,
        hashes: &[String],
        instance_id: Option<&str>,
        dry_run: bool,
        _delete_policy: monarr_core::DeletePolicy,
    ) -> Result<()> {
        // This scope can veto, never approve. `remove_attempts_reviewed`
        // acquires the scoped publication guard before mutating.
        #[cfg(feature = "media-library")]
        let _visibility = self.media.lock_transfer_visibility().await;
        let mut present = None;
        let mut targets = Vec::new();
        for raw in hashes {
            let key = raw.trim().to_ascii_lowercase();
            let not_found = || {
                MonarrError::NotFound(format!("transfer '{key}' not found on selected instance"))
            };
            if self.transfer_hash_is_restricted(&key).await? {
                return Err(not_found());
            }
            if present.is_none() {
                let mut map = std::collections::HashMap::<_, Vec<_>>::new();
                for row in self
                    .transfers
                    .list_transfers_fresh_for_hashes(hashes, false)
                    .await?
                {
                    if instance_id.is_none_or(|id| row.instance_id.eq_ignore_ascii_case(id)) {
                        map.entry(row.info_hash.trim().to_ascii_lowercase())
                            .or_default()
                            .push(row);
                    }
                }
                present = Some(map);
            }
            let rows = present
                .as_mut()
                .and_then(|map| map.get_mut(&key))
                .ok_or_else(not_found)?;
            if !rows.is_empty() {
                targets.push(std::mem::take(rows));
            }
        }
        // Only after the entire batch is visible and present may we disclose
        // the reason for a veto. A listing can never authorize a removal.
        #[cfg(feature = "guardian")]
        if dry_run && self.gate(ModuleId::Guardian).is_ok() {
            use monarr_guardian::share_limits::{removal_preflight_for_request, RemovalPreflight};
            // A missing instance is safe only if the inventory resolves to
            // exactly one owner, checked here and again under publication.
            let single_detach =
                _delete_policy == monarr_core::DeletePolicy::TorrentOnly && hashes.len() == 1;
            let cfg = self.guardian.config();
            let rules = self.guardian.store().load_rule_set().await?;
            let now = Utc::now();
            for rows in targets {
                let [row] = rows.as_slice() else {
                    return Err(MonarrError::Policy(
                        "ambiguous transfer, specify a unique instance_id".into(),
                    ));
                };
                let mut check =
                    removal_preflight_for_request(row, &cfg, &rules, now, false, single_detach);
                if matches!(check, RemovalPreflight::NeedsFileCount) {
                    let owner = self
                        .transfers
                        .backend_for_instance(&row.instance_id)
                        .await
                        .ok_or_else(|| MonarrError::Policy("transfer owner unavailable".into()))?;
                    let detail = owner.inspect_transfer(&row.info_hash).await?.info;
                    if detail.instance_id != row.instance_id
                        || detail.id != row.id
                        || !detail.info_hash.eq_ignore_ascii_case(&row.info_hash)
                        || detail.added_at != row.added_at
                        || detail.files.is_empty()
                    {
                        return Err(MonarrError::Policy(
                            "Could not verify the transfer's file list. Reopen the preview.".into(),
                        ));
                    }
                    check = removal_preflight_for_request(
                        &detail,
                        &cfg,
                        &rules,
                        now,
                        true,
                        single_detach,
                    );
                }
                if let RemovalPreflight::Blocked(reason) = check {
                    // Imports can refresh file bindings during client I/O.
                    // Recheck the whole batch in one snapshot before disclosure.
                    let restricted = self.db.restricted_transfer_hashes().await?;
                    for raw in hashes {
                        let key = raw.trim().to_ascii_lowercase();
                        if restricted.contains(&key) {
                            return Err(MonarrError::NotFound(format!(
                                "transfer '{key}' not found on selected instance"
                            )));
                        }
                    }
                    return Err(MonarrError::Policy(reason.into()));
                }
            }
        }
        #[cfg(not(feature = "guardian"))]
        let _ = dry_run;
        Ok(())
    }
}

#[cfg(feature = "media-library")]
impl MonarrRuntime {
    // A filesystem dub may have local videos but no episode map of its own.
    // Only a read-only, whole-series YouTube lookup may use the original's
    // release calendar. Never infer episode dates or dispatch indexers here.
    #[cfg(feature = "media-feeds")]
    async fn youtube_edition_released(
        &self,
        id: &str,
        node: Option<&str>,
        season: Option<i32>,
    ) -> Result<bool> {
        if node.is_some() || season.is_some() {
            return Ok(false);
        }
        let Some(item) = self.db.get_catalog_item(id).await? else {
            return Ok(false);
        };
        if item.kind != MediaKind::Tv
            || item.status != "available"
            || item.metadata_json["source_app"] != "filesystem"
            || !self.db.list_catalog_nodes(id).await?.is_empty()
        {
            return Ok(false);
        }
        let Some(original) = self.youtube.youtube_edition_source(&item).await? else {
            return Ok(false);
        };
        self.gate_catalog_item(&original).await?;
        self.media
            .ensure_search_released(&original, None, None)
            .await?;
        let files = self.db.list_media_files(Some(id.into())).await?;
        // Display evidence only. This never authorizes a media read or download.
        for batch in files.chunks(100) {
            let ids = batch.iter().map(|file| file.id.clone()).collect::<Vec<_>>();
            let verified = self.db.monarr_verified_files(&ids).await?;
            if batch.iter().any(|file| {
                let ext = file
                    .path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .unwrap_or_default();
                file.size_bytes > 0
                    && file.path.starts_with(&item.root_path)
                    && matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "mp4" | "mkv" | "m4v" | "avi" | "webm" | "mov" | "ts" | "m2ts"
                    )
                    && file.is_monarr_verified(&verified)
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn resolve_native_file_scope(
        &self,
        catalog_item_id: Option<&str>,
        domain: Option<&str>,
    ) -> Result<(MediaKind, Option<monarr_core::CatalogItem>)> {
        let parsed_domain = match domain.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(match raw.to_ascii_lowercase().as_str() {
                "tv" | "series" | "sonarr" => MediaKind::Tv,
                "movie" | "movies" | "radarr" => MediaKind::Movie,
                "music" | "artist" | "lidarr" => MediaKind::Music,
                other => {
                    return Err(MonarrError::Parse(format!(
                        "unsupported native library files domain '{other}' (expected tv, movie, or music)"
                    )));
                }
            }),
            None => None,
        };
        if let Some(raw_id) = catalog_item_id.map(str::trim).filter(|s| !s.is_empty()) {
            let item = self.db.get_catalog_item(raw_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{raw_id}' not found"))
            })?;
            if item.kind.is_restricted() {
                return Err(MonarrError::Policy(
                    "restricted catalog items cannot be accessed via native file controls".into(),
                ));
            }
            if let Some(want) = parsed_domain {
                if want != item.kind {
                    return Err(MonarrError::Parse(format!(
                        "domain '{}' does not match catalog item '{}' kind '{}'",
                        want.as_str(),
                        item.id,
                        item.kind.as_str()
                    )));
                }
            }
            return Ok((item.kind, Some(item)));
        }
        let Some(kind) = parsed_domain else {
            return Err(MonarrError::Parse(
                "specify either 'catalog_item_id' or 'domain'".into(),
            ));
        };
        Ok((kind, None))
    }

    #[cfg(feature = "media-library")]
    async fn allowed_native_compat_file_ids_for_item(
        &self,
        item: &monarr_core::CatalogItem,
    ) -> Result<std::collections::HashSet<u64>> {
        let mut files = self.db.list_media_files(Some(item.id.clone())).await?;
        let mut allowed = std::collections::HashSet::with_capacity(files.len());
        if files.is_empty() {
            return Ok(allowed);
        }
        match item.kind {
            MediaKind::Tv => {
                let compat_map = self
                    .db
                    .list_compat_id_map("sonarr", "file")
                    .await
                    .unwrap_or_default();
                for mf in &files {
                    allowed.insert(monarr_media::tv_automation::sonarr_compat_episode_file_id(
                        mf,
                    ));
                    if let Some(&cid) = compat_map.get(&mf.id) {
                        allowed.insert(cid);
                    }
                }
            }
            MediaKind::Movie => {
                #[cfg(feature = "media-movies")]
                {
                    let mut compat_map = self
                        .db
                        .list_compat_id_map("radarr", "file")
                        .await
                        .unwrap_or_default();
                    if files.iter().any(|mf| !compat_map.contains_key(&mf.id)) {
                        let _ = self.media.radarr_compat_movie_files(None, None).await;
                        compat_map = self
                            .db
                            .list_compat_id_map("radarr", "file")
                            .await
                            .unwrap_or_default();
                    }
                    for mf in &files {
                        if let Some(&cid) = compat_map.get(&mf.id) {
                            allowed.insert(cid);
                        }
                    }
                }
            }
            MediaKind::Music => {
                files.sort_by(|a, b| a.id.cmp(&b.id));
                let entries: Vec<(String, Option<u64>)> =
                    files.iter().map(|mf| (mf.id.clone(), None)).collect();
                let compat_map = self
                    .db
                    .get_or_assign_compat_ids_batch("lidarr", "track_file", &entries)
                    .await
                    .unwrap_or_default();
                for mf in &files {
                    if let Some(&cid) = compat_map.get(&mf.id) {
                        allowed.insert(cid);
                    }
                }
            }
            _ => {}
        }
        Ok(allowed)
    }
}

#[cfg(feature = "indexers")]
impl MonarrRuntime {
    async fn preflight_indexer_test(&self, id: &str) -> Result<()> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("test_indexer").await?;
        if let Some(row) = self.db.get_native_indexer(id).await? {
            self.validate_indexer_target_url(&row.url, id).await?;
        } else if let Some(snap) = self.indexers.runtime_indexer_snapshot(id).await {
            self.validate_indexer_target_url(&snap.cfg.url, id).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl ControlPlane for MonarrRuntime {
    async fn status_json(&self) -> Result<Value> {
        self.cp_status_json().await
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        self.registry.list().await
    }

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        self.registry.require_enabled(id)
    }

    async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        self.registry.require_any_enabled(ids)
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        let _mutation_guard = self.try_acquire_transition_read_gate("toggle_module")?;
        self.ensure_mutations_allowed("toggle_module").await?;
        self.cp_toggle_module(id, enabled).await
    }

    async fn live_mcp_config(&self) -> Option<monarr_core::config::McpConfig> {
        Some(self.config.read().await.mcp.clone())
    }

    #[cfg(feature = "web")]
    async fn assistant_incident(
        &self,
        command: monarr_kernel::control::IncidentCommand,
    ) -> Result<Value> {
        self.handle_incident(command).await
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        self.config.read().await.to_redacted_json()
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("patch_config")?;
        self.cp_patch_config(patch).await
    }

    #[cfg(feature = "indexers")]
    async fn indexer_resource(
        &self,
        kind: monarr_core::IndexerResource,
        action: monarr_core::IndexerResourceAction,
    ) -> Result<Value> {
        use monarr_core::IndexerResourceAction::{List, Read};
        self.gate(ModuleId::Indexers)?;
        if !matches!(action, List | Read(_)) {
            self.ensure_mutations_allowed("indexer_resource").await?;
        }
        self.indexers
            .indexer_resource(&self.vault, kind, action)
            .await
    }

    #[cfg(feature = "indexers")]
    async fn list_indexers(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        Ok(self.indexers.status_report().await)
    }

    #[cfg(feature = "indexers")]
    async fn list_indexers_for_settings(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        Ok(self.indexers.settings_status_report().await)
    }

    #[cfg(feature = "indexers")]
    async fn sync_indexers(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("sync_indexers").await?;
        let rep = self.indexers.sync_from_arr().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn test_indexer(&self, id: &str) -> Result<String> {
        self.preflight_indexer_test(id).await?;
        self.indexers.test_indexer(id).await
    }

    #[cfg(feature = "indexers")]
    async fn test_indexer_for_settings(&self, id: &str) -> Result<String> {
        self.preflight_indexer_test(id).await?;
        self.indexers.test_indexer_for_settings(id).await
    }

    #[cfg(feature = "indexers")]
    async fn indexer_probe_revision(&self, id: &str) -> Result<String> {
        self.gate(ModuleId::Indexers)?;
        self.indexers.indexer_probe_revision(id).await
    }

    #[cfg(feature = "indexers")]
    async fn test_indexer_if_current(&self, id: &str, revision: &str) -> Result<()> {
        self.preflight_indexer_test(id).await?;
        self.indexers.test_indexer_if_current(id, revision).await
    }

    #[cfg(feature = "indexers")]
    async fn diagnose_indexer(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.indexers.diagnose_indexer(id).await
    }

    #[cfg(feature = "indexers")]
    async fn search_indexers(&self, query: SearchQuery) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        for st in self.indexers.list_status().await {
            if !st.enabled {
                continue;
            }
            if let Some(snap) = self.indexers.runtime_indexer_snapshot(&st.id).await {
                self.validate_indexer_target_url(&snap.cfg.url, &st.id)
                    .await?;
            }
        }
        let rep = self.indexers.search(&query).await;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn prowlarr_search(
        &self,
        query: SearchQuery,
        principal: &str,
        application: Option<i64>,
        page: std::ops::Range<usize>,
        walk_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.indexers
            .prowlarr_search_page_with_walk(query, principal, application, page, walk_id)
            .await
    }

    #[cfg(feature = "indexers")]
    async fn prowlarr_stats(&self, query: monarr_core::IndexerStatsQuery) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let stats = self.indexers.prowlarr_stats(query).await?;
        serde_json::to_value(stats).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn prowlarr_history(
        &self,
        query: monarr_core::IndexerHistoryQuery,
        providers: Vec<i64>,
    ) -> Result<(usize, Vec<monarr_core::IndexerHistoryRow>)> {
        self.gate(ModuleId::Indexers)?;
        self.indexers.prowlarr_history(query, providers).await
    }

    #[cfg(feature = "indexers")]
    async fn prowlarr_download(
        &self,
        principal: &str,
        indexer: &str,
        reference: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        self.gate(ModuleId::Indexers)?;
        let token = self
            .indexers
            .prowlarr_download_token(principal, indexer, reference)
            .await?;
        self.cp_torznab_download_request(indexer, &token).await
    }

    #[cfg(all(feature = "indexers", any(feature = "bt-external", feature = "usenet")))]
    async fn prowlarr_download_clients(&self) -> Result<Value> {
        self.cp_prowlarr_download_clients().await
    }

    #[cfg(all(feature = "indexers", any(feature = "bt-external", feature = "usenet")))]
    async fn prowlarr_grab(
        &self,
        principal: &str,
        indexer: &str,
        reference: &str,
        request: Value,
    ) -> Result<Value> {
        self.cp_prowlarr_grab(principal, indexer, reference, request)
            .await
    }

    #[cfg(feature = "indexers")]
    async fn prowlarr_sync_application(&self, id: i64, request: Value) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let apply = request["dryRun"] == false && request["confirm"] == true;
        if apply {
            self.ensure_mutations_allowed("prowlarr_sync_application")
                .await?;
        }
        let callback_key = self.config.read().await.web.torznab_api_key.clone();
        self.indexers
            .reconcile_application(&self.vault, id, &request, callback_key.as_ref())
            .await
    }

    #[cfg(feature = "indexers")]
    async fn indexer_presets(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let presets = monarr_indexers::presets::all_presets();
        let mut seen_groups = std::collections::HashSet::new();
        let mut groups: Vec<Value> = Vec::new();
        for p in &presets {
            if seen_groups.insert(p.group) {
                groups.push(json!({
                    "id": p.group,
                    "label": p.group_label,
                }));
            }
        }
        Ok(json!({
            "presets": presets,
            "groups": groups,
        }))
    }

    #[cfg(feature = "indexers")]
    async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("upsert_native_indexer")?;
        self.cp_upsert_native_indexer(req).await
    }

    #[cfg(feature = "indexers")]
    async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("delete_native_indexer")?;
        self.cp_delete_native_indexer(id).await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_job(
        &self,
        instance: &str,
        hash: &str,
        edit: Option<monarr_core::UsenetJobEdit>,
    ) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || instance.is_empty() {
            return Err(MonarrError::Parse("invalid Usenet job reference".into()));
        }
        let write = edit.is_some();
        if write {
            self.ensure_mutations_allowed("usenet_job").await?;
        }
        let result = self
            .usenet
            .job(instance, &hash.to_ascii_lowercase(), edit)
            .await;
        if write {
            self.globe_inputs_cache.invalidate();
            return result;
        }
        let mut view = result?;
        if self.config.read().await.general.lock_runtime_mutations {
            view["actions"] = json!([]);
            if let Some(schedule) = view.get_mut("schedule") {
                schedule["editable"] = json!(false);
            }
        }
        Ok(view)
    }

    #[cfg(feature = "usenet")]
    async fn usenet_queue(
        &self,
        driver: monarr_core::config::UsenetQueueDriver,
        command: monarr_core::UsenetQueueCommand,
        authenticated: &monarr_core::config::UsenetCompatConfig,
    ) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        let write = command.mutates();
        if write {
            self.ensure_mutations_allowed("usenet_queue").await?;
        }
        // A slow upload may span a key rotation or a category change.
        // Never let the old key acquire the new key's authority.
        if &self.config.read().await.web.usenet_compat != authenticated {
            return Err(MonarrError::Policy(
                "queue credentials or scope changed".into(),
            ));
        }
        let is_nzb_listgroups = driver == monarr_core::config::UsenetQueueDriver::Nzbget
            && matches!(
                &command,
                monarr_core::UsenetQueueCommand::List { history: false, .. }
            );
        let engine = self.usenet.native_queue()?;
        let mut response = engine.queue_command(driver, command, authenticated).await?;
        if is_nzb_listgroups {
            if let Some(rows) = response.get_mut("result").and_then(Value::as_array_mut) {
                if !rows.is_empty() {
                    let snap = engine.live_schedule_snapshot(chrono::Utc::now()).await;
                    let quota_exhausted =
                        engine.status().await.daily_quota.is_some_and(|q| q.blocked);
                    for row in rows {
                        if let Some(obj) = row.as_object_mut() {
                            obj.insert("PauseState".into(), json!(snap.pause_state));
                            obj.insert("PauseSource".into(), json!(snap.pause_source));
                            obj.insert("QuotaExhausted".into(), json!(quota_exhausted));
                        }
                    }
                }
            }
        }
        if write {
            self.globe_inputs_cache.invalidate();
        }
        Ok(response)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        let restricted = self.restricted_transfer_hashes().await?;
        let mut transfers = self.transfers.list_transfers().await?;
        transfers.retain(|t| {
            let ih = t.info_hash.trim().to_ascii_lowercase();
            !restricted.contains(&ih)
                && t.info_hash_v2
                    .as_deref()
                    .is_none_or(|v2| !restricted.contains(&v2.trim().to_ascii_lowercase()))
        });
        // Keep the list and its summary independent of client file manifests.
        // The authenticated badge endpoint annotates the filtered snapshot.
        Ok(transfers)
    }

    async fn transfer_titles(
        &self,
        hashes: &[String],
    ) -> Result<std::collections::HashMap<String, Value>> {
        self.cp_transfer_titles(hashes).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_library(&self) -> Result<monarr_kernel::control::TransferLibrary> {
        self.cp_transfer_library().await
    }

    #[cfg(all(feature = "bt-external", feature = "media-library"))]
    async fn annotate_transfer_rows(&self, rows: &mut [TransferInfo]) {
        checked::annotate_rows(self, rows).await;
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        self.ensure_mutations_allowed("add_transfer").await?;
        if !matches!(req.source, monarr_core::TransferSource::NzbBytes(_)) {
            #[cfg(any(feature = "bt-external", feature = "swarm"))]
            return self
                .add_swarm_or_manual_torrent(req, Default::default())
                .await;
            #[cfg(not(any(feature = "bt-external", feature = "swarm")))]
            return Err(MonarrError::ModuleDisabled(ModuleId::BtExternal));
        }
        let res = self.transfers.add_transfer(req).await?;
        self.globe_inputs_cache.invalidate();
        Ok(res)
    }

    #[cfg(feature = "bt-external")]
    async fn add_transfer_with_options(
        &self,
        req: AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.cp_add_transfer_with_options(req, opts).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_attempts(&self, hash: &str) -> Result<Vec<monarr_core::TransferAttemptRef>> {
        self.gate(ModuleId::BtExternal)?;
        if self.transfer_hash_is_restricted(hash).await? {
            return Ok(Vec::new());
        }
        self.db
            .torrent_attempts_for_hash(hash)
            .await?
            .into_iter()
            .map(|job| job.reference())
            .collect()
    }

    #[cfg(feature = "bt-external")]
    async fn control_transfer_attempt(
        &self,
        reference: &monarr_core::TransferAttemptRef,
        action: TransferAction,
        policy: DeletePolicy,
    ) -> Result<()> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("control_transfer_attempt")
            .await?;
        if action == TransferAction::Remove {
            return Err(MonarrError::Policy(
                "destructive transfer removal requires a reviewed preview receipt (use control_transfer_reviewed / transfer_batch_control)"
                    .into(),
            ));
        }
        #[cfg(feature = "media-library")]
        let _visibility = self.media.lock_transfer_visibility().await;
        if self
            .transfer_hash_is_restricted(&reference.info_hash)
            .await?
        {
            return Err(MonarrError::Policy(
                "ended or unknown transfer attempt".into(),
            ));
        }
        let attempt = self.db.active_attempt(reference).await?;
        let backend = self
            .transfers
            .backend_for_instance(&reference.instance_id)
            .await
            .ok_or_else(|| MonarrError::NotFound("transfer owner unavailable".into()))?;
        if !backend.owns_attempt(reference) || attempt.remote_id.is_none() {
            return Err(MonarrError::Policy("unverified transfer attempt".into()));
        }
        let rows = backend
            .removal_inventory_for_hashes(std::slice::from_ref(&reference.info_hash), false)
            .await?;
        let mut matches = rows
            .iter()
            .filter(|t| t.info_hash.eq_ignore_ascii_case(&reference.info_hash));
        let live = matches
            .next()
            .ok_or_else(|| MonarrError::Policy("transfer identity changed".into()))?;
        if matches.next().is_some() || !attempt.owns_live_row(live) {
            return Err(MonarrError::Policy("transfer identity ambiguous".into()));
        }
        backend
            .control_transfer(&reference.info_hash, action, policy)
            .await?;
        self.globe_inputs_cache.invalidate();
        Ok(())
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.cp_control_transfer(info_hash, action, delete_policy)
            .await
    }

    #[cfg(any(feature = "bt-external", feature = "guardian"))]
    async fn list_staging_receipts(&self) -> Result<Value> {
        self.cp_list_staging_receipts().await
    }

    #[cfg(any(feature = "bt-external", feature = "guardian"))]
    async fn restore_staging_receipt(&self, receipt_id: &str, dry_run: bool) -> Result<Value> {
        self.cp_restore_staging_receipt(receipt_id, dry_run).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        if self.transfer_hash_is_restricted(info_hash).await? {
            return Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on any active backend"
            )));
        }
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        #[allow(unused_mut)]
        let mut val =
            serde_json::to_value(&detail).map_err(|e| MonarrError::Internal(e.to_string()))?;
        #[cfg(feature = "media-library")]
        if let Some(obj) = val.as_object_mut() {
            let prov = self
                .media
                .provenance_for_transfer(info_hash, &detail)
                .await?;
            obj.insert("provenance".to_string(), prov);
        }
        #[cfg(all(feature = "bt-external", feature = "media-library"))]
        checked::annotate_transfer(self, &mut val).await?;
        Ok(val)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("tune_transfer").await?;
        let parsed: TransferTuningPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid transfer tune patch: {e}")))?;
        Self::validate_manual_tags(&parsed.add_tags)?;
        Self::validate_manual_tags(&parsed.remove_tags)?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        self.legacy_write_backend(info_hash)
            .await?
            .tune_transfer(info_hash, &parsed)
            .await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
        self.cp_set_transfer_location(info_hash, path).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.cp_set_transfer_file_priority(info_hash, file_ids, priority)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.cp_edit_transfer_trackers(info_hash, req).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("ban_transfer_peers").await?;
        self.transfers.ban_peers(&peers).await?;
        Ok(json!({ "ok": true, "banned_count": peers.len() }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
        self.transfer_global_limits_for_instance(None, update).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_global_limits_for_instance(
        &self,
        instance_id: Option<&str>,
        update: Option<Value>,
    ) -> Result<Value> {
        self.cp_transfer_global_limits_for_instance(instance_id, update)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    async fn transfer_routing_status(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        let (default_backend, tracker_routes) = self.transfers.routing_snapshot();
        let registered = self.transfers.registered_kinds().await;
        let versions = self.transfers.client_versions().await;
        Ok(json!({
            "default_backend": default_backend,
            "tracker_routes": tracker_routes,
            "registered_backends": registered,
            "clients": versions,
        }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    async fn diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
        self.cp_diagnose_transfer(info_hash).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn update_transfer_route(&self, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("update_transfer_route")?;
        self.cp_update_transfer_route(req).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn migrate_transfers(&self, req: Value) -> Result<Value> {
        self.cp_migrate_transfers(req).await
    }

    #[cfg(feature = "media-library")]
    async fn catalog_revision(&self) -> Result<Option<String>> {
        let stamp = self.db.catalog_revision().await?;
        let enabled = [
            ModuleId::MediaTv,
            ModuleId::MediaMovies,
            ModuleId::MediaMusic,
            ModuleId::MediaBooks,
            ModuleId::MediaIllustrated,
            ModuleId::MediaFeeds,
            ModuleId::MediaSubtitles,
            ModuleId::LiveTv,
        ]
        .into_iter()
        .fold(0u8, |mask, module| {
            (mask << 1) | u8::from(self.registry.is_enabled_sync(module))
        });
        Ok(Some(format!("{stamp}-{enabled:x}")))
    }

    #[cfg(feature = "media-library")]
    async fn set_library_monitoring(
        &self,
        revision: &str,
        items: &[&CatalogItem],
        monitored: bool,
    ) -> Result<Option<usize>> {
        // Keep the enabled-module mask and the per-kind write policies stable
        // through the commit. The database rechecks its own stamp under IMMEDIATE.
        let action = "set_library_monitoring";
        let _transition = self.try_acquire_transition_read_gate(action)?;
        let _settings = self.config_patch_lock.lock().await;
        if self.catalog_revision().await?.as_deref() != Some(revision) {
            return Ok(None);
        }
        let Some((stamp, _)) = revision.rsplit_once('-') else {
            return Ok(None);
        };
        let mut checked = std::collections::HashSet::new();
        for item in items {
            if checked.insert(item.kind) {
                self.gate_media_kind(Some(item.kind))?;
                self.ensure_mutations_allowed_for_kind(item.kind, action)
                    .await?;
                self.media
                    .ensure_domain_mutation_allowed(item.kind, action)?;
            }
        }
        self.db
            .set_catalog_monitoring(stamp, items, monitored)
            .await
    }

    #[cfg(feature = "media-library")]
    async fn library_window_artwork(&self, items: &[&CatalogItem]) -> Result<Value> {
        self.catalog_artwork_for(items, true).await
    }

    #[cfg(feature = "media-library")]
    async fn library_window_quality(&self, ids: Vec<String>) -> Result<Value> {
        self.video_quality_summary(Some(ids)).await
    }

    #[cfg(feature = "media-library")]
    async fn library_quality(&self) -> Result<Value> {
        self.video_quality_summary(None).await
    }

    #[cfg(all(feature = "media-library", feature = "guardian"))]
    async fn library_storage(&self, principal: &str, request: Option<Value>) -> Result<Value> {
        self.video_storage_report(principal, request).await
    }

    #[cfg(all(feature = "media-library", feature = "guardian"))]
    async fn library_duplicates(&self, principal: &str, request: Value) -> Result<Value> {
        self.review_duplicates(principal, request).await
    }

    #[cfg(all(feature = "media-library", feature = "guardian"))]
    async fn library_cleanup(&self, principal: &str, request: Option<Value>) -> Result<Value> {
        self.cleanup_verified(principal, request).await
    }

    #[cfg(feature = "media-library")]
    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        self.gate_media_kind(kind)?;
        let mut items = self.media.list_items(kind).await?;
        if kind.is_none() {
            items.retain(|it| {
                !it.kind.is_restricted()
                    && it
                        .kind
                        .catalog_module()
                        .is_ok_and(|id| self.registry.is_enabled_sync(id))
            });
        }
        Ok(items)
    }

    #[cfg(feature = "media-library")]
    async fn add_library_item(&self, mut req: Value) -> Result<CatalogItem> {
        self.gate_media_kind(None)?;
        if let Some(obj) = req.as_object_mut() {
            if let Some(k) = obj.get("kind").and_then(Value::as_str) {
                if k.trim().eq_ignore_ascii_case("youtube") {
                    obj.insert("kind".to_string(), json!("channel_feed"));
                }
            }
        }
        let bucket_id = req
            .get("bucket_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let bucket_row = match bucket_id.as_deref() {
            Some(bid) => Some(
                self.db
                    .get_library_bucket(bid)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(format!("bucket '{bid}' not found")))?,
            ),
            None => None,
        };
        let mut parsed: AddCatalogRequest = serde_json::from_value(req.clone())
            .map_err(|e| MonarrError::Parse(format!("invalid library item payload: {e}")))?;
        if parsed.root_path.is_none() {
            if let Some(ref rp) = bucket_row
                .as_ref()
                .and_then(|b| b.default_root_path.clone())
            {
                parsed.root_path = Some(std::path::PathBuf::from(rp));
            }
        }
        if parsed.quality_profile.is_none() {
            if let Some(ref qp) = bucket_row
                .as_ref()
                .and_then(|b| b.default_quality_profile.clone())
            {
                parsed.quality_profile = Some(qp.clone());
            }
        }
        self.gate_media_kind(Some(parsed.kind))?;
        let hints: AddItemMetadataHints = serde_json::from_value(req).unwrap_or_default();
        self.ensure_mutations_allowed_for_kind(parsed.kind, "add_library_item")
            .await?;
        let item = self.media.add_item_with_hints(parsed, hints).await?;
        if let Some(ref bid) = bucket_id {
            self.db.set_catalog_item_bucket(&item.id, Some(bid)).await?;
        }
        Ok(item)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn discover_library(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let parsed: DiscoverLibraryRequest = if req.is_null() {
            DiscoverLibraryRequest::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid library discover payload: {e}")))?
        };
        let rep = self.media.discover_and_catalog(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn storage_stats(&self) -> Result<Value> {
        let (media_roots, download_roots) = {
            let cfg = self.config.read().await;
            (
                cfg.storage.media_roots.clone(),
                cfg.storage.download_roots.clone(),
            )
        };
        let effective_roots = self.configured_scan_roots().await;
        let stats = self.db.inode_stats().await?;
        Ok(json!({
            "stats": stats,
            "media_roots": media_roots,
            "download_roots": download_roots,
            "effective_roots": effective_roots,
        }))
    }

    async fn storage_scan(&self, req: Value) -> Result<Value> {
        self.cp_storage_scan(req).await
    }

    async fn discover_local_arr(&self) -> Result<Value> {
        self.cp_discover_local_arr().await
    }

    async fn port_local_arr(&self, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("port_local_arr")?;
        self.cp_port_local_arr(req).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_scan(&self, torrent_bytes: Vec<u8>, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        if !dry_run {
            self.ensure_mutations_allowed("crossseed_scan").await?;
        }
        let rep = self
            .crossseed
            .try_match_and_inject(&torrent_bytes, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_btn_hashes(&self, req: Value) -> Result<Value> {
        self.cp_crossseed_btn_hashes(req).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_review_replacement(&self, source: &str, alternate: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.cleanuperr_runner
            .review_replacement(source, alternate)
            .await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_review_duplicates(
        &self,
        catalog_item_id: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.guardian
            .review_duplicates(catalog_item_id, limit, after)
            .await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_audit(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let restricted = self.restricted_transfer_hashes().await?;
        let rep = match self.guardian.last_report().await {
            Some(cached) if (chrono::Utc::now() - cached.generated_at).num_seconds() < 120 => {
                cached
            }
            _ => self.guardian.audit().await?,
        };
        let filtered = filter_guardian_audit_report(rep, &restricted);
        serde_json::to_value(filtered).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.guardian_prune_selected(dry_run, policy, None).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune_selected(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
        info_hashes: Option<Vec<String>>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let effective_dry_run = dry_run.unwrap_or(true);
        if !effective_dry_run {
            self.ensure_mutations_allowed("guardian_prune").await?;
            return Err(MonarrError::Policy(
                "manual guardian prune requires a reviewed preview receipt (use guardian_prune_selected_reviewed)"
                    .into(),
            ));
        }
        let rep = self
            .guardian
            .prune_selected_for_principal(
                Some(true),
                policy,
                info_hashes.as_deref(),
                "local-default",
                None,
                None,
                None,
            )
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune_selected_reviewed(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
        info_hashes: Option<Vec<String>>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let effective_dry_run = dry_run.unwrap_or(true);
        let gate = || {
            Box::pin(self.ensure_mutations_allowed("guardian_prune_authority_recheck"))
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>>
        };
        if !effective_dry_run {
            self.ensure_mutations_allowed("guardian_prune").await?;
        }
        let rep = self
            .guardian
            .prune_selected_for_principal(
                Some(effective_dry_run),
                policy,
                info_hashes.as_deref(),
                principal,
                review_digest,
                policy_digest,
                (!effective_dry_run).then_some(&gate as monarr_guardian::GuardianPreDetachGate<'_>),
            )
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let restricted = self.restricted_transfer_hashes().await?;
        let mut entries = self.guardian.recent_audit_log(limit).await?;
        entries.retain(|e| {
            let ih = e.info_hash.trim().to_ascii_lowercase();
            !restricted.contains(&ih)
        });
        Ok(serde_json::json!({ "entries": entries }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_btn_sync(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_btn_sync").await?;
        let rep = self.guardian.sync_btn_account_state().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_btn_account(&self) -> Result<Value> {
        self.cp_guardian_btn_account().await
    }

    #[cfg(feature = "indexers")]
    async fn guardian_btn_intel(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let client = self.btn_rpc.read().await.clone().ok_or_else(|| {
            MonarrError::Config(
                "BTN JSON-RPC client is not configured (set secret `btn.api_key`)".into(),
            )
        })?;
        let snap = client.fetch_intel_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "mediaserver")]
    async fn mediaserver_status(&self) -> Result<Value> {
        self.gate(ModuleId::MediaServer)?;
        let st = self.mediaserver.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn ecosystem_overview(&self) -> Result<Value> {
        self.cp_ecosystem_overview().await
    }

    #[cfg(feature = "media-library")]
    async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
        self.cp_library_item_provenance(item_id).await
    }

    #[cfg(feature = "media-library")]
    async fn bind_transfer_files(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.cp_bind_transfer_files(info_hash, req).await
    }

    #[cfg(feature = "media-library")]
    async fn set_library_node_priority(
        &self,
        item_id: &str,
        node_id: &str,
        priority: u8,
    ) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "set_library_node_priority")
            .await?;
        let prio = TransferFilePriority::from_u8(priority).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {priority}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.media
            .set_node_file_priority(item_id, node_id, prio)
            .await
    }

    #[cfg(feature = "media-library")]
    async fn library_item_search(&self, item_id: &str, profile: Option<&str>) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let ranked = self
            .media
            .search_and_rank_with_profile(item_id, profile)
            .await?;
        serde_json::to_value(ranked).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
        self.cp_library_item_grab(item_id, req).await
    }

    #[cfg(feature = "media-library")]
    async fn library_item_nodes(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let nodes = self.media.list_nodes(item_id).await?;
        serde_json::to_value(nodes).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn add_library_node(&self, item_id: &str, req: Value) -> Result<Value> {
        self.cp_add_library_node(item_id, req).await
    }

    #[cfg(feature = "media-library")]
    async fn add_external_id(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "add_external_id")
            .await?;
        let scheme = req
            .get("scheme")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'scheme'".into()))?;
        let value = req
            .get("value")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'value'".into()))?;
        let ext = monarr_core::ExternalIdRef {
            catalog_item_id: item_id.to_string(),
            scheme: monarr_core::ExternalIdScheme::parse(scheme),
            value: value.to_string(),
        };
        #[cfg(feature = "media-feeds")]
        if ext.scheme == monarr_core::ExternalIdScheme::YouTubeChannel
            && !monarr_arr::domains::youtube::is_valid_channel_id(&ext.value)
        {
            return Err(MonarrError::Parse("Invalid YouTube channel ID.".into()));
        }
        self.media.add_external_id(ext.clone()).await?;
        serde_json::to_value(ext).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        let bindings = self
            .db
            .find_transfer_bindings_by_hash(info_hash)
            .await
            .unwrap_or_default();
        if bindings.is_empty() {
            self.ensure_mutations_allowed("blocklist_transfer").await?;
        } else {
            for b in &bindings {
                self.gate_catalog_item(&b.catalog_item_id).await?;
                self.ensure_item_mutations_allowed(&b.catalog_item_id, "blocklist_transfer")
                    .await?;
            }
        }
        let updated = self.media.blocklist_transfer(info_hash, reason).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "updated_bindings": updated, "reason": reason }),
        )
    }

    #[cfg(feature = "guardian")]
    async fn evaluate_queue_hygiene(&self, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if !dry_run {
            self.ensure_mutations_allowed("evaluate_queue_hygiene")
                .await?;
        }
        let sum = self.cleanuperr_runner.run_once(Some(dry_run)).await?;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn scan_subtitles(&self, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        if !dry_run {
            self.ensure_mutations_allowed("scan_subtitles").await?;
        }
        let rep = self.bazarr.scan_library(dry_run).await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn plan_transcode(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Transcode)?;
        let dry_run = Some(dry_run.unwrap_or(self.config.read().await.arr.transcode.dry_run));
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("plan_transcode").await?;
        }
        #[cfg(feature = "plex")]
        if dry_run == Some(false) {
            if let Some(reason) = self.plex.should_defer_maintenance() {
                return Ok(json!({
                    "deferred": true,
                    "reason": reason,
                    "dry_run": false,
                    "total_files": 0,
                    "jobs": [],
                }));
            }
        }
        let rep = self.tdarr.plan_library_transcodes(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn execute_transcode_job(&self, req: Value) -> Result<Value> {
        self.cp_execute_transcode_job(req).await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check(&self) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        self.run_integrity_check_with_options(None, None).await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_with_options(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<Value> {
        self.cp_run_integrity_check_with_options(limit, time_budget_ms)
            .await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        use_ffprobe: bool,
        include_sha256: bool,
    ) -> Result<Value> {
        self.cp_run_integrity_check_detailed(limit, time_budget_ms, use_ffprobe, include_sha256)
            .await
    }

    #[cfg(feature = "collections")]
    async fn evaluate_collections(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let cols = self.kometa.evaluate_collections(None).await?;
        serde_json::to_value(cols).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn sync_collections_to_plex(&self, req: Value) -> Result<Value> {
        self.cp_sync_collections_to_plex(req).await
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_bundles(&self) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let list = self.recyclarr.list_bundles_with_drift().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn sync_policy_bundle(&self, bundle_id: &str, dry_run: Option<bool>) -> Result<Value> {
        self.sync_policy_bundle_reviewed(bundle_id, dry_run, None, None, None)
            .await
    }

    #[cfg(feature = "policy-sync")]
    async fn sync_policy_bundle_reviewed(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
        expected_review_id: Option<&str>,
        expected_preview_revision: Option<&str>,
        expected_content_digest: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let effective_dry_run = dry_run.unwrap_or(self.config.read().await.arr.policy_sync.dry_run);
        if !effective_dry_run {
            self.ensure_mutations_allowed("sync_policy_bundle").await?;
        }
        let expected = monarr_arr::policy::recyclarr::PolicyReviewExpectation {
            expected_review_id: expected_review_id.map(ToOwned::to_owned),
            expected_preview_revision: expected_preview_revision.map(ToOwned::to_owned),
            expected_content_digest: expected_content_digest.map(ToOwned::to_owned),
            require_explicit_token: !effective_dry_run,
        };
        let configs = self.recyclarr.list_policy_configs_with_state().await?;
        if let Some((cfg_row, _)) = configs
            .into_iter()
            .find(|(c, _)| c.id == bundle_id || c.name.eq_ignore_ascii_case(bundle_id.trim()))
        {
            let res = self
                .recyclarr
                .sync_policy_config_reviewed(
                    &cfg_row.id,
                    Some(effective_dry_run),
                    false,
                    None,
                    expected,
                )
                .await?;
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let res = self
            .recyclarr
            .sync_bundle_reviewed(bundle_id, Some(effective_dry_run), expected)
            .await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn request_tracking(&self) -> Result<Option<Value>> {
        self.gate(ModuleId::Requests)?;
        tracking::snapshot(self).await.map(Some)
    }

    #[cfg(feature = "requests")]
    async fn list_requests(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let list = self.seerr.compat_request_snapshot().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_compat_request_snapshot(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let list = self.seerr.compat_request_snapshot().await?;
        let meta_map = self.seerr.list_all_request_edit_metadata().await?;
        let mut rows: Vec<Value> = Vec::with_capacity(list.len());
        for rec in list {
            let mut val =
                serde_json::to_value(&rec).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if let Some(meta) = meta_map.get(&rec.id) {
                control_seerr_ext::merge_request_edit_metadata_into_value(&mut val, meta);
            }
            rows.push(val);
        }
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "requests")]
    async fn seerr_compat_request_ids(&self) -> Result<std::collections::HashMap<String, u64>> {
        self.gate(ModuleId::Requests)?;
        let map: std::collections::HashMap<String, u64> = self
            .db
            .list_compat_id_map("seerr", "request")
            .await?
            .into_iter()
            .collect();
        for &compat_id in map.values() {
            if compat_id == 0 || compat_id > 9_007_199_254_740_991 {
                return Err(MonarrError::Internal(format!(
                    "invalid seerr compat request id {compat_id}"
                )));
            }
        }
        Ok(map)
    }

    #[cfg(feature = "requests")]
    async fn seerr_compat_user_id(&self, user_id: &str) -> Result<u64> {
        use monarr_db::rusqlite::{params, OptionalExtension};

        self.gate(ModuleId::Requests)?;
        if user_id.is_empty() || user_id.trim() != user_id || user_id.chars().any(char::is_control)
        {
            return Err(MonarrError::Parse(
                "user_id must be a non-empty exact identifier".into(),
            ));
        }

        let uid = user_id.to_string();
        let compat_id: Option<i64> = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT m.compat_id
                     FROM users u
                     JOIN compat_id_map m
                       ON m.domain = 'seerr'
                      AND m.entity_kind = 'user'
                      AND m.internal_id = u.id
                     WHERE u.id = ?1
                       AND u.enabled = 1",
                    params![uid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;

        let raw_id = compat_id
            .ok_or_else(|| MonarrError::NotFound("seerr compat user id unavailable".into()))?;
        u64::try_from(raw_id)
            .ok()
            .filter(|&id| (1..=9_007_199_254_740_991).contains(&id))
            .ok_or_else(|| MonarrError::Internal(format!("invalid seerr compat user id {raw_id}")))
    }

    #[cfg(feature = "requests")]
    async fn seerr_compat_user_request_snapshot(&self, user_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let list = self.seerr.compat_user_request_snapshot(user_id).await?;
        let meta_map = self.seerr.list_all_request_edit_metadata().await?;
        let mut rows: Vec<Value> = Vec::with_capacity(list.len());
        for rec in list {
            let mut val =
                serde_json::to_value(&rec).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if let Some(meta) = meta_map.get(&rec.id) {
                control_seerr_ext::merge_request_edit_metadata_into_value(&mut val, meta);
            }
            rows.push(val);
        }
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "requests")]
    async fn requester_suggestions(&self, user_id: &str, action: Option<Value>) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        if !is_requester_suggestions_consent_disable(action.as_ref()) {
            self.gate(ModuleId::Horizon)?;
        }
        if action.is_some() {
            self.ensure_mutations_allowed("requester_suggestions")
                .await?;
        }
        if user_id.is_empty() || user_id.trim() != user_id || user_id.chars().any(char::is_control)
        {
            return Err(MonarrError::Parse(
                "user_id must be a non-empty exact identifier".into(),
            ));
        }
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::Policy("user account unavailable or disabled".into()))?;
        if !user.enabled {
            return Err(MonarrError::Policy(
                "user account unavailable or disabled".into(),
            ));
        }
        self.seerr.requester_suggestions(&user, action).await
    }

    #[cfg(feature = "requests")]
    async fn submit_request(&self, req: Value) -> Result<Value> {
        self.cp_submit_request(req).await
    }

    #[cfg(feature = "requests")]
    async fn submit_admin_request(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.cp_submit_labeled_request(
            req,
            monarr_arr::ops::seerr::LabeledRequestQuota::AdminExempt,
        )
        .await
    }

    #[cfg(feature = "requests")]
    async fn approve_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("approve_request").await?;
        let rec = self.seerr.approve_request(request_id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn decline_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("decline_request").await?;
        let trimmed = request_id.trim();
        let rec = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid decline payload: {e}")))?;
            let id = v
                .get("id")
                .or_else(|| v.get("request_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing 'id' in decline payload".into()))?;
            let actor = v.get("actor").and_then(Value::as_str);
            let reason = v.get("reason").and_then(Value::as_str);
            self.seerr
                .decline_request_with_reason(id, actor, reason)
                .await?
        } else {
            self.seerr.decline_request(trimmed).await?
        };
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn delete_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("delete_request").await?;
        let deleted = self.seerr.delete_request(request_id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "retention")]
    async fn evaluate_retention(
        &self,
        min_unwatched_days: Option<u32>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let dry_run = dry_run.unwrap_or(true);
        if !dry_run {
            self.ensure_mutations_allowed("evaluate_retention").await?;
        }
        let rep = self
            .maintainerr
            .evaluate_retention(min_unwatched_days, Some(dry_run))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let rules = self.maintainerr.list_rules().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rule_upsert(&self, rule: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("retention_rule_upsert")?;
        self.cp_retention_rule_upsert(rule).await
    }

    #[cfg(feature = "retention")]
    async fn retention_rule_delete(&self, id: &str) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("retention_rule_delete")?;
        self.gate(ModuleId::Retention)?;
        self.ensure_mutations_allowed("retention_rule_delete")
            .await?;
        let deleted = self.maintainerr.delete_rule(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "retention")]
    async fn retention_item_exempt(&self, id: &str, exempt: bool) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("retention_item_exempt")?;
        self.gate(ModuleId::Retention)?;
        self.ensure_mutations_allowed("retention_item_exempt")
            .await?;
        self.maintainerr.set_queue_exemption(id, exempt).await
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_list(&self, status: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let rows = self.maintainerr.list_queue(status).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let dry_run = dry_run.unwrap_or(true);
        if !dry_run {
            self.ensure_mutations_allowed("retention_queue_execute")
                .await?;
        }
        self.maintainerr.execute_due_queue(Some(dry_run)).await
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_execute_reviewed(
        &self,
        dry_run: Option<bool>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let dry_run = dry_run.unwrap_or(true);
        let gate = || {
            Box::pin(self.ensure_mutations_allowed("retention_queue_execute_authority_recheck"))
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>>
        };
        if !dry_run {
            self.ensure_mutations_allowed("retention_queue_execute")
                .await?;
        }
        self.maintainerr
            .execute_due_queue_for_principal(
                Some(dry_run),
                principal,
                review_digest,
                policy_digest,
                (!dry_run)
                    .then_some(&gate as monarr_arr::ops::maintainerr::RetentionPreStageGate<'_>),
            )
            .await
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_restore(
        &self,
        operation: &str,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let dry_run = dry_run.unwrap_or(true);
        if !dry_run {
            self.ensure_mutations_allowed("retention_queue_restore")
                .await?;
        }
        self.maintainerr
            .restore_recycled(operation, Some(dry_run))
            .await
    }

    async fn record_watch_event(&self, req: Value) -> Result<Value> {
        self.cp_record_watch_event(req).await
    }

    async fn telemetry_summary(&self) -> Result<Value> {
        self.cp_telemetry_summary().await
    }

    #[cfg(feature = "notifications")]
    async fn notification_history(&self) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let h = self.notifiarr.history().await?;
        serde_json::to_value(h).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn send_test_notification(&self, req: Value) -> Result<Value> {
        self.cp_send_test_notification(req).await
    }

    #[cfg(feature = "requests")]
    async fn list_invites(&self) -> Result<Value> {
        let list = self.auth_service.list_invites().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn create_invite(&self, req: Value) -> Result<Value> {
        self.cp_create_invite(req).await
    }

    #[cfg(feature = "requests")]
    async fn redeem_invite(&self, code: &str) -> Result<Value> {
        self.ensure_mutations_allowed("redeem_invite").await?;
        let inv = self.consume_invite_code_via_auth_service(code).await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn redeem_invite_with_user(
        &self,
        code: &str,
        username: Option<&str>,
        email: Option<&str>,
    ) -> Result<Value> {
        self.cp_redeem_invite_with_user(code, username, email).await
    }

    #[cfg(feature = "live-tv")]
    async fn list_live_channels(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.list_live_channels().await
    }

    #[cfg(feature = "live-tv")]
    async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("upsert_live_channel").await?;
        self.livetv.upsert_live_channel(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_import_m3u").await?;
        self.livetv.livetv_import_m3u(m3u).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_m3u(&self) -> Result<String> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_m3u().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_xmltv(&self) -> Result<String> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_xmltv().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_status(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_status().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_sources(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_sources().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_source")
            .await?;
        self.livetv.livetv_upsert_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_source")
            .await?;
        self.livetv.livetv_delete_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_sync_source").await?;
        self.livetv.livetv_sync_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_stream_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_stream_profiles().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_stream_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_stream_profile")
            .await?;
        self.livetv.livetv_upsert_stream_profile(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_stream_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_stream_profile")
            .await?;
        self.livetv.livetv_delete_stream_profile(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_groups(&self, include_adult: bool, include_hidden: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv
            .livetv_list_groups(include_adult, include_hidden)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_group(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_group").await?;
        self.livetv.livetv_upsert_group(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_group(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_group").await?;
        self.livetv.livetv_delete_group(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_channels_page(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_channels_page(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_get_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_get_channel(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_channel")
            .await?;
        self.livetv.livetv_upsert_channel(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_channel")
            .await?;
        self.livetv.livetv_delete_channel(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_get_channel_streams(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_get_channel_streams(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_set_channel_streams(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_set_channel_streams")
            .await?;
        self.livetv
            .livetv_set_channel_streams(channel_id, req)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_streams_page(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_streams_page(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_channel_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_channel_profiles().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_channel_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_channel_profile")
            .await?;
        self.livetv.livetv_upsert_channel_profile(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_channel_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_channel_profile")
            .await?;
        self.livetv.livetv_delete_channel_profile(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_set_channel_profile_items(
        &self,
        profile_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_set_channel_profile_items")
            .await?;
        self.livetv
            .livetv_set_channel_profile_items(profile_id, req)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_rules().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_rule").await?;
        self.livetv.livetv_upsert_rule(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_rule").await?;
        self.livetv.livetv_delete_rule(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rules_preview(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_rules_preview(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_rules_apply").await?;
        self.livetv.livetv_rules_apply(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_epg_sources(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_epg_sources().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_epg_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_epg_source")
            .await?;
        self.livetv.livetv_upsert_epg_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_epg_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_epg_source")
            .await?;
        self.livetv.livetv_delete_epg_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_sync_epg_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_sync_epg_source")
            .await?;
        self.livetv.livetv_sync_epg_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_epg_channels(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_epg_channels(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_guide(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_guide(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_now(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_now(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_automatch_preview(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_automatch_preview(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_epg_automatch_apply")
            .await?;
        self.livetv.livetv_epg_automatch_apply(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_clients(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_clients().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_client(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_client")
            .await?;
        self.livetv.livetv_upsert_client(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rotate_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_rotate_client")
            .await?;
        self.livetv.livetv_rotate_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_revoke_client")
            .await?;
        self.livetv.livetv_revoke_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_client")
            .await?;
        self.livetv.livetv_delete_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_endpoints_preview(
        &self,
        client_id: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv
            .livetv_endpoints_preview(client_id, base_url)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_sessions(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_sessions().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_kick").await?;
        self.livetv.livetv_session_kick(session_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_failover")
            .await?;
        self.livetv.livetv_session_failover(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_reconnect")
            .await?;
        self.livetv.livetv_session_reconnect(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_telemetry_snapshot().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_telemetry_subscribe(&self) -> Result<tokio::sync::broadcast::Receiver<Value>> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_telemetry_subscribe().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_mappings(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_mappings(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_sync(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_sync").await?;
        self.livetv.livetv_vod_sync(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_probe_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_probe_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_onboard_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_onboard_source")
            .await?;
        self.livetv.livetv_onboard_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_mint_watch_ticket(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_mint_watch_ticket(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_list_recordings(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_dvr_list_recordings(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_schedule_recording(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_schedule_recording")
            .await?;
        self.livetv.livetv_dvr_schedule_recording(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_stop_recording(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_stop_recording")
            .await?;
        self.livetv.livetv_dvr_stop_recording(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_delete_recording(&self, id: &str, delete_file: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_delete_recording")
            .await?;
        self.livetv
            .livetv_dvr_delete_recording(id, delete_file)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_dvr_list_rules().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_upsert_rule")
            .await?;
        self.livetv.livetv_dvr_upsert_rule(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_delete_rule")
            .await?;
        self.livetv.livetv_dvr_delete_rule(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_categories(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_categories(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_series_info(&self, vod_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_series_info(vod_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_queue_download(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_queue_download")
            .await?;
        self.livetv.livetv_vod_queue_download(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_list_downloads(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_list_downloads(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_cancel_download(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_cancel_download")
            .await?;
        self.livetv.livetv_vod_cancel_download(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_delete_download(&self, id: &str, delete_file: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_delete_download")
            .await?;
        self.livetv
            .livetv_vod_delete_download(id, delete_file)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_playout_get(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_playout_get(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_playout_publish(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_playout_publish")
            .await?;
        self.livetv.livetv_playout_publish(channel_id, req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_playout_guide(&self, channel_id: &str, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_playout_guide(channel_id, query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_playout_handoff(&self, channel_id: &str, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_playout_handoff(channel_id, query).await
    }

    // -------------------------------------------------------------------------
    // Sonarr v4 & Radarr v5 fidelity surface
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-tv")]
    async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let mut detail = self.media.series_detail(item_id).await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "series_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-tv")]
    async fn tv_apply_monitoring(&self, item_id: &str, monitor_type: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("tv_apply_monitoring")
            .await?;
        self.media
            .apply_series_monitoring(item_id, monitor_type)
            .await
    }

    #[cfg(feature = "media-library")]
    async fn library_node_monitor(
        &self,
        item_id: &str,
        node_id: &str,
        monitored: bool,
    ) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "library_node_monitor")
            .await?;
        let node = self
            .media
            .set_node_monitored(item_id, node_id, monitored)
            .await?;
        serde_json::to_value(node).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let mut detail = self.media.movie_detail(item_id).await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "movie_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-movies")]
    async fn movie_update(
        &self,
        item_id: &str,
        monitored: Option<bool>,
        quality_profile_id: Option<i64>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_update").await?;
        let mut detail = self
            .media
            .movie_update(item_id, monitored, quality_profile_id)
            .await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "movie_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collections_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let rows = self.db.list_movie_collections().await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn interactive_search(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let source = req
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("legacy")
            .to_owned();
        let parsed: monarr_media::sonarr_radarr::InteractiveSearchRequest = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid interactive_search payload: {e}"))
            })?
        };
        #[cfg(feature = "media-feeds")]
        let local_edition = matches!(source.as_str(), "youtube" | "both")
            && self.gate(ModuleId::MediaFeeds).is_ok()
            && self
                .youtube_edition_released(item_id, parsed.node_id.as_deref(), parsed.season)
                .await?;
        #[cfg(not(feature = "media-feeds"))]
        let local_edition = false;
        if source == "youtube" || source == "special_title" || local_edition {
            if !local_edition {
                self.media
                    .ensure_search_released(item_id, parsed.node_id.as_deref(), parsed.season)
                    .await?;
            }
            let item = self
                .db
                .get_catalog_item(item_id)
                .await?
                .ok_or_else(|| MonarrError::NotFound("Title not found".into()))?;
            if !matches!(
                item.kind,
                MediaKind::Tv | MediaKind::Movie | MediaKind::ChannelFeed
            ) {
                return Err(MonarrError::Policy(
                    "This search source only supports movies and TV.".into(),
                ));
            }
            let target = if let Some(nid) = &parsed.node_id {
                Some(
                    self.db
                        .list_catalog_nodes(item_id)
                        .await?
                        .into_iter()
                        .find(|n| n.id == *nid)
                        .ok_or_else(|| MonarrError::NotFound("Episode no longer exists".into()))?,
                )
            } else {
                None
            };
            if target
                .as_ref()
                .is_some_and(|n| n.node_kind == monarr_core::CatalogNodeKind::Event)
            {
                return Err(MonarrError::Policy(
                    "Use the event replay search for this selection.".into(),
                ));
            }
            let mut query = item.title.clone();
            if let Some(t) = &target {
                if t.title
                    .to_lowercase()
                    .starts_with(&item.title.to_lowercase())
                {
                    query = t.title.clone();
                } else if !t.title.trim().is_empty() {
                    query.push(' ');
                    query.push_str(&t.title);
                }
            }
            if source == "special_title" {
                let Some(t) = target.filter(|n| {
                    n.node_kind == monarr_core::CatalogNodeKind::Episode
                        && n.index_number == Some(0)
                }) else {
                    return Err(MonarrError::Policy(
                        "Select an individual special first.".into(),
                    ));
                };
                return self.media.search_special_listing(&item, &t, query).await;
            }
            #[cfg(not(feature = "media-feeds"))]
            return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds));
            #[cfg(feature = "media-feeds")]
            {
                self.gate(ModuleId::MediaFeeds)?;
                if let Some(terms) = parsed
                    .query
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if terms.to_lowercase().starts_with(&item.title.to_lowercase()) {
                        query = terms.to_owned();
                    } else {
                        query.push(' ');
                        query.push_str(terms);
                    }
                }
                let videos = tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    self.youtube.search_youtube_candidates(&item, &query, 8),
                )
                .await
                .map_err(|_| {
                    MonarrError::Network("YouTube timed out. Try again later.".into())
                })??;
                let mut result = json!({"source":"youtube","query":query,"youtube_candidates":Self::interactive_videos(videos),"results":[]});
                if source == "both" {
                    result["errors"] = json!({"Indexers": "Waiting for episode dates for this edition. Only YouTube was searched."});
                }
                return Ok(result);
            }
        }
        if source == "both" {
            self.gate(ModuleId::MediaFeeds)?;
        }
        if source != "legacy" && source != "releases" && source != "both" {
            return Err(MonarrError::Parse("Unknown search source".into()));
        }
        #[cfg(feature = "media-feeds")]
        let include_youtube =
            source == "both" || (source == "legacy" && parsed.include_youtube.unwrap_or(false));
        #[cfg(feature = "media-feeds")]
        let custom_query = parsed.query.clone();
        #[cfg(feature = "media-feeds")]
        let node_id = parsed.node_id.clone();
        #[cfg_attr(not(feature = "media-feeds"), allow(unused_mut))]
        let mut report = self.media.interactive_search(item_id, parsed).await?;
        #[cfg(feature = "media-feeds")]
        if self.gate(ModuleId::MediaFeeds).is_ok()
            && include_youtube
            && !report.item.kind.is_restricted()
            && matches!(report.item.kind, MediaKind::Tv | MediaKind::Movie)
        {
            let target_node = if let Some(ref nid) = node_id {
                self.db
                    .list_catalog_nodes(item_id)
                    .await
                    .ok()
                    .and_then(|nodes| nodes.into_iter().find(|n| &n.id == nid))
            } else {
                None
            };
            if should_lookup_interactive_youtube_fallback(
                self.gate(ModuleId::MediaFeeds).is_ok(),
                include_youtube,
                report.item.kind,
                target_node.as_ref().map(|n| n.node_kind),
            ) {
                let mut yt_q = custom_query
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| report.item.title.clone());
                if custom_query.is_none() {
                    if let Some(ref node) = target_node {
                        if !node.title.trim().is_empty()
                            && !node.title.eq_ignore_ascii_case(&report.item.title)
                        {
                            yt_q = format!("{} {}", report.item.title, node.title);
                        }
                    }
                }
                if source == "both" {
                    if !yt_q
                        .to_lowercase()
                        .starts_with(&report.item.title.to_lowercase())
                    {
                        yt_q = format!("{} {yt_q}", report.item.title);
                    }
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(20),
                        self.youtube
                            .search_youtube_candidates(&report.item, &yt_q, 8),
                    )
                    .await
                    {
                        Ok(Ok(rows)) => report.youtube_candidates = Self::interactive_videos(rows),
                        Ok(Err(e)) => {
                            report.errors.insert("YouTube".into(), e.to_string());
                        }
                        Err(_) => {
                            report
                                .errors
                                .insert("YouTube".into(), "Timed out. Try again later.".into());
                        }
                    }
                } else {
                    report.youtube_candidates = self
                        .fetch_interactive_youtube_fallback(&report.item, &yt_q)
                        .await;
                }
            }
        }
        let mut output =
            serde_json::to_value(&report).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(rows) = output["results"].as_array_mut() {
            for (value, row) in rows.iter_mut().zip(&report.results) {
                value["can_override"] = json!(
                    !monarr_db::CatalogCoverage::supports(report.item.kind)
                        && row.override_allowed()
                );
            }
        }
        Ok(output)
    }

    #[cfg(feature = "media-library")]
    async fn wanted_missing(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.cp_wanted_missing(kind).await
    }

    #[cfg(feature = "media-library")]
    async fn wanted_cutoff(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_cutoff(kind).await?;
        deduplicate_wanted_payload(&mut val);
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_search(
        &self,
        kind: monarr_core::MediaKind,
        cutoff: bool,
        limit: usize,
        preview_only: bool,
        after: Option<String>,
    ) -> Result<Value> {
        self.wanted_search_with_selection(kind, cutoff, limit, preview_only, after, None)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_search_with_selection(
        &self,
        kind: monarr_core::MediaKind,
        cutoff: bool,
        limit: usize,
        preview_only: bool,
        after: Option<String>,
        expected_selection_revision: Option<String>,
    ) -> Result<Value> {
        match kind {
            MediaKind::Tv => {
                #[cfg(not(feature = "media-tv"))]
                return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv));
                #[cfg(feature = "media-tv")]
                self.gate(ModuleId::MediaTv)?;
            }
            MediaKind::Movie => {
                #[cfg(not(feature = "media-movies"))]
                return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies));
                #[cfg(feature = "media-movies")]
                self.gate(ModuleId::MediaMovies)?;
            }
            _ => {
                return Err(MonarrError::Parse(format!(
                    "unsupported wanted_search kind: {}",
                    kind.as_str()
                )));
            }
        }
        if !(1..=25).contains(&limit) {
            return Err(MonarrError::Parse(
                "wanted_search limit must be between 1 and 25".into(),
            ));
        }
        if let Some(ref cursor) = after {
            if cursor.is_empty()
                || cursor.trim() != cursor
                || cursor.len() > 512
                || cursor.chars().any(char::is_control)
            {
                return Err(MonarrError::Parse(
                    "after must be a non-empty bounded opaque cursor without control characters or surrounding whitespace".into(),
                ));
            }
        }
        if let Some(ref expected) = expected_selection_revision {
            if preview_only {
                return Err(MonarrError::Parse(
                    "expected_selection_revision is only allowed when preview_only is false".into(),
                ));
            }
            if !is_valid_selection_revision(expected) {
                return Err(MonarrError::Parse(
                    "expected_selection_revision must be 64 lowercase hex characters".into(),
                ));
            }
        }
        if !preview_only {
            self.ensure_mutations_allowed_for_kind(kind, "wanted_search")
                .await?;
        }
        self.media
            .wanted_search_with_selection(
                kind,
                cutoff,
                limit,
                preview_only,
                after,
                expected_selection_revision,
            )
            .await
    }

    #[cfg(feature = "media-library")]
    async fn wanted_unreleased(
        &self,
        kind: Option<monarr_core::MediaKind>,
        stage: Option<&str>,
    ) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_unreleased(kind, stage).await?;
        deduplicate_wanted_payload(&mut val);
        Ok(val)
    }

    #[cfg(feature = "media-library")]
    async fn activity_queue(&self) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.media.list_activity_queue().await
    }

    async fn activity_records(
        &self,
        blocked: bool,
        offset: u32,
        search: &str,
        indexer: &str,
    ) -> Result<Value> {
        self.gate_media_kind(None)?;
        let mut page = self
            .db
            .activity_records(blocked, offset, search, indexer)
            .await?;
        if page["records"].as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            enrich_indexer_rows(
                &mut page["records"],
                &build_indexer_display_map(&report),
                "indexer_id",
            );
        }
        Ok(page)
    }

    async fn activity_history(&self, item_id: Option<&str>, limit: usize) -> Result<Value> {
        if let Some(id) = item_id {
            self.gate_catalog_item(id).await?;
        } else {
            self.gate_media_kind(None)?;
        }
        let rows = self
            .db
            .list_recent_grab_history(item_id, limit.clamp(1, 500))
            .await?;
        let mut val =
            serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if val.as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            let map = build_indexer_display_map(&report);
            enrich_indexer_rows(&mut val, &map, "indexer_id");
        }
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn video_history(
        &self,
        kind: monarr_core::MediaKind,
        query: monarr_core::VideoHistoryQuery,
    ) -> Result<Value> {
        match kind {
            MediaKind::Tv => {
                #[cfg(not(feature = "media-tv"))]
                return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv));
                #[cfg(feature = "media-tv")]
                self.gate(ModuleId::MediaTv)?;
            }
            MediaKind::Movie => {
                #[cfg(not(feature = "media-movies"))]
                return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies));
                #[cfg(feature = "media-movies")]
                self.gate(ModuleId::MediaMovies)?;
            }
            _ => {
                return Err(MonarrError::Parse(format!(
                    "unsupported video_history kind: {}",
                    kind.as_str()
                )));
            }
        }
        self.media.video_history(kind, query).await
    }

    async fn blocklist_list(&self, item_id: Option<&str>) -> Result<Value> {
        if let Some(id) = item_id {
            self.gate_catalog_item(id).await?;
        } else {
            self.gate_media_kind(None)?;
        }
        let rows = self.db.list_blocklist_entries(item_id).await?;
        let mut val =
            serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if val.as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            let map = build_indexer_display_map(&report);
            enrich_indexer_rows(&mut val, &map, "indexer");
        }
        Ok(val)
    }

    async fn blocklist_remove(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        let entry = self.db.get_blocklist_entry(id).await?;
        if let Some(item_id) = entry.as_ref().and_then(|e| e.catalog_item_id.as_ref()) {
            self.gate_catalog_item(item_id).await?;
            self.ensure_item_mutations_allowed(item_id, "blocklist_remove")
                .await?;
        } else {
            self.ensure_mutations_allowed("blocklist_remove").await?;
        }
        let deleted = self.db.delete_blocklist_entry(id).await?;
        let still_blocked = if let Some(row) = entry {
            self.db
                .is_release_blocklisted(row.info_hash.as_deref(), &row.source_title)
                .await
                .ok()
        } else {
            None
        };
        Ok(serde_json::json!({ "deleted": deleted, "id": id, "still_blocked": still_blocked }))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-illustrated"
    ))]
    async fn calendar_events(
        &self,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Value> {
        self.cp_calendar_events(start, end, include_unmonitored, horizon_overlay)
            .await
    }

    #[cfg(feature = "media-library")]
    async fn rename_preview(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.media.preview_rename(item_id).await
    }

    #[cfg(feature = "media-library")]
    async fn rename_apply(&self, item_id: &str, dry_run: bool) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        if !dry_run {
            self.ensure_item_mutations_allowed(item_id, "rename_apply")
                .await?;
        }
        self.media.apply_rename(item_id, dry_run).await
    }

    async fn quality_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        monarr_scoring::trash_sync::list_editable_quality_profiles(&self.db, kind).await
    }

    async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
        self.cp_quality_profile_upsert(req).await
    }

    async fn custom_formats_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_custom_formats(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
        self.cp_custom_format_upsert(req).await
    }

    async fn delay_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_delay_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn release_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_release_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn naming_config_get(&self, kind: monarr_core::MediaKind) -> Result<Value> {
        self.gate(kind.catalog_module()?)?;
        if let Some(cfg) = self.db.get_naming_config(kind).await? {
            return Ok(cfg);
        }
        match kind {
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            monarr_core::MediaKind::Tv => {
                serde_json::to_value(self.media.load_sonarr_naming().await)
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
            monarr_core::MediaKind::Tv => {
                serde_json::to_value(monarr_scoring::SonarrNamingConfig::default())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            monarr_core::MediaKind::Movie => {
                serde_json::to_value(self.media.load_radarr_naming().await)
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
            monarr_core::MediaKind::Movie => {
                serde_json::to_value(monarr_scoring::RadarrNamingConfig::default())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            monarr_core::MediaKind::Music => {
                serde_json::to_value(monarr_scoring::MusicNamingConfig::default())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            monarr_core::MediaKind::Book => {
                serde_json::to_value(monarr_scoring::BookNamingConfig::default())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            monarr_core::MediaKind::Audiobook => {
                serde_json::to_value(monarr_scoring::AudiobookNamingConfig::default())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            monarr_core::MediaKind::Comic => {
                serde_json::to_value(monarr_scoring::IllustratedNamingConfig::default_comic())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            monarr_core::MediaKind::Manga => {
                serde_json::to_value(monarr_scoring::IllustratedNamingConfig::default_manga())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            monarr_core::MediaKind::ChannelFeed => {
                serde_json::to_value(monarr_scoring::FeedNamingConfig::default())
                    .map_err(|e| MonarrError::Internal(e.to_string()))
            }
            _ => Ok(serde_json::json!({})),
        }
    }

    async fn naming_config_set(&self, kind: monarr_core::MediaKind, req: Value) -> Result<Value> {
        self.gate(kind.catalog_module()?)?;
        self.ensure_mutations_allowed_for_kind(kind, "naming_config_set")
            .await?;
        let normalized = match kind {
            monarr_core::MediaKind::Tv => {
                let cfg = monarr_scoring::SonarrNamingConfig::from_canonical_or_arr_json(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Movie => {
                let cfg = monarr_scoring::RadarrNamingConfig::from_canonical_or_arr_json(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Music => {
                let cfg = monarr_scoring::MusicNamingConfig::from_json_lossy(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Book => {
                let cfg = monarr_scoring::BookNamingConfig::from_json_lossy(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Audiobook => {
                let cfg = monarr_scoring::AudiobookNamingConfig::from_json_lossy(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Comic => {
                let cfg = monarr_scoring::IllustratedNamingConfig::from_json_lossy(&req, false)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Manga => {
                let cfg = monarr_scoring::IllustratedNamingConfig::from_json_lossy(&req, true)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::ChannelFeed => {
                let cfg = monarr_scoring::FeedNamingConfig::from_json_lossy(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            _ => req,
        };
        self.db.upsert_naming_config(kind, &normalized).await?;
        Ok(normalized)
    }

    #[cfg(feature = "horizon")]
    async fn horizon_status(&self) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let st = self.horizon.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_next(&self, query: Value) -> Result<Value> {
        self.cp_horizon_next(query).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_conflicts(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let items = self.horizon.list_conflicts(status, limit).await?;
        Ok(json!({ "count": items.len(), "items": items }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_sync(&self, sources: Option<Vec<String>>) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_sync").await?;
        let rep = self.horizon.sync_all(sources).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_curate(
        &self,
        dry_run: bool,
        limit: Option<usize>,
        backend_override: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        if !dry_run {
            self.ensure_mutations_allowed("horizon_curate").await?;
        }
        let rep = self
            .horizon
            .curate_open_conflicts(dry_run, limit, backend_override)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_resolve_conflict(&self, conflict_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_resolve_conflict")
            .await?;
        let parsed: ResolveConflictInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid resolve payload: {e}")))?;
        let updated = self
            .horizon
            .resolve_conflict_human(conflict_id, parsed)
            .await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_audit(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let rows = self.horizon.audit_log(limit).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_recent(&self, query: Value) -> Result<Value> {
        self.cp_horizon_recent(query).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_premieres(&self, query: Value) -> Result<Value> {
        self.cp_horizon_premieres(query).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_track_title(&self, title_id: &str) -> Result<Value> {
        self.cp_horizon_track_title(title_id).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_set_title_state(&self, title_id: &str, state: &str) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_set_title_state")
            .await?;
        self.horizon
            .set_title_curation_state(title_id, state)
            .await?;
        Ok(json!({ "ok": true, "title_id": title_id, "curation_state": state }))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let effective_dry = match dry_run {
            Some(v) => v,
            None => self.config.read().await.media.tv_automation_dry_run,
        };
        if !effective_dry {
            self.ensure_tv_mutations_allowed("tv_rss_sync").await?;
        }
        let rep = self.media.run_tv_rss_sync_cycle(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("tv_refresh_metadata")
            .await?;
        self.media.refresh_tv_series_metadata(item_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_lookup(&self, term: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_lookup(term).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_list(&self, tvdb_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_series_list(tvdb_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_series_get(id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_add")
            .await?;
        self.media.sonarr_compat_series_add(body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_update")
            .await?;
        self.media.sonarr_compat_series_update(id, body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_delete")
            .await?;
        self.media
            .sonarr_compat_series_delete(id, delete_files, add_import_exclusion)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episodes(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let rows = self
            .media
            .sonarr_compat_episodes(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episodes_stream(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        self.gate(ModuleId::MediaTv)?;
        self.media
            .sonarr_compat_episodes_stream(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_episode_update")
            .await?;
        self.media.sonarr_compat_episode_update(id, body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_files(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let rows = self
            .media
            .sonarr_compat_episode_files(series_id, file_ids)
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_files_stream(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        self.gate(ModuleId::MediaTv)?;
        self.media
            .sonarr_compat_episode_files_stream(series_id, file_ids)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        self.cp_sonarr_compat_episode_file_update_batch(updates)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_episode_file_delete")
            .await?;
        self.media.sonarr_compat_episode_file_delete(file_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_root_folders().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_quality_profiles().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_tags(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_tags().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_tag_create(&self, label: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_tag_create")
            .await?;
        self.media.sonarr_compat_tag_create(label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_tags(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_create")
            .await?;
        self.media.arr_compat_tag_create(domain, label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_update(&self, domain: &str, id: u64, label: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_update")
            .await?;
        self.media.arr_compat_tag_update(domain, id, label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_delete")
            .await?;
        self.media.arr_compat_tag_delete(domain, id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_command(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_command")
            .await?;
        self.media.sonarr_compat_execute_command(&body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_release_push(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_release_push")
            .await?;
        self.media.sonarr_compat_release_push(body).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_queue_delete(
        &self,
        kind: MediaKind,
        queue_id: u64,
        remove_from_client: bool,
        blocklist: bool,
        skip_redownload: bool,
    ) -> Result<Value> {
        self.gate(kind.catalog_module()?)?;
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_queue_delete")
            .await?;
        #[cfg(not(feature = "media-movies"))]
        let _ = skip_redownload;
        let result = match kind {
            #[cfg(feature = "media-tv")]
            MediaKind::Tv => {
                self.media
                    .sonarr_compat_queue_delete(queue_id, remove_from_client, blocklist)
                    .await
            }
            #[cfg(feature = "media-movies")]
            MediaKind::Movie => {
                self.media
                    .radarr_compat_queue_delete(
                        queue_id,
                        remove_from_client,
                        blocklist,
                        skip_redownload,
                    )
                    .await
            }
            _ => Err(MonarrError::Policy("unsupported queue domain".into())),
        };
        self.globe_inputs_cache.invalidate();
        result
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_queue(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_queue().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_history(page_size).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_wanted(cutoff, page_size).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let effective_dry = match dry_run {
            Some(v) => v,
            None => self.config.read().await.media.movie_automation_dry_run,
        };
        if !effective_dry {
            self.ensure_movie_mutations_allowed("movie_rss_sync")
                .await?;
        }
        let rep = self.media.run_movie_rss_sync_cycle(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_refresh_metadata")
            .await?;
        self.media.refresh_movie_metadata(item_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collection_update(&self, id: &str, monitored: bool) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_collection_update")
            .await?;
        self.media.update_movie_collection(id, monitored).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collection_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_collection_delete")
            .await?;
        self.media.delete_movie_collection(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusions_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let rows = self.media.list_movie_exclusions().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let tmdb_val = parse_exclusion_tmdb_id(&row.external_id);
            let mut val =
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("tmdb_id".to_string(), tmdb_val);
            }
            out.push(val);
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusion_add(&self, body: Value) -> Result<Value> {
        self.cp_movie_exclusion_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusion_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_exclusion_delete")
            .await?;
        let deleted = self.media.delete_movie_exclusion(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "media-library")]
    async fn quality_definitions_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let target_kind = kind.unwrap_or(MediaKind::Movie);
        self.media.arr_compat_quality_definitions(target_kind).await
    }

    #[cfg(feature = "media-library")]
    async fn quality_definition_upsert(&self, body: Value) -> Result<Value> {
        let kind = body
            .get("kind")
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
            .unwrap_or(MediaKind::Movie);
        self.gate_media_kind(Some(kind))?;
        self.ensure_mutations_allowed_for_kind(kind, "quality_definition_upsert")
            .await?;
        let row = self
            .media
            .arr_compat_quality_definition_upsert(kind, body)
            .await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn manual_import_preview(&self, folder: &str, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        self.media
            .manual_import_preview(std::path::Path::new(folder), kind)
            .await
    }

    #[cfg(feature = "media-library")]
    async fn manual_import_execute(&self, body: Value) -> Result<Value> {
        self.cp_manual_import_execute(body).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_commands_list(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_backups_list(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_backups_list(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_command_get(domain, id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = if domain == "radarr" {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_command_execute")
            .await?;
        self.media.arr_compat_command_execute(domain, body).await
    }

    #[cfg(feature = "media-library")]
    async fn arr_compat_quality_definitions(&self, kind: MediaKind) -> Result<Value> {
        self.gate(kind.catalog_module()?)?;
        self.media.arr_compat_quality_definitions(kind).await
    }

    #[cfg(feature = "media-library")]
    async fn arr_compat_custom_formats(&self, kind: MediaKind) -> Result<Value> {
        self.gate(kind.catalog_module()?)?;
        self.media.arr_compat_custom_formats(kind).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_lookup(
        &self,
        term: &str,
        tmdb_id: Option<u64>,
        imdb_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .radarr_compat_lookup(term, tmdb_id, imdb_id)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_movie_list(tmdb_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_movie_get(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_add")
            .await?;
        self.media.radarr_compat_movie_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_update")
            .await?;
        self.media.radarr_compat_movie_update(id, body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_delete")
            .await?;
        self.media
            .radarr_compat_movie_delete(id, delete_files, add_import_exclusion)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_files(
        &self,
        movie_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .radarr_compat_movie_files(movie_id, file_ids)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        self.cp_radarr_compat_movie_file_update_batch(updates).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_file_delete")
            .await?;
        self.media.radarr_compat_movie_file_delete(file_id).await
    }

    #[cfg(feature = "media-music")]
    async fn lidarr_compat_track_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        self.cp_lidarr_compat_track_file_update_batch(updates).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music"
    ))]
    async fn arr_compat_custom_filters(
        &self,
        domain: &str,
        principal: &str,
        op: Value,
    ) -> Result<Value> {
        self.cp_arr_compat_custom_filters(domain, principal, op)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_collections(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_collections().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_collection_update")
            .await?;
        self.media.radarr_compat_collection_update(id, body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_exclusions_list().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_exclusion_add")
            .await?;
        self.media.radarr_compat_exclusion_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_exclusion_delete")
            .await?;
        self.media.radarr_compat_exclusion_delete(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_root_folders(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.arr_compat_root_folders(MediaKind::Movie).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .arr_compat_quality_profiles(MediaKind::Movie)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_release_push(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_release_push")
            .await?;
        self.media.radarr_compat_release_push(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_queue(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_queue().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .arr_compat_history(MediaKind::Movie, page_size)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_wanted(cutoff, page_size).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_calendar(
        &self,
        start: Option<String>,
        end: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let parse_opt = |s: Option<String>| {
            s.as_deref().and_then(|raw| {
                chrono::DateTime::parse_from_rfc3339(raw)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc))
            })
        };
        self.media
            .radarr_compat_calendar(parse_opt(start), parse_opt(end))
            .await
    }

    #[cfg(feature = "media-music")]
    async fn music_catalog_snapshot(&self, artist_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        monarr_arr::domains::music::catalog_api::music_catalog_snapshot(&self.db, artist_id).await
    }

    #[cfg(feature = "media-music")]
    async fn lidarr_history(&self, query: monarr_core::LidarrHistoryQuery) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        monarr_arr::domains::music::catalog_api::music_history_records(&self.db, query).await
    }

    #[cfg(feature = "media-music")]
    async fn lidarr_command_list(&self) -> Result<Value> {
        self.cp_lidarr_command_list().await
    }

    #[cfg(feature = "media-music")]
    async fn lidarr_command_get(&self, id: u64) -> Result<Value> {
        self.cp_lidarr_command_get(id).await
    }

    #[cfg(feature = "media-music")]
    async fn lidarr_command_execute(
        &self,
        body: Value,
        idempotency_key: Option<String>,
    ) -> Result<Value> {
        self.cp_lidarr_command_execute(body, idempotency_key).await
    }

    async fn email_status(&self) -> Result<Value> {
        let cfg = self.config.read().await;
        Ok(crate::email::redacted_email_status(&cfg.email))
    }

    async fn email_configure(&self, body: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("email_configure")?;
        self.ensure_mutations_allowed("email_configure").await?;
        let next = {
            let guard = self.config.read().await;
            crate::email::merge_email_config(&guard.email, &body)?
        };
        crate::email::save_email_config_to_db_with_vault(&self.db, &self.vault, &next).await?;
        let status = crate::email::redacted_email_status(&next);
        self.config.write().await.email = next;
        Ok(status)
    }

    async fn email_provision_muddlemail(&self, body: Value) -> Result<Value> {
        let _mutation_guard =
            self.try_acquire_transition_read_gate("email_provision_muddlemail")?;
        self.ensure_mutations_allowed("email_provision_muddlemail")
            .await?;
        let prev = self.config.read().await.email.clone();
        let report = crate::email::provision_with_muddlemail(&prev, &body).await?;
        crate::email::save_email_config_to_db_with_vault(&self.db, &self.vault, &report.config)
            .await?;
        self.config.write().await.email = report.config;
        Ok(report.details)
    }

    async fn email_test(&self) -> Result<Value> {
        let email_cfg = self.config.read().await.email.clone();
        crate::email::test_email_connection(&email_cfg).await
    }

    async fn email_send(&self, body: Value) -> Result<Value> {
        self.cp_email_send(body).await
    }

    #[cfg(feature = "racer")]
    async fn racer_status(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let mut st = self.racer.status_snapshot();
        let module_enabled = self.config.read().await.modules.is_enabled(ModuleId::Racer);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("module_enabled".to_string(), json!(module_enabled));
        }
        Ok(st)
    }

    #[cfg(feature = "racer")]
    async fn list_racer_filters(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let rows = self.db.list_racer_filters().await?;
        let active = self.racer.current_filters();
        Ok(json!({ "filters": rows, "active_filters": active }))
    }

    #[cfg(feature = "racer")]
    async fn upsert_racer_filter(&self, body: Value) -> Result<Value> {
        self.cp_upsert_racer_filter(body).await
    }

    #[cfg(feature = "racer")]
    async fn delete_racer_filter(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("delete_racer_filter").await?;
        let deleted = self.db.delete_racer_filter(id).await?;
        let all_rows = self.db.list_racer_filters().await?;
        let active: Vec<monarr_core::config::RacerFilterConfig> = all_rows
            .iter()
            .filter_map(|r| {
                serde_json::from_value::<monarr_core::config::RacerFilterConfig>(
                    r.filter_json.clone(),
                )
                .ok()
                .map(|mut fc| {
                    fc.name = r.name.clone();
                    fc.enabled = r.enabled;
                    fc
                })
            })
            .collect();
        self.racer.set_filters(active);
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_release_metrics(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.tv_release_metrics().await
    }

    async fn onboarding_status(&self) -> Result<Value> {
        self.cp_onboarding_status().await
    }

    async fn onboarding_configure_irc_bridge(&self, body: Value) -> Result<Value> {
        let _mutation_guard =
            self.try_acquire_transition_read_gate("onboarding_configure_irc_bridge")?;
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("onboarding_configure_irc_bridge")
            .await?;
        let next = {
            let guard = self.config.read().await;
            crate::email::merge_irc_bridge_config(&guard.racer.irc_bridge, &body)?
        };
        crate::email::save_irc_bridge_config_to_db_with_vault(&self.db, &self.vault, &next).await?;
        let status = crate::email::redacted_irc_bridge_status(&next);
        self.config.write().await.racer.irc_bridge = next.clone();
        let test = match crate::email::test_irc_bridge_connection(&next).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        Ok(json!({
            "ok": true,
            "config": status,
            "test": test,
        }))
    }

    async fn onboarding_provision_irc_bridge(&self, body: Value) -> Result<Value> {
        let _mutation_guard =
            self.try_acquire_transition_read_gate("onboarding_provision_irc_bridge")?;
        self.cp_onboarding_provision_irc_bridge(body).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_status(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let mut st = self.youtube.status().await?;
        let module_enabled = self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaFeeds);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("module_enabled".to_string(), json!(module_enabled));
        }
        Ok(st)
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_config_save(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_config_save")
            .await?;
        let parsed: monarr_arr::domains::youtube::OAuthConfigSaveReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid oauth config payload: {e}")))?;
        self.youtube.save_oauth_config(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_device_start(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_device_start")
            .await?;
        self.youtube.start_device_auth().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_device_poll(&self, device_code: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_device_poll")
            .await?;
        self.youtube.poll_device_auth(device_code).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_web_start(&self, redirect_uri: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_web_start")
            .await?;
        self.youtube.start_web_oauth(redirect_uri).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_web_callback")
            .await?;
        self.youtube.complete_web_oauth(code, state).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_disconnect(&self, account_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_disconnect")
            .await?;
        self.youtube.disconnect_oauth(account_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_sync_subscriptions(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_sync_subscriptions")
            .await?;
        self.youtube.sync_oauth_subscriptions().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_import_takeout(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_import_takeout")
            .await?;
        let parsed: monarr_arr::domains::youtube::TakeoutImportReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid takeout import payload: {e}")))?;
        self.youtube.import_takeout_subscriptions(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_sync_cookies_subscriptions(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(
            MediaKind::ChannelFeed,
            "youtube_sync_cookies_subscriptions",
        )
        .await?;
        let parsed: monarr_arr::domains::youtube::CookiesSyncReq = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid cookies sync payload: {e}")))?
        };
        self.youtube.sync_subscriptions_from_cookies(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let q = query.get("q").and_then(Value::as_str);
        let download_enabled = query.get("download_enabled").and_then(Value::as_bool);
        let source = query.get("source").and_then(Value::as_str);
        let bucket_id = query
            .get("bucket_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(200);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        let mut res = self
            .youtube
            .list_channels(q, download_enabled, source, limit, offset)
            .await?;
        if let Some(bf) = bucket_id {
            if let Some(arr) = res.get_mut("items").and_then(Value::as_array_mut) {
                arr.retain(|it| it.get("bucket_id").and_then(Value::as_str) == Some(bf));
                let len = arr.len();
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("count".to_string(), json!(len));
                    obj.insert("total".to_string(), json!(len));
                }
            }
        }
        Ok(res)
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_add(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_add").await?;
        let parsed: monarr_arr::domains::youtube::AddChannelReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid add channel payload: {e}")))?;
        self.youtube.add_channel(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_update(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_update")
            .await?;
        let patch: monarr_db::youtube::YouTubeChannelPatch = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid channel patch payload: {e}")))?;
        let updated = self.youtube.update_channel(channel_id, patch).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
        self.cp_youtube_channels_bulk_select(req).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_poll(
        &self,
        channel_id: Option<&str>,
        backfill_limit: Option<usize>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_poll")
            .await?;
        match channel_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(cid) => self.youtube.poll_channel(cid, backfill_limit).await,
            None => self.youtube.poll_enabled_channels().await,
        }
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_grab_all(&self, channel_id: &str, req: Value) -> Result<Value> {
        let authorize = || async {
            self.gate(ModuleId::MediaFeeds)?;
            self.ensure_mutations_allowed_for_kind(
                MediaKind::ChannelFeed,
                "youtube_channel_grab_all",
            )
            .await
        };
        authorize().await?;
        self.youtube
            .grab_channel_uploads(
                channel_id,
                req.get("title").and_then(Value::as_str),
                req.get("bucket_id").and_then(Value::as_str),
                authorize,
            )
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_delete(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_delete")
            .await?;
        self.youtube.delete_channel(channel_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_videos_list(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let channel_id = query.get("channel_id").and_then(Value::as_str);
        let status = query.get("status").and_then(Value::as_str);
        let q = query.get("q").and_then(Value::as_str);
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(100);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        let mut result = self
            .youtube
            .list_videos(channel_id, status, q, limit, offset)
            .await?;
        checked::annotate_files(&self.db, &mut result, "items", None).await?;
        Ok(result)
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_channel(&self, video_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.youtube.video_channel(video_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_video_grab").await?;
        let parsed: monarr_arr::domains::youtube::GrabVideoReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid grab payload: {e}")))?;
        if let Some(item_id) = parsed.catalog_item_id.as_deref() {
            self.gate_catalog_item(item_id).await?;
        }
        self.youtube.grab_video_or_url(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_action(&self, video_id: &str, action: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        match classify_feed_action_gate(action) {
            FeedActionGate::ReadOnly => self.youtube.video_action(video_id, action).await,
            FeedActionGate::Preview => {
                self.youtube
                    .video_action_with_auth(video_id, action, || {
                        self.ensure_mutations_allowed("youtube_video_restore")
                    })
                    .await
            }
            FeedActionGate::Mutating => {
                self.ensure_mutations_allowed("youtube_video_action")
                    .await?;
                self.youtube
                    .video_action_with_auth(video_id, action, || {
                        self.ensure_mutations_allowed("youtube_video_restore")
                    })
                    .await
            }
        }
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_process_queue(&self, max_items: Option<usize>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_process_queue")
            .await?;
        self.youtube
            .process_queue_batch(max_items.unwrap_or(8))
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_search_wanted(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let query = req
            .get("query")
            .or_else(|| req.get("q"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing search 'query'".into()))?;
        let limit = req
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(8)
            .clamp(1, 10);
        let id = req
            .get("catalog_item_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| MonarrError::Parse("Missing 'catalog_item_id'.".into()))?;
        let item = self
            .db
            .get_catalog_item(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("Title not found".into()))?;
        if !matches!(item.kind, MediaKind::Tv | MediaKind::Movie) {
            return Err(MonarrError::Policy("Select a movie or TV episode.".into()));
        }
        self.gate_media_kind(Some(item.kind))?;
        #[cfg(feature = "media-library")]
        {
            let node = req.get("node_id").and_then(Value::as_str);
            if !self.youtube_edition_released(id, node, None).await? {
                self.media.ensure_search_released(id, node, None).await?;
            }
        }
        let candidates = self
            .youtube
            .search_youtube_candidates(&item, query, limit)
            .await?;
        Ok(json!({ "candidates": candidates }))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_grab_wanted(&self, req: Value) -> Result<Value> {
        self.cp_youtube_grab_wanted(req).await
    }

    async fn secrets_list(&self) -> Result<Value> {
        self.cp_secrets_list().await
    }

    async fn secrets_set(&self, key: &str, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("secrets_set")?;
        self.cp_secrets_set(key, req).await
    }

    async fn secrets_delete(&self, key: &str) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("secrets_delete")?;
        self.ensure_mutations_allowed("secrets_delete").await?;
        self.cp_secrets_delete(key).await
    }

    async fn secrets_test(&self, key: &str) -> Result<Value> {
        let key = validate_secret_key(key)?;
        let verify_result = self.check_credential(&key).await?;
        let ok = verify_result
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut resp = json!({
            "key": key,
            "ok": ok,
            "status": verify_result["status"],
            "status_detail": verify_result["status_detail"],
            "tested_at": verify_result["tested_at"],
            "message": verify_result.get("message").cloned().unwrap_or(Value::Null),
            "error": verify_result.get("error").cloned().unwrap_or(Value::Null),
            "verify_result": verify_result,
        });
        if let Some(ev) = resp["verify_result"]
            .get("evidence")
            .filter(|v| v.is_object())
            .cloned()
        {
            resp["evidence"] = ev;
        }
        for field in [
            "check_kind",
            "account_vip",
            "consumer_vip",
            "allowed_downloads",
        ] {
            if let Some(val) = resp["verify_result"]
                .get(field)
                .filter(|v| !v.is_null())
                .cloned()
            {
                resp[field] = val;
            }
        }
        Ok(resp)
    }

    async fn secrets_visibility_set(&self, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("secrets_visibility_set")?;
        self.ensure_mutations_allowed("secrets_visibility_set")
            .await?;
        self.cp_secrets_visibility_set(req).await
    }

    async fn secrets_extract_passkey(&self, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("secrets_extract_passkey")?;
        self.cp_secrets_extract_passkey(req).await
    }

    async fn globe_snapshot(
        &self,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        self.cp_globe_snapshot(info_hash, backend).await
    }

    async fn globe_status(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        let home = self.globe.home_anchor(&cfg);
        let atlas = self.globe.atlas_status();
        Ok(json!({
            "enabled": cfg.globe.enabled,
            "tick_ms": cfg.globe.clamped_tick_ms(),
            "history_enabled": cfg.globe.history_enabled,
            "home": home,
            "atlas": atlas,
        }))
    }

    async fn globe_history(
        &self,
        mode: &str,
        range: &str,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        self.cp_globe_history(mode, range, info_hash, backend).await
    }

    async fn globe_ban_peer(&self, peer_token: &str) -> Result<Value> {
        self.cp_globe_ban_peer(peer_token).await
    }

    async fn globe_set_home(&self, lat: f64, lon: f64, label: String) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("globe_set_home")?;
        self.ensure_mutations_allowed("globe_set_home").await?;
        self.cp_globe_set_home(lat, lon, label).await
    }

    async fn globe_lookup_wan(&self) -> Result<Value> {
        let _guard = self.try_acquire_transition_read_gate("globe_set_home")?;
        self.ensure_mutations_allowed("globe_set_home").await?;
        let location = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.globe.lookup_wan_home(),
        )
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            MonarrError::Network(
                "Cannot locate the server. Search for a city or pick a point on the map.".into(),
            )
        })?;
        serde_json::to_value(location).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn globe_reset_home(&self) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("globe_reset_home")?;
        self.ensure_mutations_allowed("globe_reset_home").await?;
        if !self.config.read().await.globe.auto_detect_wan_home {
            return Err(MonarrError::Parse(
                "Automatic WAN detection is off. Use a one-time lookup or choose a location."
                    .into(),
            ));
        }
        // Keep the existing pin on failure, even across a restart.
        let anchor = self
            .globe
            .detect_wan_home(true, true)
            .await
            .ok_or_else(|| {
                MonarrError::Network("Could not locate the server. Home is unchanged.".into())
            })?;
        self.db
            .set_kv("globe:home", &serde_json::Value::Null)
            .await?;
        let mut cfg = self.config.write().await;
        cfg.globe.home_lat = None;
        cfg.globe.home_lon = None;
        cfg.globe.home_label = "Local Node".to_string();
        serde_json::to_value(anchor).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn globe_download_atlas(&self) -> Result<Value> {
        self.globe_download_atlas_kind("city").await
    }

    async fn globe_download_atlas_kind(&self, kind: &str) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("globe_download_atlas_kind")?;
        self.ensure_mutations_allowed("globe_download_atlas_kind")
            .await?;
        let status = self
            .globe
            .download_free_atlas(kind, &self.config, &self.db)
            .await?;
        serde_json::to_value(status).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn cutover_readiness(&self) -> Result<Value> {
        self.cp_cutover_readiness().await
    }

    async fn globe_geocode(&self, query: &str) -> Result<Value> {
        let results = self.globe.geocode_location(query).await?;
        Ok(json!({ "results": results }))
    }

    #[cfg(feature = "plex")]
    async fn plex_status(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let snap = self.plex.status_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_server_settings(
        &self,
        changes: Value,
        expected_revision: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let _guard = if expected_revision.is_some() {
            self.ensure_mutations_allowed("plex_server_settings")
                .await?;
            Some(self.try_acquire_transition_read_gate("plex_server_settings")?)
        } else {
            None
        };
        self.plex
            .server_settings(changes, expected_revision, || async {
                self.gate(ModuleId::Plex)?;
                self.ensure_mutations_allowed("plex_server_settings").await
            })
            .await
    }

    #[cfg(feature = "plex")]
    async fn plex_sessions(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let snap = self.plex.status_snapshot().await;
        Ok(json!({
            "count": snap.active_sessions.len(),
            "transcode_count": snap.active_sessions.iter().filter(|s| s.is_transcode).count(),
            "defer_maintenance": self.plex.should_defer_maintenance(),
            "defer_maintenance_during_streams": snap.defer_maintenance_during_streams,
            "completed_direct_play": self.plex.completed_direct_play(),
            "sessions": snap.active_sessions,
        }))
    }

    #[cfg(feature = "plex")]
    async fn plex_drift(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let rep = self.plex.drift_report().await?;
        let mut result =
            serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))?;
        checked::annotate_drift(&self.db, &mut result).await?;
        Ok(result)
    }

    #[cfg(feature = "plex")]
    async fn plex_sync(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let _guard = self.try_acquire_transition_read_gate("plex_sync")?;
        self.ensure_mutations_allowed("plex_sync").await?;
        let rep = self.plex.sync_now().await?;
        self.artwork_enrichment_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_scan(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let dry_run = match req.get("dry_run") {
            Some(Value::Bool(b)) => *b,
            None => false,
            _ => return Err(MonarrError::Parse("expected a boolean dry_run".into())),
        };
        if !req.is_object()
            || ["path", "section_key"].iter().any(|k| {
                req.get(k).is_some_and(|v| {
                    !v.is_null()
                        && v.as_str()
                            .is_none_or(|s| s.trim().is_empty() || s.chars().any(char::is_control))
                })
            })
        {
            return Err(MonarrError::Parse("invalid Plex scan target".into()));
        }
        let _guard = if !dry_run {
            self.ensure_mutations_allowed("plex_scan").await?;
            Some(self.try_acquire_transition_read_gate("plex_scan")?)
        } else {
            None
        };
        let section_key = req
            .get("section_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let path = req
            .get("path")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let entry = self.plex.scan_path_now(section_key, path, dry_run).await?;
        serde_json::to_value(entry).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_item_matches(
        &self,
        rating_key: &str,
        title: Option<&str>,
        year: Option<u16>,
        agent: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.plex
            .search_item_matches(rating_key, title, year, agent)
            .await
    }

    #[cfg(feature = "plex")]
    async fn plex_item_match_apply(&self, rating_key: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.ensure_mutations_allowed("plex_item_match_apply")
            .await?;
        let _guard = self.try_acquire_transition_read_gate("plex_item_match_apply")?;
        let Some(obj) = req.as_object() else {
            return Err(MonarrError::Parse("expected JSON object".into()));
        };
        let guid = obj
            .get("guid")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("guid is required".into()))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("name is required".into()))?;
        let year = match obj.get("year") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|y| u16::try_from(y).ok())
                    .ok_or_else(|| MonarrError::Parse("invalid year".into()))?,
            ),
        };
        let res = self
            .plex
            .apply_item_match(rating_key, guid, name, year)
            .await?;
        self.artwork_enrichment_cache.invalidate();
        Ok(res)
    }

    #[cfg(feature = "plex")]
    async fn plex_item_refresh(&self, rating_key: &str) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.ensure_mutations_allowed("plex_item_refresh").await?;
        let _guard = self.try_acquire_transition_read_gate("plex_item_refresh")?;
        self.plex.refresh_item_metadata(rating_key).await
    }

    #[cfg(feature = "plex")]
    async fn plex_drift_link(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.ensure_mutations_allowed("plex_drift_link").await?;
        let _guard = self.try_acquire_transition_read_gate("plex_drift_link")?;
        let Some(obj) = req.as_object() else {
            return Err(MonarrError::Parse("expected JSON object".into()));
        };
        let rating_key = obj
            .get("rating_key")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("rating_key is required".into()))?;
        let catalog_item_id = match obj.get("catalog_item_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s.trim();
                (!t.is_empty()).then_some(t)
            }
            Some(_) => return Err(MonarrError::Parse("invalid catalog_item_id".into())),
        };
        let accept_local_agent = match obj.get("accept_local_agent") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(MonarrError::Parse("invalid accept_local_agent".into())),
        };
        let res = self
            .plex
            .set_drift_link(rating_key, catalog_item_id, accept_local_agent)
            .await?;
        self.artwork_enrichment_cache.invalidate();
        Ok(res)
    }

    #[cfg(feature = "plex")]
    async fn plex_drift_ignore(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.ensure_mutations_allowed("plex_drift_ignore").await?;
        let _guard = self.try_acquire_transition_read_gate("plex_drift_ignore")?;
        let Some(obj) = req.as_object() else {
            return Err(MonarrError::Parse("expected JSON object".into()));
        };
        let key = obj
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("key is required".into()))?;
        let ignore = match obj.get("ignore") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(MonarrError::Parse("invalid ignore flag".into())),
        };
        let note = match obj.get("note") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(MonarrError::Parse("invalid note".into())),
        };
        self.plex.set_drift_ignore(key, ignore, note).await
    }

    #[cfg(feature = "plex")]
    async fn plex_section_empty_trash(&self, section_key: &str) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.ensure_mutations_allowed("plex_section_empty_trash")
            .await?;
        let _guard = self.try_acquire_transition_read_gate("plex_section_empty_trash")?;
        self.plex.empty_section_trash(section_key).await
    }

    #[cfg(feature = "plex")]
    async fn plex_test(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let url = req.get("url").and_then(Value::as_str);
        let token = req.get("token").and_then(Value::as_str);
        let mappings = req.get("path_mappings").and_then(|v| {
            serde_json::from_value::<Vec<monarr_core::PlexPathMapping>>(v.clone()).ok()
        });
        self.plex
            .test_connection_and_mappings(url, token, mappings)
            .await
    }

    #[cfg(feature = "plex")]
    async fn plex_auth_pin_create(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let auth = PlexAuthClient::new(None)?;
        let pin = auth.create_pin(self.plex.client_id()).await?;
        serde_json::to_value(pin).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_auth_pin_check(
        &self,
        pin_id: u64,
        apply: bool,
        server_url: Option<String>,
    ) -> Result<Value> {
        let _mutation_guard = if apply {
            Some(self.try_acquire_transition_read_gate("plex_auth_pin_check")?)
        } else {
            None
        };
        self.cp_plex_auth_pin_check(pin_id, apply, server_url).await
    }

    #[cfg(feature = "plex")]
    async fn plex_artwork_signed(
        &self,
        item_id: &str,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.gate(ModuleId::Plex)?;
        if !self.plex.artwork_cache().verify_sig(item_id, exp, sig) {
            return Err(MonarrError::Policy(
                "invalid or expired artwork signature".into(),
            ));
        }
        self.plex.get_signed_artwork_bytes(item_id).await
    }

    #[cfg(feature = "plex")]
    async fn plex_library_enrichment(&self) -> Result<Value> {
        self.cp_plex_library_enrichment().await
    }

    #[cfg(feature = "plex")]
    async fn plex_history_aggregate(
        &self,
        principal_id: &str,
        account_id: &str,
        section_key: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        self.plex
            .scoped_history_aggregate(principal_id, account_id, section_key)
            .await
    }

    #[cfg(all(feature = "plex", feature = "mediaserver"))]
    async fn plex_combined_history(
        &self,
        principal_id: &str,
        account_id: &str,
        section_key: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaServer)?;
        self.gate(ModuleId::Plex)?;
        let clean_principal = principal_id.trim();
        let clean_account = account_id.trim();
        let clean_section = section_key.trim();
        if clean_principal.is_empty() || clean_account.is_empty() || clean_section.is_empty() {
            return Err(MonarrError::Policy(
                "principal, account, and section_key are required for scoped combined history"
                    .into(),
            ));
        }

        let (expected_machine, expected_link, initial_url, initial_token, initial_sections) = {
            let cfg = self.config.read().await;
            let (machine, link) = validate_plex_combined_history_cfg(
                cfg.mediaserver.record_playback_history,
                &cfg.plex,
                clean_principal,
                clean_account,
                clean_section,
            )?;
            (
                machine,
                link,
                cfg.plex.url.clone(),
                cfg.plex.token.clone(),
                cfg.plex.sections.clone(),
            )
        };

        let result = self
            .plex
            .scoped_combined_history(principal_id, account_id, section_key)
            .await?;

        self.gate(ModuleId::MediaServer)?;
        self.gate(ModuleId::Plex)?;
        {
            let cfg = self.config.read().await;
            let (final_machine, final_link) = validate_plex_combined_history_cfg(
                cfg.mediaserver.record_playback_history,
                &cfg.plex,
                clean_principal,
                clean_account,
                clean_section,
            )?;
            if final_machine != expected_machine
                || final_link != expected_link
                || cfg.plex.url != initial_url
                || cfg.plex.token != initial_token
                || cfg.plex.sections != initial_sections
            {
                return Err(MonarrError::Policy(
                    "active authorized history link changed during request".into(),
                ));
            }
        }
        let engine_cfg = self.plex.current_config();
        let (engine_machine, engine_link) = validate_plex_combined_history_cfg(
            true,
            &engine_cfg,
            clean_principal,
            clean_account,
            clean_section,
        )?;
        if engine_machine != expected_machine || engine_link != expected_link {
            return Err(MonarrError::Policy(
                "Plex runtime configuration changed during request".into(),
            ));
        }

        Ok(result)
    }

    #[cfg(feature = "media-library")]
    async fn metadata_status(&self) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.media.metadata_status().await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_lookup(&self, kind: &str, query: &str, year: Option<i32>) -> Result<Value> {
        let mk = match MediaKind::parse(kind) {
            Some(kind @ (MediaKind::Tv | MediaKind::Movie)) => kind,
            _ => return Err(MonarrError::Parse("unsupported metadata kind".into())),
        };
        self.gate(mk.catalog_module()?)?;
        self.media.metadata_lookup(mk, query, year).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        self.cp_discover_detail(kind, id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_refresh(&self, req: Value) -> Result<Value> {
        self.cp_metadata_refresh(req).await
    }

    #[cfg(feature = "media-library")]
    async fn artwork_candidates(&self, item_id: &str, kind: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.media.artwork_candidates(item_id, kind).await
    }

    #[cfg(feature = "media-library")]
    async fn artwork_pin(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_mutations_allowed("artwork_pin").await?;
        let kind = req.get("kind").and_then(Value::as_str).unwrap_or("poster");
        let season = req
            .get("season")
            .and_then(Value::as_i64)
            .map(|n| n as i32)
            .unwrap_or(-1);
        let unpin = req.get("unpin").and_then(Value::as_bool).unwrap_or(false);
        let source = req
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("custom");
        let source_ref = req.get("source_ref").and_then(Value::as_str).unwrap_or("");
        let res = self
            .media
            .artwork_pin(item_id, kind, source, source_ref, season, unpin)
            .await?;
        self.artwork_enrichment_cache.invalidate();
        Ok(res)
    }

    #[cfg(feature = "media-library")]
    async fn artwork_signed(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.cp_artwork_signed(item_id, kind, season, source, exp, sig)
            .await
    }

    async fn library_artwork_enrichment(&self) -> Result<Value> {
        if let Some(cached) = self.artwork_enrichment_cache.get_fresh() {
            return Ok(cached);
        }
        let _flight = self.artwork_enrichment_cache.build_lock.lock().await;
        if let Some(cached) = self.artwork_enrichment_cache.get_fresh() {
            return Ok(cached);
        }
        let expected_gen = self.artwork_enrichment_cache.current_gen();
        let val = self.build_library_artwork_enrichment().await?;
        self.artwork_enrichment_cache
            .store_if_gen(expected_gen, val.clone());
        Ok(val)
    }

    async fn transition_status(&self) -> Result<Value> {
        self.transition_status_impl().await
    }

    async fn transition_discover(&self, req: Value) -> Result<Value> {
        self.transition_discover_impl(req).await
    }

    async fn transition_submit_secrets(&self, req: Value) -> Result<Value> {
        self.transition_submit_secrets_impl(req).await
    }

    async fn transition_shadow_sync(&self, req: Value) -> Result<Value> {
        self.transition_shadow_sync_impl(req).await
    }

    async fn transition_parity(&self) -> Result<Value> {
        self.transition_parity_impl().await
    }

    async fn transition_cutover(&self, req: Value) -> Result<Value> {
        self.transition_cutover_impl(req).await
    }

    async fn transition_rollback(&self, req: Value) -> Result<Value> {
        self.transition_rollback_impl(req).await
    }

    async fn transition_artifacts(&self) -> Result<Value> {
        self.transition_artifacts_impl().await
    }

    // -------------------------------------------------------------------------
    // Parity 01–02: Library, Sonarr v4 & Radarr v5 Operations
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-library")]
    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        self.gate(kind.catalog_module()?)?;
        let items = self.media.list_catalog_wall_items(kind).await?;
        Ok(json!({ "kind": kind.as_str(), "count": items.len(), "items": items }))
    }

    #[cfg(feature = "media-library")]
    async fn catalog_delete_preview(&self, id: &str) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        let prev = self.media.catalog_delete_preview(id).await?;
        serde_json::to_value(prev).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn delete_catalog_item(&self, id: &str, opts: Value) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        self.ensure_item_mutations_allowed(id, "delete_catalog_item")
            .await?;
        let review = opts
            .get("review_digest")
            .map(|digest| {
                digest
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| MonarrError::Parse("invalid catalog review digest".into()))
            })
            .transpose()?;
        let parsed: monarr_media::tv_automation::CatalogDeleteOptions =
            serde_json::from_value(opts)
                .map_err(|_| MonarrError::Parse("invalid catalog deletion options".into()))?;
        let rep = self
            .media
            .delete_catalog_item_reviewed(id, parsed, review.as_deref())
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn bulk_catalog_delete_preview(&self, req: Value) -> Result<Value> {
        self.cp_bulk_delete_catalog_items(req, true).await
    }

    #[cfg(feature = "media-library")]
    async fn bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
        self.cp_bulk_delete_catalog_items(req, false).await
    }

    #[cfg(feature = "media-library")]
    async fn delete_media_file(&self, item_id: &str, file_id: &str, opts: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("delete_media_file")?;
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "delete_media_file")
            .await?;
        let parsed: monarr_media::tv_automation::FileDeleteOptions =
            serde_json::from_value(opts)
                .map_err(|_| MonarrError::Parse("invalid file deletion options".into()))?;
        let rep = self
            .media
            .delete_media_file_and_reset_status(item_id, file_id, parsed)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn probe_media_file(&self, item_id: &str, file_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let mf = files
            .into_iter()
            .find(|f| f.id == file_id)
            .ok_or_else(|| MonarrError::NotFound(format!("media file '{file_id}' not found")))?;
        let summary = self
            .media
            .probe_and_cache_mediainfo(&mf.id, &item.id, item.kind, &mf.path, Some(&self.admission))
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(summary).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn update_tv_series(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("update_tv_series").await?;
        let parsed: monarr_media::tv_automation::TvSeriesEditPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid tv series patch: {e}")))?;
        let item = self.media.update_tv_series(id, parsed).await?;
        serde_json::to_value(item).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn bulk_edit_tv_series(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("bulk_edit_tv_series")
            .await?;
        let parsed: monarr_media::tv_automation::TvBulkEditRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid tv bulk edit payload: {e}")))?;
        let rep = self.media.bulk_edit_tv_series(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn set_tv_season_monitored(
        &self,
        id: &str,
        season: i32,
        monitored: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("set_tv_season_monitored")
            .await?;
        self.media
            .set_tv_season_monitored(id, season, monitored)
            .await
    }

    #[cfg(feature = "media-library")]
    async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let lists = self.media.list_import_lists(kind).await?;
        Ok(json!({ "count": lists.len(), "items": lists }))
    }

    #[cfg(feature = "media-library")]
    async fn upsert_import_list(&self, req: Value) -> Result<Value> {
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str).unwrap_or(MediaKind::Tv);
        self.gate_media_kind(Some(kind))?;
        self.ensure_mutations_allowed_for_kind(kind, "upsert_import_list")
            .await?;
        let parsed: monarr_media::tv_automation::ImportListUpsertRequest =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid import list payload: {e}")))?;
        let saved = self.media.upsert_import_list(parsed).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn delete_import_list(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("delete_import_list").await?;
        let deleted = self.media.delete_import_list(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "media-library")]
    async fn sync_import_list(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("sync_import_list").await?;
        let rep = self.media.sync_import_list(id, None).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    async fn list_import_exclusions(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.media.list_import_exclusions(kind).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(feature = "media-library")]
    async fn add_import_exclusion(&self, req: Value) -> Result<Value> {
        self.cp_add_import_exclusion(req).await
    }

    #[cfg(feature = "media-library")]
    async fn delete_import_exclusion(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("delete_import_exclusion")
            .await?;
        let deleted = self.media.delete_import_exclusion(id).await?;
        Ok(json!({ "deleted": deleted > 0, "count": deleted, "id": id }))
    }

    #[cfg(feature = "media-library")]
    async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
        self.cp_upsert_delay_profile(req).await
    }

    #[cfg(feature = "media-library")]
    async fn delete_delay_profile(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("delete_delay_profile")
            .await?;
        let n = self.media.delete_delay_profile_record(id).await?;
        Ok(json!({ "deleted": n > 0, "id": id }))
    }

    #[cfg(feature = "media-library")]
    async fn upsert_release_profile(&self, req: Value) -> Result<Value> {
        self.cp_upsert_release_profile(req).await
    }

    #[cfg(feature = "media-library")]
    async fn delete_release_profile(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("delete_release_profile")
            .await?;
        let n = self.media.delete_release_profile_record(id).await?;
        Ok(json!({ "deleted": n > 0, "id": id }))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_update_patch(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_update_patch")
            .await?;
        let parsed: monarr_media::domain_automation::MovieUpdatePatch =
            serde_json::from_value(patch)
                .map_err(|e| MonarrError::Parse(format!("invalid movie update patch: {e}")))?;
        self.media.movie_update_patch(id, parsed).await
    }

    #[cfg(feature = "media-movies")]
    async fn get_movie_collection_detail(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.get_movie_collection_detail(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn update_movie_collection(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("update_movie_collection")
            .await?;
        let parsed: monarr_media::domain_automation::MovieCollectionPatch =
            serde_json::from_value(patch)
                .map_err(|e| MonarrError::Parse(format!("invalid movie collection patch: {e}")))?;
        self.media.update_movie_collection_full(id, parsed).await
    }

    #[cfg(feature = "media-movies")]
    async fn sync_movie_collections(
        &self,
        collection_id: Option<&str>,
        force: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("sync_movie_collections")
            .await?;
        let rep = self
            .media
            .sync_movie_collections(collection_id, force)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_discover_recommendations(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.movie_discover_recommendations().await
    }

    // -------------------------------------------------------------------------
    // Parity 03: Prowlarr Indexer Hub, Telemetry & Torznab Proxy
    // -------------------------------------------------------------------------

    #[cfg(feature = "indexers")]
    async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("patch_runtime_indexer")?;
        self.cp_patch_runtime_indexer(id, patch).await
    }

    #[cfg(feature = "indexers")]
    async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("reset_indexer_circuit")
            .await?;
        let reset = self.indexers.reset_circuit(id).await?;
        Ok(json!({ "id": id, "reset": reset }))
    }

    #[cfg(feature = "indexers")]
    async fn indexer_telemetry_summary(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let sum = self.indexers.telemetry_summary().await;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn torznab_proxy_request(
        &self,
        indexer_id: Option<&str>,
        query_params: std::collections::BTreeMap<String, String>,
    ) -> Result<Value> {
        self.cp_torznab_proxy_request(indexer_id, query_params, None)
            .await
    }

    #[cfg(feature = "indexers")]
    /// Principal is derived by the authentication gate, never by a query parameter.
    async fn torznab_proxy_request_scoped(
        &self,
        indexer_id: Option<&str>,
        query_params: std::collections::BTreeMap<String, String>,
        principal: Option<&str>,
    ) -> Result<Value> {
        self.cp_torznab_proxy_request(indexer_id, query_params, principal)
            .await
    }

    #[cfg(feature = "indexers")]
    async fn torznab_download_request(
        &self,
        indexer_id: &str,
        token: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        self.cp_torznab_download_request(indexer_id, token).await
    }

    // -------------------------------------------------------------------------
    // Parity 04: Recyclarr Scoring, Naming Preview & YAML Policy Sync
    // -------------------------------------------------------------------------

    async fn delete_quality_profile(&self, id: &str, reassign_to: Option<&str>) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("delete_quality_profile")
            .await?;
        let res = monarr_scoring::delete_quality_profile_tx(&self.db, id, reassign_to).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn delete_custom_format(&self, id: &str) -> Result<Value> {
        self.gate_media_kind(None)?;
        self.ensure_mutations_allowed("delete_custom_format")
            .await?;
        let res = monarr_scoring::delete_custom_format_tx(&self.db, id).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn preview_naming(&self, kind: MediaKind, patch: Value) -> Result<Value> {
        self.cp_preview_naming(kind, patch).await
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_configs(&self) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let rows = self.recyclarr.list_policy_configs_with_state().await?;
        let items: Vec<Value> = rows
            .into_iter()
            .map(|(config, state)| json!({ "config": config, "state": state }))
            .collect();
        Ok(json!({ "count": items.len(), "configs": items }))
    }

    #[cfg(feature = "policy-sync")]
    async fn upsert_policy_config(&self, req: Value) -> Result<Value> {
        self.cp_upsert_policy_config(req).await
    }

    #[cfg(feature = "policy-sync")]
    async fn delete_policy_config(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        self.ensure_mutations_allowed("delete_policy_config")
            .await?;
        let deleted = self.recyclarr.delete_policy_config(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "policy-sync")]
    async fn import_policy_profiles(&self, request: Value, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        if !dry_run {
            self.ensure_mutations_allowed("import_policy_profiles")
                .await?;
        }
        self.recyclarr
            .import_policy_profiles(request, dry_run)
            .await
    }

    #[cfg(feature = "policy-sync")]
    async fn import_recyclarr_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        if !dry_run {
            self.ensure_mutations_allowed("import_recyclarr_yaml")
                .await?;
        }
        let res = self.recyclarr.import_recyclarr_yaml(yaml, dry_run).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 05: Autobrr Racer Networks, Filters, Actions & Announces
    // -------------------------------------------------------------------------

    #[cfg(feature = "racer")]
    async fn racer_definitions(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let defs = monarr_racer::shared_definitions().list_summaries();
        Ok(json!({ "count": defs.len(), "definitions": defs }))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_networks(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let nets = self.racer_store.list_networks().await?;
        Ok(json!({ "count": nets.len(), "networks": nets }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_network(&self, req: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("racer_upsert_network")?;
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_network")
            .await?;
        let parsed: monarr_racer::RacerNetworkUpsert = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid racer network payload: {e}")))?;
        let saved = self.racer_store.upsert_network(parsed).await?;
        if self.config.read().await.modules.is_enabled(ModuleId::Racer) {
            let _ = self.reconcile_racer_networks().await?;
        }
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_network(&self, id: &str) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("racer_delete_network")?;
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_network")
            .await?;
        let deleted = self.racer_store.delete_network(id).await?;
        if self.config.read().await.modules.is_enabled(ModuleId::Racer) {
            let _ = self.reconcile_racer_networks().await;
        }
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_reconnect_network(&self, id: &str, ack_kill_switch: bool) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_reconnect_network")
            .await?;
        self.racer_supervisor
            .reconnect_network(id, ack_kill_switch)
            .await
            .map_err(MonarrError::Policy)?;
        Ok(json!({ "reconnected": true, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_filters(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let rows = self.racer_store.list_filters().await?;
        Ok(json!({ "count": rows.len(), "filters": rows }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_filter(&self, req: Value) -> Result<Value> {
        self.cp_racer_upsert_filter(req).await
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_filter(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_filter").await?;
        let deleted = self.racer_store.delete_filter(id).await?;
        self.racer.reload_from_store().await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_test_filter(&self, req: Value) -> Result<Value> {
        self.cp_racer_test_filter(req).await
    }

    #[cfg(feature = "racer")]
    async fn racer_list_actions(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let actions = self.racer_store.list_actions(None).await?;
        Ok(json!({ "count": actions.len(), "actions": actions }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_action(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_action").await?;
        let parsed: monarr_racer::RacerActionUpsert = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid racer action payload: {e}")))?;
        let saved = self.racer_store.upsert_action(parsed).await?;
        self.racer.reload_from_store().await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_action(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_action").await?;
        let deleted = self.racer_store.delete_action(id).await?;
        self.racer.reload_from_store().await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_query_announces(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let q: monarr_racer::RacerAnnounceQuery = serde_json::from_value(query).unwrap_or_default();
        let rows = self.racer_store.query_announces(&q).await?;
        let stats = self.racer_store.announce_stats().await?;
        Ok(json!({ "count": rows.len(), "stats": stats, "announces": rows }))
    }

    #[cfg(feature = "racer")]
    async fn racer_replay_announce(&self, id: &str) -> Result<Value> {
        self.cp_racer_replay_announce(id).await
    }

    #[cfg(feature = "racer")]
    async fn racer_set_listen_only(&self, listen_only: bool) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("racer_set_listen_only")?;
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_set_listen_only")
            .await?;
        Box::pin(self.cp_patch_config(json!({"racer": {"listen_only": listen_only}}))).await?;
        Ok(json!({ "listen_only": listen_only }))
    }

    // -------------------------------------------------------------------------
    // Parity 06: ytdl-sub Presets, Cookies, Importer & RSS Feeds
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-feeds")]
    async fn youtube_list_presets(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.youtube.list_presets_with_resolved().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_upsert_preset(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_upsert_preset")
            .await?;
        let input: monarr_db::youtube::YouTubePresetInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid youtube preset payload: {e}")))?;
        self.youtube.upsert_preset(input).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_delete_preset(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_delete_preset")
            .await?;
        self.youtube.delete_preset(id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_preview_preset(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let preset_id = req.get("preset_id").and_then(Value::as_str);
        let sample_channel = req.get("sample_channel").and_then(Value::as_str);
        let sample_title = req.get("sample_title").and_then(Value::as_str);
        let sample_uid = req.get("sample_uid").and_then(Value::as_str);
        self.youtube
            .preview_preset_and_args(preset_id, sample_channel, sample_title, sample_uid)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_import_ytdl_sub(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let parsed: monarr_arr::domains::youtube::ytdl_sub_import::YtdlSubImportRequest =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid ytdl-sub import payload: {e}")))?;
        if !parsed.dry_run {
            self.ensure_mutations_allowed_for_kind(
                MediaKind::ChannelFeed,
                "youtube_import_ytdl_sub",
            )
            .await?;
        }
        let rep = self.youtube.import_ytdl_sub(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_save_cookies(&self, raw: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_save_cookies")
            .await?;
        self.youtube.save_cookies_txt(raw).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_clear_cookies(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_clear_cookies")
            .await?;
        self.youtube.clear_cookies_txt().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_progress(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let snaps = self.youtube.active_progress_snapshot();
        Ok(json!({ "count": snaps.len(), "active": snaps }))
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_list_feeds(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.list_feeds(None, 200, 0).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_add_feed(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_add_feed")
            .await?;
        let parsed: monarr_arr::domains::feeds::AddRssFeedReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid rss feed payload: {e}")))?;
        self.rss_feeds.add_feed(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_update_feed(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_update_feed")
            .await?;
        let parsed: monarr_db::youtube::RssFeedPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid rss feed patch: {e}")))?;
        let updated = self.rss_feeds.update_feed(id, parsed).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_delete_feed(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_delete_feed")
            .await?;
        self.rss_feeds.delete_feed(id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_poll_feed(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.poll_feed(id, false).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_list_items(&self, feed_id: &str, status: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let mut result = self
            .rss_feeds
            .list_items(Some(feed_id), status, 200, 0)
            .await?;
        checked::annotate_files(&self.db, &mut result, "items", None).await?;
        Ok(result)
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_item_action(&self, id: &str, action: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        match classify_feed_action_gate(action) {
            FeedActionGate::ReadOnly => self.rss_feeds.item_action(id, action).await,
            FeedActionGate::Preview => {
                self.rss_feeds
                    .item_action_with_auth(id, action, || {
                        self.ensure_mutations_allowed_for_kind(
                            MediaKind::ChannelFeed,
                            "rss_item_restore",
                        )
                    })
                    .await
            }
            FeedActionGate::Mutating => {
                self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_item_action")
                    .await?;
                self.rss_feeds
                    .item_action_with_auth(id, action, || {
                        self.ensure_mutations_allowed_for_kind(
                            MediaKind::ChannelFeed,
                            "rss_item_restore",
                        )
                    })
                    .await
            }
        }
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_export_opml(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.export_opml().await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_import_opml(&self, xml: &str, apply: bool) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        if apply {
            self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_import_opml")
                .await?;
        }
        self.rss_feeds.portable_opml_import(xml, apply).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_prune_retention(&self, apply: bool) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let candidates = self.rss_feeds.preview_retention().await?;
        let eligible_count = candidates.len();
        if !apply {
            let sample: Vec<Value> = candidates
                .into_iter()
                .take(100)
                .map(|(feed_id, item_id)| json!({ "feed_id": feed_id, "item_id": item_id }))
                .collect();
            return Ok(json!({
                "applied": false,
                "eligible_count": eligible_count,
                "pruned_count": 0,
                "candidates": sample,
            }));
        }
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_prune_retention")
            .await?;
        let pruned_items = self.rss_feeds.apply_retention_detailed().await?;
        let pruned = pruned_items.len();
        Ok(json!({
            "applied": true,
            "eligible_count": eligible_count,
            "pruned_count": pruned,
            "skipped_count": eligible_count.saturating_sub(pruned),
            "pruned": pruned_items,
        }))
    }

    // -------------------------------------------------------------------------
    // Parity 07: Cross-Seed Matcher, Search/Webhook/Announce & Season Pack
    // -------------------------------------------------------------------------

    #[cfg(feature = "crossseed")]
    async fn crossseed_status(&self) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let rt = self.crossseed.runtime_status().await;
        let counts = monarr_crossseed::get_crossseed_summary_counts(&self.db).await?;
        let cursor = monarr_crossseed::get_search_cursor_stats(&self.db).await?;
        let cfg = self.crossseed.config_snapshot().await;
        let eligibility = monarr_crossseed::store::search_eligibility(
            &self.db,
            chrono::Utc::now(),
            cfg.exclude_older_secs,
            cfg.exclude_recent_search_secs,
        )
        .await?;
        Ok(json!({
            "eligibility":eligibility,
            "runtime": rt,
            "counts": counts,
            "search_cursor": cursor,
        }))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_matches(&self, filter: Value) -> Result<Value> {
        self.cp_crossseed_matches(filter).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_search_scan(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        // A missing or invalid request may never inherit live policy.
        let mut parsed: monarr_crossseed::CrossSeedSearchRequest =
            serde_json::from_value(req.clone())
                .map_err(|_| MonarrError::Policy("Invalid cross-seed search request".into()))?;
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_search_scan")
                .await?;
            if self.crossseed.config_snapshot().await.dry_run {
                return Err(MonarrError::Policy("Preview-only policy is active".into()));
            }
        } else {
            parsed.dry_run = Some(true);
        }
        if let Some(candidate) = req.get("reviewed_candidate") {
            let id = candidate
                .as_str()
                .filter(|id| !id.is_empty() && parsed.dry_run == Some(false))
                .ok_or_else(|| {
                    MonarrError::Policy("Confirm a specific reviewed candidate".into())
                })?;
            let result = self.crossseed.apply_reviewed_candidate(id).await?;
            return serde_json::to_value(result).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let rep = monarr_crossseed::run_proactive_search(
            &self.crossseed,
            parsed,
            self.root_cancel.child_token(),
        )
        .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_webhook(&self, payload: Value) -> Result<Value> {
        self.cp_crossseed_webhook(payload).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_announce(&self, payload: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let parsed: monarr_crossseed::CrossSeedAnnouncePayload = serde_json::from_value(payload)
            .map_err(|e| MonarrError::Parse(format!("invalid crossseed announce payload: {e}")))?;
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_announce").await?;
        }
        let rep = monarr_crossseed::dispatch_announce(&self.crossseed, parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
        self.cp_crossseed_plan_season_pack(req).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_diagnose_links(&self) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let roots = self.configured_scan_roots().await;
        let diag = self.crossseed.diagnose_link_safety(&roots).await;
        serde_json::to_value(diag).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 08: Guardian Automation, Orphans & Cleanuperr
    // -------------------------------------------------------------------------

    #[cfg(feature = "guardian")]
    async fn guardian_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rules = self.guardian.reload_rules_from_db().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_upsert_rule(&self, kind: &str, req: Value) -> Result<Value> {
        self.cp_guardian_upsert_rule(kind, req).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_delete_rule(&self, kind: &str, id: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_delete_rule")
            .await?;
        let store = self.guardian.store();
        let n = match kind.trim().to_ascii_lowercase().as_str() {
            "tracker" | "tracker_rule" => store.delete_tracker_rule(id).await?,
            "share_limit" | "share_limit_rule" => store.delete_share_limit_rule(id).await?,
            "automation" | "automation_rule" => store.delete_automation_rule(id).await?,
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown guardian rule kind '{other}'"
                )));
            }
        };
        let _ = self.guardian.reload_rules_from_db().await?;
        Ok(json!({ "deleted": n > 0, "kind": kind, "id": id }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_run_automation(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        // Only the scheduler may inherit live execution from configuration.
        let dry_run = dry_run.unwrap_or(true);
        if !dry_run {
            self.ensure_mutations_allowed("guardian_run_automation")
                .await?;
        }
        let rep = self.guardian.run_automation(Some(dry_run)).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_list_orphans(
        &self,
        state: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let mut val = self.cp_guardian_list_orphans(state, limit, offset).await?;
        let cfg = self.guardian.config();
        let mp = self.guardian.mutation_policy();
        let lock_reason = monarr_guardian::OrphanManager::manual_reviewed_lock_reason(&cfg, &mp);
        let ignored_paths = self
            .guardian
            .list_ignored_orphan_paths()
            .await
            .unwrap_or_default();
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ignored_paths".into(), json!(ignored_paths));
            obj.insert(
                "manual_lock_reason".into(),
                match lock_reason {
                    Some(reason) => json!(reason),
                    None => Value::Null,
                },
            );
            obj.insert(
                "auto_replace_unregistered".into(),
                json!(cfg.auto_replace_unregistered),
            );
        }
        Ok(val)
    }

    #[cfg(feature = "guardian")]
    async fn guardian_scan_orphans(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        // The engine supplies protected directories on both scan and staging recheck.
        let rep = self.guardian.scan_orphans_full(&[]).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_stage_orphans(
        &self,
        ids: Option<Vec<String>>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            return Err(MonarrError::Policy(
                "manual orphan staging requires a reviewed selection".into(),
            ));
        }
        let rep = self
            .guardian
            .stage_orphans(ids.as_deref(), Some(true))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_stage_orphans_reviewed(
        &self,
        ids: Vec<String>,
        dry_run: bool,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let _guard = self.try_acquire_transition_read_gate("guardian_stage_orphans_reviewed")?;
        if !dry_run {
            self.ensure_mutations_allowed("guardian_stage_orphans_reviewed")
                .await?;
        }
        let report = self
            .guardian
            .stage_orphans_reviewed(&ids, dry_run, principal, review_digest, policy_digest)
            .await?;
        if report.staged.len() != ids.len() {
            return Err(MonarrError::Policy(format!(
                "staged {} of {} orphans; inspect the recycle list before retrying",
                report.staged.len(),
                ids.len()
            )));
        }
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_restore_orphan(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let _guard = self.try_acquire_transition_read_gate("guardian_restore_orphan")?;
        self.ensure_mutations_allowed("guardian_restore_orphan")
            .await?;
        let rec = self.guardian.restore_orphan(id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_purge_orphans(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_purge_orphans")
                .await?;
        }
        let rep = self.guardian.purge_expired_orphans(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_purge_orphans_reviewed(
        &self,
        ids: Option<Vec<String>>,
        dry_run: bool,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let _guard = self.try_acquire_transition_read_gate("guardian_purge_orphans_reviewed")?;
        if !dry_run {
            self.ensure_mutations_allowed("guardian_purge_orphans_reviewed")
                .await?;
        }
        let rep = self
            .guardian
            .purge_staged_orphans_reviewed(
                ids.as_deref(),
                dry_run,
                principal,
                review_digest,
                policy_digest,
            )
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_ignore_orphan_path(&self, path: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let _guard = self.try_acquire_transition_read_gate("guardian_ignore_orphan_path")?;
        let ignored_paths = self.guardian.ignore_orphan_path(path).await?;
        Ok(json!({ "ok": true, "ignored_paths": ignored_paths }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_unignore_orphan_path(&self, path: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let _guard = self.try_acquire_transition_read_gate("guardian_unignore_orphan_path")?;
        let ignored_paths = self.guardian.unignore_orphan_path(path).await?;
        Ok(json!({ "ok": true, "ignored_paths": ignored_paths }))
    }

    #[cfg(feature = "guardian")]
    async fn cleanuperr_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let dry_run = dry_run.unwrap_or(true);
        if !dry_run {
            self.ensure_mutations_allowed("cleanuperr_execute").await?;
        }
        let sum = self.cleanuperr_runner.run_once(Some(dry_run)).await?;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn cleanuperr_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rows = self
            .guardian
            .store()
            .list_cleanuperr_audit_log(limit.clamp(1, 500), 0)
            .await?;
        let recent = self.cleanuperr_runner.recent_summaries().await;
        Ok(json!({ "count": rows.len(), "items": rows, "recent_runs": recent }))
    }

    // -------------------------------------------------------------------------
    // Parity 09: Bazarr Subtitles & PostProcess Worker Pool
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_list_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let profiles =
            monarr_postprocess::providers::list_subtitle_language_profiles(&self.db).await?;
        Ok(json!({
            "count": profiles.len(),
            "profiles": profiles,
            "language_catalog": monarr_postprocess::subtitle_language_catalog(),
        }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_upsert_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_upsert_profile")
            .await?;
        // The type's seed defaults describe the initial English profile.
        // An omitted ID on create must never overwrite it or make a new default.
        let creating = req
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|id| id.trim().is_empty());
        let default_requested = req.get("is_default").and_then(Value::as_bool);
        if req
            .get("items")
            .and_then(Value::as_array)
            .is_none_or(|items| {
                items.is_empty()
                    || items.iter().any(|item| {
                        item["lang"].as_str().is_none_or(|tag| {
                            matches!(
                                monarr_postprocess::normalize_lang_code(tag).as_str(),
                                "und" | "mis" | "mul" | "zxx"
                            )
                        })
                    })
            })
        {
            return Err(MonarrError::Policy(
                "select a valid language for every subtitle entry".into(),
            ));
        }
        let mut profile: monarr_postprocess::SubtitleLanguageProfile = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid subtitle profile payload: {e}")))?;
        if creating {
            profile.id = uuid::Uuid::new_v4().to_string();
        }
        profile.is_default = match default_requested {
            Some(requested) => requested,
            None if creating => false,
            None => {
                monarr_postprocess::providers::get_subtitle_language_profile(&self.db, &profile.id)
                    .await?
                    .is_some_and(|p| p.is_default)
            }
        };
        let profile =
            monarr_postprocess::providers::upsert_subtitle_language_profile(&self.db, &profile)
                .await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(profile).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_delete_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_delete_profile")
            .await?;
        let deleted =
            monarr_postprocess::providers::delete_subtitle_language_profile(&self.db, id).await?;
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_set_item_profile(&self, item_id: &str, profile_id: &str) -> Result<Value> {
        self.cp_subtitles_set_item_profile(item_id, profile_id)
            .await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        let mut result = self.cp_subtitles_item_tracks(item_id).await?;
        if result["wanted"] == true {
            checked::annotate_files(&self.db, &mut result, "items", None).await?;
        } else {
            checked::annotate_files(&self.db, &mut result, "files", Some(item_id)).await?;
        }
        Ok(result)
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_search_item(&self, item_id: &str, file_id: Option<&str>) -> Result<Value> {
        self.cp_subtitles_search_item(item_id, file_id).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_download(&self, req: Value) -> Result<Value> {
        self.cp_subtitles_download(req).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_sync(&self, req: Value) -> Result<Value> {
        self.cp_subtitles_sync(req).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_blacklist(&self, item_id: Option<&str>) -> Result<Value> {
        self.cp_subtitles_blacklist(item_id).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let rows =
            monarr_postprocess::providers::list_subtitle_history(&self.db, None, limit, 0).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    ))]
    async fn postprocess_list_jobs(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        let jobs = monarr_postprocess::list_postprocess_jobs_filtered(
            &self.db,
            None,
            status,
            None,
            limit.clamp(1, 500),
            0,
        )
        .await?;
        let counts = monarr_postprocess::count_visible_postprocess_jobs(&self.db).await?;
        Ok(json!({
            "count": jobs.len(),
            "total": counts.total,
            "counts": counts,
            "jobs": jobs,
        }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    ))]
    async fn postprocess_enqueue_job(&self, req: Value) -> Result<Value> {
        self.cp_postprocess_enqueue_job(req).await
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    ))]
    async fn postprocess_retry_job(&self, id: &str) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        self.ensure_mutations_allowed("postprocess_retry_job")
            .await?;
        let job = monarr_postprocess::retry_postprocess_job_manual(&self.db, id).await?;
        self.postprocess_worker.notify_wakeup();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    ))]
    async fn postprocess_cancel_job(&self, id: &str) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        self.ensure_mutations_allowed("postprocess_cancel_job")
            .await?;
        let job = monarr_postprocess::cancel_postprocess_job(&self.db, id).await?;
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 10: Seerr Auth, Users, Invites, Quotas, Issues & Notifications
    // -------------------------------------------------------------------------

    #[cfg(feature = "requests")]
    async fn seerr_auth_check(&self) -> Result<Value> {
        let user_count = self.auth_service.count_users().await?;
        let admin_count = self.auth_service.count_admins().await?;
        let enabled_admin_count = self.db.count_enabled_admin_users().await?;
        Ok(json!({
            "users_total": user_count,
            "admins_total": admin_count,
            "enabled_admins_total": enabled_admin_count,
            "setup_required": user_count == 0,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
        #[cfg(feature = "web")]
        if username == monarr_web::internal_plex_pin_sentinel() {
            return self.seerr_authenticate_plex_pin(password).await;
        }
        if username.starts_with("__") {
            return Err(MonarrError::Policy("invalid credentials".into()));
        }
        let (user, sess) = self
            .auth_service
            .authenticate_local(username, password, None, None)
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "user": user,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        match self.auth_service.validate_session(token).await? {
            Some((user, session)) => Ok(json!({
                "valid": true,
                "user": user,
                "session": session,
            })),
            None => Ok(json!({ "valid": false })),
        }
    }

    #[cfg(feature = "requests")]
    async fn seerr_logout_session(&self, token: &str) -> Result<Value> {
        let revoked = self.auth_service.revoke_session_by_token(token).await?;
        Ok(json!({ "revoked": revoked }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_users(&self) -> Result<Value> {
        let users = self.auth_service.list_users().await?;
        let mut rows = Vec::with_capacity(users.len());
        for user in users {
            let (movie, tv) = self.seerr.effective_quota_limits(&user);
            let mut row =
                serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))?;
            row["effective_movie_limit"] = json!(movie);
            row["effective_tv_limit"] = json!(tv);
            rows.push(row);
        }
        Ok(json!({ "count": rows.len(), "users": rows }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_create_user(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_create_user").await?;
        if matches!(
            req.get("__action").and_then(Value::as_str),
            Some("import_plex_friends" | "preview_plex_friends" | "import_selected_plex_friends")
        ) {
            return self.seerr_import_plex_friends(&req).await;
        }
        let input: monarr_arr::ops::seerr::auth::CreateUserInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid create user payload: {e}")))?;
        let user = self.auth_service.create_user(input).await?;
        serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_update_user(&self, id: &str, patch: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_update_user").await?;
        let input: monarr_arr::ops::seerr::auth::UpdateUserInput = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid update user payload: {e}")))?;
        let user = self.auth_service.update_user(id, input).await?;
        serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_user(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_delete_user").await?;
        let deleted = self.auth_service.delete_user(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_create_invite(&self, req: Value) -> Result<Value> {
        self.cp_create_invite(req).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_invites(&self) -> Result<Value> {
        let invites = self.auth_service.list_invites().await?;
        Ok(json!({ "count": invites.len(), "invites": invites }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_invite(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_delete_invite").await?;
        let deleted = self.auth_service.delete_invite(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
        self.cp_seerr_redeem_invite(req).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_user_quota(&self, user_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let quota = self.seerr.get_user_quota_status(&user).await?;
        let mut result =
            serde_json::to_value(quota).map_err(|e| MonarrError::Internal(e.to_string()))?;
        result["can_request"] = json!(user.can_request(false));
        result["can_request_4k"] = json!(user.can_request(true));
        result["suggestions_available"] =
            json!(user.can_request(false) && self.gate(ModuleId::Horizon).is_ok());
        Ok(result)
    }

    #[cfg(feature = "requests")]
    async fn seerr_submit_compat_user_request(&self, user_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_compat_request")
            .await?;
        self.seerr_compat_request_as(&req, Some(user_id)).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_submit_rich_request(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_submit_rich_request")
            .await?;
        // The key is opaque client data. It only selects a replay and never a principal.
        const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;
        let idempotency_key = match req.get("idempotency_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(key))
                if !key.trim().is_empty() && key.len() <= MAX_IDEMPOTENCY_KEY_BYTES =>
            {
                Some(key.clone())
            }
            Some(_) => {
                return Err(MonarrError::Parse(format!(
                    "'idempotency_key' must be a non-empty string of at most {MAX_IDEMPOTENCY_KEY_BYTES} bytes"
                )));
            }
        };
        let user_id = req
            .get("user_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'user_id'".into()))?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let input: monarr_arr::ops::seerr::SubmitRichRequestInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid rich request payload: {e}")))?;
        let rec = self
            .seerr
            .submit_user_request_keyed(&user, input, idempotency_key.as_deref())
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_approve_request_rich(&self, id: &str, opts: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_approve_request_rich")
            .await?;
        let parsed: monarr_arr::ops::seerr::ApproveRequestOptions = serde_json::from_value(opts)
            .map_err(|_| MonarrError::Parse("invalid request approval options".into()))?;
        let rec = self.seerr.approve_request_with_options(id, parsed).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_issues(&self, filter: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let parsed: monarr_arr::ops::seerr::issues::IssueListFilter =
            serde_json::from_value(filter)
                .map_err(|e| MonarrError::Parse(format!("invalid issue filter: {e}")))?;
        let (rows, cursor) = self.seerr.issues().list_issues_page(parsed).await?;
        Ok(json!({ "count": rows.len(), "issues": rows, "next_cursor": cursor }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_get_issue(&self, issue_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let detail = self
            .seerr
            .get_issue(issue_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("issue not found".into()))?;
        let mut issue =
            serde_json::to_value(detail.issue).map_err(|e| MonarrError::Internal(e.to_string()))?;
        issue["comments"] = json!(detail.comments);
        Ok(issue)
    }

    #[cfg(feature = "requests")]
    async fn seerr_reopen_issue(&self, issue_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_reopen_issue").await?;
        let issue = self.seerr.reopen_issue(issue_id).await?;
        serde_json::to_value(issue).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_report_issue").await?;
        let input: monarr_arr::ops::seerr::issues::ReportIssueInput =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid issue payload: {e}")))?;
        let rec = self.seerr.report_issue(input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_add_issue_comment(&self, issue_id: &str, req: Value) -> Result<Value> {
        self.cp_seerr_add_issue_comment(issue_id, req).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_add_own_issue_comment(
        &self,
        issue_id: &str,
        authenticated_user_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.cp_seerr_add_own_issue_comment(issue_id, authenticated_user_id, req)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_resolve_issue(&self, issue_id: &str, resolved_by: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_resolve_issue").await?;
        let rec = self
            .seerr
            .issues()
            .resolve_issue(issue_id, None, resolved_by, None)
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_issue(&self, issue_id: &str) -> Result<bool> {
        self.cp_seerr_delete_issue(issue_id).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_get_issue_comment(
        &self,
        comment_id: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<Option<Value>> {
        self.cp_seerr_get_issue_comment(comment_id, actor_user_id, is_privileged)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_update_issue_comment(
        &self,
        comment_id: &str,
        body: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<Value> {
        self.cp_seerr_update_issue_comment(comment_id, body, actor_user_id, is_privileged)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_issue_comment(
        &self,
        comment_id: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<bool> {
        self.cp_seerr_delete_issue_comment(comment_id, actor_user_id, is_privileged)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_edit_request(&self, request_id: &str, patch: Value) -> Result<Value> {
        self.cp_seerr_edit_request(request_id, patch).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_retry_request(&self, request_id: &str, opts: Value) -> Result<Value> {
        self.cp_seerr_retry_request(request_id, opts).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_authenticate_plex(&self, req: Value) -> Result<Value> {
        self.cp_seerr_authenticate_plex(req).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_request_password_reset(&self, email: &str) -> Result<Value> {
        self.cp_seerr_request_password_reset(email).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_confirm_password_reset(&self, guid: &str, new_password: &str) -> Result<Value> {
        self.cp_seerr_confirm_password_reset(guid, new_password)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_user_settings_get(&self, user_id: &str, section: &str) -> Result<Value> {
        self.cp_seerr_user_settings_get(user_id, section).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_user_settings_update(
        &self,
        user_id: &str,
        section: &str,
        patch: Value,
        is_privileged: bool,
    ) -> Result<Value> {
        self.cp_seerr_user_settings_update(user_id, section, patch, is_privileged)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_watchlist_list(&self, user_id: &str) -> Result<Value> {
        self.cp_seerr_watchlist_list(user_id).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_watchlist_add(&self, user_id: &str, item: Value) -> Result<Value> {
        self.cp_seerr_watchlist_add(user_id, item).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_watchlist_remove(
        &self,
        user_id: &str,
        tmdb_id: u64,
        kind: Option<MediaKind>,
    ) -> Result<bool> {
        self.cp_seerr_watchlist_remove(user_id, tmdb_id, kind).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_override_rules_list(&self) -> Result<Value> {
        self.cp_seerr_override_rules_list().await
    }

    #[cfg(feature = "requests")]
    async fn seerr_override_rule_create(&self, rule: Value) -> Result<Value> {
        self.cp_seerr_override_rule_create(rule).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_override_rule_update(&self, rule_id: u64, rule: Value) -> Result<Value> {
        self.cp_seerr_override_rule_update(rule_id, rule).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_override_rule_delete(&self, rule_id: u64) -> Result<bool> {
        self.cp_seerr_override_rule_delete(rule_id).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_blocklist_list(&self) -> Result<Value> {
        self.cp_seerr_blocklist_list().await
    }

    #[cfg(feature = "requests")]
    async fn seerr_blocklist_add(&self, entry: Value) -> Result<Value> {
        self.cp_seerr_blocklist_add(entry).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_blocklist_collection_add(
        &self,
        collection_id: u64,
        movies: Vec<(u64, Option<String>)>,
        title: Option<String>,
        user_id: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_blocklist_collection_add")
            .await?;
        let (_, added) = self
            .seerr
            .block_collection_movies(collection_id, movies, title, user_id)
            .await?;
        Ok(json!({"collectionId": collection_id, "added": added}))
    }

    #[cfg(feature = "requests")]
    async fn seerr_blocklist_collection_remove(&self, collection_id: u64) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_blocklist_collection_remove")
            .await?;
        self.seerr
            .remove_collection_blocklist_entry(collection_id)
            .await
    }

    #[cfg(feature = "requests")]
    async fn seerr_blocklist_remove(&self, tmdb_id: u64, kind: Option<MediaKind>) -> Result<bool> {
        self.cp_seerr_blocklist_remove(tmdb_id, kind).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_media_list(&self) -> Result<Value> {
        self.cp_seerr_media_list().await
    }

    #[cfg(feature = "requests")]
    async fn seerr_media_set_status(&self, media_id: &str, status: &str) -> Result<Value> {
        self.cp_seerr_media_set_status(media_id, status).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_media_delete(&self, media_id: &str) -> Result<bool> {
        self.cp_seerr_media_delete(media_id).await
    }

    #[cfg(feature = "requests")]
    async fn detach_catalog_item_files(
        &self,
        media_id: &str,
        is_4k: Option<bool>,
    ) -> Result<Value> {
        self.cp_detach_catalog_item_files(media_id, is_4k).await
    }

    #[cfg(feature = "requests")]
    async fn detach_catalog_item_files_reviewed(
        &self,
        media_id: &str,
        is_4k: Option<bool>,
        expected_file_ids: &[String],
    ) -> Result<Value> {
        self.cp_detach_files_checked(media_id, is_4k, Some(expected_file_ids.to_vec()))
            .await
    }

    async fn prowlarr_custom_filters_list(&self, principal_key: &str) -> Result<Value> {
        self.cp_prowlarr_custom_filters_list(principal_key).await
    }

    async fn prowlarr_custom_filter_upsert(
        &self,
        principal_key: &str,
        id: Option<i64>,
        filter: Value,
    ) -> Result<Value> {
        self.cp_prowlarr_custom_filter_upsert(principal_key, id, filter)
            .await
    }

    async fn prowlarr_custom_filter_delete(&self, principal_key: &str, id: i64) -> Result<bool> {
        self.cp_prowlarr_custom_filter_delete(principal_key, id)
            .await
    }

    async fn prowlarr_commands_list(&self) -> Result<Value> {
        self.cp_prowlarr_commands_list().await
    }

    async fn prowlarr_command_get(&self, id: u64) -> Result<Option<Value>> {
        self.cp_prowlarr_command_get(id).await
    }

    async fn prowlarr_command_record(&self, entry: Value) -> Result<Value> {
        self.cp_prowlarr_command_record(entry).await
    }

    async fn prowlarr_command_delete(&self, id: u64) -> Result<bool> {
        self.cp_prowlarr_command_delete(id).await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_native_status(&self) -> Result<Value> {
        self.cp_usenet_native_status().await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_quotas_get(&self) -> Result<Value> {
        self.cp_usenet_quotas_get().await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_quotas_put(&self, body: Value) -> Result<Value> {
        self.cp_usenet_quotas_put(body).await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_schedule_get(&self) -> Result<Value> {
        self.cp_usenet_schedule_get().await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_schedule_put(&self, body: Value) -> Result<Value> {
        self.cp_usenet_schedule_put(body).await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_pause_set(
        &self,
        paused: bool,
        duration_secs: Option<u64>,
        clear_manual: bool,
    ) -> Result<Value> {
        self.cp_usenet_pause_set(paused, duration_secs, clear_manual)
            .await
    }

    #[cfg(feature = "usenet")]
    async fn usenet_speed_limit_set(&self, bytes_per_second: Option<u64>) -> Result<Value> {
        self.cp_usenet_speed_limit_set(bytes_per_second).await
    }

    #[cfg(feature = "media-library")]
    async fn native_library_files_list(
        &self,
        catalog_item_id: Option<&str>,
        domain: Option<&str>,
    ) -> Result<Value> {
        let (kind, scoped_item) = self
            .resolve_native_file_scope(catalog_item_id, domain)
            .await?;
        match kind {
            MediaKind::Tv => {
                #[cfg(feature = "media-tv")]
                {
                    self.gate(ModuleId::MediaTv)?;
                    let file_ids = if let Some(ref item) = scoped_item {
                        let allowed = self.allowed_native_compat_file_ids_for_item(item).await?;
                        if allowed.is_empty() {
                            return Ok(Value::Array(Vec::new()));
                        }
                        Some(allowed.into_iter().collect())
                    } else {
                        None
                    };
                    let rows = self
                        .media
                        .sonarr_compat_episode_files(None, file_ids)
                        .await?;
                    Ok(Value::Array(rows))
                }
                #[cfg(not(feature = "media-tv"))]
                {
                    let _ = scoped_item;
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
                }
            }
            MediaKind::Movie => {
                #[cfg(feature = "media-movies")]
                {
                    self.gate(ModuleId::MediaMovies)?;
                    let file_ids = if let Some(ref item) = scoped_item {
                        let allowed = self.allowed_native_compat_file_ids_for_item(item).await?;
                        if allowed.is_empty() {
                            return Ok(Value::Array(Vec::new()));
                        }
                        Some(allowed.into_iter().collect())
                    } else {
                        None
                    };
                    self.media.radarr_compat_movie_files(None, file_ids).await
                }
                #[cfg(not(feature = "media-movies"))]
                {
                    let _ = scoped_item;
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
                }
            }
            MediaKind::Music => {
                #[cfg(feature = "media-music")]
                {
                    self.gate(ModuleId::MediaMusic)?;
                    let artist_cid = match scoped_item.as_ref() {
                        Some(item) => Some(
                            self.db
                                .get_or_assign_compat_id("lidarr", "artist", &item.id, None)
                                .await?,
                        ),
                        None => None,
                    };
                    let snapshot = monarr_arr::domains::music::catalog_api::music_catalog_snapshot(
                        &self.db, artist_cid,
                    )
                    .await?;
                    let mut track_files = snapshot
                        .get("trackFiles")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(ref item) = scoped_item {
                        if track_files.is_empty() {
                            let active = self.db.list_media_files(Some(item.id.clone())).await?;
                            if !active.is_empty() {
                                let details = self
                                    .db
                                    .list_media_file_details_for_item(&item.id)
                                    .await
                                    .unwrap_or_default();
                                let det_map: std::collections::HashMap<_, _> = details
                                    .into_iter()
                                    .map(|d| (d.media_file_id.clone(), d))
                                    .collect();
                                let entries: Vec<(String, Option<u64>)> =
                                    active.iter().map(|mf| (mf.id.clone(), None)).collect();
                                let compat = self
                                    .db
                                    .get_or_assign_compat_ids_batch(
                                        "lidarr",
                                        "track_file",
                                        &entries,
                                    )
                                    .await
                                    .unwrap_or_default();
                                let aid = artist_cid.unwrap_or(0);
                                for mf in active {
                                    let cid = compat.get(&mf.id).copied().unwrap_or(0);
                                    let det = det_map.get(&mf.id);
                                    track_files.push(json!({
                                        "id": cid,
                                        "artistId": aid,
                                        "albumId": 0,
                                        "mediaFileId": mf.id,
                                        "path": mf.path.to_string_lossy(),
                                        "size": mf.size_bytes,
                                        "dateAdded": mf.imported_at.to_rfc3339(),
                                        "quality": det.map(|d| d.quality_json.clone()).unwrap_or_else(|| json!({})),
                                        "releaseGroup": det.and_then(|d| d.release_group.clone()),
                                        "sceneName": det.and_then(|d| d.scene_name.clone()),
                                        "edition": det.and_then(|d| d.edition.clone()),
                                        "languages": det.map(|d| d.languages_json.clone()).unwrap_or_else(|| json!([])),
                                    }));
                                }
                            }
                        }
                    }
                    Ok(Value::Array(track_files))
                }
                #[cfg(not(feature = "media-music"))]
                {
                    let _ = scoped_item;
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
                }
            }
            other => Err(MonarrError::Parse(format!(
                "native library files listing does not support domain '{}'",
                other.as_str()
            ))),
        }
    }

    #[cfg(feature = "media-library")]
    async fn native_library_files_edit(
        &self,
        catalog_item_id: Option<&str>,
        domain: Option<&str>,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        let (kind, scoped_item) = self
            .resolve_native_file_scope(catalog_item_id, domain)
            .await?;
        if let Some(ref item) = scoped_item {
            let allowed = self.allowed_native_compat_file_ids_for_item(item).await?;
            for (fid, _) in &updates {
                if !allowed.contains(fid) {
                    return Err(MonarrError::NotFound(format!(
                        "file {fid} does not belong to catalog item '{}'",
                        item.id
                    )));
                }
            }
        }
        match kind {
            MediaKind::Tv => {
                #[cfg(feature = "media-tv")]
                {
                    self.cp_sonarr_compat_episode_file_update_batch(updates)
                        .await
                }
                #[cfg(not(feature = "media-tv"))]
                {
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
                }
            }
            MediaKind::Movie => {
                #[cfg(feature = "media-movies")]
                {
                    self.cp_radarr_compat_movie_file_update_batch(updates).await
                }
                #[cfg(not(feature = "media-movies"))]
                {
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
                }
            }
            MediaKind::Music => {
                #[cfg(feature = "media-music")]
                {
                    self.cp_lidarr_compat_track_file_update_batch(updates).await
                }
                #[cfg(not(feature = "media-music"))]
                {
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
                }
            }
            other => Err(MonarrError::Parse(format!(
                "native library files editing does not support domain '{}'",
                other.as_str()
            ))),
        }
    }

    #[cfg(feature = "media-library")]
    async fn native_verify_audio_file(
        &self,
        catalog_item_id: &str,
        file_id: &str,
    ) -> Result<Value> {
        let item_id = catalog_item_id.trim();
        let fid_raw = file_id.trim();
        if item_id.is_empty() || fid_raw.is_empty() {
            return Err(MonarrError::Parse(
                "catalog_item_id and file_id are required".into(),
            ));
        }
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if item.kind.is_restricted() {
            return Err(MonarrError::Policy(
                "audio verification is not permitted on restricted catalog items".into(),
            ));
        }
        match item.kind {
            MediaKind::Music => self.gate(ModuleId::MediaMusic)?,
            MediaKind::Audiobook | MediaKind::Book => self.gate(ModuleId::MediaBooks)?,
            _ => {
                return Err(MonarrError::Parse(format!(
                    "audio verification only supports music or audiobook items (got '{}')",
                    item.kind.as_str()
                )));
            }
        }

        let active_files = self.db.list_media_files(Some(item.id.clone())).await?;
        let compat_resolved = if let Ok(num) = fid_raw.parse::<u64>() {
            self.db
                .resolve_compat_id("lidarr", "track_file", num)
                .await?
        } else {
            None
        };
        let mf = active_files
            .into_iter()
            .find(|f| {
                f.id == fid_raw
                    || compat_resolved
                        .as_deref()
                        .is_some_and(|mapped| mapped == f.id)
            })
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "active file '{fid_raw}' not found on catalog item '{}'",
                    item.id
                ))
            })?;

        let allowed_roots: Vec<std::path::PathBuf> = {
            let cfg = self.config.read().await;
            let mut roots = cfg.storage.media_roots.clone();
            roots.push(cfg.media.music_root.clone());
            roots.push(cfg.media.book_root.clone());
            roots.push(item.root_path.clone());
            roots
                .into_iter()
                .filter(|p| !p.as_os_str().is_empty())
                .filter_map(|p| std::fs::canonicalize(&p).ok())
                .collect()
        };
        let file_path = mf.path.clone();
        let meta = std::fs::symlink_metadata(&file_path)
            .map_err(|e| MonarrError::NotFound(format!("audio file missing on disk: {e}")))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(MonarrError::Policy(
                "audio verification rejects symlinks and non-regular files".into(),
            ));
        }
        let canon = file_path.canonicalize().map_err(|e| {
            MonarrError::Policy(format!("failed to canonicalize audio file path: {e}"))
        })?;
        if allowed_roots.is_empty() || !allowed_roots.iter().any(|r| canon.starts_with(r)) {
            return Err(MonarrError::Policy(
                "audio file path escapes configured media roots".into(),
            ));
        }

        let mut proof = tokio::task::spawn_blocking(move || {
            monarr_media::verify_audio_middle_frame_path(&canon)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("audio verification task failed: {e}")))??;
        if let Some(obj) = proof.as_object_mut() {
            obj.insert("catalog_item_id".to_owned(), json!(item.id));
            obj.insert("media_file_id".to_owned(), json!(mf.id));
        }
        Ok(proof)
    }

    #[cfg(feature = "media-music")]
    async fn music_albums_monitor(&self, album_ids: Vec<String>, monitored: bool) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::Music, "music_albums_monitor")
            .await?;
        if album_ids.is_empty() || album_ids.len() > 200 {
            return Err(MonarrError::Parse(
                "album_ids must contain between 1 and 200 entries".into(),
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(album_ids.len());
        let mut normalized_ids = Vec::with_capacity(album_ids.len());
        for raw in album_ids {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                return Err(MonarrError::Parse(
                    "album_ids cannot contain empty strings".into(),
                ));
            }
            if !seen.insert(trimmed.clone()) {
                return Err(MonarrError::Parse(format!(
                    "duplicate album_id '{trimmed}' in batch"
                )));
            }
            normalized_ids.push(trimmed);
        }

        let artists = self.db.list_catalog_items(Some(MediaKind::Music)).await?;
        let mut album_nodes_by_id: std::collections::HashMap<String, monarr_core::CatalogNode> =
            std::collections::HashMap::new();
        for artist in artists {
            if artist.kind.is_restricted() {
                continue;
            }
            for node in self.db.list_catalog_nodes(&artist.id).await? {
                if node.node_kind == monarr_core::CatalogNodeKind::Album {
                    album_nodes_by_id.insert(node.id.clone(), node);
                }
            }
        }

        let now = Utc::now();
        let mut nodes_to_update = Vec::with_capacity(normalized_ids.len());
        let mut resolved_ids = Vec::with_capacity(normalized_ids.len());
        for aid in &normalized_ids {
            let internal = if album_nodes_by_id.contains_key(aid) {
                aid.clone()
            } else if let Ok(num) = aid.parse::<u64>() {
                self.db
                    .resolve_compat_id("lidarr", "album", num)
                    .await?
                    .filter(|iid| album_nodes_by_id.contains_key(iid))
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!("music album '{aid}' not found"))
                    })?
            } else {
                return Err(MonarrError::NotFound(format!(
                    "music album '{aid}' not found"
                )));
            };
            let mut node = album_nodes_by_id
                .get(&internal)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("music album '{aid}' not found")))?;
            node.monitored = monitored;
            node.updated_at = now;
            resolved_ids.push(node.id.clone());
            nodes_to_update.push(node);
        }

        self.db.upsert_catalog_nodes_batch(&nodes_to_update).await?;
        Ok(json!({
            "updated": nodes_to_update.len(),
            "monitored": monitored,
            "album_ids": resolved_ids,
        }))
    }

    #[cfg(feature = "media-music")]
    async fn music_retag_preview(
        &self,
        artist_id: Option<&str>,
        album_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        let artist_filter = match artist_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                if let Ok(num) = raw.parse::<u64>() {
                    Some(
                        self.db
                            .resolve_compat_id("lidarr", "artist", num)
                            .await?
                            .unwrap_or_else(|| raw.to_owned()),
                    )
                } else {
                    Some(raw.to_owned())
                }
            }
            None => None,
        };
        let album_filter = match album_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                if let Ok(num) = raw.parse::<u64>() {
                    Some(
                        self.db
                            .resolve_compat_id("lidarr", "album", num)
                            .await?
                            .unwrap_or_else(|| raw.to_owned()),
                    )
                } else {
                    Some(raw.to_owned())
                }
            }
            None => None,
        };

        let artists = self.db.list_catalog_items(Some(MediaKind::Music)).await?;
        let mut previews = Vec::new();
        for artist in artists {
            if artist.kind.is_restricted() {
                continue;
            }
            if artist_filter
                .as_deref()
                .is_some_and(|want| want != artist.id)
            {
                continue;
            }
            let nodes = self.db.list_catalog_nodes(&artist.id).await?;
            let node_by_id: std::collections::HashMap<&str, &monarr_core::CatalogNode> =
                nodes.iter().map(|n| (n.id.as_str(), n)).collect();
            let files = self.db.list_media_files(Some(artist.id.clone())).await?;
            let details = self
                .db
                .list_media_file_details_for_item(&artist.id)
                .await
                .unwrap_or_default();
            let det_by_file: std::collections::HashMap<&str, &monarr_db::MediaFileDetailsRow> =
                details
                    .iter()
                    .map(|d| (d.media_file_id.as_str(), d))
                    .collect();

            for mf in files {
                let det = det_by_file.get(mf.id.as_str()).copied();
                let linked_track = det
                    .and_then(|d| {
                        d.node_ids
                            .iter()
                            .find_map(|nid| node_by_id.get(nid.as_str()).copied())
                    })
                    .filter(|n| n.node_kind == monarr_core::CatalogNodeKind::Track);
                let linked_album = linked_track.and_then(|track| {
                    let mut cur = track.parent_node_id.as_deref();
                    while let Some(pid) = cur {
                        let Some(parent) = node_by_id.get(pid).copied() else {
                            break;
                        };
                        if parent.node_kind == monarr_core::CatalogNodeKind::Album {
                            return Some(parent);
                        }
                        cur = parent.parent_node_id.as_deref();
                    }
                    None
                });
                if let Some(want_album) = album_filter.as_deref() {
                    if linked_album.map(|a| a.id.as_str()) != Some(want_album) {
                        continue;
                    }
                }
                let mut changes = Vec::new();
                let existing_artist = det.and_then(|d| d.release_group.as_deref()).unwrap_or("");
                if !artist.title.trim().is_empty() && existing_artist != artist.title {
                    changes.push(json!({
                        "field": "albumArtist",
                        "existingValue": existing_artist,
                        "newValue": artist.title,
                    }));
                }
                if let Some(album) = linked_album {
                    changes.push(json!({
                        "field": "album",
                        "existingValue": det.and_then(|d| d.edition.as_deref()).unwrap_or(""),
                        "newValue": album.title,
                    }));
                }
                if let Some(track) = linked_track {
                    changes.push(json!({
                        "field": "title",
                        "existingValue": mf.path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
                        "newValue": track.title,
                    }));
                    if let Some(num) = track.index_number {
                        changes.push(json!({
                            "field": "trackNumber",
                            "existingValue": null,
                            "newValue": num,
                        }));
                    }
                }
                previews.push(json!({
                    "catalog_item_id": artist.id,
                    "album_id": linked_album.map(|a| a.id.as_str()),
                    "track_id": linked_track.map(|t| t.id.as_str()),
                    "media_file_id": mf.id,
                    "path": mf.path.to_string_lossy(),
                    "changes": changes,
                }));
            }
        }
        Ok(json!({
            "dry_run": true,
            "files_modified": 0,
            "count": previews.len(),
            "items": previews,
        }))
    }

    async fn transition_import_books(&self, req: Value) -> Result<Value> {
        self.cp_transition_import_books(req).await
    }

    async fn transition_import_comics(&self, req: Value) -> Result<Value> {
        self.cp_transition_import_comics(req).await
    }

    #[cfg(feature = "media-books")]
    async fn books_evaluate_variants(&self, req: Value) -> Result<Value> {
        use monarr_arr::domains::reading::variants::{
            evaluate_variant_match, filter_author_follow_releases,
            request_is_satisfied_by_available, AuthorFollowPolicy, AuthorWorkRelease,
            ReadingVariantCandidate, ReadingVariantTarget,
        };
        self.gate(ModuleId::MediaBooks)?;
        let Some(obj) = req.as_object() else {
            return Err(MonarrError::Parse(
                "books_evaluate_variants payload must be a JSON object".into(),
            ));
        };
        let mode = obj
            .get("mode")
            .or_else(|| obj.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("match")
            .trim()
            .to_ascii_lowercase();
        match mode.as_str() {
            "match" | "evaluate_variant_match" => {
                let target: ReadingVariantTarget = serde_json::from_value(
                    obj.get("target")
                        .cloned()
                        .ok_or_else(|| MonarrError::Parse("missing 'target'".into()))?,
                )
                .map_err(|e| MonarrError::Parse(format!("invalid reading variant target: {e}")))?;
                let candidate: ReadingVariantCandidate = serde_json::from_value(
                    obj.get("candidate")
                        .cloned()
                        .ok_or_else(|| MonarrError::Parse("missing 'candidate'".into()))?,
                )
                .map_err(|e| {
                    MonarrError::Parse(format!("invalid reading variant candidate: {e}"))
                })?;
                let result = evaluate_variant_match(&target, &candidate);
                serde_json::to_value(result).map_err(|e| MonarrError::Internal(e.to_string()))
            }
            "satisfied" | "request_is_satisfied_by_available" => {
                let target: ReadingVariantTarget = serde_json::from_value(
                    obj.get("target")
                        .cloned()
                        .ok_or_else(|| MonarrError::Parse("missing 'target'".into()))?,
                )
                .map_err(|e| MonarrError::Parse(format!("invalid reading variant target: {e}")))?;
                let available: Vec<ReadingVariantCandidate> = serde_json::from_value(
                    obj.get("available")
                        .cloned()
                        .ok_or_else(|| MonarrError::Parse("missing 'available' array".into()))?,
                )
                .map_err(|e| MonarrError::Parse(format!("invalid 'available' candidates: {e}")))?;
                let satisfied = request_is_satisfied_by_available(&target, &available);
                let results: Vec<Value> = available
                    .iter()
                    .map(|cand| {
                        let res = evaluate_variant_match(&target, cand);
                        json!({
                            "work_id": cand.work_id,
                            "edition_id": cand.edition_id,
                            "matched": res.matched,
                            "reasons": res.reasons,
                        })
                    })
                    .collect();
                Ok(json!({
                    "satisfied": satisfied,
                    "results": results,
                }))
            }
            "author_follow" | "filter_author_follow_releases" => {
                let policy: AuthorFollowPolicy = serde_json::from_value(
                    obj.get("policy")
                        .cloned()
                        .ok_or_else(|| MonarrError::Parse("missing 'policy'".into()))?,
                )
                .map_err(|e| MonarrError::Parse(format!("invalid author follow policy: {e}")))?;
                let releases: Vec<AuthorWorkRelease> = serde_json::from_value(
                    obj.get("releases")
                        .cloned()
                        .ok_or_else(|| MonarrError::Parse("missing 'releases' array".into()))?,
                )
                .map_err(|e| MonarrError::Parse(format!("invalid 'releases' list: {e}")))?;
                let now = match obj.get("now_utc").and_then(Value::as_str) {
                    Some(raw) => chrono::DateTime::parse_from_rfc3339(raw)
                        .map_err(|e| MonarrError::Parse(format!("invalid 'now_utc': {e}")))?
                        .with_timezone(&Utc),
                    None => Utc::now(),
                };
                let decision = filter_author_follow_releases(&policy, &releases, now);
                serde_json::to_value(decision).map_err(|e| MonarrError::Internal(e.to_string()))
            }
            _ => Err(MonarrError::Parse(format!(
                "unsupported books_evaluate_variants mode '{mode}' (expected match, satisfied, or author_follow)"
            ))),
        }
    }

    #[cfg(feature = "notifications")]
    async fn notification_list_channels(&self) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let channels = self.notifiarr.list_db_channels().await?;
        Ok(json!({ "count": channels.len(), "channels": channels }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_upsert_channel(&self, req: Value) -> Result<Value> {
        let _mutation_guard =
            self.try_acquire_transition_read_gate("notification_upsert_channel")?;
        self.gate(ModuleId::Notifications)?;
        self.ensure_mutations_allowed("notification_upsert_channel")
            .await?;
        let input: monarr_arr::ops::notifiarr::UpsertNotificationChannelInput =
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid notification channel payload: {e}"))
            })?;
        let rec = self.notifiarr.upsert_db_channel(input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_delete_channel(&self, id: &str) -> Result<Value> {
        let _mutation_guard =
            self.try_acquire_transition_read_gate("notification_delete_channel")?;
        self.gate(ModuleId::Notifications)?;
        self.ensure_mutations_allowed("notification_delete_channel")
            .await?;
        let deleted = self.notifiarr.delete_db_channel(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_test_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let rec = self.notifiarr.test_db_channel(id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_list_deliveries(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let rows = self
            .notifiarr
            .list_deliveries(None, limit.clamp(1, 500))
            .await?;
        Ok(json!({ "count": rows.len(), "deliveries": rows }))
    }

    // -------------------------------------------------------------------------
    // Deep qBittorrent Control, Fleet Observability & Transfer Operations
    // -------------------------------------------------------------------------

    #[cfg(any(feature = "bt-external", feature = "swarm"))]
    async fn bt_piece_states(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Swarm])?;
        if self.db.transfer_hash_is_restricted(info_hash).await? {
            return Err(MonarrError::NotFound("transfer not found".into()));
        }
        #[cfg(feature = "swarm")]
        if let Some(backend) = self.transfers.backend_for_instance("monarr_swarm").await {
            if backend.kind() == monarr_core::TransferBackendKind::MonarrSwarm
                && backend.get_transfer(info_hash).await?.is_some()
            {
                self.gate(ModuleId::Swarm)?;
                let states = backend.piece_states(info_hash).await?;
                return Ok(
                    json!({"info_hash":info_hash,"instance_id":backend.instance_id(),"states":states,"pieces":states}),
                );
            }
        }
        #[cfg(feature = "bt-external")]
        {
            self.gate(ModuleId::BtExternal)?;
            let qb = self
                .transfers
                .find_qbit_backend_for_transfer(info_hash)
                .await?;
            let states = qb.piece_states_impl(info_hash).await?;
            Ok(
                json!({"info_hash": info_hash,"instance_id":qb.instance_id(),"states":states,"pieces":states}),
            )
        }
        #[cfg(not(feature = "bt-external"))]
        Err(MonarrError::NotFound("transfer not found".into()))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_list_categories(&self, instance_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let cats = self
            .transfers
            .list_categories_for_instance(instance_id)
            .await?;
        Ok(json!({ "count": cats.len(), "categories": cats }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_upsert_category(
        &self,
        instance_id: Option<&str>,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<Value> {
        let opts = monarr_core::QbitCategoryOptions {
            save_path: save_path.to_string(),
            download_path: download_path.map(ToOwned::to_owned),
            download_path_enabled: download_path.map(|s| !s.trim().is_empty()),
            ..Default::default()
        };
        self.bt_upsert_category_with_options(instance_id, name, opts)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn bt_upsert_category_with_options(
        &self,
        instance_id: Option<&str>,
        name: &str,
        opts: monarr_core::QbitCategoryOptions,
    ) -> Result<Value> {
        self.cp_bt_upsert_category_with_options(instance_id, name, opts)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn bt_remove_categories(
        &self,
        instance_id: Option<&str>,
        names: Vec<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_remove_categories")
            .await?;
        let count = names.len();
        self.transfers
            .remove_categories_for_instance(instance_id, &names)
            .await?;
        Ok(json!({ "ok": true, "removed": count, "names": names }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_list_tags(&self, instance_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let tags = self.transfers.list_tags_for_instance(instance_id).await?;
        Ok(json!({ "count": tags.len(), "tags": tags }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_create_tags(&self, instance_id: Option<&str>, tags: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_create_tags").await?;
        Self::validate_manual_tags(&tags)?;
        self.transfers
            .create_tags_for_instance(instance_id, &tags)
            .await?;
        Ok(json!({ "ok": true, "tags": tags }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_delete_tags(&self, instance_id: Option<&str>, tags: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_delete_tags").await?;
        Self::validate_manual_tags(&tags)?;
        let count = tags.len();
        self.transfers
            .delete_tags_for_instance(instance_id, &tags)
            .await?;
        Ok(json!({ "ok": true, "deleted": count, "tags": tags }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_set_queue_priority")
            .await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let qb = self.qbit_for_owner(&owner).await?;
        qb.set_queue_priority(info_hash, op).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "op": op }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_rename_file(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_rename_file").await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let qb = self.qbit_for_owner(&owner).await?;
        qb.rename_file_impl(info_hash, old_path, new_path).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
        )
    }

    #[cfg(feature = "bt-external")]
    async fn bt_rename_folder(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_rename_folder").await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let qb = self.qbit_for_owner(&owner).await?;
        qb.rename_folder_impl(info_hash, old_path, new_path).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
        )
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_reannounce(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_reannounce").await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        owner.reannounce_transfer(info_hash).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        if self.transfer_hash_is_restricted(info_hash).await? {
            return Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on any active backend"
            )));
        }
        self.transfers.export_torrent(info_hash).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_set_share_limits(
        &self,
        info_hash: &str,
        ratio_limit: Option<f64>,
        seed_time_mins: Option<i64>,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_set_share_limits").await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let patch = TransferTuningPatch {
            ratio_limit,
            seeding_time_limit_mins: seed_time_mins,
            ..Default::default()
        };
        owner.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_set_file_priority(
        &self,
        info_hash: &str,
        file_indices: Vec<usize>,
        prio: u8,
    ) -> Result<Value> {
        self.cp_bt_set_file_priority(info_hash, file_indices, prio)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_toggle_sequential(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_toggle_sequential")
            .await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let detail = owner.inspect_transfer(info_hash).await?;
        let next = !detail.sequential_download;
        let patch = TransferTuningPatch {
            sequential_download: Some(next),
            ..Default::default()
        };
        owner.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "sequential_download": next }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_toggle_first_last(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_toggle_first_last")
            .await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let detail = owner.inspect_transfer(info_hash).await?;
        let next = !detail.first_last_piece_prio;
        let patch = TransferTuningPatch {
            first_last_piece_prio: Some(next),
            ..Default::default()
        };
        owner.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "first_last_piece_prio": next }))
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_rename(&self, info_hash: &str, new_name: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("transfer_rename").await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_transfer_visible(info_hash).await?;
        let owner = self.legacy_write_backend(info_hash).await?;
        let qb = self.qbit_for_owner(&owner).await?;
        qb.rename_transfer_impl(info_hash, new_name).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "name": new_name }))
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_webseeds(&self, info_hash: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        if self.transfer_hash_is_restricted(info_hash).await? {
            return Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on any active qBittorrent instance"
            )));
        }
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        let webseeds = qb.webseeds_impl(info_hash).await?;
        Ok(json!({ "info_hash": info_hash, "count": webseeds.len(), "webseeds": webseeds }))
    }

    #[cfg(any(feature = "bt-external", feature = "swarm"))]
    async fn transfer_batch_control(&self, req: Value) -> Result<Value> {
        #[cfg(feature = "swarm")]
        if let Some(report) = self.try_swarm_batch(&req).await? {
            return Ok(report);
        }
        #[cfg(feature = "bt-external")]
        {
            if [req.get("instance_id"), req.pointer("/attempt/instance_id")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|id| id.trim().eq_ignore_ascii_case("monarr_swarm"))
            {
                self.check_legacy_swarm_batch_owner(&req).await?;
            }
            self.preflight_batch_remove_visibility(&req).await?;
            return self.cp_transfer_batch_control(req).await;
        }
        #[cfg(not(feature = "bt-external"))]
        {
            let _ = req;
            Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
        }
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instances_list(&self) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let instances = self.transfers.qbit_instances_snapshot().await;
        Ok(json!({
            "count": instances.len(),
            "instances": instances,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_preferences_get(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let prefs = qb.get_safe_preferences().await?;
        serde_json::to_value(prefs).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_preferences_patch(
        &self,
        instance_id: &str,
        patch: Value,
    ) -> Result<Value> {
        self.cp_qbit_instance_preferences_patch(instance_id, patch)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_logs(
        &self,
        instance_id: &str,
        kind: &str,
        last_known_id: Option<i64>,
        limit: usize,
    ) -> Result<Value> {
        self.cp_qbit_instance_logs(instance_id, kind, last_known_id, limit)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_verify_paths(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_instance_verify_paths(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_diagnose(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let diag = qb.diagnose_instance().await?;
        serde_json::to_value(diag).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_network_interfaces(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let interfaces = qb.network_interfaces().await?;
        Ok(json!({
            "instance_id": qb.instance_id(),
            "count": interfaces.len(),
            "interfaces": interfaces,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_test(&self, req: Value) -> Result<Value> {
        self.cp_qbit_instance_test(req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_session_control(&self, instance_id: &str, action: &str) -> Result<Value> {
        self.cp_qbit_session_control(instance_id, action).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_speed_limits_v2(
        &self,
        instance_id: &str,
        update: Option<Value>,
    ) -> Result<Value> {
        self.cp_qbit_speed_limits_v2(instance_id, update).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_free_space_at_path(&self, instance_id: &str, path: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let trimmed = path.trim();
        let free_bytes = qb.get_free_space_at_path(trimmed).await?;
        Ok(json!({
            "instance_id": qb.instance_id(),
            "path": trimmed,
            "free_bytes": free_bytes,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_rotate_api_key(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_rotate_api_key(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_fleet_ip_audit(&self) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let audit = self.transfers.audit_fleet_egress_ips().await;
        serde_json::to_value(audit).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_db_health(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_db_health(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_db_backup(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_db_backup(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_db_compact(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_db_compact(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_managed_status(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_managed_status(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_managed_action(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_managed_action(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_hook_ingest(
        &self,
        instance_id: &str,
        timestamp: &str,
        signature: &str,
        raw_body: &[u8],
    ) -> Result<Value> {
        self.cp_qbit_hook_ingest(instance_id, timestamp, signature, raw_body)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_tuner_status(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qbit_cfg = self.find_qbit_config(instance_id).await?;
        let canonical_id = qbit_cfg.effective_instance_id();
        let _serial = self.qbit_preference_writer(&qbit_cfg).await;
        let status = self
            .load_qbit_tuner(&Self::qbit_tuner_key(&qbit_cfg))
            .await?
            .status();
        let mut val =
            serde_json::to_value(status).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("instance_id".into(), Value::String(canonical_id));
        }
        Ok(val)
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_tuner_control(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_tuner_control(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_set_comment(
        &self,
        hashes: &[String],
        comment: &str,
        instance_id: Option<&str>,
    ) -> Result<Value> {
        self.cp_transfer_set_comment(hashes, comment, instance_id)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_piece_availability(&self, info_hash: &str) -> Result<Value> {
        self.cp_transfer_piece_availability(info_hash).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_webseeds_mutate(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.cp_transfer_webseeds_mutate(info_hash, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_add_peers(
        &self,
        hashes: &[String],
        peers: &[String],
        instance_id: Option<&str>,
    ) -> Result<Value> {
        self.cp_transfer_add_peers(hashes, peers, instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn torrent_create(&self, req: Value) -> Result<Value> {
        self.cp_torrent_create(req).await
    }

    // -------------------------------------------------------------------------
    // Parity 12: Kometa Collections, YAML Rules & Poster Overlays
    // -------------------------------------------------------------------------

    #[cfg(feature = "collections")]
    async fn kometa_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let rules =
            monarr_arr::postops::kometa::db::list_kometa_rules(&self.db, None, false).await?;
        let sections: Vec<_> = self
            .db
            .list_plex_sections()
            .await?
            .into_iter()
            .filter(|s| matches!(s.section_type.as_str(), "movie" | "show"))
            .map(|s| json!({"key":s.section_key,"title":s.title,"kind":s.section_type}))
            .collect();
        let cfg = self.kometa.current_cfg();
        Ok(
            json!({ "count": rules.len(), "rules": rules, "sections":sections,
            "schedule":cfg.schedule_cron,"automatic_preview":cfg.dry_run,"poster_automation":cfg.apply_overlays }),
        )
    }

    #[cfg(feature = "collections")]
    async fn kometa_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_upsert_rule").await?;
        let mut rule: monarr_arr::postops::kometa::db::KometaRuleRow = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid kometa rule payload: {e}")))?;
        let create = rule.id.trim().is_empty();
        if create {
            rule.id = uuid::Uuid::new_v4().to_string();
            rule.enabled = false;
        } else if monarr_arr::postops::kometa::db::get_kometa_rule(&self.db, &rule.id)
            .await?
            .is_none()
        {
            return Err(MonarrError::NotFound("Collection rule not found".into()));
        }
        monarr_arr::postops::kometa::rules::validate_rule(&rule)?;
        rule.updated_at = chrono::Utc::now();
        monarr_arr::postops::kometa::db::save_rules(&self.db, &[rule.clone()], create).await?;
        serde_json::to_value(rule).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn kometa_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_delete_rule").await?;
        let deleted = monarr_arr::postops::kometa::db::delete_kometa_rule(&self.db, id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "collections")]
    async fn kometa_import_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        if !dry_run {
            self.ensure_mutations_allowed("kometa_import_yaml").await?;
        }
        use monarr_arr::postops::kometa::{db, rules};
        let mut parsed = rules::parse_kometa_yaml(yaml)?;
        if parsed.rules.is_empty() {
            return Err(MonarrError::Parse(
                "No supported collection or poster rules.".into(),
            ));
        }
        let current = db::list_kometa_rules(&self.db, None, false).await?;
        let mut names = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for r in current {
            names.insert((r.rule_kind, r.name.trim().to_lowercase()));
            ids.insert(r.id);
        }
        for r in &mut parsed.rules {
            r.enabled = false;
            rules::validate_rule(r)?;
            if !names.insert((r.rule_kind.clone(), r.name.trim().to_lowercase()))
                || !ids.insert(r.id.clone())
            {
                return Err(MonarrError::Policy(format!(
                    "Duplicate rule '{}'. Rename it or edit the existing rule.",
                    r.name
                )));
            }
        }
        let imported_rules = if dry_run {
            0
        } else {
            db::save_rules(&self.db, &parsed.rules, true).await?;
            parsed.rules.len()
        };
        Ok(json!({
            "dry_run": dry_run,
            "imported_rules": imported_rules,
            "parsed": parsed,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
        self.cp_kometa_dry_run(rule_ids).await
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_sync_plex(&self, req: Value) -> Result<Value> {
        self.cp_kometa_sync_plex(req).await
    }

    #[cfg(feature = "collections")]
    async fn kometa_overlay_status(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let states =
            monarr_arr::postops::kometa::db::list_public_kometa_overlay_states(&self.db, None)
                .await?;
        let applied_count = states.iter().filter(|s| s.applied_hash.is_some()).count();
        let originals_bytes = self
            .kometa
            .compositor()
            .originals_store()
            .attributed_bytes(states.iter().map(|s| s.original_rel_path.as_str()));
        Ok(json!({
            "total": states.len(),
            "applied_count": applied_count,
            "originals_bytes": originals_bytes,
            "states": states,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_preview(&self, item_id: &str, req: Value) -> Result<Value> {
        self.cp_kometa_overlay_preview(item_id, req).await
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_apply(&self, req: Value) -> Result<Value> {
        self.cp_kometa_overlay_apply(req).await
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
        self.cp_kometa_overlay_reset(item_id).await
    }

    async fn mcp_audit_list(&self, limit: usize) -> Result<Value> {
        let rows = self.db.list_mcp_audit(limit.clamp(1, 200)).await?;
        Ok(json!({ "items": rows }))
    }

    async fn list_buckets(&self) -> Result<Value> {
        self.cp_list_buckets().await
    }

    async fn create_bucket(&self, req: Value) -> Result<Value> {
        self.cp_create_bucket(req).await
    }

    async fn update_bucket(&self, id: &str, req: Value) -> Result<Value> {
        self.cp_update_bucket(id, req).await
    }

    async fn delete_bucket(&self, id: &str) -> Result<Value> {
        self.cp_delete_bucket(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn bulk_edit_movie_tags(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("bulk_edit_movie_tags")
            .await?;
        let parsed: monarr_media::tv_automation::VideoBulkEditRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid movie tag edit: {e}")))?;
        let rep = self.media.bulk_edit_movie_tags(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn catalog_video_tags(&self, kind: MediaKind, item_id: Option<&str>) -> Result<Value> {
        if !matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            return Err(MonarrError::Policy(
                "Expected a TV or movie catalog.".into(),
            ));
        }
        self.gate_media_kind(Some(kind))?;
        let mut by_item = self.db.list_item_tags_by_kind(Some(kind)).await?;
        let mut labels = std::collections::BTreeSet::new();
        let mut rules = std::collections::BTreeSet::new();
        for tags in by_item.values() {
            labels.extend(tags.iter().cloned());
        }
        let profiles = self
            .db
            .list_delay_profiles(Some(kind))
            .await?
            .into_iter()
            .map(|p| p.profile_json)
            .chain(
                self.db
                    .list_release_profiles(Some(kind))
                    .await?
                    .into_iter()
                    .filter(|p| p.enabled)
                    .map(|p| p.profile_json),
            );
        for profile in profiles {
            if let Some(tags) = profile["tags"].as_array() {
                rules.extend(tags.iter().filter_map(Value::as_str).map(str::to_owned));
            }
        }
        labels.extend(rules.iter().cloned());
        // Do not expose other catalog domains through the tag picker.
        if let Some(id) = item_id {
            let tags = by_item.remove(id).unwrap_or_default();
            Ok(json!({"labels":labels, "rules":rules, "tags":tags}))
        } else {
            Ok(json!({"labels":labels, "rules":rules, "by_item":by_item}))
        }
    }

    async fn catalog_item_buckets(&self) -> Result<std::collections::HashMap<String, String>> {
        self.db.list_catalog_item_buckets().await
    }

    #[cfg(feature = "media-library")]
    async fn update_library_item(&self, id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        self.cp_update_library_item(id, req).await
    }

    async fn unified_search(&self, query: &str, sources: Option<&str>) -> Result<Value> {
        self.cp_unified_search(query, sources, false, None).await
    }

    async fn unified_search_with_options(
        &self,
        query: &str,
        sources: Option<&str>,
        youtube_all: bool,
        language: Option<&str>,
    ) -> Result<Value> {
        self.cp_unified_search(query, sources, youtube_all, language)
            .await
    }

    async fn unified_search_add(&self, req: Value) -> Result<Value> {
        self.cp_unified_search_add(req).await
    }

    async fn job_metrics(&self) -> Result<monarr_kernel::control::JobMetrics> {
        job_metrics::collect_job_metrics(&self.db).await
    }

    #[cfg(all(unix, feature = "web"))]
    async fn mycelium_web_read(
        &self,
        user_id: &str,
        request: monarr_kernel::control::MyceliumWebRead,
    ) -> std::result::Result<Value, monarr_kernel::control::MyceliumWebError> {
        use monarr_kernel::control::MyceliumWebError::Unavailable;
        let _transition = self
            .try_acquire_transition_read_gate("mycelium_web")
            .map_err(|_| Unavailable)?;
        self.gate(ModuleId::Web).map_err(|_| Unavailable)?;
        if self.embedded_owner(&*self.config.read().await) {
            return Err(Unavailable);
        }
        let response = crate::ecosystem::web_read(user_id, request).await?;
        self.gate(ModuleId::Web).map_err(|_| Unavailable)?;
        if self.embedded_owner(&*self.config.read().await) {
            return Err(Unavailable);
        }
        Ok(response)
    }

    #[cfg(feature = "swarm")]
    async fn swarm_policy_revision(&self) -> Result<String> {
        let _guard = self.try_acquire_transition_read_gate("mycelium_policy")?;
        self.gate(ModuleId::Swarm)?;
        self.swarm.ingest_policy_revision().await
    }

    #[cfg(feature = "swarm")]
    async fn swarm_set_policy(&self, payload: Value, actor: &str, revision: &str) -> Result<Value> {
        let _guard = self.try_acquire_transition_read_gate("mycelium_policy")?;
        self.gate(ModuleId::Swarm)?;
        let save = payload.get("dry_run").and_then(Value::as_bool) == Some(false);
        if save {
            self.ensure_mutations_allowed("mycelium").await?;
        }
        let response = self
            .swarm
            .reviewed_ingest_policy(payload, actor, revision)
            .await?;
        if save {
            self.backfill.settings_changed();
        }
        Ok(response)
    }

    async fn swarm_dispatch(&self, action: &str, payload: Value, actor: &str) -> Result<Value> {
        #[cfg(feature = "swarm")]
        {
            self.cp_swarm_dispatch(action, payload, actor).await
        }
        #[cfg(not(feature = "swarm"))]
        {
            let _ = (action, payload, actor);
            Err(MonarrError::ModuleNotCompiled(ModuleId::Swarm))
        }
    }
}

#[cfg(feature = "swarm")]
fn append_tracker_domain_hint(input: &mut Value, raw_domain: Option<&str>) {
    let Some(domain) = raw_domain.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(obj) = input.as_object_mut() else {
        return;
    };
    let entry = obj
        .entry("source_announce_urls")
        .or_insert_with(|| json!([]));
    if let Some(arr) = entry.as_array_mut() {
        arr.push(json!(domain));
    } else {
        *entry = json!([domain]);
    }
}

#[cfg(all(test, feature = "swarm"))]
mod swarm_hint_tests {
    use super::*;

    #[test]
    fn append_tracker_domain_hint_preserves_existing_urls_and_ignores_blank() {
        let mut input = json!({"source_announce_urls": ["https://tracker.example/announce"]});
        append_tracker_domain_hint(&mut input, Some("   "));
        append_tracker_domain_hint(&mut input, Some(""));
        append_tracker_domain_hint(&mut input, None);
        assert_eq!(
            input["source_announce_urls"],
            json!(["https://tracker.example/announce"])
        );

        append_tracker_domain_hint(&mut input, Some("  hint.example  "));
        assert_eq!(
            input["source_announce_urls"],
            json!(["https://tracker.example/announce", "hint.example"])
        );

        let mut empty = json!({});
        append_tracker_domain_hint(&mut empty, Some("first.example"));
        assert_eq!(empty["source_announce_urls"], json!(["first.example"]));
    }
}

#[cfg(feature = "swarm")]
impl MonarrRuntime {
    pub(crate) async fn read_embedded_mycelium(
        &self,
        read: monarr_swarm::EmbeddedRead,
    ) -> Result<Value> {
        let _guard = self.try_acquire_transition_read_gate("mycelium_read")?;
        self.gate(ModuleId::Swarm)?;
        let policy = matches!(read, monarr_swarm::EmbeddedRead::IngestPolicy);
        let mut value = self.swarm.read_embedded(read).await?;
        if policy {
            value["backfill"] = self.backfill.status().await;
        }
        self.gate(ModuleId::Swarm)?;
        monarr_core::redact_json_secrets(&mut value);
        Ok(value)
    }

    async fn cp_swarm_dispatch(
        &self,
        action: &str,
        mut payload: Value,
        actor: &str,
    ) -> Result<Value> {
        use monarr_swarm::EmbeddedRead;
        if action == "ingest_policy_set" {
            return Err(MonarrError::Policy(
                "Mycelium sharing settings require a policy review".into(),
            ));
        }
        if actor.trim().is_empty() || actor.chars().any(char::is_control) {
            return Err(MonarrError::Policy("Mycelium operator required".into()));
        }
        // The existing web and MCP observers share the CLI's open-owner
        // checks. None of these methods accepts an identity or an action
        // from request data.
        let read = match action {
            "status" => Some(EmbeddedRead::Status),
            "standing" => Some(EmbeddedRead::Standing),
            "tree" => Some(EmbeddedRead::Tree),
            "requests" => Some(EmbeddedRead::Requests),
            "flags" => Some(EmbeddedRead::Flags),
            "ingest_policy" => Some(EmbeddedRead::IngestPolicy),
            "diagnostics" => Some(EmbeddedRead::Diagnostics),
            _ => None,
        };
        if let Some(read) = read {
            if !payload.is_null() && !payload.as_object().is_some_and(|fields| fields.is_empty()) {
                return Err(MonarrError::Policy(
                    "Unexpected Mycelium read arguments".into(),
                ));
            }
            return self.read_embedded_mycelium(read).await;
        }
        let secret_field = match action {
            "voucher_redeem" => Some("voucher"),
            "billing_activate_seat" => Some("ticket"),
            "billing_confirm_activation" => Some("proof"),
            "invites" => Some("lease"),
            _ => None,
        };
        let secret = secret_field.and_then(|field| match payload.get_mut(field).map(Value::take) {
            Some(Value::String(raw)) => Some(SecretString::new(raw)),
            _ => None,
        });
        self.dispatch_mycelium(action, payload, secret.as_ref(), Some(actor))
            .await
    }

    pub(crate) async fn dispatch_mycelium(
        &self,
        action: &str,
        mut payload: Value,
        secret: Option<&SecretString>,
        actor: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::Swarm)?;
        let _guard = if payload.get("dry_run").and_then(Value::as_bool) == Some(false) {
            Some(self.try_acquire_transition_read_gate("mycelium")?)
        } else {
            None
        };
        if _guard.is_some() {
            self.ensure_mutations_allowed("mycelium").await?;
        }
        if action == "ingest_backfill" {
            // Backfill requires an authenticated caller from the control
            // plane. Never infer a reviewer from a body field or CLI default.
            let actor =
                actor.ok_or_else(|| MonarrError::Policy("Mycelium operator required".into()))?;
            return self
                .backfill
                .request(&self.swarm, &self.db, &self.vault, actor, &payload)
                .await;
        }
        if action == "ingest_policy" {
            let mut policy = self.swarm.dispatch(action, payload, None, None).await?;
            policy["backfill"] = self.backfill.status().await;
            return Ok(policy);
        }
        if action == "ingest_preview" {
            let file_id = payload["media_file_id"].as_str().map(str::to_owned);
            let mut inputs = self.db.ingest_preview_candidates(file_id).await?;
            // Supplemental tracker hints may only restrict the authoritative DB provenance.
            let hint_domain = payload["source_tracker_domain"].as_str().map(str::to_owned);
            for input in &mut inputs {
                append_tracker_domain_hint(input, hint_domain.as_deref());
                if payload["source_backend"]
                    .as_str()
                    .is_some_and(|s| input["source_backend"] != s)
                {
                    input["exclusive"] = json!(true);
                }
            }
            payload = json!({"dry_run":true,"candidates":inputs});
        }
        let slot = match action {
            "voucher_redeem"
            | "voucher_reconcile"
            | "billing_activate_seat"
            | "billing_confirm_activation" => Some("swarm.billing_token"),
            "invites" | "flag_submit" | "bounty_fill" | "retract" | "request_create" => {
                Some("swarm.node_ed25519_pkcs8")
            }
            _ => None,
        };
        let credential = if let Some(name) = slot {
            self.db
                .get_vault_secret_blob(name)
                .await?
                .map(|b| self.vault.open(name, &b.ciphertext, &b.nonce))
                .transpose()?
        } else {
            None
        };
        let wake =
            matches!(action, "ingest_policy_set" | "cryo_freeze") && payload["dry_run"] == false;
        let response = self
            .swarm
            .dispatch_as(
                action,
                payload,
                secret,
                credential.as_ref(),
                actor.unwrap_or("embedded:local-cli"),
            )
            .await?;
        if wake {
            self.backfill.settings_changed();
        }
        Ok(response)
    }
}

#[cfg(all(test, feature = "media-music", feature = "media-feeds"))]
mod tests {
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

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn youtube_edition_needs_local_evidence_and_a_released_original() {
        let tmp = TempDirGuard::new("monarr-yt-edition");
        let root = tmp.0.canonicalize().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = root.clone();
        cfg.general.db_path = Some(root.join("monarr.db"));
        cfg.modules.media_tv = true;
        cfg.modules.media_feeds = true;
        let rt = MonarrRuntime::build(cfg).await.unwrap();
        let now = Utc::now();
        let base = CatalogItem {
            id: "original".into(),
            kind: MediaKind::Tv,
            title: "Example".into(),
            year: Some(2009),
            external_id: None,
            monitored: false,
            quality_profile: "default".into(),
            root_path: root.join("Example"),
            status: "partial".into(),
            metadata_json: json!({"tvdb_id":123}),
            created_at: now,
            updated_at: now,
        };
        let dub = CatalogItem {
            id: "edition".into(),
            title: "Example (RU)".into(),
            year: None,
            root_path: root.join("Example (RU)"),
            status: "available".into(),
            metadata_json: json!({"source_app":"filesystem","file_count":1}),
            ..base.clone()
        };
        rt.db.upsert_catalog_item(&base).await.unwrap();
        rt.db.upsert_catalog_item(&dub).await.unwrap();
        let mut episode = monarr_core::CatalogNode {
            id: "episode".into(),
            catalog_item_id: base.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode One".into(),
            monitored: false,
            air_or_release_at: Some(now),
            status: monarr_core::NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_nodes_batch(std::slice::from_ref(&episode))
            .await
            .unwrap();
        let eligible = || rt.youtube_edition_released(&dub.id, None, None);
        assert!(!eligible().await.unwrap());
        std::fs::create_dir_all(&dub.root_path).unwrap();
        let path = dub.root_path.join("episode.mp4");
        std::fs::write(&path, [42; 4096]).unwrap();
        let file = monarr_db::MediaFileEntry::discovered(
            &dub.id,
            path.clone(),
            &std::fs::metadata(&path).unwrap(),
        );
        rt.db.insert_media_file(&file).await.unwrap();
        assert!(eligible().await.unwrap());
        assert!(rt
            .media
            .ensure_search_released(&dub.id, None, None)
            .await
            .is_err());
        assert!(!rt
            .youtube_edition_released(&dub.id, Some("missing"), None)
            .await
            .unwrap());
        assert!(!rt
            .youtube_edition_released(&dub.id, None, Some(1))
            .await
            .unwrap());
        episode.air_or_release_at = Some(now + chrono::Duration::days(10));
        rt.db
            .upsert_catalog_nodes_batch(std::slice::from_ref(&episode))
            .await
            .unwrap();
        assert!(matches!(eligible().await, Err(MonarrError::Policy(_))));
        episode.air_or_release_at = Some(now);
        rt.db.upsert_catalog_nodes_batch(&[episode]).await.unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!eligible().await.unwrap());
        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn interactive_search_skips_youtube_fallback_for_catalog_coverage_kinds() {
        let tmp = TempDirGuard::new("monarr-interactive-no-yt");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.indexers = true;
        cfg.modules.music_catalog = true;
        cfg.modules.media_feeds = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        let item = CatalogItem {
            id: "music-yt-guard".to_string(),
            kind: MediaKind::Music,
            title: "Example Album".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "lossless-flac".to_string(),
            root_path: tmp.0.join("music"),
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&item).await.unwrap();
        let node = monarr_core::CatalogNode {
            id: "track-1".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Track One".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_nodes_batch(&[node]).await.unwrap();

        let res = rt
            .interactive_search(
                &item.id,
                json!({ "include_youtube": true, "node_id": "track-1" }),
            )
            .await
            .expect("interactive search");
        assert!(res["results"].as_array().is_some_and(Vec::is_empty));
        assert!(res["youtube_candidates"]
            .as_array()
            .is_some_and(Vec::is_empty));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "media-library")]
    #[test]
    fn interactive_youtube_fallback_decision_requires_enabled_feeds_explicit_opt_in_and_eligible_video(
    ) {
        use monarr_core::CatalogNodeKind;

        assert!(!should_lookup_interactive_youtube_fallback(
            false,
            true,
            MediaKind::Tv,
            None,
        ));
        assert!(!should_lookup_interactive_youtube_fallback(
            false,
            true,
            MediaKind::Movie,
            None,
        ));
        assert!(!should_lookup_interactive_youtube_fallback(
            true,
            false,
            MediaKind::Tv,
            None,
        ));
        assert!(!should_lookup_interactive_youtube_fallback(
            true,
            false,
            MediaKind::Movie,
            None,
        ));
        for ineligible in [
            MediaKind::Music,
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
            MediaKind::Subtitle,
            MediaKind::Adult,
            MediaKind::ChannelFeed,
            MediaKind::LiveChannel,
        ] {
            assert!(
                !should_lookup_interactive_youtube_fallback(true, true, ineligible, None),
                "expected {ineligible:?} to be ineligible for YouTube fallback"
            );
        }
        assert!(!should_lookup_interactive_youtube_fallback(
            true,
            true,
            MediaKind::Tv,
            Some(CatalogNodeKind::Event),
        ));

        assert!(should_lookup_interactive_youtube_fallback(
            true,
            true,
            MediaKind::Tv,
            None,
        ));
        assert!(should_lookup_interactive_youtube_fallback(
            true,
            true,
            MediaKind::Tv,
            Some(CatalogNodeKind::Episode),
        ));
        assert!(should_lookup_interactive_youtube_fallback(
            true,
            true,
            MediaKind::Movie,
            None,
        ));
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn interactive_search_skips_youtube_when_feeds_disabled_omitted_or_sports_event() {
        let tmp = TempDirGuard::new("monarr-interactive-yt-gate");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.indexers = true;
        cfg.modules.media_tv = true;
        cfg.modules.media_feeds = false;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        let item = CatalogItem {
            id: "tv-yt-gate".to_string(),
            kind: MediaKind::Tv,
            title: "Example Sports Show".to_string(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("tv"),
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&item).await.unwrap();

        let episode_node = monarr_core::CatalogNode {
            id: "ep-1".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".to_string(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: monarr_core::NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let event_node = monarr_core::CatalogNode {
            id: "event-1".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: "City vs United".to_string(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::hours(2)),
            status: monarr_core::NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "sports_event_id": "sportradar:evt-yt-gate",
                "sports_revision": 1,
            }),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_nodes_batch(&[episode_node, event_node])
            .await
            .unwrap();

        let event_id = monarr_core::sports::ProviderId::new("sportradar", "evt-yt-gate").unwrap();
        let mut cal = monarr_core::sports::SportsCalendar::new();
        let incoming = monarr_core::sports::IncomingSportsEvent {
            canonical_id: event_id,
            catalog_item_id: item.id.clone(),
            catalog_node_id: "event-1".to_string(),
            revision: monarr_core::sports::SportsEventRevision {
                revision: 1,
                title: "City vs United".to_string(),
                competition: "Premier League".to_string(),
                home_competitor: Some("City".to_string()),
                away_competitor: Some("United".to_string()),
                doubleheader_game: None,
                schedule: monarr_core::sports::EventScheduleWindow::new(
                    now - chrono::Duration::hours(2),
                    0,
                    Some("UTC".to_string()),
                    Some(120),
                )
                .unwrap(),
                status: monarr_core::sports::SportsEventStatus::Completed,
                postponed_to_utc: None,
                aliases: std::collections::BTreeSet::new(),
                source_updated_at: now,
            },
            recording_refs: Vec::new(),
        };
        let plan = cal.plan_apply(&incoming, now).unwrap();
        cal.apply_planned(plan).unwrap();
        rt.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                monarr_db::sports::save_calendar_tx(&tx, &cal)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        // Disabled media_feeds: empty results and explicit include_youtube=true both skip YouTube.
        for payload in [
            json!({}),
            json!({ "include_youtube": true, "node_id": "ep-1" }),
        ] {
            let res = rt.interactive_search(&item.id, payload).await.unwrap();
            assert!(res["results"].as_array().is_some_and(Vec::is_empty));
            assert!(res["youtube_candidates"]
                .as_array()
                .is_some_and(Vec::is_empty));
        }

        // Hot-reload media_feeds=true: still skips YouTube when omitted or targeting a sports event.
        rt.apply_module_toggle(ModuleId::MediaFeeds, true)
            .await
            .unwrap();
        for payload in [
            json!({ "node_id": "ep-1" }),
            json!({ "include_youtube": true, "node_id": "event-1" }),
        ] {
            let res = rt.interactive_search(&item.id, payload).await.unwrap();
            assert!(res["results"].as_array().is_some_and(Vec::is_empty));
            assert!(res["youtube_candidates"]
                .as_array()
                .is_some_and(Vec::is_empty));
        }

        #[cfg(feature = "media-feeds")]
        {
            // The caller cannot authorize a channel by submitting its name or ID.
            let unlinked = json!({
                "catalog_item_id":item.id, "query":"Example", "node_id":"ep-1",
                "channel_id":"UC5PYHgAzJ1wLEidB58SK6Xw", "source":"youtube"
            });
            assert!(matches!(
                rt.youtube_search_wanted(json!({"query":"Example"})).await,
                Err(MonarrError::Parse(_))
            ));
            assert!(matches!(
                rt.youtube_search_wanted(unlinked.clone()).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                rt.interactive_search(&item.id, unlinked).await,
                Err(MonarrError::Policy(_))
            ));
            let both = rt
                .interactive_search(&item.id, json!({"source":"both", "node_id":"ep-1"}))
                .await
                .unwrap();
            assert_eq!(both["youtube_candidates"], json!([]));
            assert!(both["errors"]["YouTube"]
                .as_str()
                .unwrap()
                .contains("official"));
        }

        // Hot-reload media_feeds=false: explicit include_youtube=true skips YouTube again.
        rt.apply_module_toggle(ModuleId::MediaFeeds, false)
            .await
            .unwrap();
        let res = rt
            .interactive_search(
                &item.id,
                json!({ "include_youtube": true, "node_id": "ep-1" }),
            )
            .await
            .unwrap();
        assert!(res["results"].as_array().is_some_and(Vec::is_empty));
        assert!(res["youtube_candidates"]
            .as_array()
            .is_some_and(Vec::is_empty));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "plex")]
    #[tokio::test]
    async fn plex_artwork_signed_restricted_matches_missing() {
        let tmp = TempDirGuard::new("monarr-plex-signed-restricted");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.plex = true;
        cfg.plex.enabled = true;
        cfg.plex.url = Some("http://127.0.0.1:9".to_string());
        cfg.plex.token = Some(monarr_core::SecretString::new("test-token"));
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let restricted_id = "restricted-plex-item";
        let missing_id = "missing-plex-item";
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'adult', 'Restricted Item', 2024, 1, 'any', '/tmp/adult', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![restricted_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed restricted catalog item");
        rt.db
            .upsert_plex_items_batch(&[monarr_db::plex::PlexItemRow {
                rating_key: "rk-1".to_string(),
                section_key: "1".to_string(),
                item_type: "movie".to_string(),
                parent_rating_key: None,
                title: "Restricted Item".to_string(),
                year: Some(2024),
                catalog_item_id: Some(restricted_id.to_string()),
                catalog_node_id: None,
                match_confidence: Some("exact".to_string()),
                file_path: None,
                guids: Vec::new(),
                thumb_path: Some("/library/metadata/1/thumb".to_string()),
                art_path: Some("/library/metadata/1/art".to_string()),
                view_count: 0,
                last_viewed_at: None,
                added_at: None,
                updated_at: chrono::Utc::now(),
            }])
            .await
            .expect("seed restricted plex item");

        let cache = rt.plex.artwork_cache();
        let exp = chrono::Utc::now().timestamp() + 300;
        let invalid_restricted = rt
            .plex_artwork_signed(restricted_id, 0, "bad-sig")
            .await
            .unwrap_err();
        let invalid_missing = rt
            .plex_artwork_signed(missing_id, 0, "bad-sig")
            .await
            .unwrap_err();
        assert!(matches!(invalid_restricted, MonarrError::Policy(_)));
        assert_eq!(
            format!("{invalid_restricted}"),
            format!("{invalid_missing}")
        );

        let signed_url_r = cache.sign_url_with_exp(restricted_id, exp);
        let sig_r = signed_url_r
            .split("&sig=")
            .nth(1)
            .expect("sig param for restricted")
            .to_string();
        let signed_url_m = cache.sign_url_with_exp(missing_id, exp);
        let sig_m = signed_url_m
            .split("&sig=")
            .nth(1)
            .expect("sig param for missing")
            .to_string();

        let err_r = rt
            .plex_artwork_signed(restricted_id, exp, &sig_r)
            .await
            .unwrap_err();
        let err_m = rt
            .plex_artwork_signed(missing_id, exp, &sig_m)
            .await
            .unwrap_err();
        assert!(matches!(err_r, MonarrError::NotFound(_)), "got {err_r:?}");
        assert!(matches!(err_m, MonarrError::NotFound(_)), "got {err_m:?}");
        assert_eq!(
            format!("{err_r}").replace(restricted_id, "<ID>"),
            format!("{err_m}").replace(missing_id, "<ID>")
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(all(feature = "media-tv", feature = "media-movies"))]
    #[tokio::test]
    async fn tv_and_movie_detail_restricted_matches_missing() {
        let tmp = TempDirGuard::new("monarr-detail-restricted");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let restricted_id = "restricted-detail-item";
        let missing_id = "missing-detail-item";
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'xxx', 'Restricted Detail', 2024, 1, 'any', '/tmp/xxx', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![restricted_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed restricted item");

        let tv_r = rt.tv_series_detail(restricted_id).await.unwrap_err();
        let tv_m = rt.tv_series_detail(missing_id).await.unwrap_err();
        assert!(matches!(tv_r, MonarrError::NotFound(_)), "got {tv_r:?}");
        assert_eq!(
            format!("{tv_r}").replace(restricted_id, "<ID>"),
            format!("{tv_m}").replace(missing_id, "<ID>")
        );

        let mv_r = rt.movie_detail(restricted_id).await.unwrap_err();
        let mv_m = rt.movie_detail(missing_id).await.unwrap_err();
        assert!(matches!(mv_r, MonarrError::NotFound(_)), "got {mv_r:?}");
        assert_eq!(
            format!("{mv_r}").replace(restricted_id, "<ID>"),
            format!("{mv_m}").replace(missing_id, "<ID>")
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn rss_opml_control_plane_gates_and_safe_portable_round_trip() {
        let tmp = TempDirGuard::new("monarr-rss-opml-cp");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.media_feeds = false;
        let rt_disabled = MonarrRuntime::build(cfg).await.expect("build runtime");

        let sample_opml = r#"<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0">
  <head><title>Secret Reader Export</title></head>
  <body>
    <outline type="rss" text="Private Show Title" title="Private Show Title" description="Secret Desc" xmlUrl="https://feeds.example.org/podcast.xml" />
    <outline type="rss" text="Tokenized Feed" xmlUrl="https://feeds.example.org/private.xml?token=supersecret#frag" />
  </body>
</opml>"#;

        let err_export = rt_disabled.rss_export_opml().await.unwrap_err();
        assert!(
            matches!(
                err_export,
                MonarrError::ModuleDisabled(ModuleId::MediaFeeds)
            ),
            "expected ModuleDisabled, got {err_export:?}"
        );
        let err_import = rt_disabled
            .rss_import_opml(sample_opml, false)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err_import,
                MonarrError::ModuleDisabled(ModuleId::MediaFeeds)
            ),
            "expected ModuleDisabled, got {err_import:?}"
        );
        rt_disabled
            .shutdown(std::time::Duration::from_secs(2))
            .await;

        let tmp2 = TempDirGuard::new("monarr-rss-opml-cp-locked");
        let mut cfg2 = MonarrConfig::default();
        cfg2.general.data_dir = tmp2.0.clone();
        cfg2.general.db_path = Some(tmp2.0.join("monarr.db"));
        cfg2.general.lock_runtime_mutations = true;
        cfg2.modules.media_feeds = true;
        let rt_locked = MonarrRuntime::build(cfg2).await.expect("build runtime");

        let dry = rt_locked
            .rss_import_opml(sample_opml, false)
            .await
            .expect("dry-run import allowed under mutation lock");
        assert_eq!(dry["dry_run"], json!(true));
        assert_eq!(dry["count"], json!(1));
        assert_eq!(dry["omitted"], json!(1));
        assert_eq!(dry["inserted"], json!(0));
        let dry_str = dry.to_string();
        assert!(!dry_str.contains("Private Show Title"));
        assert!(!dry_str.contains("Secret Desc"));
        assert!(!dry_str.contains("supersecret"));
        assert!(!dry_str.contains("feeds.example.org"));

        let err_apply_locked = rt_locked
            .rss_import_opml(sample_opml, true)
            .await
            .unwrap_err();
        assert!(
            matches!(err_apply_locked, MonarrError::Policy(_)),
            "expected Policy error when mutations locked, got {err_apply_locked:?}"
        );

        let bad_xml = "<opml><body><outline title=\"LeakTitle\" xmlUrl=\"https://bad.example.org/a?token=leak\"";
        let err_malformed = rt_locked.rss_import_opml(bad_xml, false).await.unwrap_err();
        let err_msg = format!("{err_malformed}");
        assert!(!err_msg.contains("LeakTitle"));
        assert!(!err_msg.contains("bad.example.org"));
        assert!(!err_msg.contains("token=leak"));
        rt_locked.shutdown(std::time::Duration::from_secs(2)).await;

        let tmp3 = TempDirGuard::new("monarr-rss-opml-cp-apply");
        let mut cfg3 = MonarrConfig::default();
        cfg3.general.data_dir = tmp3.0.clone();
        cfg3.general.db_path = Some(tmp3.0.join("monarr.db"));
        cfg3.modules.media_feeds = true;
        let rt = MonarrRuntime::build(cfg3).await.expect("build runtime");

        let existing_input = monarr_db::youtube::NewRssFeedInput {
            id: "existing-secret-feed".to_string(),
            title: "Existing Secret Feed".to_string(),
            feed_url: "https://feeds.example.org/existing.xml?token=keepme".to_string(),
            feed_kind: "podcast".to_string(),
            enabled: true,
            description: Some("Existing description".to_string()),
            poll_interval_secs: 900,
            ..Default::default()
        };
        rt.db.upsert_rss_feed(&existing_input).await.unwrap();

        let applied = rt
            .rss_import_opml(sample_opml, true)
            .await
            .expect("apply opml import");
        assert_eq!(applied["dry_run"], json!(false));
        assert_eq!(applied["count"], json!(1));
        assert_eq!(applied["omitted"], json!(1));
        assert_eq!(applied["inserted"], json!(1));

        let (feeds, total) = rt.db.list_rss_feeds(None, 50, 0).await.unwrap();
        assert_eq!(total, 2);
        let existing = feeds
            .iter()
            .find(|f| f.id == "existing-secret-feed")
            .expect("existing feed preserved");
        assert!(existing.enabled);
        assert_eq!(existing.title, "Existing Secret Feed");

        let imported = feeds
            .iter()
            .find(|f| f.feed_url == "https://feeds.example.org/podcast.xml")
            .expect("imported feed inserted");
        assert!(!imported.enabled);
        assert_ne!(imported.title, "Private Show Title");
        assert!(imported.description.is_none());

        let exported = rt.rss_export_opml().await.expect("export opml");
        assert_eq!(exported["count"], json!(1));
        assert_eq!(exported["omitted"], json!(1));
        let xml_out = exported["xml"].as_str().expect("xml string");
        assert!(xml_out.contains("https://feeds.example.org/podcast.xml"));
        assert!(!xml_out.contains("keepme"));
        assert!(!xml_out.contains("Existing Secret Feed"));
        assert!(!xml_out.contains("Private Show Title"));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "requests")]
    #[tokio::test]
    async fn seerr_compat_user_request_snapshot_gates_and_serializes() {
        let tmp = TempDirGuard::new("monarr-seerr-user-snapshot-cp");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.requests = false;
        let rt_disabled = MonarrRuntime::build(cfg).await.expect("build runtime");
        let err = rt_disabled
            .seerr_compat_user_request_snapshot("user-1")
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::ModuleDisabled(ModuleId::Requests)),
            "expected ModuleDisabled(Requests), got {err:?}"
        );
        rt_disabled
            .shutdown(std::time::Duration::from_secs(2))
            .await;

        let tmp2 = TempDirGuard::new("monarr-seerr-user-snapshot-cp-enabled");
        let mut cfg2 = MonarrConfig::default();
        cfg2.general.data_dir = tmp2.0.clone();
        cfg2.general.db_path = Some(tmp2.0.join("monarr.db"));
        cfg2.modules.requests = true;
        let rt = MonarrRuntime::build(cfg2).await.expect("build runtime");

        let user_a = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "compat_user_a".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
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
            .expect("create enabled user a");
        let user_b = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "compat_user_b".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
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
            .expect("create enabled user b");

        rt.seerr
            .submit_request(monarr_arr::ops::seerr::SubmitRequestInput {
                kind: MediaKind::Movie,
                title: "Global Unowned Movie".to_string(),
                external_id: Some("tmdb:1001".to_string()),
                requested_by: "legacy-global".to_string(),
            })
            .await
            .expect("submit global request");
        rt.seerr
            .submit_user_request(
                &user_b,
                monarr_arr::ops::seerr::SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "User B Movie".to_string(),
                    year: Some(2025),
                    tmdb_id: Some(1002),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .expect("submit user b request");

        let empty_val = rt
            .seerr_compat_user_request_snapshot(&user_a.id)
            .await
            .expect("user-scoped empty request snapshot");
        assert_eq!(empty_val, json!([]));

        let unknown_err = rt
            .seerr_compat_user_request_snapshot("missing-user-id")
            .await
            .unwrap_err();
        assert!(
            matches!(unknown_err, MonarrError::Policy(ref msg) if msg.contains("unavailable or disabled")),
            "expected Policy unavailable or disabled for unknown user, got {unknown_err:?}"
        );

        let user_a_req = rt
            .seerr
            .submit_user_request(
                &user_a,
                monarr_arr::ops::seerr::SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "User A Movie".to_string(),
                    year: Some(2026),
                    tmdb_id: Some(1003),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .expect("submit user a request");

        let val = rt
            .seerr_compat_user_request_snapshot(&user_a.id)
            .await
            .expect("user-scoped request snapshot");
        let arr = val.as_array().expect("snapshot array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], json!(user_a_req.id));
        assert_eq!(arr[0]["title"], json!("User A Movie"));

        rt.auth_service
            .update_user(
                &user_a.id,
                monarr_arr::ops::seerr::auth::UpdateUserInput {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("disable user a");
        let disabled_err = rt
            .seerr_compat_user_request_snapshot(&user_a.id)
            .await
            .unwrap_err();
        assert!(
            matches!(disabled_err, MonarrError::Policy(ref msg) if msg.contains("unavailable or disabled")),
            "expected Policy unavailable or disabled for disabled user, got {disabled_err:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "requests")]
    #[tokio::test]
    async fn seerr_compat_request_ids_gates_requests_module() {
        let tmp = TempDirGuard::new("monarr-seerr-request-ids-cp");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.requests = false;
        let rt_disabled = MonarrRuntime::build(cfg).await.expect("build runtime");
        let err = rt_disabled.seerr_compat_request_ids().await.unwrap_err();
        assert!(
            matches!(err, MonarrError::ModuleDisabled(ModuleId::Requests)),
            "expected ModuleDisabled(Requests), got {err:?}"
        );
        rt_disabled
            .shutdown(std::time::Duration::from_secs(2))
            .await;

        let tmp2 = TempDirGuard::new("monarr-seerr-request-ids-cp-enabled");
        let mut cfg2 = MonarrConfig::default();
        cfg2.general.data_dir = tmp2.0.clone();
        cfg2.general.db_path = Some(tmp2.0.join("monarr.db"));
        cfg2.modules.requests = true;
        let rt = MonarrRuntime::build(cfg2).await.expect("build runtime");
        let map = rt
            .seerr_compat_request_ids()
            .await
            .expect("list seerr compat request ids");
        assert!(map.is_empty());
        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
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
#[path = "tests/restricted_transfers.rs"]
mod restricted_transfers_tests;

#[cfg(all(test, feature = "collections"))]
mod kometa_overlay_status_tests {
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

    const TEST_PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    async fn seed_visible_overlay_fixture(
        rt: &MonarrRuntime,
        root: &std::path::Path,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let movie = monarr_core::CatalogItem {
            id: "cat-ov-movie-1".to_string(),
            kind: MediaKind::Movie,
            title: "Visible Overlay Movie".to_string(),
            year: Some(2025),
            external_id: Some("tmdb:5001".to_string()),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: root.to_path_buf(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_item(&movie)
            .await
            .expect("upsert visible movie");
        let sha = rt
            .kometa
            .compositor()
            .originals_store()
            .write_atomic("rk_ov_movie_1.png", TEST_PNG_1X1)
            .expect("write visible original");
        monarr_arr::postops::kometa::db::upsert_kometa_overlay_state(
            &rt.db,
            &monarr_arr::postops::kometa::db::KometaOverlayStateRow {
                plex_item_rating_key: "rk-ov-movie-1".to_string(),
                plex_section_key: "1".to_string(),
                catalog_item_id: Some("cat-ov-movie-1".to_string()),
                original_rel_path: "rk_ov_movie_1.png".to_string(),
                original_sha256: sha,
                original_plex_thumb_path: Some("/library/metadata/5001/thumb".to_string()),
                applied_hash: Some("applied-hash-movie-1".to_string()),
                applied_badges: vec!["4K".to_string()],
                applied_plex_thumb_path: Some("/library/metadata/5001/thumb/applied".to_string()),
                applied_at: Some(now),
                last_error: None,
                updated_at: now,
            },
        )
        .await
        .expect("upsert visible overlay state");
    }

    #[tokio::test]
    async fn kometa_overlay_status_excludes_reclassified_restricted_and_foreign_bytes() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-02-01T12:00:00Z")
            .expect("fixed timestamp")
            .with_timezone(&chrono::Utc);

        let tmp_ord = TempDirGuard::new("monarr-kometa-ov-ord");
        let mut cfg_ord = MonarrConfig::default();
        cfg_ord.general.data_dir = tmp_ord.0.clone();
        cfg_ord.general.db_path = Some(tmp_ord.0.join("monarr.db"));
        cfg_ord.modules.collections = true;
        let rt_ord = MonarrRuntime::build(cfg_ord)
            .await
            .expect("build ordinary runtime");
        seed_visible_overlay_fixture(&rt_ord, &tmp_ord.0, now).await;

        let tmp_mix = TempDirGuard::new("monarr-kometa-ov-mix");
        let mut cfg_mix = MonarrConfig::default();
        cfg_mix.general.data_dir = tmp_mix.0.clone();
        cfg_mix.general.db_path = Some(tmp_mix.0.join("monarr.db"));
        cfg_mix.modules.collections = true;
        let rt_mix = MonarrRuntime::build(cfg_mix)
            .await
            .expect("build mixed runtime");
        seed_visible_overlay_fixture(&rt_mix, &tmp_mix.0, now).await;

        // Seed a movie that will be reclassified to 'adult' after overlay history is recorded.
        let reclass = monarr_core::CatalogItem {
            id: "cat-ov-reclassified".to_string(),
            kind: MediaKind::Movie,
            title: "Reclassified Movie".to_string(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp_mix.0.clone(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt_mix
            .db
            .upsert_catalog_item(&reclass)
            .await
            .expect("upsert reclassified item");

        let root_str = tmp_mix.0.to_string_lossy().into_owned();
        let now_str = now.to_rfc3339();
        rt_mix
            .db
            .with_conn(move |conn| {
                for (id, kind, title) in [
                    ("cat-ov-xxx-alias", " XXX ", "Alias Restricted"),
                    ("cat-ov-unknown", "legacy_unknown", "Unknown Kind"),
                ] {
                    conn.execute(
                        "INSERT INTO catalog_items
                         (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, 2025, 1, 'default', ?4, 'available', '{}', ?5, ?5)",
                        monarr_db::rusqlite::params![id, kind, title, root_str, now_str],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await
            .expect("seed restricted alias and unknown catalog rows");

        for (rk, cid, rel) in [
            (
                "rk-ov-reclassified",
                Some("cat-ov-reclassified"),
                "rk_ov_reclassified.png",
            ),
            (
                "rk-ov-xxx-alias",
                Some("cat-ov-xxx-alias"),
                "rk_ov_xxx_alias.png",
            ),
            ("rk-ov-unknown", Some("cat-ov-unknown"), "rk_ov_unknown.png"),
            (
                "rk-ov-dangling",
                Some("cat-ov-missing"),
                "rk_ov_dangling.png",
            ),
        ] {
            let sha = rt_mix
                .kometa
                .compositor()
                .originals_store()
                .write_atomic(rel, TEST_PNG_1X1)
                .expect("write hidden original");
            monarr_arr::postops::kometa::db::upsert_kometa_overlay_state(
                &rt_mix.db,
                &monarr_arr::postops::kometa::db::KometaOverlayStateRow {
                    plex_item_rating_key: rk.to_string(),
                    plex_section_key: "1".to_string(),
                    catalog_item_id: cid.map(ToOwned::to_owned),
                    original_rel_path: rel.to_string(),
                    original_sha256: sha,
                    original_plex_thumb_path: None,
                    applied_hash: Some(format!("applied-hash-{rk}")),
                    applied_badges: vec!["4K".to_string()],
                    applied_plex_thumb_path: None,
                    applied_at: Some(now),
                    last_error: None,
                    updated_at: now,
                },
            )
            .await
            .expect("upsert hidden overlay state");
        }
        std::fs::write(
            rt_mix
                .kometa
                .compositor()
                .originals_store()
                .dir()
                .join("foreign-unattributed.bin"),
            vec![9u8; 4096],
        )
        .expect("write foreign file in originals dir");

        // Reclassify previously visible movie to restricted 'adult'.
        rt_mix
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = 'cat-ov-reclassified'",
                    [],
                )
                .map(|_| ())
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("reclassify catalog item to adult");

        let ord_status = rt_ord
            .kometa_overlay_status()
            .await
            .expect("ordinary overlay status");
        let mix_status = rt_mix
            .kometa_overlay_status()
            .await
            .expect("mixed overlay status");

        assert_eq!(ord_status["total"], json!(1));
        assert_eq!(ord_status["applied_count"], json!(1));
        assert_eq!(
            ord_status["originals_bytes"],
            json!(TEST_PNG_1X1.len() as u64)
        );
        assert_eq!(mix_status, ord_status);

        let mix_str = mix_status.to_string();
        for forbidden in [
            "rk-ov-reclassified",
            "cat-ov-reclassified",
            "rk-ov-xxx-alias",
            "cat-ov-xxx-alias",
            "rk-ov-unknown",
            "cat-ov-unknown",
            "rk-ov-dangling",
            "cat-ov-missing",
        ] {
            assert!(!mix_str.contains(forbidden), "leaked {forbidden}");
        }

        // Targeted public lookup on reclassified/restricted rating keys must also return None.
        assert!(
            monarr_arr::postops::kometa::db::get_public_kometa_overlay_state(
                &rt_mix.db,
                "rk-ov-reclassified",
            )
            .await
            .expect("targeted public lookup")
            .is_none()
        );

        // Internal listing remains intact for cleanup/reset.
        let internal =
            monarr_arr::postops::kometa::db::list_kometa_overlay_states(&rt_mix.db, None)
                .await
                .expect("internal overlay states");
        assert_eq!(internal.len(), 5);

        // Fail closed on DB uncertainty.
        rt_mix
            .db
            .with_conn(|conn| {
                conn.execute_batch("DROP TABLE catalog_items;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("drop catalog_items");
        let db_err = rt_mix
            .kometa_overlay_status()
            .await
            .expect_err("db error must fail closed");
        assert!(matches!(db_err, MonarrError::Database(_)));

        rt_ord.shutdown(std::time::Duration::from_secs(2)).await;
        rt_mix.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(all(test, feature = "requests"))]
mod requester_suggestions_tests {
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
    async fn requester_suggestions_gates_requests_horizon_mutations_and_enabled_user() {
        let tmp = TempDirGuard::new("monarr-requester-suggestions-cp-disabled");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.requests = false;
        cfg.modules.horizon = false;
        let rt_disabled = MonarrRuntime::build(cfg).await.expect("build runtime");

        for action in [None, Some(json!({ "op": "consent", "enabled": false }))] {
            let err = rt_disabled
                .requester_suggestions("user-1", action)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::ModuleDisabled(ModuleId::Requests)),
                "expected ModuleDisabled(Requests), got {err:?}"
            );
        }
        rt_disabled
            .shutdown(std::time::Duration::from_secs(2))
            .await;

        let tmp_locked = TempDirGuard::new("monarr-requester-suggestions-cp-locked");
        let mut cfg_locked = MonarrConfig::default();
        cfg_locked.general.data_dir = tmp_locked.0.clone();
        cfg_locked.general.db_path = Some(tmp_locked.0.join("monarr.db"));
        cfg_locked.general.lock_runtime_mutations = true;
        cfg_locked.modules.requests = true;
        cfg_locked.modules.horizon = false;
        let rt_locked = MonarrRuntime::build(cfg_locked)
            .await
            .expect("build locked runtime");
        let locked_err = rt_locked
            .requester_suggestions("user-1", Some(json!({ "op": "consent", "enabled": false })))
            .await
            .unwrap_err();
        assert!(
            matches!(locked_err, MonarrError::Policy(_)),
            "expected Policy under mutation lock, got {locked_err:?}"
        );
        rt_locked.shutdown(std::time::Duration::from_secs(2)).await;

        let tmp2 = TempDirGuard::new("monarr-requester-suggestions-cp-horizon-off");
        let mut cfg2 = MonarrConfig::default();
        cfg2.general.data_dir = tmp2.0.clone();
        cfg2.general.db_path = Some(tmp2.0.join("monarr.db"));
        cfg2.general.lock_runtime_mutations = false;
        cfg2.modules.requests = true;
        cfg2.modules.horizon = false;
        let rt = MonarrRuntime::build(cfg2).await.expect("build runtime");

        for gated_action in [
            None,
            Some(json!({ "op": "consent", "enabled": true })),
            Some(json!({ "op": "watched", "request_id": "req-1" })),
            Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 123 })),
            Some(json!({ "op": "unknown" })),
            Some(json!({ "op": "consent", "enabled": false, "extra": 1 })),
        ] {
            let err = rt
                .requester_suggestions("user-1", gated_action)
                .await
                .unwrap_err();
            #[cfg(feature = "horizon")]
            assert!(
                matches!(err, MonarrError::ModuleDisabled(ModuleId::Horizon)),
                "expected ModuleDisabled(Horizon), got {err:?}"
            );
            #[cfg(not(feature = "horizon"))]
            assert!(
                matches!(err, MonarrError::ModuleNotCompiled(ModuleId::Horizon)),
                "expected ModuleNotCompiled(Horizon), got {err:?}"
            );
        }

        // Disabling consent remains allowed with Horizon off, but still validates exact user_id and enabled account.
        for bad_uid in ["", " user-1", "user-1 ", "user\n1"] {
            let err = rt
                .requester_suggestions(bad_uid, Some(json!({ "op": "consent", "enabled": false })))
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)), "got {err:?}");
        }

        let missing_err = rt
            .requester_suggestions(
                "missing-user-id",
                Some(json!({ "op": "consent", "enabled": false })),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(missing_err, MonarrError::Policy(ref msg) if msg.contains("unavailable or disabled")),
            "expected Policy unavailable or disabled, got {missing_err:?}"
        );

        let user = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "suggestions_user".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: false,
            })
            .await
            .expect("create disabled user");
        let disabled_err = rt
            .requester_suggestions(&user.id, Some(json!({ "op": "consent", "enabled": false })))
            .await
            .unwrap_err();
        assert!(
            matches!(disabled_err, MonarrError::Policy(ref msg) if msg.contains("unavailable or disabled")),
            "expected Policy unavailable or disabled, got {disabled_err:?}"
        );

        rt.auth_service
            .update_user(
                &user.id,
                monarr_arr::ops::seerr::auth::UpdateUserInput {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("enable user");
        let opt_out = rt
            .requester_suggestions(&user.id, Some(json!({ "op": "consent", "enabled": false })))
            .await
            .expect("opt-out allowed with Horizon off for enabled user");
        assert_eq!(opt_out["enabled"], json!(false));
        assert_eq!(opt_out["results"], json!([]));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn seerr_add_own_issue_comment_enforces_gates_enabled_user_and_ownership() {
        let tmp_disabled = TempDirGuard::new("monarr-own-issue-comment-disabled");
        let mut cfg_disabled = MonarrConfig::default();
        cfg_disabled.general.data_dir = tmp_disabled.0.clone();
        cfg_disabled.general.db_path = Some(tmp_disabled.0.join("monarr.db"));
        cfg_disabled.modules.requests = false;
        let rt_disabled = MonarrRuntime::build(cfg_disabled)
            .await
            .expect("build disabled runtime");
        let disabled_gate_err = rt_disabled
            .seerr_add_own_issue_comment("issue-1", "user-1", json!({ "body": "hello" }))
            .await
            .unwrap_err();
        assert!(
            matches!(
                disabled_gate_err,
                MonarrError::ModuleDisabled(ModuleId::Requests)
            ),
            "expected ModuleDisabled(Requests), got {disabled_gate_err:?}"
        );
        rt_disabled
            .shutdown(std::time::Duration::from_secs(2))
            .await;

        let tmp_locked = TempDirGuard::new("monarr-own-issue-comment-locked");
        let mut cfg_locked = MonarrConfig::default();
        cfg_locked.general.data_dir = tmp_locked.0.clone();
        cfg_locked.general.db_path = Some(tmp_locked.0.join("monarr.db"));
        cfg_locked.general.lock_runtime_mutations = true;
        cfg_locked.modules.requests = true;
        let rt_locked = MonarrRuntime::build(cfg_locked)
            .await
            .expect("build locked runtime");
        let locked_err = rt_locked
            .seerr_add_own_issue_comment("issue-1", "user-1", json!({ "body": "hello" }))
            .await
            .unwrap_err();
        assert!(
            matches!(locked_err, MonarrError::Policy(_)),
            "expected Policy under mutation lock, got {locked_err:?}"
        );
        rt_locked.shutdown(std::time::Duration::from_secs(2)).await;

        let tmp = TempDirGuard::new("monarr-own-issue-comment");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.requests = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        for bad_uid in ["", "  ", " user-1", "user-1 "] {
            let err = rt
                .seerr_add_own_issue_comment("issue-1", bad_uid, json!({ "body": "hello" }))
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)), "got {err:?}");
        }

        let missing_err = rt
            .seerr_add_own_issue_comment("issue-1", "missing-user", json!({ "body": "hello" }))
            .await
            .unwrap_err();
        assert!(
            matches!(missing_err, MonarrError::Policy(_)),
            "got {missing_err:?}"
        );

        let owner = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "issue_owner".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: false,
            })
            .await
            .expect("create disabled owner");

        let other = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "other_user".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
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
            .expect("create other user");

        let issue = rt
            .seerr
            .report_issue(monarr_arr::ops::seerr::issues::ReportIssueInput {
                catalog_item_id: None,
                kind: MediaKind::Movie,
                title: "Audio Out of Sync".to_string(),
                tmdb_id: Some(42),
                season_number: None,
                episode_number: None,
                issue_type: monarr_arr::ops::seerr::issues::IssueType::Audio,
                message: "Audio drifts after 10 minutes".to_string(),
                reported_by_user_id: Some(owner.id.clone()),
                reported_by_name: owner.username.clone(),
            })
            .await
            .expect("report issue");

        let disabled_user_err = rt
            .seerr_add_own_issue_comment(&issue.id, &owner.id, json!({ "body": "still broken" }))
            .await
            .unwrap_err();
        assert!(
            matches!(disabled_user_err, MonarrError::Policy(_)),
            "expected Policy for disabled user, got {disabled_user_err:?}"
        );

        rt.auth_service
            .update_user(
                &owner.id,
                monarr_arr::ops::seerr::auth::UpdateUserInput {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("enable owner");

        // Non-owner cannot comment via scoped path.
        let non_owner_err = rt
            .seerr_add_own_issue_comment(
                &issue.id,
                &other.id,
                json!({ "body": "hijack", "user_id": owner.id }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(non_owner_err, MonarrError::NotFound(_)),
            "expected NotFound for non-owner, got {non_owner_err:?}"
        );

        // Owner comment succeeds and ignores spoofed user_id / author_name in req.
        let comment = rt
            .seerr_add_own_issue_comment(
                &issue.id,
                &owner.id,
                json!({
                    "body": "confirmed on second watch",
                    "user_id": other.id,
                    "author_name": "spoofed_admin",
                }),
            )
            .await
            .expect("owner add own comment");
        assert_eq!(comment["issue_id"], json!(issue.id));
        assert_eq!(comment["user_id"], json!(owner.id));
        assert_eq!(comment["author_name"], json!(owner.username));
        assert_eq!(comment["body"], json!("confirmed on second watch"));

        // Existing manager/admin path remains unchanged and can comment without ownership.
        let admin_comment = rt
            .seerr_add_issue_comment(
                &issue.id,
                json!({
                    "user_id": other.id,
                    "author_name": "moderator",
                    "body": "investigating",
                }),
            )
            .await
            .expect("admin add comment");
        assert_eq!(admin_comment["user_id"], json!(other.id));
        assert_eq!(admin_comment["author_name"], json!("moderator"));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn seerr_compat_user_id_enforces_gate_canonical_id_enabled_user_and_bounds() {
        let tmp_off = TempDirGuard::new("monarr-seerr-compat-user-id-off");
        let mut cfg_off = MonarrConfig::default();
        cfg_off.general.data_dir = tmp_off.0.clone();
        cfg_off.general.db_path = Some(tmp_off.0.join("monarr.db"));
        cfg_off.modules.requests = false;
        let rt_off = MonarrRuntime::build(cfg_off).await.expect("build runtime");
        let off_err = rt_off.seerr_compat_user_id("user-1").await.unwrap_err();
        assert!(
            matches!(off_err, MonarrError::ModuleDisabled(ModuleId::Requests)),
            "expected ModuleDisabled(Requests), got {off_err:?}"
        );
        rt_off.shutdown(std::time::Duration::from_secs(2)).await;

        let tmp = TempDirGuard::new("monarr-seerr-compat-user-id");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.requests = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        for bad_uid in ["", "  ", " user-1", "user-1 ", "user\n1", "user\u{0}1"] {
            let err = rt.seerr_compat_user_id(bad_uid).await.unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)), "got {err:?}");
        }

        let missing_err = rt
            .seerr_compat_user_id("missing-user-id")
            .await
            .unwrap_err();
        assert!(
            matches!(missing_err, MonarrError::NotFound(_)),
            "expected NotFound for missing user, got {missing_err:?}"
        );

        let user = rt
            .auth_service
            .create_user(monarr_arr::ops::seerr::auth::CreateUserInput {
                username: "compat_user".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: monarr_arr::ops::seerr::auth::UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: false,
            })
            .await
            .expect("create disabled user");
        let disabled_err = rt.seerr_compat_user_id(&user.id).await.unwrap_err();
        assert!(
            matches!(disabled_err, MonarrError::NotFound(_)),
            "expected NotFound for disabled user, got {disabled_err:?}"
        );

        rt.auth_service
            .update_user(
                &user.id,
                monarr_arr::ops::seerr::auth::UpdateUserInput {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("enable user");
        let compat_id = rt
            .seerr_compat_user_id(&user.id)
            .await
            .expect("resolve enabled user compat id");
        assert!((1..=9_007_199_254_740_991).contains(&compat_id));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod plex_combined_history_control_tests {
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
    async fn plex_combined_history_enforces_feature_module_opt_in_and_link_gates() {
        let tmp = TempDirGuard::new("monarr-plex-combined-history-cp");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.mediaserver = false;
        cfg.modules.plex = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let err = rt
            .plex_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        #[cfg(all(feature = "plex", feature = "mediaserver"))]
        assert!(
            matches!(err, MonarrError::ModuleDisabled(ModuleId::MediaServer)),
            "expected ModuleDisabled(MediaServer), got {err:?}"
        );
        #[cfg(not(all(feature = "plex", feature = "mediaserver")))]
        assert!(
            matches!(err, MonarrError::ModuleNotCompiled(ModuleId::Plex)),
            "expected ModuleNotCompiled(Plex), got {err:?}"
        );
        rt.shutdown(std::time::Duration::from_secs(2)).await;

        #[cfg(all(feature = "plex", feature = "mediaserver"))]
        {
            let tmp_plex_off = TempDirGuard::new("monarr-plex-combined-history-plex-off");
            let mut cfg_plex_off = MonarrConfig::default();
            cfg_plex_off.general.data_dir = tmp_plex_off.0.clone();
            cfg_plex_off.general.db_path = Some(tmp_plex_off.0.join("monarr.db"));
            cfg_plex_off.modules.mediaserver = true;
            cfg_plex_off.modules.plex = false;
            let rt_plex_off = MonarrRuntime::build(cfg_plex_off)
                .await
                .expect("build runtime");
            let err = rt_plex_off
                .plex_combined_history("admin-1", "acct-1", "1")
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::ModuleDisabled(ModuleId::Plex)),
                "expected ModuleDisabled(Plex), got {err:?}"
            );
            rt_plex_off
                .shutdown(std::time::Duration::from_secs(2))
                .await;

            let tmp_opt_off = TempDirGuard::new("monarr-plex-combined-history-opt-off");
            let mut cfg_opt_off = MonarrConfig::default();
            cfg_opt_off.general.data_dir = tmp_opt_off.0.clone();
            cfg_opt_off.general.db_path = Some(tmp_opt_off.0.join("monarr.db"));
            cfg_opt_off.modules.mediaserver = true;
            cfg_opt_off.modules.plex = true;
            cfg_opt_off.mediaserver.record_playback_history = false;
            let rt_opt_off = MonarrRuntime::build(cfg_opt_off)
                .await
                .expect("build runtime");
            let err = rt_opt_off
                .plex_combined_history("admin-1", "acct-1", "1")
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy when record_playback_history=false, got {err:?}"
            );

            rt_opt_off
                .config
                .write()
                .await
                .mediaserver
                .record_playback_history = true;
            rt_opt_off.config.write().await.plex.enabled = true;
            let err_no_link = rt_opt_off
                .plex_combined_history("admin-1", "acct-1", "1")
                .await
                .unwrap_err();
            assert!(
                matches!(err_no_link, MonarrError::Policy(_)),
                "expected Policy when no history_links configured, got {err_no_link:?}"
            );

            let valid_link = monarr_core::config::PlexHistoryLink {
                machine_id: "m-1".to_string(),
                section_key: "1".to_string(),
                section_uuid: "sec-uuid-1".to_string(),
                account_id: "acct-1".to_string(),
                local_profile: "alice-local".to_string(),
                principal_id: "admin-1".to_string(),
            };

            // Absent or blank machine_id must fail even with a valid history_link.
            {
                let mut guard = rt_opt_off.config.write().await;
                guard.plex.machine_id = None;
                guard.plex.history_links = vec![valid_link.clone()];
            }
            let err_unpinned = rt_opt_off
                .plex_combined_history("admin-1", "acct-1", "1")
                .await
                .unwrap_err();
            assert!(
                matches!(err_unpinned, MonarrError::Policy(_)),
                "expected Policy when machine_id is absent, got {err_unpinned:?}"
            );

            rt_opt_off.config.write().await.plex.machine_id = Some("   ".to_string());
            let err_blank_pin = rt_opt_off
                .plex_combined_history("admin-1", "acct-1", "1")
                .await
                .unwrap_err();
            assert!(
                matches!(err_blank_pin, MonarrError::Policy(_)),
                "expected Policy when machine_id is blank, got {err_blank_pin:?}"
            );

            // Duplicate and conflicting links must fail even with a pinned machine_id.
            rt_opt_off.config.write().await.plex.machine_id = Some("m-1".to_string());
            let mut conflict_uuid = valid_link.clone();
            conflict_uuid.section_uuid = "sec-uuid-2".to_string();
            conflict_uuid.account_id = "acct-2".to_string();
            conflict_uuid.local_profile = "bob-local".to_string();

            let mut conflict_key = valid_link.clone();
            conflict_key.section_key = "2".to_string();
            conflict_key.account_id = "acct-2".to_string();
            conflict_key.local_profile = "bob-local".to_string();

            let mut conflict_account = valid_link.clone();
            conflict_account.local_profile = "bob-local".to_string();
            conflict_account.principal_id = "user-2".to_string();

            let mut conflict_profile = valid_link.clone();
            conflict_profile.account_id = "acct-2".to_string();
            conflict_profile.principal_id = "user-2".to_string();

            let mut malformed_link = valid_link.clone();
            malformed_link.local_profile = "  ".to_string();

            for links in [
                vec![valid_link.clone(), valid_link.clone()],
                vec![valid_link.clone(), conflict_uuid],
                vec![valid_link.clone(), conflict_key],
                vec![valid_link.clone(), conflict_account],
                vec![valid_link.clone(), conflict_profile],
                vec![malformed_link],
            ] {
                rt_opt_off.config.write().await.plex.history_links = links;
                let err_link = rt_opt_off
                    .plex_combined_history("admin-1", "acct-1", "1")
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err_link, MonarrError::Policy(_)),
                    "expected Policy for duplicate/conflicting/malformed links, got {err_link:?}"
                );
            }
            rt_opt_off.shutdown(std::time::Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod video_history_control_tests {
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
    async fn video_history_enforces_feature_module_gates_and_kind() {
        let query = monarr_core::VideoHistoryQuery {
            since: Some(chrono::Utc::now() - chrono::Duration::days(1)),
            ..Default::default()
        };

        let tmp_off = TempDirGuard::new("monarr-video-history-cp-off");
        let mut cfg_off = MonarrConfig::default();
        cfg_off.general.data_dir = tmp_off.0.clone();
        cfg_off.general.db_path = Some(tmp_off.0.join("monarr.db"));
        cfg_off.modules.media_tv = false;
        cfg_off.modules.media_movies = false;
        let rt_off = MonarrRuntime::build(cfg_off).await.expect("build runtime");

        let tv_err = rt_off
            .video_history(MediaKind::Tv, query.clone())
            .await
            .unwrap_err();
        #[cfg(feature = "media-tv")]
        assert!(
            matches!(tv_err, MonarrError::ModuleDisabled(ModuleId::MediaTv)),
            "expected ModuleDisabled(MediaTv), got {tv_err:?}"
        );
        #[cfg(not(feature = "media-tv"))]
        assert!(
            matches!(tv_err, MonarrError::ModuleNotCompiled(ModuleId::MediaTv)),
            "expected ModuleNotCompiled(MediaTv), got {tv_err:?}"
        );

        let movie_err = rt_off
            .video_history(MediaKind::Movie, query.clone())
            .await
            .unwrap_err();
        #[cfg(feature = "media-movies")]
        assert!(
            matches!(
                movie_err,
                MonarrError::ModuleDisabled(ModuleId::MediaMovies)
            ),
            "expected ModuleDisabled(MediaMovies), got {movie_err:?}"
        );
        #[cfg(not(feature = "media-movies"))]
        assert!(
            matches!(
                movie_err,
                MonarrError::ModuleNotCompiled(ModuleId::MediaMovies)
            ),
            "expected ModuleNotCompiled(MediaMovies), got {movie_err:?}"
        );

        let music_err = rt_off
            .video_history(MediaKind::Music, query.clone())
            .await
            .unwrap_err();
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        assert!(
            matches!(music_err, MonarrError::Parse(_)),
            "expected Parse for unsupported kind, got {music_err:?}"
        );
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        assert!(
            matches!(music_err, MonarrError::ModuleNotCompiled(_)),
            "expected ModuleNotCompiled when neither video feature compiled, got {music_err:?}"
        );
        rt_off.shutdown(std::time::Duration::from_secs(2)).await;

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            let tmp_on = TempDirGuard::new("monarr-video-history-cp-on");
            let mut cfg_on = MonarrConfig::default();
            cfg_on.general.data_dir = tmp_on.0.clone();
            cfg_on.general.db_path = Some(tmp_on.0.join("monarr.db"));
            cfg_on.modules.media_tv = true;
            cfg_on.modules.media_movies = true;
            let rt_on = MonarrRuntime::build(cfg_on).await.expect("build runtime");

            #[cfg(feature = "media-tv")]
            {
                let rows = rt_on
                    .video_history(MediaKind::Tv, query.clone())
                    .await
                    .expect("tv video_history");
                assert_eq!(rows, json!([]));
            }
            #[cfg(feature = "media-movies")]
            {
                let rows = rt_on
                    .video_history(MediaKind::Movie, query)
                    .await
                    .expect("movie video_history");
                assert_eq!(rows, json!([]));
            }
            rt_on.shutdown(std::time::Duration::from_secs(2)).await;
        }
    }

    #[tokio::test]
    async fn wanted_search_with_selection_validates_expected_revision_and_delegates() {
        let tmp_off = TempDirGuard::new("monarr-wanted-search-sel-off");
        let mut cfg_off = MonarrConfig::default();
        cfg_off.general.data_dir = tmp_off.0.clone();
        cfg_off.general.db_path = Some(tmp_off.0.join("monarr.db"));
        cfg_off.modules.media_tv = false;
        cfg_off.modules.media_movies = false;
        let rt_off = MonarrRuntime::build(cfg_off).await.expect("build runtime");

        let off_some_err = rt_off
            .wanted_search_with_selection(
                MediaKind::Tv,
                false,
                5,
                false,
                None,
                Some("0".repeat(64)),
            )
            .await
            .unwrap_err();
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        assert!(
            matches!(off_some_err, MonarrError::Policy(_)),
            "expected Policy when neither video feature compiled, got {off_some_err:?}"
        );
        #[cfg(all(not(feature = "media-tv"), feature = "media-movies"))]
        assert!(
            matches!(
                off_some_err,
                MonarrError::ModuleNotCompiled(ModuleId::MediaTv)
            ),
            "expected ModuleNotCompiled(MediaTv), got {off_some_err:?}"
        );
        #[cfg(feature = "media-tv")]
        assert!(
            matches!(off_some_err, MonarrError::ModuleDisabled(ModuleId::MediaTv)),
            "expected ModuleDisabled(MediaTv), got {off_some_err:?}"
        );
        rt_off.shutdown(std::time::Duration::from_secs(2)).await;

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            let tmp_on = TempDirGuard::new("monarr-wanted-search-sel-on");
            let mut cfg_on = MonarrConfig::default();
            cfg_on.general.data_dir = tmp_on.0.clone();
            cfg_on.general.db_path = Some(tmp_on.0.join("monarr.db"));
            cfg_on.modules.media_tv = true;
            cfg_on.modules.media_movies = true;
            cfg_on.general.lock_runtime_mutations = true;
            cfg_on.general.allow_tv_mutations_in_shadow = false;
            cfg_on.general.allow_movie_mutations_in_shadow = false;
            let rt_on = MonarrRuntime::build(cfg_on).await.expect("build runtime");

            #[cfg(feature = "media-tv")]
            let kind = MediaKind::Tv;
            #[cfg(all(not(feature = "media-tv"), feature = "media-movies"))]
            let kind = MediaKind::Movie;

            let preview_with_expected_err = rt_on
                .wanted_search_with_selection(kind, false, 5, true, None, Some("0".repeat(64)))
                .await
                .unwrap_err();
            assert!(
                matches!(preview_with_expected_err, MonarrError::Parse(_)),
                "expected Parse when expected_selection_revision sent on preview, got {preview_with_expected_err:?}"
            );

            for bad_rev in [
                "".to_string(),
                "abc".to_string(),
                "A".repeat(64),
                "g".repeat(64),
                "0".repeat(63),
                "0".repeat(65),
            ] {
                let err = rt_on
                    .wanted_search_with_selection(kind, false, 5, false, None, Some(bad_rev))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, MonarrError::Parse(_)),
                    "expected Parse for malformed expected_selection_revision, got {err:?}"
                );
            }

            let locked_live_err = rt_on
                .wanted_search_with_selection(kind, false, 5, false, None, Some("0".repeat(64)))
                .await
                .unwrap_err();
            assert!(
                matches!(locked_live_err, MonarrError::Policy(_)),
                "expected Policy when live wanted_search_with_selection is locked, got {locked_live_err:?}"
            );

            let preview = rt_on
                .wanted_search_with_selection(kind, false, 5, true, None, None)
                .await
                .expect("preview wanted_search_with_selection");
            let rev = preview["selection_revision"]
                .as_str()
                .expect("selection_revision string");
            assert!(
                is_valid_selection_revision(rev),
                "expected 64-char lowercase hex selection_revision, got {rev}"
            );

            rt_on.shutdown(std::time::Duration::from_secs(2)).await;
        }
    }

    #[cfg(all(feature = "requests", feature = "web"))]
    #[tokio::test]
    async fn p08_wave15_http_to_native_sqlite_reopen_enforces_downstream_effects() {
        use monarr_arr::ops::seerr::{
            AddIssueCommentInput, CreateUserInput, ReportIssueInput, SubmitRichRequestInput,
            UserRole,
        };
        use std::time::Duration;

        let tmp = TempDirGuard::new("monarr-seerr-wave15-reopen");
        let db_path = tmp.0.join("monarr.db");

        let make_cfg = |port: u16| {
            let mut cfg = MonarrConfig::default();
            cfg.general.data_dir = tmp.0.clone();
            cfg.general.db_path = Some(db_path.clone());
            cfg.modules.requests = true;
            cfg.modules.indexers = true;
            cfg.modules.media_tv = true;
            cfg.modules.web = true;
            cfg.web.bind_addr = format!("127.0.0.1:{port}");
            cfg.web.auth_token = Some(SecretString::new("admin-tok-wave15"));
            cfg.web.seerr_compat_api_key = Some(SecretString::new("seerr-key-wave15"));
            cfg.web.enable_seerr_compat = true;
            cfg.web.enable_requests_portal = true;
            cfg.arr.requests.auto_approve_default = false;
            cfg.arr.requests.auto_approve_movies = false;
            cfg.arr.requests.auto_approve_tv = false;
            cfg.arr.requests.search_on_approve = false;
            cfg.storage.media_roots = vec![std::path::PathBuf::from("/media")];
            cfg
        };

        async fn spawn_web(
            rt: Arc<MonarrRuntime>,
            web_cfg: monarr_core::config::WebConfig,
        ) -> (
            String,
            reqwest::Client,
            tokio_util::sync::CancellationToken,
            tokio::task::JoinHandle<()>,
        ) {
            let web_mod = monarr_web::WebServerModule::with_live_config(
                monarr_web::WebAppState {
                    cfg: web_cfg.clone(),
                    control: rt.clone(),
                    mcp: None,
                    events: rt.events.clone(),
                },
                None,
                Arc::clone(&rt.live_web_cfg),
            );
            let cancel = tokio_util::sync::CancellationToken::new();
            let cancel_srv = cancel.clone();
            let handle = tokio::spawn(async move {
                let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
            });
            let client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("build loopback reqwest client");
            let base = format!("http://{}", web_cfg.bind_addr);
            let mut ready = false;
            for _ in 0..40 {
                if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
                    if r.status().is_success() {
                        ready = true;
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert!(ready, "web server failed to start on {base}");
            (base, client, cancel, handle)
        }

        let (alice_id, req_id, cmt_id) = {
            let port1 = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("bind free port 1")
                .local_addr()
                .unwrap()
                .port();
            let cfg1 = make_cfg(port1);
            let web_cfg1 = cfg1.web.clone();
            let rt1 = MonarrRuntime::build(cfg1).await.expect("build runtime 1");

            let alice = rt1
                .auth_service
                .create_user(CreateUserInput {
                    username: "alice".into(),
                    email: Some("alice@example.test".into()),
                    display_name: Some("Alice".into()),
                    role: UserRole::Requester,
                    permissions: None,
                    password: Some(SecretString::new("StrongPass!2026")),
                    movie_quota_limit: Some(5),
                    movie_quota_days: Some(7),
                    tv_quota_limit: Some(5),
                    tv_quota_days: Some(7),
                    auto_approve_movies: false,
                    auto_approve_tv: false,
                    auto_approve_4k: false,
                    allow_4k_requests: false,
                    enabled: true,
                })
                .await
                .expect("create alice");

            let pending_req = rt1
                .seerr
                .submit_user_request(
                    &alice,
                    SubmitRichRequestInput {
                        kind: MediaKind::Tv,
                        title: "Severance".into(),
                        year: Some(2022),
                        tmdb_id: Some(95396),
                        tvdb_id: None,
                        external_id: Some("tmdb:95396".into()),
                        season_numbers: Some(vec![1]),
                        quality_profile: None,
                        root_path: None,
                        is_4k: false,
                        note: None,
                        poster_url: None,
                    },
                )
                .await
                .expect("submit pending tv request");

            let issue = rt1
                .seerr
                .report_issue(ReportIssueInput {
                    kind: MediaKind::Movie,
                    title: "Fight Club".into(),
                    tmdb_id: Some(550),
                    catalog_item_id: None,
                    season_number: None,
                    episode_number: None,
                    issue_type: monarr_arr::ops::seerr::IssueType::Video,
                    message: "audio drift".into(),
                    reported_by_user_id: Some(alice.id.clone()),
                    reported_by_name: "alice".into(),
                })
                .await
                .expect("report issue");
            let comment = rt1
                .seerr
                .issues()
                .add_comment(AddIssueCommentInput {
                    issue_id: issue.id.clone(),
                    user_id: Some(alice.id.clone()),
                    author_name: "alice".into(),
                    body: "initial comment".into(),
                })
                .await
                .expect("add comment");

            let (base, client, cancel, srv) = spawn_web(rt1.clone(), web_cfg1).await;

            // 1. PUT /seerr/api/v1/request/{id}
            let resp = client
                .put(format!("{base}/seerr/api/v1/request/{}", pending_req.id))
                .header("Authorization", "Bearer admin-tok-wave15")
                .header("X-Api-Key", "seerr-key-wave15")
                .json(&json!({
                    "seasons": [1, 2],
                    "profileId": 9,
                    "rootFolder": "/media/tv-edited",
                    "serverId": 4,
                    "tags": [10, 20],
                    "is4k": true
                }))
                .send()
                .await
                .expect("PUT request");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);

            // 2. POST /seerr/api/v1/overrideRule
            let resp = client
                .post(format!("{base}/seerr/api/v1/overrideRule"))
                .header("Authorization", "Bearer admin-tok-wave15")
                .header("X-Api-Key", "seerr-key-wave15")
                .json(&json!({
                    "users": alice.id,
                    "profileId": 7,
                    "rootFolder": "/media/movies-override",
                    "tags": [33],
                    "radarrServiceId": 2
                }))
                .send()
                .await
                .expect("POST overrideRule");
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

            // 3. POST /seerr/api/v1/blocklist
            let resp = client
                .post(format!("{base}/seerr/api/v1/blocklist"))
                .header("Authorization", "Bearer admin-tok-wave15")
                .header("X-Api-Key", "seerr-key-wave15")
                .json(&json!({
                    "tmdbId": 550,
                    "mediaType": "movie",
                    "title": "Fight Club"
                }))
                .send()
                .await
                .expect("POST blocklist");
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

            // 4. POST /seerr/api/v1/watchlist
            let resp = client
                .post(format!("{base}/seerr/api/v1/watchlist"))
                .header("Authorization", "Bearer admin-tok-wave15")
                .header("X-Api-Key", "seerr-key-wave15")
                .json(&json!({
                    "tmdbId": 603,
                    "mediaType": "movie",
                    "title": "The Matrix"
                }))
                .send()
                .await
                .expect("POST watchlist");
            assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

            // 5. PUT /seerr/api/v1/issueComment/{id}
            let resp = client
                .put(format!("{base}/seerr/api/v1/issueComment/{}", comment.id))
                .header("Authorization", "Bearer admin-tok-wave15")
                .header("X-Api-Key", "seerr-key-wave15")
                .json(&json!({ "message": "Edited after moderation" }))
                .send()
                .await
                .expect("PUT issueComment");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);

            // 6. POST /seerr/api/v1/user/{id}/settings/permissions (grant REQUEST | REQUEST_4K = 3)
            let resp = client
                .post(format!(
                    "{base}/seerr/api/v1/user/{}/settings/permissions",
                    alice.id
                ))
                .header("Authorization", "Bearer admin-tok-wave15")
                .header("X-Api-Key", "seerr-key-wave15")
                .json(&json!({ "permissions": 3 }))
                .send()
                .await
                .expect("POST user permissions");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);

            // 7. Also verify durable Prowlarr custom filters & command history across reopen.
            let pf = rt1
                .prowlarr_custom_filter_upsert(
                    "admin",
                    None,
                    json!({ "type": "indexer", "label": "HD Trackers" }),
                )
                .await
                .expect("upsert prowlarr custom filter");
            assert_eq!(pf["id"], json!(1));
            let cmd = rt1
                .prowlarr_command_record(json!({ "name": "RssSync", "status": "completed" }))
                .await
                .expect("record prowlarr command");
            assert_eq!(cmd["id"], json!(1));

            cancel.cancel();
            let _ = srv.await;
            rt1.shutdown(Duration::from_secs(2)).await;
            (alice.id, pending_req.id, comment.id)
        };

        // Reopen fresh MonarrRuntime + fresh WebServerModule on the SAME SQLite file!
        let port2 = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind free port 2")
            .local_addr()
            .unwrap()
            .port();
        let cfg2 = make_cfg(port2);
        let web_cfg2 = cfg2.web.clone();
        let rt2 = MonarrRuntime::build(cfg2).await.expect("build runtime 2");
        let (base2, client2, cancel2, srv2) = spawn_web(rt2.clone(), web_cfg2).await;

        // (a) Every HTTP GET reads back the persisted changes after reopen.
        let req_get: Value = client2
            .get(format!("{base2}/seerr/api/v1/request/{req_id}"))
            .header("Authorization", "Bearer admin-tok-wave15")
            .header("X-Api-Key", "seerr-key-wave15")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            req_get["seasons"],
            json!([{ "seasonNumber": 1 }, { "seasonNumber": 2 }])
        );
        assert_eq!(req_get["profileId"], json!(9));
        assert_eq!(req_get["rootFolder"], json!("/media/tv-edited"));
        assert_eq!(req_get["serverId"], json!(4));
        assert_eq!(req_get["tags"], json!([10, 20]));
        assert_eq!(req_get["is4k"], json!(true));

        let rules_get: Value = client2
            .get(format!("{base2}/seerr/api/v1/overrideRule"))
            .header("Authorization", "Bearer admin-tok-wave15")
            .header("X-Api-Key", "seerr-key-wave15")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rules_get.as_array().unwrap().len(), 1);
        assert_eq!(rules_get[0]["profileId"], json!(7));
        assert_eq!(rules_get[0]["rootFolder"], json!("/media/movies-override"));

        let bl_get: Value = client2
            .get(format!("{base2}/seerr/api/v1/blocklist"))
            .header("Authorization", "Bearer admin-tok-wave15")
            .header("X-Api-Key", "seerr-key-wave15")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bl_get["pageInfo"]["results"], json!(1));
        assert_eq!(bl_get["results"][0]["tmdbId"], json!(550));

        let wl_get: Value = client2
            .get(format!("{base2}/seerr/api/v1/watchlist"))
            .header("Authorization", "Bearer admin-tok-wave15")
            .header("X-Api-Key", "seerr-key-wave15")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(wl_get["totalResults"], json!(1));
        assert_eq!(wl_get["results"][0]["tmdbId"], json!(603));

        let cmt_get: Value = client2
            .get(format!("{base2}/seerr/api/v1/issueComment/{cmt_id}"))
            .header("Authorization", "Bearer admin-tok-wave15")
            .header("X-Api-Key", "seerr-key-wave15")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cmt_get["message"], json!("Edited after moderation"));

        let perms_get: Value = client2
            .get(format!(
                "{base2}/seerr/api/v1/user/{alice_id}/settings/permissions"
            ))
            .header("Authorization", "Bearer admin-tok-wave15")
            .header("X-Api-Key", "seerr-key-wave15")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(perms_get["permissions"], json!(3));

        // Prowlarr durable kv_settings also survived reopen.
        let p_filters = rt2.prowlarr_custom_filters_list("admin").await.unwrap();
        assert_eq!(p_filters.as_array().unwrap().len(), 1);
        assert_eq!(p_filters[0]["label"], json!("HD Trackers"));
        let p_cmd = rt2.prowlarr_command_get(1).await.unwrap().unwrap();
        assert_eq!(p_cmd["name"], json!("RssSync"));

        // (b) Persisted blocklist blocks non-admin native RequestsEngine::submit_user_request.
        let alice_reloaded = rt2
            .auth_service
            .get_user_by_id(&alice_id)
            .await
            .unwrap()
            .expect("reloaded alice");
        assert!(alice_reloaded.allow_4k_requests);
        let bl_err = rt2
            .seerr
            .submit_user_request(
                &alice_reloaded,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Fight Club".into(),
                    year: Some(1999),
                    tmdb_id: Some(550),
                    tvdb_id: None,
                    external_id: Some("tmdb:550".into()),
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(bl_err, MonarrError::Policy(ref m) if m.contains("blocklisted")),
            "expected blocklisted policy error, got {bl_err:?}"
        );

        // (c) & (e) Updated permissions enable 4K native submission AND OverrideRule populates profile/root/tags!
        let new_movie_req = rt2
            .seerr
            .submit_user_request(
                &alice_reloaded,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "The Matrix".into(),
                    year: Some(1999),
                    tmdb_id: Some(603),
                    tvdb_id: None,
                    external_id: Some("tmdb:603".into()),
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: true,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .expect("4K movie request allowed after HTTP permissions update");
        assert!(new_movie_req.is_4k);
        assert_eq!(new_movie_req.quality_profile.as_deref(), Some("profile:7"));
        assert_eq!(
            new_movie_req.root_path.as_deref(),
            Some("/media/movies-override")
        );
        let new_meta = rt2
            .seerr
            .get_request_edit_metadata(&new_movie_req.id)
            .await
            .unwrap()
            .expect("override rule metadata persisted");
        assert_eq!(new_meta.server_id, Some(2));
        assert_eq!(new_meta.tags, Some(vec![33]));

        // (d) Approving the edited pending TV request carries edited seasons/profile/root/server_id/tags into catalog!
        let approved = rt2
            .seerr
            .approve_request(&req_id)
            .await
            .expect("approve edited tv request");
        assert_eq!(approved.season_numbers, Some(vec![1, 2]));
        assert_eq!(approved.quality_profile.as_deref(), Some("profile:9"));
        assert_eq!(approved.root_path.as_deref(), Some("/media/tv-edited"));
        assert!(approved.is_4k);
        let cat_id = approved
            .catalog_item_id
            .clone()
            .expect("catalog item linked");
        let cat = rt2
            .db
            .get_catalog_item(&cat_id)
            .await
            .unwrap()
            .expect("provisioned catalog item");
        assert_eq!(cat.quality_profile, "profile:9");
        assert!(
            cat.root_path
                .to_string_lossy()
                .starts_with("/media/tv-edited"),
            "unexpected root_path: {}",
            cat.root_path.display()
        );
        assert_eq!(cat.metadata_json["server_id"], json!(4));
        assert_eq!(cat.metadata_json["tags"], json!([10, 20]));
        assert_eq!(cat.metadata_json["season_numbers"], json!([1, 2]));
        assert_eq!(cat.metadata_json["is_4k"], json!(true));

        cancel2.cancel();
        let _ = srv2.await;
        rt2.shutdown(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod lidarr_history_control_tests {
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
    async fn lidarr_history_enforces_feature_and_module_gates() {
        let tmp_off = TempDirGuard::new("monarr-lidarr-history-cp-off");
        let mut cfg_off = MonarrConfig::default();
        cfg_off.general.data_dir = tmp_off.0.clone();
        cfg_off.general.db_path = Some(tmp_off.0.join("monarr.db"));
        cfg_off.modules.music_catalog = false;
        let rt_off = MonarrRuntime::build(cfg_off).await.expect("build runtime");

        let err = rt_off
            .lidarr_history(monarr_core::LidarrHistoryQuery::default())
            .await
            .unwrap_err();
        #[cfg(feature = "media-music")]
        assert!(
            matches!(err, MonarrError::ModuleDisabled(ModuleId::MediaMusic)),
            "expected ModuleDisabled(MediaMusic), got {err:?}"
        );
        #[cfg(not(feature = "media-music"))]
        assert!(
            matches!(err, MonarrError::ModuleNotCompiled(ModuleId::MediaMusic)),
            "expected ModuleNotCompiled(MediaMusic), got {err:?}"
        );

        rt_off.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod wanted_search_control_tests {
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
    async fn wanted_search_enforces_feature_module_kind_bounds_and_mutation_gates() {
        let tmp_off = TempDirGuard::new("monarr-wanted-search-cp-off");
        let mut cfg_off = MonarrConfig::default();
        cfg_off.general.data_dir = tmp_off.0.clone();
        cfg_off.general.db_path = Some(tmp_off.0.join("monarr.db"));
        cfg_off.modules.media_tv = false;
        cfg_off.modules.media_movies = false;
        let rt_off = MonarrRuntime::build(cfg_off).await.expect("build runtime");

        let tv_err = rt_off
            .wanted_search(MediaKind::Tv, false, 5, true, None)
            .await
            .unwrap_err();
        #[cfg(feature = "media-tv")]
        assert!(
            matches!(tv_err, MonarrError::ModuleDisabled(ModuleId::MediaTv)),
            "expected ModuleDisabled(MediaTv), got {tv_err:?}"
        );
        #[cfg(not(feature = "media-tv"))]
        assert!(
            matches!(tv_err, MonarrError::ModuleNotCompiled(ModuleId::MediaTv)),
            "expected ModuleNotCompiled(MediaTv), got {tv_err:?}"
        );

        let movie_err = rt_off
            .wanted_search(MediaKind::Movie, true, 5, true, None)
            .await
            .unwrap_err();
        #[cfg(feature = "media-movies")]
        assert!(
            matches!(
                movie_err,
                MonarrError::ModuleDisabled(ModuleId::MediaMovies)
            ),
            "expected ModuleDisabled(MediaMovies), got {movie_err:?}"
        );
        #[cfg(not(feature = "media-movies"))]
        assert!(
            matches!(
                movie_err,
                MonarrError::ModuleNotCompiled(ModuleId::MediaMovies)
            ),
            "expected ModuleNotCompiled(MediaMovies), got {movie_err:?}"
        );

        let music_err = rt_off
            .wanted_search(MediaKind::Music, false, 5, true, None)
            .await
            .unwrap_err();
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        assert!(
            matches!(music_err, MonarrError::Parse(_)),
            "expected Parse for unsupported kind, got {music_err:?}"
        );
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        assert!(
            matches!(music_err, MonarrError::ModuleNotCompiled(_)),
            "expected ModuleNotCompiled when neither video feature compiled, got {music_err:?}"
        );
        rt_off.shutdown(std::time::Duration::from_secs(2)).await;

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            let tmp_on = TempDirGuard::new("monarr-wanted-search-cp-on");
            let mut cfg_on = MonarrConfig::default();
            cfg_on.general.data_dir = tmp_on.0.clone();
            cfg_on.general.db_path = Some(tmp_on.0.join("monarr.db"));
            cfg_on.modules.media_tv = true;
            cfg_on.modules.media_movies = true;
            cfg_on.general.lock_runtime_mutations = true;
            cfg_on.general.allow_tv_mutations_in_shadow = false;
            cfg_on.general.allow_movie_mutations_in_shadow = false;
            let rt_on = MonarrRuntime::build(cfg_on).await.expect("build runtime");

            #[cfg(feature = "media-tv")]
            {
                for bad_limit in [0usize, 26usize] {
                    let err = rt_on
                        .wanted_search(MediaKind::Tv, false, bad_limit, true, None)
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(err, MonarrError::Parse(_)),
                        "expected Parse for limit {bad_limit}, got {err:?}"
                    );
                }

                for bad_after in [
                    "".to_string(),
                    " cursor".to_string(),
                    "cursor ".to_string(),
                    "bad\ncursor".to_string(),
                    "x".repeat(513),
                ] {
                    let err = rt_on
                        .wanted_search(MediaKind::Tv, false, 5, true, Some(bad_after.clone()))
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(err, MonarrError::Parse(_)),
                        "expected Parse for bad after, got {err:?}"
                    );
                }

                let live_err = rt_on
                    .wanted_search(MediaKind::Tv, false, 5, false, None)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(live_err, MonarrError::Policy(_)),
                    "expected Policy when live wanted_search is locked, got {live_err:?}"
                );

                let preview = rt_on
                    .wanted_search(MediaKind::Tv, false, 5, true, None)
                    .await
                    .expect("tv preview wanted_search");
                assert_eq!(preview["kind"], "tv");
                assert_eq!(preview["cutoff"], false);
                assert_eq!(preview["preview_only"], true);
                assert_eq!(preview["count"], 0);
            }

            #[cfg(feature = "media-movies")]
            {
                let live_err = rt_on
                    .wanted_search(MediaKind::Movie, true, 5, false, None)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(live_err, MonarrError::Policy(_)),
                    "expected Policy when live movie wanted_search is locked, got {live_err:?}"
                );

                let preview = rt_on
                    .wanted_search(MediaKind::Movie, true, 5, true, None)
                    .await
                    .expect("movie preview wanted_search");
                assert_eq!(preview["kind"], "movie");
                assert_eq!(preview["cutoff"], true);
                assert_eq!(preview["preview_only"], true);
                assert_eq!(preview["count"], 0);
            }

            rt_on.shutdown(std::time::Duration::from_secs(2)).await;
        }
    }

    #[tokio::test]
    async fn wanted_search_with_selection_validates_expected_revision_and_delegates() {
        let tmp_off = TempDirGuard::new("monarr-wanted-search-sel-off");
        let mut cfg_off = MonarrConfig::default();
        cfg_off.general.data_dir = tmp_off.0.clone();
        cfg_off.general.db_path = Some(tmp_off.0.join("monarr.db"));
        cfg_off.modules.media_tv = false;
        cfg_off.modules.media_movies = false;
        let rt_off = MonarrRuntime::build(cfg_off).await.expect("build runtime");

        let off_some_err = rt_off
            .wanted_search_with_selection(
                MediaKind::Tv,
                false,
                5,
                false,
                None,
                Some("0".repeat(64)),
            )
            .await
            .unwrap_err();
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        assert!(
            matches!(off_some_err, MonarrError::Policy(_)),
            "expected Policy when neither video feature compiled, got {off_some_err:?}"
        );
        #[cfg(all(not(feature = "media-tv"), feature = "media-movies"))]
        assert!(
            matches!(
                off_some_err,
                MonarrError::ModuleNotCompiled(ModuleId::MediaTv)
            ),
            "expected ModuleNotCompiled(MediaTv), got {off_some_err:?}"
        );
        #[cfg(feature = "media-tv")]
        assert!(
            matches!(off_some_err, MonarrError::ModuleDisabled(ModuleId::MediaTv)),
            "expected ModuleDisabled(MediaTv), got {off_some_err:?}"
        );
        rt_off.shutdown(std::time::Duration::from_secs(2)).await;

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            let tmp_on = TempDirGuard::new("monarr-wanted-search-sel-on");
            let mut cfg_on = MonarrConfig::default();
            cfg_on.general.data_dir = tmp_on.0.clone();
            cfg_on.general.db_path = Some(tmp_on.0.join("monarr.db"));
            cfg_on.modules.media_tv = true;
            cfg_on.modules.media_movies = true;
            cfg_on.general.lock_runtime_mutations = true;
            cfg_on.general.allow_tv_mutations_in_shadow = false;
            cfg_on.general.allow_movie_mutations_in_shadow = false;
            let rt_on = MonarrRuntime::build(cfg_on).await.expect("build runtime");

            #[cfg(feature = "media-tv")]
            let kind = MediaKind::Tv;
            #[cfg(all(not(feature = "media-tv"), feature = "media-movies"))]
            let kind = MediaKind::Movie;

            let preview_with_expected_err = rt_on
                .wanted_search_with_selection(kind, false, 5, true, None, Some("0".repeat(64)))
                .await
                .unwrap_err();
            assert!(
                matches!(preview_with_expected_err, MonarrError::Parse(_)),
                "expected Parse when expected_selection_revision sent on preview, got {preview_with_expected_err:?}"
            );

            for bad_rev in [
                "".to_string(),
                "abc".to_string(),
                "A".repeat(64),
                "g".repeat(64),
                "0".repeat(63),
                "0".repeat(65),
            ] {
                let err = rt_on
                    .wanted_search_with_selection(kind, false, 5, false, None, Some(bad_rev))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, MonarrError::Parse(_)),
                    "expected Parse for malformed expected_selection_revision, got {err:?}"
                );
            }

            let locked_live_err = rt_on
                .wanted_search_with_selection(kind, false, 5, false, None, Some("0".repeat(64)))
                .await
                .unwrap_err();
            assert!(
                matches!(locked_live_err, MonarrError::Policy(_)),
                "expected Policy when live wanted_search_with_selection is locked, got {locked_live_err:?}"
            );

            let preview = rt_on
                .wanted_search_with_selection(kind, false, 5, true, None, None)
                .await
                .expect("preview wanted_search_with_selection");
            let rev = preview["selection_revision"]
                .as_str()
                .expect("selection_revision string");
            assert!(
                is_valid_selection_revision(rev),
                "expected 64-char lowercase hex selection_revision, got {rev}"
            );

            rt_on.shutdown(std::time::Duration::from_secs(2)).await;
        }
    }

    #[cfg(all(
        feature = "usenet",
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books"
    ))]
    #[tokio::test]
    async fn p18_wave18_native_usenet_files_music_and_offline_migration_survive_reopen_without_compat_modes(
    ) {
        fn crc8_flac(bytes: &[u8]) -> u8 {
            let mut crc = 0u32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc <<= 1;
                    if crc & 0x100 != 0 {
                        crc ^= 0x07;
                    }
                }
            }
            (crc & 0xff) as u8
        }
        fn crc16_flac(bytes: &[u8]) -> u16 {
            let mut crc = 0u32;
            for &byte in bytes {
                crc ^= u32::from(byte) << 8;
                for _ in 0..8 {
                    crc <<= 1;
                    if crc & 0x10000 != 0 {
                        crc ^= 0x8005;
                    }
                }
            }
            (crc & 0xffff) as u16
        }
        fn build_valid_multiframe_flac(frame_count: u64) -> Vec<u8> {
            let block_size: u16 = 576;
            let sample_rate: u64 = 44_100;
            let total_samples = frame_count * u64::from(block_size);
            let mut frames = Vec::new();
            let mut min_frame = u32::MAX;
            let mut max_frame = 0u32;
            for idx in 0..frame_count {
                let mut f = vec![0xff, 0xf8, 0x29, 0x08];
                if idx < 0x80 {
                    f.push(idx as u8);
                } else {
                    f.push(0xc0 | ((idx >> 6) as u8));
                    f.push(0x80 | ((idx & 0x3f) as u8));
                }
                let hcrc = crc8_flac(&f);
                f.push(hcrc);
                f.extend_from_slice(&[0x02, 0x00, 0x00]);
                for j in 0..197u8 {
                    f.push(0x21u8.wrapping_add(j).wrapping_add((idx & 0x3f) as u8));
                }
                let fcrc = crc16_flac(&f);
                f.extend_from_slice(&fcrc.to_be_bytes());
                let flen = f.len() as u32;
                min_frame = min_frame.min(flen);
                max_frame = max_frame.max(flen);
                frames.extend_from_slice(&f);
            }
            let mut out = Vec::new();
            out.extend_from_slice(b"fLaC");
            out.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
            out.extend_from_slice(&block_size.to_be_bytes());
            out.extend_from_slice(&block_size.to_be_bytes());
            out.extend_from_slice(&min_frame.to_be_bytes()[1..4]);
            out.extend_from_slice(&max_frame.to_be_bytes()[1..4]);
            let packed: u64 = (sample_rate << 44) | ((16 - 1) << 36) | total_samples;
            out.extend_from_slice(&packed.to_be_bytes());
            out.extend_from_slice(&[0u8; 16]);
            out.extend_from_slice(&frames);
            out
        }

        let tmp = TempDirGuard::new("monarr-wave18-native");
        let base = tmp.0.canonicalize().expect("canonical temp dir");
        let tv_root = base.join("tv");
        let movie_root = base.join("movies");
        let music_root = base.join("music");
        let book_root = base.join("books");
        let usenet_dir = base.join("usenet");
        for p in [&tv_root, &movie_root, &music_root, &book_root, &usenet_dir] {
            std::fs::create_dir_all(p).expect("create dir");
        }

        let make_cfg = || {
            let mut cfg = MonarrConfig::default();
            cfg.general.data_dir = base.clone();
            cfg.general.db_path = Some(base.join("monarr.db"));
            cfg.general.lock_runtime_mutations = false;
            cfg.modules.usenet = true;
            cfg.modules.media_tv = true;
            cfg.modules.media_movies = true;
            cfg.modules.music_catalog = true;
            cfg.modules.book_catalog = true;
            cfg.modules.illustrated_catalog = true;
            cfg.usenet.download_dir = usenet_dir.clone();
            cfg.storage.media_roots = vec![
                tv_root.clone(),
                movie_root.clone(),
                music_root.clone(),
                book_root.clone(),
            ];
            cfg.media.tv_root = tv_root.clone();
            cfg.media.movie_root = movie_root.clone();
            cfg.media.music_root = music_root.clone();
            cfg.media.book_root = book_root.clone();
            // Explicitly keep ALL compat modes OFF to prove native-first ownership.
            cfg.web.enable_sonarr_compat = false;
            cfg.web.enable_radarr_compat = false;
            cfg.web.enable_lidarr_compat = false;
            cfg.web.enable_seerr_compat = false;
            cfg.web.enable_torznab_proxy = false;
            cfg.web.usenet_compat.api_key = None;
            cfg
        };

        let rt = MonarrRuntime::build(make_cfg())
            .await
            .expect("build runtime");

        // 1. Native Usenet quotas, schedule, manual-pause preservation, and speed limit.
        let q_out = rt
            .usenet_quotas_put(json!({
                "providers": [
                    { "name": "primary-nntp", "window": "daily", "limit_bytes": 100_000_000_000u64 },
                    { "name": "fill-nntp", "window": "monthly", "limit_bytes": 500_000_000_000u64 }
                ]
            }))
            .await
            .expect("put usenet quotas");
        assert_eq!(q_out["providers"].as_array().unwrap().len(), 2);

        let sched_out = rt
            .usenet_schedule_put(json!({
                "base_speed_limit_bps": 10_000_000u64,
                "rules": [{
                    "id": "night-cap",
                    "days": ["mon", "tue", "wed", "thu", "fri"],
                    "hour_utc": 2,
                    "minute_utc": 0,
                    "action": { "kind": "speed_limit", "bytes_per_second": 4_000_000u64 },
                    "enabled": true
                }]
            }))
            .await
            .expect("put usenet schedule");
        assert_eq!(sched_out["rules"].as_array().unwrap().len(), 1);

        let p_manual = rt
            .usenet_pause_set(true, None, false)
            .await
            .expect("manual pause");
        assert_eq!(p_manual["manual_paused"], true);
        assert_eq!(p_manual["pause_source"], "manual");

        // Timed pause and scheduled resume (clear_manual=false) MUST preserve manual pause.
        let p_timed = rt
            .usenet_pause_set(true, Some(300), false)
            .await
            .expect("timed pause");
        assert_eq!(p_timed["manual_paused"], true);
        assert_eq!(p_timed["scheduled_paused"], true);
        assert_eq!(p_timed["pause_source"], "both");
        assert_eq!(p_timed["manual_pause_preserved"], true);

        let r_sched = rt
            .usenet_pause_set(false, None, false)
            .await
            .expect("scheduled resume");
        assert_eq!(r_sched["manual_paused"], true);
        assert_eq!(r_sched["manual_pause_preserved"], true);

        let lim = rt
            .usenet_speed_limit_set(Some(5_000_000))
            .await
            .expect("set speed limit");
        assert_eq!(lim["base_speed_limit_bps"], 5_000_000);

        let status1 = rt.usenet_native_status().await.expect("usenet status");
        assert_eq!(status1["manual_paused"], true);
        assert_eq!(status1["providers"].as_array().unwrap().len(), 2);

        // 2. Native TV file list & atomic edit (fail-closed on cross-item file IDs).
        let now = Utc::now();
        let show_dir = tv_root.join("Native Show");
        std::fs::create_dir_all(&show_dir).expect("create show dir");
        let ep_path = show_dir.join("Native.Show.S01E01.720p.WEB-DL-OLD.mkv");
        std::fs::write(&ep_path, b"native-episode-bytes").expect("write ep");
        let ep_disk = monarr_storage::StorageEngine::inspect_file(&ep_path).expect("stat ep");
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv:native-1".into(),
                kind: MediaKind::Tv,
                title: "Native Show".into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: show_dir.clone(),
                status: "continuing".into(),
                metadata_json: json!({ "tvdb_id": 777101 }),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("upsert show");
        let mf_tv = monarr_db::MediaFileEntry {
            id: "mf-native-tv-1".into(),
            catalog_item_id: "tv:native-1".into(),
            path: ep_path.clone(),
            size_bytes: ep_disk.size_bytes,
            dev: ep_disk.dev,
            ino: ep_disk.ino,
            quality_label: "WEBDL-720p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        };
        rt.db.insert_media_file(&mf_tv).await.expect("insert tv mf");
        let tv_fid = monarr_media::tv_automation::sonarr_compat_episode_file_id(&mf_tv);
        assert!(matches!(
            rt.native_library_files_edit(
                Some("tv:native-1"),
                Some("tv"),
                vec![(999_999, json!({ "releaseGroup": "WRONG" }))]
            )
            .await,
            Err(MonarrError::NotFound(_))
        ));
        let edited_tv = rt
            .native_library_files_edit(
                Some("tv:native-1"),
                Some("tv"),
                vec![(
                    tv_fid,
                    json!({
                        "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } },
                        "releaseGroup": "NATIVEGRP"
                    }),
                )],
            )
            .await
            .expect("edit native tv file");
        assert_eq!(edited_tv[0]["releaseGroup"], "NATIVEGRP");

        // 3. Native Music audio middle-frame verify, album monitor, and retag preview.
        let artist_dir = music_root.join("Harbor Quartet");
        std::fs::create_dir_all(&artist_dir).expect("create artist dir");
        let flac_path = artist_dir.join("01 - Dawn.flac");
        std::fs::write(&flac_path, build_valid_multiframe_flac(32)).expect("write flac");
        let flac_disk = monarr_storage::StorageEngine::inspect_file(&flac_path).expect("stat flac");
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "music:harbor".into(),
                kind: MediaKind::Music,
                title: "Harbor Quartet".into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "Lossless".into(),
                root_path: artist_dir.clone(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("upsert artist");
        rt.db
            .upsert_catalog_nodes_batch(&[
                monarr_core::CatalogNode {
                    id: "music:harbor:album-1".into(),
                    catalog_item_id: "music:harbor".into(),
                    parent_node_id: None,
                    node_kind: monarr_core::CatalogNodeKind::Album,
                    index_number: Some(1),
                    secondary_index: None,
                    title: "Dawn Suite".into(),
                    monitored: true,
                    air_or_release_at: None,
                    status: monarr_core::NodeStatus::Available,
                    cutoff_met: true,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                },
                monarr_core::CatalogNode {
                    id: "music:harbor:track-1".into(),
                    catalog_item_id: "music:harbor".into(),
                    parent_node_id: Some("music:harbor:album-1".into()),
                    node_kind: monarr_core::CatalogNodeKind::Track,
                    index_number: Some(1),
                    secondary_index: None,
                    title: "Dawn".into(),
                    monitored: true,
                    air_or_release_at: None,
                    status: monarr_core::NodeStatus::Available,
                    cutoff_met: true,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                },
            ])
            .await
            .expect("upsert music nodes");
        rt.db
            .insert_media_file(&monarr_db::MediaFileEntry {
                id: "mf-music-1".into(),
                catalog_item_id: "music:harbor".into(),
                path: flac_path.clone(),
                size_bytes: flac_disk.size_bytes,
                dev: flac_disk.dev,
                ino: flac_disk.ino,
                quality_label: "FLAC".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .expect("insert music mf");
        rt.db
            .upsert_media_file_details(&monarr_db::MediaFileDetailsRow {
                media_file_id: "mf-music-1".into(),
                node_ids: vec!["music:harbor:track-1".into()],
                quality_json: json!({ "quality": { "id": 6, "name": "FLAC" } }),
                custom_formats_json: json!([]),
                release_group: Some("OLDTAG".into()),
                scene_name: None,
                edition: None,
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await
            .expect("upsert music details");

        let audio_proof = rt
            .native_verify_audio_file("music:harbor", "mf-music-1")
            .await
            .expect("verify flac middle frame");
        assert_eq!(audio_proof["verified"], true);
        assert_eq!(audio_proof["codec"], "flac");
        assert!(
            audio_proof["consecutive_frames_verified"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        );

        let mon_out = rt
            .music_albums_monitor(vec!["music:harbor:album-1".into()], false)
            .await
            .expect("unmonitor album");
        assert_eq!(mon_out["updated"], 1);
        assert_eq!(mon_out["monitored"], false);

        let retag = rt
            .music_retag_preview(Some("music:harbor"), None)
            .await
            .expect("retag preview");
        assert_eq!(retag["dry_run"], true);
        assert_eq!(retag["files_modified"], 0);
        assert_eq!(retag["count"], 1);

        // 4. Native offline Books & Comics snapshot import + Reading Variant Evaluator.
        let readarr_snap = base.join("readarr_offline.db");
        {
            let conn =
                monarr_db::rusqlite::Connection::open(&readarr_snap).expect("open readarr snap");
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE RootFolders (Id INTEGER PRIMARY KEY, Path TEXT);
                 CREATE TABLE AuthorMetadata (Id INTEGER PRIMARY KEY, ForeignAuthorId TEXT, Name TEXT);
                 CREATE TABLE Authors (Id INTEGER PRIMARY KEY, AuthorMetadataId INTEGER, Path TEXT);
                 CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT, AuthorMetadataId INTEGER);
                 CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL, ForeignEditionId TEXT,
                     Title TEXT, Language TEXT, Format TEXT, IsEbook INTEGER, Monitored INTEGER,
                     Isbn13 TEXT, Asin TEXT, Narration TEXT, Abridgement TEXT);
                 CREATE TABLE BookFiles (Id INTEGER PRIMARY KEY, EditionId INTEGER, Path TEXT, Part INTEGER);
                 INSERT INTO RootFolders VALUES (1, '/library/ebooks');
                 INSERT INTO AuthorMetadata VALUES (7, 'ol-author-7', 'Ursula K. Le Guin');
                 INSERT INTO Authors VALUES (7, 7, '/library/ebooks');
                 INSERT INTO Books VALUES (1, 'ol-work-1', 'A Wizard of Earthsea', 7);
                 INSERT INTO Editions VALUES (10, 1, 'ed-eb-en', 'A Wizard of Earthsea', 'eng', 'EPUB', 1, 1, '9780547773742', NULL, NULL, NULL);
                 INSERT INTO BookFiles VALUES (1, 10, '/library/ebooks/earthsea.epub', NULL);",
            )
            .expect("seed readarr snap");
        }
        let books_imp = rt
            .transition_import_books(json!({
                "app": "readarr",
                "snapshot_path": readarr_snap.to_string_lossy(),
                "source_instance": "readarr-native",
                "stage_shadow": true
            }))
            .await
            .expect("import books snapshot");
        assert_eq!(books_imp["files_moved"], 0);
        assert_eq!(books_imp["staged"], true);
        assert!(
            books_imp["shadow_outcome"]["inserted_editions"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        );

        let kapowarr_snap = base.join("kapowarr_offline.db");
        {
            let conn =
                monarr_db::rusqlite::Connection::open(&kapowarr_snap).expect("open kapowarr snap");
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE root_folders (id INTEGER PRIMARY KEY, folder TEXT);
                 CREATE TABLE volumes (id INTEGER PRIMARY KEY, comicvine_id INTEGER, title TEXT NOT NULL,
                     year INTEGER, monitored INTEGER NOT NULL, root_folder INTEGER, folder TEXT, special_version TEXT);
                 CREATE TABLE issues (id INTEGER PRIMARY KEY, volume_id INTEGER NOT NULL, comicvine_id INTEGER,
                     issue_number TEXT NOT NULL, title TEXT, monitored INTEGER NOT NULL);
                 CREATE TABLE files (id INTEGER PRIMARY KEY, filepath TEXT NOT NULL);
                 CREATE TABLE issues_files (issue_id INTEGER NOT NULL, file_id INTEGER NOT NULL);
                 INSERT INTO root_folders VALUES (1, '/comics/main');
                 INSERT INTO volumes VALUES (10, 4050, 'Starlight', 2024, 1, 1, '/comics/main/Starlight', NULL);
                 INSERT INTO issues VALUES (100, 10, 9001, '1', 'First Issue', 1);",
            )
            .expect("seed kapowarr snap");
        }
        let comics_imp = rt
            .transition_import_comics(json!({
                "app": "kapowarr",
                "snapshot_path": kapowarr_snap.to_string_lossy(),
                "source_instance": "kapowarr-native",
                "stage_shadow": true
            }))
            .await
            .expect("import comics snapshot");
        assert_eq!(comics_imp["files_moved"], 0);
        assert_eq!(comics_imp["staged"], true);
        assert!(
            comics_imp["shadow_outcome"]["inserted_entries"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        );

        let variant_eval = rt
            .books_evaluate_variants(json!({
                "mode": "satisfied",
                "target": {
                    "work_id": "ol-work-1",
                    "edition_id": null,
                    "medium": "audiobook",
                    "format_slot": "m4b",
                    "language": "eng",
                    "narrator": "Rob Inglis",
                    "abridgement": "unabridged",
                    "isbn13": null,
                    "asin": null,
                    "expected_parts": null
                },
                "available": [{
                    "work_id": "ol-work-1",
                    "edition_id": "ed-eb-en",
                    "medium": "ebook",
                    "format_slot": "epub",
                    "language": "eng",
                    "narrator": null,
                    "abridgement": "unknown",
                    "isbn13": "9780547773742",
                    "asin": null,
                    "part_count": null,
                    "is_sample": false
                }]
            }))
            .await
            .expect("evaluate reading variant");
        assert_eq!(variant_eval["satisfied"], false);

        // 5. Shutdown and reopen MonarrRuntime on same SQLite DB with ALL compat modes still OFF.
        rt.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt);
        let rt2 = MonarrRuntime::build(make_cfg())
            .await
            .expect("reopen runtime");

        let status2 = rt2
            .usenet_native_status()
            .await
            .expect("usenet status after reopen");
        assert_eq!(status2["manual_paused"], true);
        assert_eq!(status2["base_speed_limit_bps"], 5_000_000);
        assert_eq!(status2["providers"].as_array().unwrap().len(), 2);

        let tv_files_after = rt2
            .native_library_files_list(Some("tv:native-1"), Some("tv"))
            .await
            .expect("list tv files after reopen");
        assert_eq!(tv_files_after[0]["releaseGroup"], "NATIVEGRP");
        assert_eq!(tv_files_after[0]["quality"]["quality"]["id"], 7);

        let music_nodes = rt2
            .db
            .list_catalog_nodes("music:harbor")
            .await
            .expect("list music nodes after reopen");
        let album_after = music_nodes
            .iter()
            .find(|n| n.id == "music:harbor:album-1")
            .expect("album node");
        assert!(!album_after.monitored);

        rt2.shutdown(std::time::Duration::from_secs(2)).await;
    }
}
