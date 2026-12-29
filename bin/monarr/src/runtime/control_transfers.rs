#[allow(unused_imports)]
use super::*;

#[cfg(feature = "guardian")]
fn is_unplayable_incomplete(tr: &TransferInfo) -> bool {
    monarr_guardian::share_limits::is_never_completed_download(tr)
        && !matches!(
            tr.state,
            monarr_core::TransferState::Seeding | monarr_core::TransferState::Completed
        )
        && (!tr.files.is_empty() || (tr.progress == 0.0 && tr.downloaded_bytes == 0))
        && tr
            .files
            .iter()
            .all(|f| std::fs::symlink_metadata(&f.path).is_err())
}

#[cfg(feature = "bt-external")]
pub(super) struct PreparedExternal {
    qbits: monarr_clients::PreparedQbitInstances,
    routed: Vec<Arc<TransmissionBackend>>,
    offline: Vec<Arc<dyn monarr_core::TransferBackend>>,
    tuner_keys: std::collections::HashSet<String>,
}

impl MonarrRuntime {
    #[cfg(feature = "bt-external")]
    pub(super) fn configured_transmissions(
        cfg: &MonarrConfig,
    ) -> Result<Vec<Arc<TransmissionBackend>>> {
        cfg.validate_transmission_instances()?;
        cfg.clients
            .transmission_configs()
            .map(|(id, config)| TransmissionBackend::new_named(id, config.clone()).map(Arc::new))
            .collect()
    }

    /// Boot and live fleet changes need the same durable baseline. A fresh
    /// adapter without its checkpoint treats the first poll as a quiet snapshot
    /// and can miss a download completed while the clients were being rebuilt.
    #[cfg(feature = "bt-external")]
    pub(super) fn transmission_backends(
        cfg: &MonarrConfig,
        db: &Database,
        events: &EventBus,
    ) -> Result<Vec<Arc<TransmissionBackend>>> {
        let clients = Self::configured_transmissions(cfg)?;
        for client in &clients {
            client.attach_checkpoint_db(db.clone());
            client.attach_completion_events(events.clone());
        }
        Ok(clients)
    }

    #[cfg(feature = "bt-external")]
    pub(crate) async fn reconcile_external_transfer_backends(
        &self,
        cfg: &MonarrConfig,
    ) -> Result<()> {
        let mut guard = self.bt_external_backends.write().await;
        let prepared = self
            .prepare_external_transfer_backends(
                cfg,
                self.registry.is_enabled_sync(ModuleId::BtExternal),
            )
            .await?;
        self.publish_external_transfer_backends(&mut guard, prepared)
            .await;
        Ok(())
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn prepare_external_transfer_backends(
        &self,
        cfg: &MonarrConfig,
        enabled: bool,
    ) -> Result<PreparedExternal> {
        let mut qbit_cfgs = cfg.clients.all_qbittorrent_configs();
        for qb_cfg in &mut qbit_cfgs {
            let pw_raw = qb_cfg.password.expose_secret().trim();
            if pw_raw == "[REDACTED]" || pw_raw.starts_with("${secret:") {
                qb_cfg.password = SecretString::new(String::new());
            }
            if qb_cfg.api_key.as_ref().is_some_and(|s| {
                let t = s.expose_secret().trim();
                t.is_empty() || t == "[REDACTED]" || t.starts_with("${secret:")
            }) {
                qb_cfg.api_key = None;
            }
            let mut vault_map = std::collections::HashMap::new();
            for key in qb_cfg
                .vault_password_keys()
                .into_iter()
                .chain(qb_cfg.vault_api_key_keys())
            {
                if let Some(sec) = self.open_vault_secret_opt(&key).await? {
                    vault_map.insert(key, sec);
                }
            }
            qb_cfg.password =
                monarr_clients::resolve_qbit_vault_password(qb_cfg, |k| vault_map.get(k).cloned());
            qb_cfg.api_key =
                monarr_clients::resolve_qbit_vault_api_key(qb_cfg, |k| vault_map.get(k).cloned());
            if qb_cfg.api_key.is_none() {
                let explicit_slot = format!(
                    "clients.qbittorrent.{}.api_key",
                    qb_cfg.effective_instance_id()
                );
                if let Some(sec) = self.open_vault_secret_opt(&explicit_slot).await? {
                    qb_cfg.api_key = Some(sec);
                }
            }
        }

        let transmissions = Self::transmission_backends(cfg, &self.db, &self.events)?;

        let tuner_keys = qbit_cfgs
            .iter()
            .filter(|_| enabled)
            .map(Self::qbit_tuner_key)
            .collect();
        let mut offline: Vec<Arc<dyn monarr_core::TransferBackend>> = Vec::new();
        let routed = if enabled {
            transmissions
        } else {
            for cfg in qbit_cfgs.drain(..) {
                let vpn = (cfg.require_vpn_bound, cfg.require_vpn_interface.clone());
                offline.push(Arc::new(
                    QbittorrentBackend::new(cfg)?.with_vpn_policy(vpn.0, vpn.1),
                ));
            }
            for client in transmissions {
                offline.push(client);
            }
            Vec::new()
        };
        let qbits = self.transfers.prepare_qbit_instances(qbit_cfgs).await?;
        Ok(PreparedExternal {
            qbits,
            routed,
            offline,
            tuner_keys,
        })
    }

    /// The write lease also fences tuner read/modify/verify operations.
    #[cfg(feature = "bt-external")]
    pub(super) async fn publish_external_transfer_backends(
        &self,
        backends: &mut Vec<Arc<dyn monarr_core::TransferBackend>>,
        prepared: PreparedExternal,
    ) {
        let PreparedExternal {
            qbits,
            routed,
            mut offline,
            tuner_keys,
        } = prepared;
        // A just-enabled module still has its old registry bit here.
        // Use the installed handles directly, before the public route gate.
        for qb in self.transfers.publish_instances(qbits, Some(&routed)).await {
            offline.push(qb);
        }
        for client in routed {
            offline.push(client);
        }
        *backends = offline;
        self.qbit_tuners
            .lock()
            .await
            .retain(|key, _| tuner_keys.contains(key));
        self.globe_inputs_cache.invalidate();
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn find_qbit_config(
        &self,
        instance_id: &str,
    ) -> Result<monarr_core::config::QbittorrentConfig> {
        let (_, q) = self.find_qbit_config_with_root(instance_id).await?;
        Ok(q)
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn find_qbit_config_with_root(
        &self,
        instance_id: &str,
    ) -> Result<(MonarrConfig, monarr_core::config::QbittorrentConfig)> {
        let trimmed = instance_id.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse(
                "qBittorrent instance_id cannot be empty".into(),
            ));
        }
        let cfg = self.config.read().await.clone();
        let found = cfg
            .clients
            .all_qbittorrent_configs()
            .into_iter()
            .find(|q| q.effective_instance_id().eq_ignore_ascii_case(trimmed))
            .ok_or_else(|| {
                MonarrError::NotFound(format!("qBittorrent instance '{trimmed}' not found"))
            })?;
        Ok((cfg, found))
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn ensure_qbit_cfg_writable(
        qbit_cfg: &monarr_core::config::QbittorrentConfig,
        op: &str,
    ) -> Result<()> {
        if qbit_cfg.read_only {
            return Err(MonarrError::Policy(format!(
                "qBittorrent instance '{}' is configured read_only; {op} refused",
                qbit_cfg.effective_instance_id()
            )));
        }
        Ok(())
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn ensure_qbit_backend_writable(
        &self,
        qb: &QbittorrentBackend,
        op: &str,
    ) -> Result<()> {
        if qb.snapshot().await.read_only {
            return Err(MonarrError::Policy(format!(
                "qBittorrent instance '{}' is configured read_only; {op} refused",
                qb.instance_id()
            )));
        }
        Ok(())
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn sanitize_qbit_dir_slug(id: &str) -> String {
        let cleaned: String = id
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        if cleaned.is_empty() {
            "qbittorrent".to_string()
        } else {
            cleaned
        }
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn validate_clean_qbit_path(raw: &str, label: &str) -> Result<std::path::PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(MonarrError::Policy(format!(
                "{label} cannot be empty or contain NUL bytes"
            )));
        }
        let path = std::path::PathBuf::from(trimmed);
        for comp in path.components() {
            if matches!(comp, std::path::Component::ParentDir) {
                return Err(MonarrError::Policy(format!(
                    "{label} '{trimmed}' contains forbidden '..' traversal segment"
                )));
            }
        }
        Ok(path)
    }

    #[cfg(feature = "bt-external")]
    pub(crate) fn resolve_qbit_profile_dir(
        cfg: &MonarrConfig,
        qbit_cfg: &monarr_core::config::QbittorrentConfig,
    ) -> Result<std::path::PathBuf> {
        if let Some(ref raw) = qbit_cfg.profile_dir {
            if !raw.trim().is_empty() {
                return Self::validate_clean_qbit_path(raw, "profile_dir");
            }
        }
        Ok(cfg
            .general
            .data_dir
            .join("qbit")
            .join(Self::sanitize_qbit_dir_slug(
                &qbit_cfg.effective_instance_id(),
            ))
            .join("profile"))
    }

    #[cfg(feature = "bt-external")]
    pub(crate) fn resolve_qbit_binary_path(
        cfg: &MonarrConfig,
        qbit_cfg: &monarr_core::config::QbittorrentConfig,
    ) -> Result<std::path::PathBuf> {
        if let Some(ref raw) = qbit_cfg.binary_path {
            if !raw.trim().is_empty() {
                return Self::validate_clean_qbit_path(raw, "binary_path");
            }
        }
        Ok(cfg
            .general
            .data_dir
            .join("qbit")
            .join("bin")
            .join("qbittorrent-nox"))
    }

    #[cfg(feature = "bt-external")]
    pub(crate) fn resolve_qbit_hook_secret_path(
        cfg: &MonarrConfig,
        qbit_cfg: &monarr_core::config::QbittorrentConfig,
    ) -> Result<std::path::PathBuf> {
        if let Some(ref raw) = qbit_cfg.hook_secret_path {
            if !raw.trim().is_empty() {
                return Self::validate_clean_qbit_path(raw, "hook_secret_path");
            }
        }
        Ok(cfg
            .general
            .data_dir
            .join("qbit")
            .join(Self::sanitize_qbit_dir_slug(
                &qbit_cfg.effective_instance_id(),
            ))
            .join("hook.secret"))
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn parse_qbit_host_port(raw_url: &str) -> (String, u16) {
        if let Ok(parsed) = url::Url::parse(raw_url.trim()) {
            let host = parsed.host_str().unwrap_or("127.0.0.1").to_string();
            let port = parsed.port_or_known_default().unwrap_or(8080);
            (host, port)
        } else {
            ("127.0.0.1".to_string(), 8080)
        }
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn is_qbit_url_listening(raw_url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
            return false;
        };
        let Some(host) = parsed.host_str().map(ToOwned::to_owned) else {
            return false;
        };
        let Some(port) = parsed.port_or_known_default() else {
            return false;
        };
        tokio::time::timeout(
            std::time::Duration::from_millis(250),
            tokio::net::TcpStream::connect((host.as_str(), port)),
        )
        .await
        .is_ok_and(|r| r.is_ok())
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn active_strict_trackers_for_instance(
        &self,
        instance_id: &str,
    ) -> Vec<String> {
        let mut found = Vec::new();
        let transfers = self.transfers.list_transfers().await.unwrap_or_default();
        let mut has_btn = false;
        let mut has_ptp = false;
        for t in transfers {
            if !t.instance_id.is_empty() && !t.instance_id.eq_ignore_ascii_case(instance_id) {
                continue;
            }
            if let Some(ref d) = t.tracker_domain {
                if monarr_core::is_immutable_btn_tracker_domain(d) {
                    has_btn = true;
                }
                if monarr_core::is_immutable_ptp_tracker_domain(d) {
                    has_ptp = true;
                }
            }
        }
        if has_btn {
            found.push("broadcasthe.net".to_string());
        }
        if has_ptp {
            found.push("passthepopcorn.me".to_string());
        }
        found
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn seal_qbit_vault_secret(
        &self,
        key: &str,
        raw_value: &str,
        label: &str,
    ) -> Result<()> {
        let hint = mask_secret_hint(raw_value);
        let (ciphertext, nonce) = self.vault.seal(key, raw_value)?;
        self.db
            .upsert_vault_secret(key, &ciphertext, &nonce, label, &hint)
            .await?;
        Ok(())
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn update_qbit_config_api_key(
        cfg: &mut MonarrConfig,
        canonical_id: &str,
        api_key: SecretString,
    ) {
        if let Some(ref mut qb) = cfg.clients.qbittorrent {
            if qb
                .effective_instance_id()
                .eq_ignore_ascii_case(canonical_id)
            {
                qb.api_key = Some(api_key.clone());
            }
        }
        for qb in &mut cfg.clients.qbittorrent_instances {
            if qb
                .effective_instance_id()
                .eq_ignore_ascii_case(canonical_id)
            {
                qb.api_key = Some(api_key.clone());
            }
        }
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn update_qbit_config_paths(
        cfg: &mut MonarrConfig,
        canonical_id: &str,
        profile_dir: Option<String>,
        hook_secret_path: Option<String>,
        hook_enabled: Option<bool>,
    ) {
        let apply = |qb: &mut monarr_core::config::QbittorrentConfig| {
            if qb
                .effective_instance_id()
                .eq_ignore_ascii_case(canonical_id)
            {
                if let Some(ref pd) = profile_dir {
                    qb.profile_dir = Some(pd.clone());
                }
                if let Some(ref hsp) = hook_secret_path {
                    qb.hook_secret_path = Some(hsp.clone());
                }
                if let Some(he) = hook_enabled {
                    qb.hook_enabled = he;
                }
            }
        };
        if let Some(ref mut qb) = cfg.clients.qbittorrent {
            apply(qb);
        }
        for qb in &mut cfg.clients.qbittorrent_instances {
            apply(qb);
        }
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn default_qbit_tuner_for_cfg(
        qbit_cfg: &monarr_core::config::QbittorrentConfig,
    ) -> monarr_clients::qbit_tuner::QbitTuner {
        monarr_clients::qbit_tuner::QbitTuner::new(monarr_clients::qbit_tuner::QbitTunerConfig {
            enabled: qbit_cfg.tuner_enabled,
            dry_run: qbit_cfg.tuner_dry_run,
            ..Default::default()
        })
    }

    #[cfg(feature = "bt-external")]
    pub(super) fn read_managed_rss_for_cfg(
        cfg: &MonarrConfig,
        qbit_cfg: &monarr_core::config::QbittorrentConfig,
    ) -> Option<u64> {
        let profile_dir = Self::resolve_qbit_profile_dir(cfg, qbit_cfg).ok()?;
        let rec = monarr_clients::qbit_supervisor::read_pid_record(&profile_dir)?;
        if !monarr_clients::qbit_supervisor::is_pid_matching_process(rec.pid, &rec.cmdline_marker) {
            return None;
        }
        monarr_clients::qbit_tuner::read_process_rss_bytes(rec.pid)
    }

    #[cfg(all(feature = "bt-external", feature = "maker"))]
    fn write_private_file_0600(
        path: &std::path::Path,
        bytes: &[u8],
        create_new: bool,
    ) -> Result<()> {
        use std::io::Write;
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "refusing to write torrent through symlink '{}'",
                    path.display()
                )));
            }
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        if create_new {
            options.create_new(true);
        } else {
            options.create(true).truncate(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = match options.open(path) {
            Err(err) if create_new && err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(MonarrError::Policy(
                    "A torrent already exists here. Choose a different output file.".into(),
                ));
            }
            result => result?,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn remove_attempts_reviewed(
        &self,
        instance_id: Option<&str>,
        hashes: &[String],
        policy: DeletePolicy,
        dry_run: bool,
        expected: Option<&monarr_core::TransferAttemptRef>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        let _transition = (!dry_run)
            .then(|| self.try_acquire_transition_read_gate("transfer_remove"))
            .transpose()?;
        #[cfg(feature = "media-library")]
        let (_visibility, _publication) = if dry_run {
            (Some(self.media.lock_transfer_visibility().await), None)
        } else {
            (
                None,
                Some(self.media.lock_transfer_removal_for_hashes(hashes).await),
            )
        };
        if expected.is_none() {
            self.ensure_transfers_visible_for_remove(hashes).await?;
        } else if let Some(current) = expected {
            if self.transfer_hash_is_restricted(&current.info_hash).await? {
                return Err(MonarrError::Policy("unknown removal target".into()));
            }
        }
        // A successful detach removes the target from the next inventory.
        // Report replays as spent reviews even then. The router still checks
        // current evidence and consumes the receipt atomically before apply.
        if !dry_run {
            if let Some(digest) = review_digest {
                self.transfers.review_store.peek_for_apply(
                    monarr_core::ReviewScopeKind::TransferRemove,
                    principal,
                    digest,
                    chrono::Utc::now(),
                )?;
            }
        }
        let mut attempts = std::collections::HashMap::new();
        #[cfg(feature = "guardian")]
        let mut empty_detach = None;
        #[cfg(feature = "guardian")]
        let mut incomplete_paused_hashes = std::collections::HashSet::new();
        #[cfg(feature = "guardian")]
        let mut unplayable_incomplete_hashes = std::collections::HashSet::new();
        let mut legacy_hnr_hashes = std::collections::HashSet::new();
        let mut mixed_binding_hashes = std::collections::HashSet::new();
        for raw in hashes {
            let hash = raw.trim().to_ascii_lowercase();
            if expected.is_none() {
                if let Some(owner) = self.db.legacy_transfer_write(&hash).await? {
                    if instance_id.is_some_and(|id| !id.eq_ignore_ascii_case(&owner.instance_id)) {
                        return Err(MonarrError::Policy("transfer owner mismatch".into()));
                    }
                }
            }
            let bindings = self.db.find_transfer_bindings_by_hash(&hash).await?;
            if bindings.iter().any(|b| b.hnr_protected) {
                legacy_hnr_hashes.insert(hash.clone());
            }
            let hash_q = hash.clone();
            let mixed_binding = self
                .db
                .with_conn(move |conn| {
                    let has_imported: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE lower(info_hash)=?1 AND imported_at IS NOT NULL)",
                            [&hash_q],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let has_unresolved: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE lower(info_hash)=?1 AND imported_at IS NULL)",
                            [&hash_q],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(has_imported && has_unresolved)
                })
                .await?;
            if mixed_binding {
                mixed_binding_hashes.insert(hash.clone());
            }

            let mut rows = self
                .db
                .torrent_attempts_for_hash(&hash)
                .await?
                .into_iter()
                .filter(|a| instance_id.is_none_or(|id| id.eq_ignore_ascii_case(&a.instance_id)));
            if let Some(attempt) = rows.next() {
                if rows.next().is_some()
                    || attempt.remote_id.is_none()
                    || (expected.is_none() && attempt.generation > 1)
                {
                    return Err(MonarrError::Policy(
                        "removal requires a current attempt reference".into(),
                    ));
                }
                if let Some(current) = expected {
                    if attempt.reference()? != *current {
                        return Err(MonarrError::Policy("stale removal request".into()));
                    }
                }
                attempts.insert(hash, attempt);
            } else if expected.is_some() {
                return Err(MonarrError::Policy("unknown removal target".into()));
            }
        }

        // Collect short-lived SQLite facts BEFORE remote inventory or file operations.
        let (lib_paths, lib_inodes, claimed_reader_hashes, claimed_reader_inodes) = self
            .db
            .with_conn(|conn| {
                let mut paths = Vec::new();
                let mut inodes = Vec::new();
                {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT path, dev, ino FROM media_files WHERE superseded = 0",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in rows {
                        let (p, dev, ino) =
                            row.map_err(|e| MonarrError::Database(e.to_string()))?;
                        paths.push(std::path::PathBuf::from(p));
                        if dev >= 0 && ino > 0 {
                            inodes.push((dev as u64, ino as u64));
                        }
                    }
                }
                let mut claim_hashes = std::collections::HashSet::new();
                let mut claim_inodes = std::collections::HashSet::new();
                {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT COALESCE(lower(m.source_info_hash), ''), m.dev, m.ino
                             FROM reader_deliveries r
                             JOIN media_files m ON m.id = r.media_file_id
                             WHERE r.state = 'claimed'",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in rows {
                        let (h, dev, ino) =
                            row.map_err(|e| MonarrError::Database(e.to_string()))?;
                        if !h.is_empty() {
                            claim_hashes.insert(h);
                        }
                        if dev >= 0 && ino > 0 {
                            claim_inodes.insert((dev as u64, ino as u64));
                        }
                    }
                }
                Ok((paths, inodes, claim_hashes, claim_inodes))
            })
            .await?;

        let guardian_enabled = self.registry.enabled_predicate(ModuleId::Guardian);
        #[cfg(feature = "guardian")]
        let (g_cfg, g_rules) = (
            self.guardian.config(),
            self.guardian.store().load_rule_set().await?,
        );
        #[cfg(feature = "guardian")]
        let guardian_policy = serde_json::to_vec(&(&g_cfg, &g_rules))
            .map_err(|err| MonarrError::Internal(err.to_string()))?;

        #[cfg_attr(not(any(feature = "mediaserver", feature = "plex")), allow(unused_mut))]
        let mut active_stream_sources: Vec<String> = Vec::new();
        #[cfg(feature = "mediaserver")]
        if self.gate(ModuleId::MediaServer).is_ok() && self.mediaserver.retention_stream_hold() {
            active_stream_sources.push("mediaserver_stream".to_string());
        }
        #[cfg(feature = "plex")]
        if self.gate(ModuleId::Plex).is_ok() && self.plex.retention_stream_hold() {
            active_stream_sources.push("plex_stream".to_string());
        }

        let now = chrono::Utc::now();
        let mut target_facts: std::collections::HashMap<String, monarr_core::SafetyEvidenceFacts> =
            std::collections::HashMap::new();
        let mut observed = std::collections::HashMap::new();
        {
            let fresh_inventory = self
                .transfers
                .list_transfers_fresh_for_hashes(hashes, true)
                .await?;
            #[cfg(feature = "guardian")]
            let guardian_healthy = self.removal_guardian_healthy().await;
            let mut by_hash: std::collections::HashMap<String, Vec<TransferInfo>> =
                std::collections::HashMap::new();
            for row in fresh_inventory {
                if instance_id.is_none_or(|id| row.instance_id.eq_ignore_ascii_case(id.trim())) {
                    by_hash
                        .entry(row.info_hash.trim().to_ascii_lowercase())
                        .or_default()
                        .push(row);
                }
            }
            for raw in hashes {
                let key = raw.trim().to_ascii_lowercase();
                if observed.contains_key(&key) {
                    continue;
                }
                let Some(mut candidates) = by_hash.remove(&key) else {
                    return Err(MonarrError::NotFound(format!(
                        "transfer '{key}' not found on selected instance"
                    )));
                };
                if candidates.len() != 1 {
                    return Err(MonarrError::Policy(format!(
                        "ambiguous transfer '{key}', specify a unique instance_id"
                    )));
                }
                let mut tr = candidates.remove(0);
                observed.insert(key.clone(), tr.clone());
                // Guardian and the router must inspect the same local inodes
                // when the client sees a different mount prefix.
                let backend = self
                    .transfers
                    .backend_for_instance(&tr.instance_id)
                    .await
                    .ok_or_else(|| MonarrError::Policy("transfer owner unavailable".into()))?;
                #[cfg(feature = "guardian")]
                if matches!(
                    policy,
                    DeletePolicy::TorrentOnly | DeletePolicy::SafeHardlink
                ) && !tr.instance_id.trim().is_empty()
                    && !mixed_binding_hashes.contains(&key)
                    && tr.state == monarr_core::TransferState::Paused
                    && monarr_guardian::share_limits::is_never_completed_download(&tr)
                    && monarr_guardian::is_hnr_satisfied_with_rules(&tr, &g_cfg, &g_rules, now)
                {
                    incomplete_paused_hashes.insert(key.clone());
                }
                #[cfg(feature = "guardian")]
                if policy == DeletePolicy::TorrentOnly
                    && hashes.len() == 1
                    && !tr.instance_id.trim().is_empty()
                    && !mixed_binding_hashes.contains(&key)
                    && monarr_guardian::share_limits::needs_empty_queue_proof(&tr, &g_cfg, &g_rules)
                    && backend.confirmed_never_started(&tr).await?
                {
                    empty_detach = Some(key.clone());
                }
                for file in &mut tr.files {
                    file.path = backend.translate_remote_to_local(&file.path)?;
                }
                #[cfg(feature = "guardian")]
                let unplayable_incomplete = is_unplayable_incomplete(&tr);
                #[cfg(feature = "guardian")]
                if unplayable_incomplete {
                    unplayable_incomplete_hashes.insert(key.clone());
                }
                #[cfg(not(feature = "guardian"))]
                let unplayable_incomplete = false;
                let mut reader_sources = if unplayable_incomplete {
                    Vec::new()
                } else {
                    active_stream_sources.clone()
                };
                let db_claimed = claimed_reader_hashes.contains(&key);
                if db_claimed {
                    reader_sources.push("reader_deliveries:claimed".into());
                }
                #[cfg(feature = "guardian")]
                if !unplayable_incomplete && self.guardian.is_transfer_actively_read(&tr) {
                    reader_sources.push("guardian_active_reader".into());
                }

                #[cfg(feature = "guardian")]
                let facts = {
                    let mut ctx =
                        monarr_guardian::TransferSafetyContext::for_guardian(&g_cfg, &g_rules, now);
                    ctx.instance_id = Some(tr.instance_id.clone());
                    ctx.attempt_generation = attempts
                        .get(&key)
                        .and_then(|a| i64::try_from(a.generation).ok());
                    ctx.delete_policy = Some(policy);
                    ctx.confirmed_never_started = empty_detach.as_ref() == Some(&key);
                    ctx.confirmed_incomplete_paused = incomplete_paused_hashes.contains(&key);
                    ctx.legacy_hnr_protected = legacy_hnr_hashes.contains(&key);
                    ctx.guardian_enabled = guardian_enabled();
                    ctx.guardian_healthy = guardian_healthy;
                    ctx.enforce_active_state_guard = false;
                    ctx.library_owned_paths = lib_paths.clone();
                    ctx.library_owned_inodes = lib_inodes.clone();
                    ctx.active_readers = monarr_core::ActiveReaderEvidence {
                        check_available: true,
                        active_count: reader_sources.len(),
                        blocks_detach: db_claimed || !reader_sources.is_empty(),
                        sources: reader_sources,
                    };
                    ctx.writer_lease = monarr_core::WriterLeaseEvidence {
                        lease_active: mixed_binding_hashes.contains(&key),
                        locked_publication: false,
                        owner_job_id: attempts.get(&key).map(|a| a.job_id.clone()),
                        attempt_generation: ctx.attempt_generation,
                    };
                    let (decision, _, _) =
                        monarr_guardian::evaluate_transfer_decision_with_context(&tr, &ctx, now);
                    decision.facts
                };
                #[cfg(not(feature = "guardian"))]
                let facts = {
                    let _ = &lib_paths;
                    let _ = &lib_inodes;
                    monarr_core::SafetyEvidenceFacts {
                        instance_id: Some(tr.instance_id.clone()),
                        info_hash: tr.info_hash.clone(),
                        attempt_generation: attempts
                            .get(&key)
                            .and_then(|a| i64::try_from(a.generation).ok()),
                        delete_policy: Some(policy),
                        legacy_hnr_protected: legacy_hnr_hashes.contains(&key),
                        guardian_enabled: false,
                        guardian_healthy: false,
                        target_present: true,
                        evidence_timestamp: Some(now),
                        ..Default::default()
                    }
                };
                target_facts.insert(key, facts);
            }
        }

        type ReaderHook = std::sync::Arc<dyn Fn(&std::path::Path, u64, u64) -> bool + Send + Sync>;
        let reader_hook: ReaderHook = {
            let claimed_inodes = claimed_reader_inodes.clone();
            #[cfg(feature = "guardian")]
            let playback_hold = self.guardian.playback_hold();
            #[cfg(feature = "plex")]
            let plex = self.plex.clone();
            #[cfg(feature = "mediaserver")]
            let mediaserver = self.mediaserver.clone();
            let check_plex = {
                #[cfg(feature = "plex")]
                {
                    self.gate(ModuleId::Plex).is_ok()
                }
                #[cfg(not(feature = "plex"))]
                {
                    false
                }
            };
            let check_ms = {
                #[cfg(feature = "mediaserver")]
                {
                    self.gate(ModuleId::MediaServer).is_ok()
                }
                #[cfg(not(feature = "mediaserver"))]
                {
                    false
                }
            };
            std::sync::Arc::new(move |path, dev, ino| {
                if claimed_inodes.contains(&(dev, ino)) {
                    return true;
                }
                let is_partial_temp = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".!qB") || n.ends_with(".part"));
                if is_partial_temp {
                    return false;
                }
                #[cfg(feature = "guardian")]
                if playback_hold.as_ref().is_some_and(|check| check()) {
                    return true;
                }
                #[cfg(feature = "plex")]
                if check_plex && plex.retention_stream_hold() {
                    return true;
                }
                #[cfg(feature = "mediaserver")]
                if check_ms && mediaserver.retention_stream_hold() {
                    return true;
                }
                let _ = (check_plex, check_ms);
                false
            })
        };

        let report = self
            .transfers
            .remove_transfers_for_principal(
                &self.storage,
                instance_id,
                hashes,
                policy,
                dry_run,
                principal,
                review_digest,
                policy_digest,
                &target_facts,
                Some(reader_hook),
                true,
                None,
                |t| {
                    let key = t.info_hash.trim().to_ascii_lowercase();
                    let old = observed.get(&key).ok_or_else(|| {
                        MonarrError::Policy("missing verified transfer inventory".into())
                    })?;
                    if old.instance_id != t.instance_id
                        || old.backend != t.backend
                        || old.id != t.id
                        || old.added_at != t.added_at
                        || old.info_hash_v2 != t.info_hash_v2
                        || old.category != t.category
                        || old.tags != t.tags
                        || old.save_path != t.save_path
                        || old.state != t.state
                        || old.client_state != t.client_state
                        || old.tracker_status != t.tracker_status
                        || !old
                            .files
                            .iter()
                            .map(|f| (f.index, &f.path, f.size_bytes))
                            .eq(t.files.iter().map(|f| (f.index, &f.path, f.size_bytes)))
                    {
                        return Err(MonarrError::Policy(
                            "transfer changed during safety review; re-preview required".into(),
                        ));
                    }
                    if let Some(job) = attempts.get(&key) {
                        if !job.owns_live_row(t) {
                            return Err(MonarrError::Policy("removal target changed".into()));
                        }
                    }
                    self.gate(TransferRouter::module_id_for_backend_kind(t.backend))?;
                    #[cfg(feature = "guardian")]
                    if self.gate(ModuleId::Guardian).is_ok()
                        && !self.guardian.is_hnr_satisfied(t, chrono::Utc::now())
                    {
                        return Err(MonarrError::Policy(format!(
                            "HnR obligation active for '{}' on '{}', refusing removal",
                            t.info_hash, t.instance_id
                        )));
                    }
                    Ok(())
                },
                |t| {
                    let key = t.info_hash.trim().to_ascii_lowercase();
                    let expected = attempts.get(&key);
                    let guardian_enabled = &guardian_enabled;
                    #[cfg(feature = "guardian")]
                    let guardian_policy = &guardian_policy;
                    #[cfg(feature = "guardian")]
                    let recheck_empty = empty_detach.as_ref() == Some(&key);
                    #[cfg(feature = "guardian")]
                    let skip_global_stream = unplayable_incomplete_hashes.contains(&key);
                    async move {
                        self.ensure_mutations_allowed("transfer_remove_authority_recheck")
                            .await?;
                        self.gate(TransferRouter::module_id_for_backend_kind(t.backend))?;
                        if !guardian_enabled() {
                            return Err(MonarrError::Policy("guardian offline or disabled".into()));
                        }
                        #[cfg(feature = "guardian")]
                        {
                            let still_unplayable = if skip_global_stream {
                                if let Some(backend) =
                                    self.transfers.backend_for_instance(&t.instance_id).await
                                {
                                    let mut local_t = t.clone();
                                    let mapped_ok = local_t.files.iter_mut().all(|f| match backend
                                        .translate_remote_to_local(&f.path)
                                    {
                                        Ok(p) => {
                                            f.path = p;
                                            true
                                        }
                                        Err(_) => false,
                                    });
                                    mapped_ok && is_unplayable_incomplete(&local_t)
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            let current = serde_json::to_vec(&(
                                self.guardian.config(),
                                self.guardian.store().load_rule_set().await?,
                            ))
                            .map_err(|err| MonarrError::Internal(err.to_string()))?;
                            if !self.removal_guardian_healthy().await
                                || &current != guardian_policy
                                || !self.guardian.is_hnr_satisfied(&t, chrono::Utc::now())
                                || (!still_unplayable
                                    && self.guardian.is_transfer_actively_read(&t))
                            {
                                return Err(MonarrError::Policy(
                                    "Guardian authority changed during removal".into(),
                                ));
                            }
                        }
                        let mut rows = self
                            .db
                            .torrent_attempts_for_hash(&key)
                            .await?
                            .into_iter()
                            .filter(|a| a.instance_id.eq_ignore_ascii_case(&t.instance_id));
                        #[cfg(feature = "guardian")]
                        if recheck_empty {
                            let backend = self
                                .transfers
                                .backend_for_instance(&t.instance_id)
                                .await
                                .ok_or_else(|| {
                                    MonarrError::Policy("transfer owner unavailable".into())
                                })?;
                            if !backend.confirmed_never_started(&t).await? {
                                return Err(MonarrError::Policy(
                                    "Empty transfer proof changed. Reopen the preview.".into(),
                                ));
                            }
                        }
                        match (expected, rows.next(), rows.next()) {
                            (None, None, None) => Ok(()),
                            (Some(expected), Some(current), None)
                                if current.reference()? == expected.reference()?
                                    && current.owns_live_row(&t) =>
                            {
                                Ok(())
                            }
                            _ => Err(MonarrError::Policy(
                                "transfer generation changed before detach".into(),
                            )),
                        }
                    }
                },
            )
            .await;
        if !dry_run {
            self.globe_inputs_cache.invalidate();
        }
        let report = report?;
        if !dry_run {
            for (_, job) in attempts {
                let owner = self
                    .transfers
                    .backend_for_instance(&job.instance_id)
                    .await
                    .ok_or_else(|| {
                        MonarrError::Policy("removal unconfirmed, inspect transfer owner".into())
                    })?;
                let reference = job.reference()?;
                if !owner.owns_attempt(&reference)
                    || owner
                        .removal_inventory_for_hashes(std::slice::from_ref(&job.info_hash), false)
                        .await?
                        .iter()
                        .any(|t| t.info_hash.eq_ignore_ascii_case(&job.info_hash))
                {
                    return Err(MonarrError::Policy(
                        "removal unconfirmed, automatic re-add held".into(),
                    ));
                }
                self.db.confirm_torrent_removal(&reference).await?;
            }
        }
        let mut result = json!(report);
        if dry_run {
            // A general Guardian audit still protects automatic pruning.
            // Only this specific reviewed action can report an empty queue.
            #[cfg(feature = "guardian")]
            if empty_detach.is_some()
                && policy == DeletePolicy::TorrentOnly
                && report.holds.is_empty()
                && report.verified_files.is_empty()
                && matches!(report.decisions.as_slice(), [d]
                    if d.permissions.detach.is_known_safe()
                    && Some(&d.facts.info_hash) == empty_detach.as_ref())
            {
                result["verified_empty_queue"] = json!(true);
            }
            // Use the precise reviewed subset, including sibling protection. Do not
            // expose the private inode inventory or infer deletion from link counts.
            result["files_to_remove"] = json!(report
                .verified_files
                .iter()
                .filter_map(|(path, _)| path.file_name().map(|n| n.to_string_lossy()))
                .collect::<Vec<_>>());
        }
        Ok(result)
    }

    #[cfg(feature = "guardian")]
    async fn removal_guardian_healthy(&self) -> bool {
        // Policy evaluation is synchronous and backed by freshly loaded rules,
        // including when the scheduler has been registered but not yet started.
        self.registry.list().await.into_iter().any(|m| {
            m.id == ModuleId::Guardian
                && m.enabled
                && matches!(
                    m.state,
                    monarr_core::ModuleState::Starting | monarr_core::ModuleState::Running
                )
                && m.last_error.is_none()
        })
    }
}

impl MonarrRuntime {
    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_add_transfer_with_options(
        &self,
        req: AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        self.ensure_mutations_allowed("add_transfer_with_options")
            .await?;
        if matches!(req.source, monarr_core::TransferSource::NzbBytes(_)) {
            if opts != monarr_core::QbitAddOptions::default() {
                return Err(MonarrError::Policy(
                    "BitTorrent options cannot be used for NZBs".into(),
                ));
            }
            return self.add_transfer(req).await;
        }
        self.add_swarm_or_manual_torrent(req, opts).await
    }

    #[cfg(any(feature = "bt-external", feature = "swarm"))]
    pub(super) async fn add_swarm_or_manual_torrent(
        &self,
        mut req: AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<TransferInfo> {
        let owner = self.transfers.prepare_transfer(&req).await?;
        if owner.kind() == TransferBackendKind::MonarrSwarm {
            self.gate(ModuleId::Swarm)?;
            Self::validate_manual_tags(&req.tags)?;
            if opts != monarr_core::QbitAddOptions::default()
                || req
                    .preferred_backend
                    .is_some_and(|kind| kind != TransferBackendKind::MonarrSwarm)
                || [&req.instance_id, &req.preferred_backend_name]
                    .into_iter()
                    .flatten()
                    .any(|id| {
                        !id.trim().is_empty()
                            && !id.trim().eq_ignore_ascii_case(owner.instance_id())
                            && !id.trim().eq_ignore_ascii_case(owner.name())
                    })
                || req
                    .save_path
                    .as_ref()
                    .is_some_and(|sp| !sp.as_os_str().is_empty())
            {
                return Err(MonarrError::Policy(
                    "conflicting MonarrSwarm route, save_path override, or unsupported client options"
                        .into(),
                ));
            }
            let limited = req.ratio_limit.is_some_and(|ratio| ratio != -2.0)
                || [
                    req.seeding_time_limit_mins,
                    req.inactive_seeding_time_limit_mins,
                ]
                .into_iter()
                .flatten()
                .any(|mins| mins != -2)
                || [req.dl_limit_bps, req.up_limit_bps]
                    .into_iter()
                    .flatten()
                    .any(|bps| bps > 0);
            if limited {
                return Err(MonarrError::Policy(
                    "MonarrSwarm does not accept ratio, seeding time, or speed limits on add"
                        .into(),
                ));
            }
            req.instance_id = Some(owner.instance_id().to_owned());
            // Keep Mycelium state strictly isolated inside swarm.db; never write
            // private Swarm info-hashes into monarr.db::torrent_attempts.
            let added = owner.add_transfer(req).await?;
            self.globe_inputs_cache.invalidate();
            return Ok(added);
        }
        #[cfg(feature = "bt-external")]
        return self.add_manual_torrent(req, opts).await;
        #[cfg(not(feature = "bt-external"))]
        Err(MonarrError::ModuleDisabled(ModuleId::BtExternal))
    }

    // Older external installations could use the internal client's instance
    // name. A disabled Mycelium client does not transfer its jobs to that
    // namesake. Prove each external owner locally, before any client lookup
    // involving a hash. Unknown and reused generations stay on hold.
    #[cfg(feature = "bt-external")]
    pub(super) async fn check_legacy_swarm_batch_owner(&self, req: &Value) -> Result<()> {
        let held = || {
            MonarrError::Policy(
                "Cannot verify the original external client for this Mycelium instance ID.".into(),
            )
        };
        if !req["instance_id"]
            .as_str()
            .is_some_and(|id| id.trim().eq_ignore_ascii_case("monarr_swarm"))
        {
            return Err(held());
        }
        let owner = self
            .transfers
            .backend_for_instance("monarr_swarm")
            .await
            .filter(|b| {
                matches!(
                    b.kind(),
                    TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
                )
            })
            .ok_or(MonarrError::ModuleDisabled(ModuleId::Swarm))?;
        let pinned: Option<monarr_core::TransferAttemptRef> =
            serde_json::from_value(req["attempt"].clone()).map_err(|_| held())?;
        let hashes = req["hashes"]
            .as_array()
            .filter(|h| !h.is_empty())
            .ok_or_else(held)?;
        for hash in hashes {
            let job = self
                .db
                .legacy_transfer_write(hash.as_str().ok_or_else(held)?.trim())
                .await?
                .filter(|j| {
                    j.remote_id
                        .as_deref()
                        .is_some_and(|id| !id.trim().is_empty())
                })
                .ok_or_else(held)?;
            let reference = job.reference()?;
            if !owner.owns_attempt(&reference) || pinned.as_ref().is_some_and(|p| p != &reference) {
                return Err(held());
            }
        }
        Ok(())
    }

    /// Mycelium owns its own staging records. Never forward a mixed batch to qBittorrent.
    #[cfg(feature = "swarm")]
    pub(super) async fn try_swarm_batch(&self, req: &Value) -> Result<Option<Value>> {
        use monarr_core::{QbitBatchTransferAction as Batch, TransferAction};
        let instance_id = match req.get("instance_id") {
            Some(Value::String(s)) => Some(s.trim()).filter(|v| !v.is_empty()),
            Some(Value::Null) | None => None,
            _ => return Err(MonarrError::Parse("invalid transfer instance".into())),
        };
        let explicit = instance_id.is_some_and(|s| s.eq_ignore_ascii_case("monarr_swarm"));
        if instance_id.is_some() && !explicit {
            return Ok(None);
        }
        let Some(swarm_backend) = self
            .transfers
            .backend_for_instance("monarr_swarm")
            .await
            .filter(|b| b.kind() == TransferBackendKind::MonarrSwarm)
        else {
            if explicit
                && (!cfg!(feature = "bt-external")
                    || self.registry.is_enabled_sync(ModuleId::Swarm))
            {
                return Err(MonarrError::ModuleDisabled(ModuleId::Swarm));
            }
            return Ok(None);
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut unique_hashes = Vec::new();
        let mut targets = Vec::new();
        let hashes = req["hashes"]
            .as_array()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| MonarrError::Parse("expected transfer hashes".into()))?;
        for value in hashes {
            let h = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("invalid transfer hash".into()))?
                .to_ascii_lowercase();
            if !seen.insert(h.clone()) {
                continue;
            }
            if let Some(info) = swarm_backend.get_transfer(&h).await? {
                targets.push(info);
            }
            unique_hashes.push(h);
        }
        if targets.is_empty() && !explicit {
            return Ok(None);
        }
        if targets.len() != unique_hashes.len() {
            return Err(MonarrError::Policy(
                "select only Mycelium transfers in this batch".into(),
            ));
        }
        self.gate(ModuleId::Swarm)?;
        if !explicit {
            // Compare locally. Do not send a Mycelium hash to an external Web API.
            for kind in [
                TransferBackendKind::Qbittorrent,
                TransferBackendKind::Transmission,
            ] {
                for owner in self.transfers.backends_for_kind(kind).await {
                    if owner
                        .list_transfers()
                        .await?
                        .iter()
                        .any(|t| seen.contains(&t.info_hash.to_ascii_lowercase()))
                    {
                        return Err(MonarrError::Policy(
                            "ambiguous transfer, specify instance_id".into(),
                        ));
                    }
                }
            }
        }
        let action_val = req["action"].clone();
        let action: Batch = serde_json::from_value(action_val.clone())
            .map_err(|_| MonarrError::Parse("invalid Mycelium action".into()))?;
        let delete_policy = match action {
            Batch::Remove { delete_policy } => delete_policy,
            other => {
                let op = match other {
                    Batch::Pause => TransferAction::Pause,
                    Batch::Resume => TransferAction::Resume,
                    Batch::Recheck => TransferAction::Recheck,
                    _ => {
                        return Err(MonarrError::Policy(
                            "unsupported Mycelium batch action".into(),
                        ))
                    }
                };
                let dry = match req.get("dry_run") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    _ => return Err(MonarrError::Parse("invalid dry_run".into())),
                };
                if !dry {
                    self.globe_inputs_cache.invalidate();
                    for hash in &unique_hashes {
                        swarm_backend
                            .control_transfer(hash, op, monarr_core::DeletePolicy::TorrentOnly)
                            .await?;
                    }
                }
                return Ok(Some(
                    json!({"ok":true,"dry_run":dry,"action":action_val,"instance_id":"monarr_swarm","affected_transfers":unique_hashes.len(),"hashes":unique_hashes}),
                ));
            }
        };

        if delete_policy != DeletePolicy::TorrentOnly {
            return Err(MonarrError::Policy(
                "only removing a staging entry is supported".into(),
            ));
        }
        let dry_run = match req.get("dry_run") {
            None => true,
            Some(v) => v.as_bool().ok_or_else(|| {
                MonarrError::Parse(
                    "invalid 'dry_run' in transfer_batch_control: expected boolean".into(),
                )
            })?,
        };
        let principal = match req.get("principal") {
            None | Some(Value::Null) => "local-default".to_string(),
            Some(Value::String(s)) => monarr_core::normalize_principal(s),
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'principal' in transfer_batch_control: expected string".into(),
                ));
            }
        };
        let review_digest = match req.get("review_digest") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'review_digest' in transfer_batch_control: expected string".into(),
                ));
            }
        };
        let policy_digest = match req.get("policy_digest") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'policy_digest' in transfer_batch_control: expected string".into(),
                ));
            }
        };
        if !dry_run {
            self.ensure_mutations_allowed("transfer_batch_control")
                .await?;
        }
        let now = chrono::Utc::now();
        let mut decisions = Vec::with_capacity(targets.len());
        let mut policy_parts = Vec::with_capacity(targets.len());
        for t in &targets {
            let p_dig = monarr_core::compute_policy_digest(
                &format!(
                    "swarm-staging-detach:{}:{:?}:{}",
                    t.info_hash,
                    t.state,
                    t.client_state.as_deref().unwrap_or("")
                ),
                None,
            );
            policy_parts.push(format!("{}:{p_dig}", t.info_hash));
            let facts = monarr_core::SafetyEvidenceFacts {
                instance_id: Some("monarr_swarm".into()),
                info_hash: t.info_hash.clone(),
                delete_policy: Some(DeletePolicy::TorrentOnly),
                total_bytes: t.total_bytes,
                is_private_metainfo: Some(true),
                guardian_enabled: false,
                guardian_healthy: false,
                target_present: true,
                evidence_timestamp: Some(now),
                policy_context: "monarr_swarm:staging_detach".into(),
                ..Default::default()
            };
            let permissions = monarr_core::OperationPermissions {
                detach: monarr_core::SafetyDisposition::KnownSafe,
                unlink: monarr_core::SafetyDisposition::Protected,
                stage: monarr_core::SafetyDisposition::Protected,
                replace: monarr_core::SafetyDisposition::Protected,
                in_place_conversion: monarr_core::SafetyDisposition::Protected,
            };
            let r_dig = monarr_core::compute_policy_digest(
                &format!("swarm-review:{p_dig}:{}", t.total_bytes),
                None,
            );
            decisions.push(monarr_core::SafetyDecision {
                disposition: monarr_core::SafetyDisposition::KnownSafe,
                permissions,
                facts,
                reasons: vec![
                    "Detaches MonarrSwarm staging entry only (leaves disk files untouched).".into(),
                ],
                policy_digest: p_dig,
                review_digest: r_dig,
            });
        }
        let batch_policy_digest = monarr_core::compute_policy_digest(&policy_parts.join("|"), None);
        let current_receipt = monarr_core::BatchReviewReceipt::from_decisions_for_principal(
            &batch_policy_digest,
            &principal,
            &decisions,
            now,
            300,
        );
        if dry_run {
            let issued = self.transfers.review_store.issue(
                monarr_core::ReviewScopeKind::TransferRemove,
                &principal,
                current_receipt,
                now,
            );
            let target_results: Vec<monarr_core::RemovalTargetOutcome> = targets
                .iter()
                .zip(decisions.iter())
                .map(|(t, d)| monarr_core::RemovalTargetOutcome {
                    instance_id: "monarr_swarm".into(),
                    info_hash: t.info_hash.clone(),
                    attempt_generation: None,
                    disposition: d.disposition,
                    permissions: d.permissions,
                    detach_outcome: "preview".into(),
                    reconciled_present: Some(true),
                    detail: Some(d.reasons.join("; ")),
                })
                .collect();
            return Ok(Some(json!({
                "ok": true,
                "dry_run": true,
                "delete_policy": delete_policy,
                "affected_transfers": targets.len(),
                "hashes": unique_hashes,
                "total_files_inspected": 0,
                "unshared_files_to_delete": 0,
                "deleted_files": 0,
                "hardlinks_preserved": 0,
                "crossseed_siblings_preserved": 0,
                "missing_or_skipped": 0,
                "review_digest": issued.review_digest,
                "policy_digest": issued.policy_digest,
                "reviewed_at": now.to_rfc3339(),
                "decisions": decisions,
                "target_results": target_results,
                "file_results": [],
                "holds": [],
                "instance_id": instance_id,
                "action": action_val,
            })));
        }
        let (Some(rd), Some(pd)) = (review_digest.as_deref(), policy_digest.as_deref()) else {
            return Err(MonarrError::Policy(
                "destructive transfer removal requires a reviewed preview receipt (run dry_run=true first)"
                    .into(),
            ));
        };
        let _consumed = self.transfers.review_store.validate_and_consume(
            monarr_core::ReviewScopeKind::TransferRemove,
            &principal,
            rd,
            pd,
            &decisions,
            &batch_policy_digest,
            now,
        )?;
        let mut target_results = Vec::with_capacity(targets.len());
        let mut removed = 0usize;
        for (t, d) in targets.iter().zip(decisions.iter()) {
            swarm_backend
                .control_transfer(
                    &t.info_hash,
                    TransferAction::Remove,
                    DeletePolicy::TorrentOnly,
                )
                .await?;
            removed += 1;
            let still_present = swarm_backend.get_transfer(&t.info_hash).await?.is_some();
            target_results.push(monarr_core::RemovalTargetOutcome {
                instance_id: "monarr_swarm".into(),
                info_hash: t.info_hash.clone(),
                attempt_generation: None,
                disposition: d.disposition,
                permissions: d.permissions,
                detach_outcome: if still_present {
                    "detach_unconfirmed".into()
                } else {
                    "detached_confirmed".into()
                },
                reconciled_present: Some(still_present),
                detail: Some("Detached MonarrSwarm staging entry.".into()),
            });
        }
        self.globe_inputs_cache.invalidate();
        Ok(Some(json!({
            "ok": true,
            "dry_run": false,
            "delete_policy": delete_policy,
            "affected_transfers": removed,
            "hashes": unique_hashes,
            "total_files_inspected": 0,
            "unshared_files_to_delete": 0,
            "deleted_files": 0,
            "hardlinks_preserved": 0,
            "crossseed_siblings_preserved": 0,
            "missing_or_skipped": 0,
            "review_digest": rd,
            "policy_digest": pd,
            "reviewed_at": now.to_rfc3339(),
            "decisions": decisions,
            "target_results": target_results,
            "file_results": [],
            "holds": [],
            "instance_id": instance_id,
            "action": action_val,
        })))
    }

    // Interactive adds stay unbound. An explicit route may select a client,
    // but cannot adopt, replace or forge a catalog submission.
    #[cfg(feature = "bt-external")]
    pub(super) async fn add_manual_torrent(
        &self,
        mut req: AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.gate(ModuleId::BtExternal)?;
        Self::validate_manual_tags(&req.tags)?;
        let hash = TransferRouter::extract_info_hash_from_request(&req).ok_or_else(|| {
            MonarrError::Policy("manual torrent requires a unique content hash".into())
        })?;
        if let Some(ref sp) = req.save_path {
            if !sp.as_os_str().is_empty() {
                let raw_sp = sp
                    .to_str()
                    .ok_or_else(|| MonarrError::Policy("save_path must be valid UTF-8".into()))?;
                let hint_inst = req
                    .instance_id
                    .as_deref()
                    .or(req.preferred_backend_name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let _ = self
                    .validate_and_map_client_download_path(hint_inst, raw_sp)
                    .await?;
            }
        }
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        let owner = self.transfers.prepare_transfer(&req).await?;
        if let Some(ref sp) = req.save_path {
            if !sp.as_os_str().is_empty() {
                let raw_sp = sp
                    .to_str()
                    .ok_or_else(|| MonarrError::Policy("save_path must be valid UTF-8".into()))?;
                let remote_sp = self
                    .validate_and_map_client_download_path(Some(owner.instance_id()), raw_sp)
                    .await?;
                req.save_path = Some(remote_sp);
            }
        }
        let custom = opts != monarr_core::QbitAddOptions::default();
        if owner.instance_id().trim().is_empty()
            || req
                .preferred_backend
                .is_some_and(|kind| kind != owner.kind())
            || (custom && owner.kind() != TransferBackendKind::Qbittorrent)
            || [&req.instance_id, &req.preferred_backend_name]
                .into_iter()
                .flatten()
                .any(|id| {
                    !id.trim().is_empty()
                        && !id.trim().eq_ignore_ascii_case(owner.instance_id())
                        && !id.trim().eq_ignore_ascii_case(owner.name())
                })
        {
            return Err(MonarrError::Policy(
                "conflicting torrent route or unsupported client options".into(),
            ));
        }
        // Only qBittorrent takes limits with an add. -2 and a zero speed keep the client's own
        // setting. -1 is a real request: it overrides a limit set in the client.
        let limited = req.ratio_limit.is_some_and(|ratio| ratio != -2.0)
            || [
                req.seeding_time_limit_mins,
                req.inactive_seeding_time_limit_mins,
            ]
            .into_iter()
            .flatten()
            .any(|mins| mins != -2)
            || [req.dl_limit_bps, req.up_limit_bps]
                .into_iter()
                .flatten()
                .any(|bps| bps > 0);
        if limited && owner.kind() != TransferBackendKind::Qbittorrent {
            return Err(MonarrError::Policy(format!(
                "'{}' cannot set ratio, seeding time or speed limits when adding a torrent; add it without limits or choose a qBittorrent instance",
                owner.instance_id()
            )));
        }
        // Dashboard lookups may serve stale rows. Check the intended owner
        // directly before dispatch, including for magnets with extra options.
        if owner
            .removal_inventory(false)
            .await?
            .iter()
            .any(|t| t.info_hash.eq_ignore_ascii_case(&hash))
        {
            return Err(MonarrError::Policy(
                "torrent already exists on the selected instance".into(),
            ));
        }
        req.instance_id = Some(owner.instance_id().to_owned());
        use monarr_core::traits::TransferSubmissionError;
        let qb = if custom {
            Some(self.qbit_for_owner(&owner).await?)
        } else {
            None
        };
        let attempt = self
            .db
            .reserve_manual_torrent(
                owner.kind(),
                owner.instance_id(),
                req.category.clone(),
                &hash,
            )
            .await?;
        req.tags.push(attempt.marker());
        let submission = match qb {
            Some(qb) => qb.add_reserved_with_options(req, opts).await,
            None => owner.add_bound_transfer(req).await,
        };
        self.globe_inputs_cache.invalidate();
        let mut added = match submission {
            Ok(info) => info,
            Err(TransferSubmissionError::Rejected(error)) => {
                self.db.reject_torrent(&attempt.reference()?).await?;
                return Err(error);
            }
            Err(TransferSubmissionError::Unknown(error)) => return Err(error),
        };
        if added.instance_id.is_empty() {
            added.instance_id = attempt.instance_id.clone();
        }
        self.db.accept_torrent(&attempt.job_id, &added).await?;
        Ok(added)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn validate_and_map_client_download_path(
        &self,
        instance_id: Option<&str>,
        raw: &str,
    ) -> Result<std::path::PathBuf> {
        let trimmed = raw.trim();
        let _ = lexical_normalize_location(std::path::Path::new(trimmed))?;
        let (download_roots, mappings) = {
            let cfg = self.config.read().await;
            let roots = configured_download_roots_for_config(&cfg);
            let mut maps = Vec::new();
            for qb in cfg.clients.all_qbittorrent_configs() {
                if instance_id.is_none_or(|id| qb.effective_instance_id().eq_ignore_ascii_case(id))
                {
                    maps.extend(qb.path_mappings);
                }
            }
            for tr in cfg.clients.transmission_configs() {
                if instance_id.is_none_or(|id| tr.0.eq_ignore_ascii_case(id)) {
                    maps.extend(tr.1.path_mappings.clone());
                }
            }
            (roots, maps)
        };
        if let Ok(resolved_local) = validate_and_resolve_transfer_location(trimmed, &download_roots)
        {
            return self
                .transfers
                .translate_local_to_remote_for_instance(instance_id, &resolved_local)
                .await;
        }
        if !mappings.is_empty() {
            let req_path = std::path::Path::new(trimmed);
            let candidate_local = monarr_core::translate_remote_to_local(&mappings, req_path)?;
            if candidate_local != req_path {
                if let Some(local_str) = candidate_local.to_str() {
                    let resolved_local =
                        validate_and_resolve_transfer_location(local_str, &download_roots)?;
                    return monarr_core::translate_local_to_remote(&mappings, &resolved_local);
                }
            }
        }
        validate_and_resolve_transfer_location(trimmed, &download_roots)
    }

    #[cfg(feature = "bt-external")]
    async fn validate_and_map_qbit_download_path(
        &self,
        qb: &monarr_clients::QbittorrentBackend,
        raw: &str,
    ) -> Result<std::path::PathBuf> {
        self.validate_and_map_client_download_path(Some(qb.instance_id()), raw)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) fn validate_manual_tags(tags: &[String]) -> Result<()> {
        if tags
            .iter()
            .any(|tag| monarr_core::contains_ownership_tag(tag))
        {
            return Err(MonarrError::Policy(
                "reserved transfer ownership marker".into(),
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
    pub(super) async fn qbit_for_owner(
        &self,
        owner: &Arc<dyn TransferBackend>,
    ) -> Result<Arc<monarr_clients::QbittorrentBackend>> {
        let qb = self
            .transfers
            .qbit_backend(Some(owner.instance_id()))
            .await?;
        let adapter: Arc<dyn TransferBackend> = qb.clone();
        if !Arc::ptr_eq(owner, &adapter) {
            return Err(MonarrError::Policy(
                "qBittorrent instance changed during validation".into(),
            ));
        }
        Ok(qb)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    pub(super) async fn cp_control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        self.ensure_mutations_allowed("control_transfer").await?;
        if action == TransferAction::Remove {
            return Err(MonarrError::Policy(
                "destructive transfer removal requires a reviewed preview receipt (use control_transfer_reviewed / transfer_batch_control)"
                    .into(),
            ));
        }
        self.ensure_transfer_visible(info_hash).await?;
        #[cfg(feature = "bt-external")]
        if let Some(attempt) = self.db.legacy_transfer_write(info_hash).await? {
            if attempt.generation > 1 {
                return Err(MonarrError::Policy(
                    "current attempt reference required".into(),
                ));
            }
            return monarr_kernel::ControlPlane::control_transfer_attempt(
                self,
                &attempt.reference()?,
                action,
                delete_policy,
            )
            .await;
        }
        #[cfg(feature = "media-library")]
        let _visibility = self.media.lock_transfer_visibility().await;
        self.legacy_write_backend(info_hash)
            .await?
            .control_transfer(info_hash, action, delete_policy)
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
    pub(super) async fn legacy_write_backend(
        &self,
        hash: &str,
    ) -> Result<Arc<dyn monarr_core::TransferBackend>> {
        let attempt = self.db.legacy_transfer_write(hash).await?;
        let mut found = None;
        for kind in [
            TransferBackendKind::Qbittorrent,
            TransferBackendKind::Transmission,
            TransferBackendKind::Usenet,
            TransferBackendKind::MonarrSwarm,
        ] {
            for backend in self.transfers.backends_for_kind(kind).await {
                let mut matching = if matches!(
                    kind,
                    TransferBackendKind::Usenet | TransferBackendKind::MonarrSwarm
                ) {
                    backend
                        .get_transfer(hash)
                        .await?
                        .into_iter()
                        .collect::<Vec<_>>()
                } else {
                    backend
                        .removal_inventory_for_hashes(&[hash.to_string()], false)
                        .await?
                        .into_iter()
                        .filter(|row| row.info_hash.eq_ignore_ascii_case(hash))
                        .collect()
                };
                if let Some(info) = matching.pop() {
                    if found.is_some()
                        || !matching.is_empty()
                        || (kind != TransferBackendKind::Usenet
                            && (info.backend != kind
                                || !backend
                                    .instance_id()
                                    .eq_ignore_ascii_case(&info.instance_id)
                                || info.id.trim().is_empty()))
                    {
                        return Err(MonarrError::Policy(
                            "ambiguous or stale transfer owner".into(),
                        ));
                    }
                    found = Some((backend, info));
                }
            }
        }
        let (backend, info) =
            found.ok_or_else(|| MonarrError::NotFound(format!("transfer '{hash}' not found")))?;
        self.gate(TransferRouter::module_id_for_backend_kind(backend.kind()))?;
        if let Some(job) = attempt {
            if !job.owns_live_row(&info) || !backend.owns_attempt(&job.reference()?) {
                return Err(MonarrError::Policy("unverified torrent owner".into()));
            }
        }
        Ok(backend)
    }

    #[cfg(feature = "bt-external")]
    async fn checked_qbit_groups(
        &self,
        hashes: &[String],
        instance: Option<&str>,
        replace_tags: bool,
    ) -> Result<Vec<(Arc<QbittorrentBackend>, Vec<String>)>> {
        let instance = instance.map(str::trim).filter(|s| !s.is_empty());
        let mut jobs = std::collections::BTreeMap::new();
        for hash in hashes {
            let job = self.db.legacy_transfer_write(hash).await?;
            if job.as_ref().is_some_and(|job| {
                replace_tags
                    || instance.is_some_and(|name| !name.eq_ignore_ascii_case(&job.instance_id))
            }) {
                return Err(MonarrError::Policy(
                    "cannot change transfer owner or replace managed tags".into(),
                ));
            }
            jobs.insert(hash.to_ascii_lowercase(), job);
        }
        // Fetch once per instance. Keep those exact handles through dispatch.
        let mut seen = std::collections::HashSet::new();
        let mut groups = Vec::new();
        for qb in self.transfers.qbit_backends().await {
            if instance.is_some_and(|name| !name.eq_ignore_ascii_case(qb.instance_id())) {
                continue;
            }
            let mut group = Vec::new();
            for t in qb.removal_inventory(false).await? {
                let key = t.info_hash.to_ascii_lowercase();
                let Some(job) = jobs.get(&key) else { continue };
                if !seen.insert(key.clone())
                    || !qb.instance_id().eq_ignore_ascii_case(&t.instance_id)
                    || t.backend != TransferBackendKind::Qbittorrent
                    || t.id.trim().is_empty()
                    || job.as_ref().is_some_and(|j| !j.owns_live_row(&t))
                {
                    return Err(MonarrError::Policy(
                        "ambiguous or changed batch owner".into(),
                    ));
                }
                group.push(key);
            }
            if !group.is_empty() {
                groups.push((qb, group));
            }
        }
        if seen.len() != jobs.len() {
            return Err(MonarrError::Policy("missing qBittorrent target".into()));
        }
        Ok(groups)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_set_transfer_location(
        &self,
        info_hash: &str,
        path: &str,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("set_transfer_location")
            .await?;
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Config("location path cannot be empty".into()));
        }
        self.ensure_transfer_visible(info_hash).await?;
        let download_roots = {
            let cfg = self.config.read().await;
            configured_download_roots_for_config(&cfg)
        };
        let resolved = validate_and_resolve_transfer_location(trimmed, &download_roots)?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        let owner = self.legacy_write_backend(info_hash).await?;
        let remote_loc = self
            .transfers
            .translate_local_to_remote_for_instance(Some(owner.instance_id()), &resolved)
            .await?;
        owner.set_location(info_hash, &remote_loc).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "location": resolved.display().to_string()
        }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("set_transfer_file_priority")
            .await?;
        let prio = TransferFilePriority::from_u8(priority).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {priority}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.ensure_transfer_visible(info_hash).await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.legacy_write_backend(info_hash)
            .await?
            .set_file_priority(info_hash, &file_ids, prio)
            .await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "file_ids": file_ids, "priority": priority }),
        )
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_edit_transfer_trackers(
        &self,
        info_hash: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("edit_transfer_trackers")
            .await?;
        self.ensure_transfer_visible(info_hash).await?;
        let add: Vec<String> = req
            .get("add")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let remove: Vec<String> = req
            .get("remove")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let replace_obj = req.get("replace").and_then(|v| v.as_object());
        let tier = replace_obj
            .and_then(|obj| obj.get("tier"))
            .or_else(|| req.get("tier"))
            .and_then(Value::as_i64);
        let replace_orig = replace_obj
            .and_then(|obj| obj.get("orig").or_else(|| obj.get("url")))
            .and_then(Value::as_str)
            .or_else(|| {
                if tier.is_some() {
                    req.get("url").and_then(Value::as_str)
                } else {
                    None
                }
            });
        let replace_new = replace_obj
            .and_then(|obj| obj.get("new").or_else(|| obj.get("new_url")))
            .and_then(Value::as_str);

        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        let owner = self.legacy_write_backend(info_hash).await?;
        if tier.is_some() {
            let orig = replace_orig.ok_or_else(|| {
                MonarrError::Parse("tracker tier edit requires 'replace.orig' or 'url'".into())
            })?;
            let qb = self.qbit_for_owner(&owner).await?;
            if qb.snapshot().await.read_only {
                return Err(MonarrError::Policy(format!(
                    "qBittorrent instance '{}' is configured read_only; edit_transfer_trackers refused",
                    qb.instance_id()
                )));
            }
            if let Some(new_url) = replace_new {
                qb.check_tracker_replacement(info_hash, orig, new_url)
                    .await?;
            }
            if !add.is_empty() || !remove.is_empty() {
                owner.edit_trackers(info_hash, &add, &remove, None).await?;
            }
            qb.edit_tracker_with_tier(info_hash, orig, replace_new, tier)
                .await?;
        } else {
            let replace_pair = match (replace_orig, replace_new) {
                (Some(orig), Some(new_u)) => Some((orig, new_u)),
                _ => None,
            };
            owner
                .edit_trackers(info_hash, &add, &remove, replace_pair)
                .await?;
        }
        Ok(json!({ "ok": true, "info_hash": info_hash, "tier": tier }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_transfer_global_limits_for_instance(
        &self,
        instance_id: Option<&str>,
        update: Option<Value>,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        let limits = match update {
            None => {
                self.transfers
                    .get_global_limits_for_instance(instance_id)
                    .await?
            }
            Some(v) => {
                let _guard = self.try_acquire_transition_read_gate("transfer_global_limits")?;
                self.ensure_mutations_allowed("transfer_global_limits")
                    .await?;
                let dl = v.get("download_limit_bps").and_then(|x| x.as_u64());
                let ul = v.get("upload_limit_bps").and_then(|x| x.as_u64());
                let alt = v.get("alt_speed_enabled").and_then(|x| x.as_bool());
                self.transfers
                    .set_global_limits_for_instance(instance_id, dl, ul, alt)
                    .await?
            }
        };
        serde_json::to_value(limits).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn transfer_hash_is_restricted(&self, info_hash: &str) -> Result<bool> {
        self.db.transfer_hash_is_restricted(info_hash).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn ensure_transfer_visible(&self, info_hash: &str) -> Result<()> {
        if self.transfer_hash_is_restricted(info_hash).await? {
            return Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found"
            )));
        }
        Ok(())
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn ensure_transfers_visible_for_remove(
        &self,
        hashes: &[String],
    ) -> Result<()> {
        for raw in hashes {
            if self.transfer_hash_is_restricted(raw).await? {
                let key = raw.trim().to_ascii_lowercase();
                return Err(MonarrError::NotFound(format!(
                    "transfer '{key}' not found on selected instance"
                )));
            }
        }
        Ok(())
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn ensure_qbit_batch_targets_visible(&self, hashes: &[String]) -> Result<()> {
        for raw in hashes {
            if self.transfer_hash_is_restricted(raw).await? {
                return Err(MonarrError::Policy("missing qBittorrent target".into()));
            }
        }
        Ok(())
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn restricted_transfer_hashes(
        &self,
    ) -> Result<std::collections::HashSet<String>> {
        self.db.restricted_transfer_hashes().await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian",
        feature = "swarm"
    ))]
    pub(super) async fn cp_diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet, ModuleId::Swarm])?;
        let needle = info_hash.trim();
        if needle.is_empty() {
            return Err(MonarrError::Parse("missing 'info_hash'".into()));
        }
        if self.transfer_hash_is_restricted(needle).await? {
            return Err(MonarrError::NotFound(format!(
                "transfer '{needle}' not found"
            )));
        }
        if let Some(attempt) = self.db.torrent_attempt(needle).await? {
            if attempt.remote_id.is_none() {
                return Ok(json!({
                    "cause": "unconfirmed_submission",
                    "job_id": attempt.job_id,
                    "instance_id": attempt.instance_id,
                    "backend": attempt.driver,
                    "action": "Inspect the selected client for this job before retrying. Automatic resubmission is disabled."
                }));
            }
        }
        let (owner, info) = self
            .transfers
            .lookup_unique_transfer(needle)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("transfer '{needle}' not found")))?;
        let detail = owner
            .inspect_transfer(&info.info_hash)
            .await
            .ok()
            .and_then(|view| serde_json::to_value(view).ok());
        let mut diag = classify_torrent_stall(&info, detail.as_ref());
        #[cfg(feature = "bt-external")]
        if info.backend == TransferBackendKind::Qbittorrent {
            let inst = (!info.instance_id.is_empty()).then_some(info.instance_id.as_str());
            if let Ok(qb) = self.transfers.qbit_backend(inst).await {
                let server_state = qb.cached_server_state().await;
                if let Some(ev) = diag.get_mut("evidence").and_then(Value::as_object_mut) {
                    ev.insert("instance_id".into(), json!(qb.instance_id()));
                    ev.insert(
                        "connection_status".into(),
                        json!(server_state.connection_status),
                    );
                    ev.insert(
                        "free_space_on_disk".into(),
                        json!(server_state.free_space_on_disk),
                    );
                    ev.insert("queued_io_jobs".into(), json!(server_state.queued_io_jobs));
                }
            }
        }
        Ok(diag)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_update_transfer_route(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("update_transfer_route")
            .await?;
        let obj = req.as_object().ok_or_else(|| {
            MonarrError::Parse("transfer route update payload must be a JSON object".into())
        })?;
        let default_backend: Option<TransferBackendKind> = match obj.get("default_backend") {
            Some(def_val) => Some(serde_json::from_value(def_val.clone()).map_err(|e| {
                MonarrError::Parse(format!(
                    "invalid default_backend: {}",
                    monarr_core::redact_embedded_urls(&e.to_string())
                ))
            })?),
            None => None,
        };
        let remove_tracker: Option<&str> = match obj.get("remove_tracker") {
            Some(v) => Some(v.as_str().ok_or_else(|| {
                MonarrError::Parse("invalid remove_tracker: expected string".into())
            })?),
            None => None,
        };
        let single_route: Option<(String, TransferBackendKind)> = match obj.get("tracker") {
            Some(tracker_val) => {
                let tracker = tracker_val
                    .as_str()
                    .ok_or_else(|| MonarrError::Parse("invalid tracker: expected string".into()))?;
                let backend_val = obj.get("backend").ok_or_else(|| {
                    MonarrError::Parse("missing 'backend' for tracker route".into())
                })?;
                let kind: TransferBackendKind = serde_json::from_value(backend_val.clone())
                    .map_err(|e| {
                        MonarrError::Parse(format!(
                            "invalid backend: {}",
                            monarr_core::redact_embedded_urls(&e.to_string())
                        ))
                    })?;
                Some((tracker.to_string(), kind))
            }
            None => {
                if let Some(backend_val) = obj.get("backend") {
                    let _: TransferBackendKind = serde_json::from_value(backend_val.clone())
                        .map_err(|e| {
                            MonarrError::Parse(format!(
                                "invalid backend: {}",
                                monarr_core::redact_embedded_urls(&e.to_string())
                            ))
                        })?;
                    return Err(MonarrError::Parse(
                        "missing 'tracker' for 'backend' route".into(),
                    ));
                }
                None
            }
        };
        let tracker_routes: Option<std::collections::BTreeMap<String, TransferBackendKind>> =
            match obj.get("tracker_routes") {
                Some(routes_val) => {
                    Some(serde_json::from_value(routes_val.clone()).map_err(|e| {
                        MonarrError::Parse(format!(
                            "invalid tracker_routes: {}",
                            monarr_core::redact_embedded_urls(&e.to_string())
                        ))
                    })?)
                }
                None => None,
            };

        if let Some(kind) = default_backend {
            self.transfers.set_default_backend(kind);
        }
        if let Some(rm) = remove_tracker {
            self.transfers.remove_tracker_route(rm);
        }
        if let Some((tracker, kind)) = single_route {
            self.transfers.try_set_tracker_route(tracker, kind)?;
        }
        if let Some(map) = tracker_routes {
            for (k, v) in map {
                self.transfers.try_set_tracker_route(k, v)?;
            }
        }

        let (default_backend, tracker_routes) = self.transfers.routing_snapshot();
        {
            let mut cfg = self.config.write().await;
            cfg.clients.default_backend = default_backend;
            cfg.clients.tracker_routes = tracker_routes.clone();
        }
        let _ = self
            .db
            .set_kv(
                "clients:tracker_routes",
                &serde_json::to_value(&tracker_routes).unwrap_or_default(),
            )
            .await;
        let _ = self
            .db
            .set_kv(
                "clients:default_backend",
                &serde_json::to_value(default_backend).unwrap_or_default(),
            )
            .await;

        self.transfer_routing_status().await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_migrate_transfers(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        let parsed: TransferMigrationRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid migration request: {e}")))?;
        #[cfg(feature = "media-library")]
        let _publication = if parsed.dry_run {
            None
        } else {
            Some(self.media.lock_transfer_publication().await)
        };
        if !parsed.dry_run {
            self.ensure_mutations_allowed("migrate_transfers").await?;
            if parsed.info_hashes.is_empty() {
                return Err(MonarrError::Policy(
                    "explicit handoff hashes required".into(),
                ));
            }
            for hash in &parsed.info_hashes {
                let hash = hash.to_ascii_lowercase();
                if self.db.handoff_preflight(&hash).await?.is_some()
                    || !self
                        .db
                        .find_transfer_bindings_by_hash(&hash)
                        .await?
                        .is_empty()
                    || self.db.usenet_job_instance(&hash).await?.is_some()
                {
                    return Err(MonarrError::Policy(
                        "managed transfers require an owner-preserving handoff".into(),
                    ));
                }
            }
        }
        let report = self
            .transfers
            .migrate_transfers_durable(&self.db, &parsed)
            .await?;
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // Relative paths already on a remote client are relative to *its* preferences.
    // Editing limits must not rewrite such a path as Monarr’s first local root.
    #[cfg(feature = "bt-external")]
    fn existing_category_folder(
        requested: &str,
        existing: Option<&str>,
        client_base: Option<&str>,
    ) -> Result<std::path::PathBuf> {
        use std::path::{Component, Path};
        let path = Path::new(requested);
        if existing != Some(requested)
            || requested.trim().is_empty()
            || !path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(MonarrError::Policy(
                "The category folder changed. Refresh the list or choose a full folder path."
                    .into(),
            ));
        }
        let base = client_base
            .map(Path::new)
            .filter(|base| base.is_absolute())
            .ok_or_else(|| {
                MonarrError::Policy(
                    "Could not check this relative folder. Use a full folder path instead.".into(),
                )
            })?;
        Ok(base.join(path))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_bt_upsert_category_with_options(
        &self,
        instance_id: Option<&str>,
        name: &str,
        mut opts: monarr_core::QbitCategoryOptions,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_upsert_category").await?;
        use monarr_core::QbitCategoryWriteMode;
        let relative = |s: &str| {
            opts.write_mode != QbitCategoryWriteMode::Upsert
                && !s.trim().is_empty()
                && std::path::Path::new(s).is_relative()
        };
        let keep_save = relative(&opts.save_path);
        let keep_download = opts.download_path.as_deref().is_some_and(relative);
        if (keep_save || keep_download) && opts.write_mode != QbitCategoryWriteMode::Edit {
            return Err(MonarrError::Policy(
                "Use a full folder path for a new category.".into(),
            ));
        }
        if !keep_save && !opts.save_path.trim().is_empty() {
            let _ = self
                .validate_and_map_client_download_path(instance_id, &opts.save_path)
                .await?;
        }
        if let Some(ref dp) = opts.download_path {
            if !keep_download && !dp.trim().is_empty() {
                let _ = self
                    .validate_and_map_client_download_path(instance_id, dp)
                    .await?;
            }
        }
        let qb = self.transfers.qbit_backend(instance_id).await?;
        self.ensure_qbit_backend_writable(&qb, "bt_upsert_category")
            .await?;
        // Serialize the read/check/write sequence with other Monarr category and folder edits.
        let cfg = self.find_qbit_config(qb.instance_id()).await?;
        let _serial = self.qbit_preference_writer(&cfg).await;
        if keep_save || keep_download {
            // The client compares this snapshot with live settings immediately before writing.
            let current = match &opts.expected_current {
                Some(original) => original.clone(),
                None => qb
                    .list_categories_fresh()
                    .await?
                    .into_iter()
                    .find(|c| c.name == name)
                    .ok_or_else(|| {
                        MonarrError::Policy(monarr_core::QbitCategoryOptions::EDIT_CONFLICT.into())
                    })?,
            };
            let prefs = qb.get_safe_preferences().await?;
            for (keep, raw, previous, root) in [
                (
                    keep_save,
                    opts.save_path.as_str(),
                    Some(current.save_path.as_str()),
                    prefs.save_path.as_deref(),
                ),
                (
                    keep_download,
                    opts.download_path.as_deref().unwrap_or_default(),
                    current.download_path.as_deref(),
                    prefs.temp_path.as_deref(),
                ),
            ] {
                if keep {
                    let full = Self::existing_category_folder(raw, previous, root)?;
                    self.validate_and_map_qbit_download_path(&qb, &full.to_string_lossy())
                        .await?;
                }
            }
        }
        if !keep_save && !opts.save_path.trim().is_empty() {
            let mapped = self
                .validate_and_map_qbit_download_path(&qb, &opts.save_path)
                .await?;
            opts.save_path = mapped.display().to_string();
        }
        if let Some(ref dp) = opts.download_path {
            if !keep_download && !dp.trim().is_empty() {
                let mapped_dp = self.validate_and_map_qbit_download_path(&qb, dp).await?;
                opts.download_path = Some(mapped_dp.display().to_string());
            }
        }
        qb.upsert_category_with_options(name, &opts).await?;
        Ok(json!({
            "ok": true,
            "instance_id": qb.instance_id(),
            "name": name,
            "save_path": opts.save_path,
            "download_path": opts.download_path,
            "ratio_limit": opts.ratio_limit,
            "seeding_time_limit": opts.seeding_time_limit,
            "inactive_seeding_time_limit": opts.inactive_seeding_time_limit,
            "share_limits_mode": opts.share_limits_mode,
            "share_limit_action": opts.share_limit_action,
        }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_bt_set_file_priority(
        &self,
        info_hash: &str,
        file_indices: Vec<usize>,
        prio: u8,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_set_file_priority")
            .await?;
        self.ensure_transfer_visible(info_hash).await?;
        let mapped = match prio {
            0 => TransferFilePriority::DoNotDownload,
            6 => TransferFilePriority::High,
            7 => TransferFilePriority::Maximal,
            _ => TransferFilePriority::Normal,
        };
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.legacy_write_backend(info_hash)
            .await?
            .set_file_priority(info_hash, &file_indices, mapped)
            .await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "file_indices": file_indices, "priority": prio }),
        )
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_transfer_batch_control(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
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
            return Err(MonarrError::Parse(
                "missing or empty 'hashes' array for transfer_batch_control".into(),
            ));
        }
        let instance_id = req
            .get("instance_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let explicit_dry_run = match req.get("dry_run") {
            None => None,
            Some(v) => Some(v.as_bool().ok_or_else(|| {
                MonarrError::Parse(
                    "invalid 'dry_run' in transfer_batch_control: expected boolean".into(),
                )
            })?),
        };
        let action_val = req.get("action").cloned().ok_or_else(|| {
            MonarrError::Parse("missing 'action' in transfer_batch_control".into())
        })?;
        let mut action: monarr_core::QbitBatchTransferAction =
            serde_json::from_value(action_val)
                .map_err(|e| MonarrError::Parse(format!("invalid batch transfer action: {e}")))?;
        let dry_run = explicit_dry_run.unwrap_or(matches!(
            action,
            monarr_core::QbitBatchTransferAction::Remove { .. }
        ));

        if let monarr_core::QbitBatchTransferAction::Remove { delete_policy } = &action {
            let review_digest = match req.get("review_digest") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                Some(_) => {
                    return Err(MonarrError::Parse(
                        "invalid 'review_digest' in transfer_batch_control: expected string".into(),
                    ))
                }
            };
            let policy_digest = match req.get("policy_digest") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                Some(_) => {
                    return Err(MonarrError::Parse(
                        "invalid 'policy_digest' in transfer_batch_control: expected string".into(),
                    ))
                }
            };
            let principal = match req.get("principal") {
                None | Some(Value::Null) => "local-default".to_string(),
                Some(Value::String(s)) => monarr_core::normalize_principal(s),
                Some(_) => {
                    return Err(MonarrError::Parse(
                        "invalid 'principal' in transfer_batch_control: expected string".into(),
                    ))
                }
            };
            let attempt: Option<monarr_core::TransferAttemptRef> = match req.get("attempt") {
                None | Some(Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
                    MonarrError::Parse(format!("invalid 'attempt' in transfer_batch_control: {e}"))
                })?),
            };
            if !dry_run {
                self.ensure_mutations_allowed("transfer_batch_control")
                    .await?;
            }
            let mut report = self
                .remove_attempts_reviewed(
                    instance_id.as_deref(),
                    &hashes,
                    *delete_policy,
                    dry_run,
                    attempt.as_ref(),
                    &principal,
                    review_digest.as_deref(),
                    policy_digest.as_deref(),
                )
                .await?;
            report["instance_id"] = json!(instance_id);
            report["action"] = json!(action);
            return Ok(report);
        }

        use monarr_core::QbitBatchTransferAction as Batch;
        match &action {
            Batch::AddTags { tags } | Batch::RemoveTags { tags } | Batch::SetTags { tags } => {
                Self::validate_manual_tags(tags)?
            }
            _ => {}
        }
        if !dry_run {
            self.ensure_mutations_allowed("transfer_batch_control")
                .await?;
        }
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_qbit_batch_targets_visible(&hashes).await?;
        let groups = self
            .checked_qbit_groups(
                &hashes,
                instance_id.as_deref(),
                matches!(action, Batch::SetTags { .. }),
            )
            .await?;
        if let Batch::SetLocation { ref mut location } = action {
            let download_roots = {
                let cfg = self.config.read().await;
                configured_download_roots_for_config(&cfg)
            };
            let resolved = validate_and_resolve_transfer_location(location, &download_roots)?;
            let mut mapped = None;
            for (qb, _) in &groups {
                let remote = qb.translate_local_to_remote(&resolved)?;
                if mapped.as_ref().is_some_and(|path| path != &remote) {
                    return Err(MonarrError::Policy(
                        "different client path mappings require separate location requests".into(),
                    ));
                }
                mapped = Some(remote);
            }
            *location = mapped.unwrap_or(resolved).display().to_string();
        }
        if dry_run {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "affected_transfers": hashes.len(),
                "hashes": hashes,
                "instance_id": instance_id,
                "action": action,
            }));
        }
        for (qb, group_hashes) in groups {
            qb.batch_control_impl(&group_hashes, &action).await?;
        }

        self.globe_inputs_cache.invalidate();
        Ok(json!({
            "ok": true,
            "dry_run": false,
            "affected_transfers": hashes.len(),
            "hashes": hashes,
            "instance_id": instance_id,
        }))
    }

    #[cfg(any(feature = "bt-external", feature = "guardian"))]
    async fn staging_receipt_dirs(&self) -> Vec<std::path::PathBuf> {
        let mut raw_dirs = Vec::new();
        let download_roots = {
            let cfg = self.config.read().await;
            configured_download_roots_for_config(&cfg)
        };
        for root in download_roots {
            if root.as_os_str().is_empty() {
                continue;
            }
            raw_dirs.push(root.join(".RecycleBin/.monarr-receipts"));
            raw_dirs.push(root.join(".RecycleBin/.monarr-orphans/.receipts"));
        }
        #[cfg(feature = "guardian")]
        {
            let g_cfg = self.guardian.config();
            if let Some(q_dir) = g_cfg.cleanuperr.quarantine_dir {
                raw_dirs.push(q_dir.join(".receipts"));
            }
            if let Some(o_dir) = g_cfg.orphan_recycle_dir {
                raw_dirs.push(o_dir.join(".receipts"));
            }
        }
        tokio::task::spawn_blocking(move || {
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for d in raw_dirs {
                let Ok(meta) = std::fs::symlink_metadata(&d) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                if let Ok(canon) = std::fs::canonicalize(&d) {
                    if seen.insert(canon.clone()) {
                        out.push(canon);
                    }
                }
            }
            out
        })
        .await
        .unwrap_or_default()
    }

    #[cfg(any(feature = "bt-external", feature = "guardian"))]
    pub(super) async fn cp_list_staging_receipts(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Guardian])?;
        let dirs = self.staging_receipt_dirs().await;
        let entries = tokio::task::spawn_blocking(
            move || -> Result<Vec<monarr_core::StagingRestoreReceipt>> {
                let mut found = Vec::new();
                for dir in dirs {
                    let Ok(rd) = std::fs::read_dir(&dir) else {
                        continue;
                    };
                    for entry in rd.flatten() {
                        let path = entry.path();
                        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        if name.starts_with('.') || !name.ends_with(".json") {
                            continue;
                        }
                        let Ok(meta) = std::fs::symlink_metadata(&path) else {
                            continue;
                        };
                        if meta.file_type().is_symlink() || !meta.is_file() {
                            continue;
                        }
                        if let Ok(raw) = std::fs::read(&path) {
                            if let Ok(rec) =
                                serde_json::from_slice::<monarr_core::StagingRestoreReceipt>(&raw)
                            {
                                found.push(rec);
                            }
                        }
                    }
                }
                found.sort_by(|a, b| {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.receipt_id.cmp(&b.receipt_id))
                });
                Ok(found)
            },
        )
        .await
        .map_err(|e| MonarrError::Internal(format!("scan staging receipts failed: {e}")))??;
        let count = entries.len();
        Ok(json!({
            "receipts": entries,
            "count": count,
        }))
    }

    #[cfg(any(feature = "bt-external", feature = "guardian"))]
    pub(super) async fn cp_restore_staging_receipt(
        &self,
        receipt_id: &str,
        dry_run: bool,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Guardian])?;
        if !TransferRouter::is_valid_staging_receipt_id(receipt_id) {
            return Err(MonarrError::Parse(
                "invalid receipt_id: expected basename without path traversal".into(),
            ));
        }
        if !dry_run {
            #[cfg(feature = "media-library")]
            let _publication = self.media.lock_transfer_publication().await;
            self.ensure_mutations_allowed("restore_staging_receipt")
                .await?;
        }
        let dirs = self.staging_receipt_dirs().await;
        let id = receipt_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Value> {
            let filename = format!("{id}.json");
            let mut located: Option<std::path::PathBuf> = None;
            for dir in dirs {
                let candidate = dir.join(&filename);
                let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                if let Ok(canon) = std::fs::canonicalize(&candidate) {
                    if canon.parent() == Some(dir.as_path()) {
                        located = Some(canon);
                        break;
                    }
                }
            }
            let receipt_path = located.ok_or_else(|| {
                MonarrError::NotFound(format!("staging receipt '{id}' not found"))
            })?;
            let raw = std::fs::read(&receipt_path)?;
            let mut receipt: monarr_core::StagingRestoreReceipt = serde_json::from_slice(&raw)
                .map_err(|e| MonarrError::Parse(format!("invalid staging receipt JSON: {e}")))?;
            if receipt.receipt_id != id {
                return Err(MonarrError::Storage(format!(
                    "staging receipt id '{}' does not match '{id}'",
                    receipt.receipt_id
                )));
            }
            match TransferRouter::inspect_or_restore_staging_receipt(
                &mut receipt,
                Some(&receipt_path),
                dry_run,
            ) {
                Ok(changed) => Ok(json!({
                    "ok": true,
                    "dry_run": dry_run,
                    "would_restore": if dry_run { changed } else { false },
                    "restored": if !dry_run { changed } else { false },
                    "eligible": true,
                    "receipt": receipt,
                })),
                Err(err) if dry_run => Ok(json!({
                    "ok": false,
                    "dry_run": true,
                    "would_restore": false,
                    "restored": false,
                    "eligible": false,
                    "hold_reason": err.to_string(),
                    "receipt": receipt,
                })),
                Err(err) => Err(err),
            }
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("restore staging receipt task failed: {e}")))?
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_instance_preferences_patch(
        &self,
        instance_id: &str,
        patch: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let dry_run = match patch.get("dry_run") {
            None => false,
            Some(Value::Bool(v)) => *v,
            _ => return Err(MonarrError::Parse("'dry_run' must be a boolean".into())),
        };
        let expected = patch.get("expected_current").cloned();
        let mut raw_patch = if let Some(inner) = patch.get("patch") {
            inner.clone()
        } else if let Some(obj) = patch.as_object() {
            let mut cloned = obj.clone();
            cloned.remove("dry_run");
            Value::Object(cloned)
        } else {
            patch
        };
        let mut validated = monarr_core::validate_safe_qbit_preferences_json(&raw_patch)?;
        if let Some(ref sp) = validated.save_path {
            if !sp.trim().is_empty() {
                let _ = self
                    .validate_and_map_client_download_path(Some(instance_id), sp)
                    .await?;
            }
        }
        if let Some(ref tp) = validated.temp_path {
            if !tp.trim().is_empty() {
                let _ = self
                    .validate_and_map_client_download_path(Some(instance_id), tp)
                    .await?;
            }
        }
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        self.ensure_qbit_backend_writable(&qb, "qbit_instance_preferences_patch")
            .await?;
        if let Some(ref sp) = validated.save_path {
            if !sp.trim().is_empty() {
                let mapped = self.validate_and_map_qbit_download_path(&qb, sp).await?;
                let mapped_str = mapped.display().to_string();
                validated.save_path = Some(mapped_str.clone());
                if let Some(obj) = raw_patch.as_object_mut() {
                    obj.insert("save_path".into(), Value::String(mapped_str));
                }
            }
        }
        if let Some(ref tp) = validated.temp_path {
            if !tp.trim().is_empty() {
                let mapped = self.validate_and_map_qbit_download_path(&qb, tp).await?;
                let mapped_str = mapped.display().to_string();
                validated.temp_path = Some(mapped_str.clone());
                if let Some(obj) = raw_patch.as_object_mut() {
                    obj.insert("temp_path".into(), Value::String(mapped_str));
                }
            }
        }
        if !dry_run {
            self.ensure_mutations_allowed("qbit_instance_preferences_patch")
                .await?;
        }
        // Recheck the exact fields from an optional agent preview under the
        // same per-client lock as web edits, tuner trials and speed changes.
        let cfg = self.find_qbit_config(qb.instance_id()).await?;
        let _serial = self.qbit_preference_writer(&cfg).await;
        let current = json!(qb.get_safe_preferences().await?);
        let proposed = json!(validated);
        // A previously configured removal action can turn a seemingly harmless
        // threshold change into deletion. Make the client acknowledge Stop
        // separately before changing thresholds, even on the web path.
        if current["max_ratio_act"] != 0
            && (validated.max_ratio_enabled == Some(true)
                || validated.max_seeding_time_enabled == Some(true)
                || validated.max_inactive_seeding_time_enabled == Some(true)
                || validated.max_ratio.is_some()
                || validated.max_seeding_time.is_some()
                || validated.max_inactive_seeding_time.is_some()
                || validated.share_limits_mode.is_some())
        {
            return Err(MonarrError::Policy(
                "set and verify max_ratio_act=0 (Stop) before changing share limits".into(),
            ));
        }
        let mut observed = json!({});
        for key in proposed
            .as_object()
            .expect("typed preferences patch")
            .keys()
        {
            let field = if key == "banned_IPs" {
                "banned_ips"
            } else {
                key
            };
            if current[field].is_null() {
                return Err(MonarrError::Policy(format!(
                    "qBittorrent did not report preference '{key}' on this instance"
                )));
            }
            observed[key] = current[field].clone();
        }
        if expected.as_ref().is_some_and(|prior| prior != &observed) {
            return Err(MonarrError::Policy(
                "qBittorrent preferences changed since review, preview again".into(),
            ));
        }
        if dry_run {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "instance_id": qb.instance_id(),
                "patch": proposed,
                "current": current,
                "expected_current": observed,
            }));
        }
        let updated = qb.patch_safe_preferences(&raw_patch).await?;
        Ok(json!({
            "ok": true,
            "dry_run": false,
            "instance_id": qb.instance_id(),
            "applied": proposed,
            "preferences": updated,
            "verified": true,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_instance_logs(
        &self,
        instance_id: &str,
        kind: &str,
        last_known_id: Option<i64>,
        limit: usize,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let since = last_known_id.unwrap_or(-1);
        let cap = limit.clamp(1, 1000);
        let is_peers = kind.trim().eq_ignore_ascii_case("peers");
        let kind_label = if is_peers { "peers" } else { "main" };
        let empty_response = || {
            json!({
                "instance_id": qb.instance_id(),
                "kind": kind_label,
                "count": 0,
                "entries": [],
            })
        };

        // qBittorrent main/peer logs lack reliable per-line info_hash attribution;
        // fail closed when any restricted transfer bindings exist or DB state is uncertain.
        if !self.restricted_transfer_hashes().await?.is_empty() {
            return Ok(empty_response());
        }

        let entries: Value = if is_peers {
            let mut entries = qb.logs_peers(since).await?;
            if !self.restricted_transfer_hashes().await?.is_empty() {
                return Ok(empty_response());
            }
            if entries.len() > cap {
                let start = entries.len() - cap;
                entries.drain(0..start);
            }
            json!(entries)
        } else {
            let mut entries = qb.logs_main(since, true, true, true, true).await?;
            if !self.restricted_transfer_hashes().await?.is_empty() {
                return Ok(empty_response());
            }
            if entries.len() > cap {
                let start = entries.len() - cap;
                entries.drain(0..start);
            }
            json!(entries)
        };

        let count = entries.as_array().map_or(0, Vec::len);
        Ok(json!({
            "instance_id": qb.instance_id(),
            "kind": kind_label,
            "count": count,
            "entries": entries,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_instance_verify_paths(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let media_roots = {
            let cfg = self.config.read().await;
            let mut roots: Vec<std::path::PathBuf> = cfg
                .storage
                .media_roots
                .iter()
                .filter(|p| !p.as_os_str().is_empty())
                .cloned()
                .collect();
            for p in [
                &cfg.media.tv_root,
                &cfg.media.movie_root,
                &cfg.media.music_root,
                &cfg.media.book_root,
            ] {
                if !p.as_os_str().is_empty() && !roots.contains(p) {
                    roots.push(p.clone());
                }
            }
            roots
        };
        let report = qb.verify_paths(&media_roots).await?;
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_instance_test(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let inst_id = req
            .get("instance_id")
            .or_else(|| req.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let custom_url_opt = req
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (mut test_cfg, allow_vault_hydration) = if let Some(raw_url) = custom_url_opt {
            monarr_core::validate_qbit_instance_url(raw_url)?;
            let username = req
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("admin")
                .to_string();
            let password = req
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let display_name = req
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let path_mappings: Vec<monarr_core::RemotePathMapping> = req
                .get("path_mappings")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let norm_raw_url = raw_url.trim_end_matches('/');
            let matched_existing = if let Some(id) = inst_id {
                let cfg = self.config.read().await;
                cfg.clients.all_qbittorrent_configs().into_iter().any(|q| {
                    q.effective_instance_id().eq_ignore_ascii_case(id)
                        && q.url
                            .trim()
                            .trim_end_matches('/')
                            .eq_ignore_ascii_case(norm_raw_url)
                        && q.username == username
                })
            } else {
                false
            };
            (
                monarr_core::config::QbittorrentConfig {
                    id: inst_id.map(ToOwned::to_owned),
                    display_name,
                    url: raw_url.to_string(),
                    username,
                    password: SecretString::new(password),
                    path_mappings,
                    ..Default::default()
                },
                matched_existing,
            )
        } else if let Some(id) = inst_id {
            let cfg = self.config.read().await;
            let existing = cfg
                .clients
                .all_qbittorrent_configs()
                .into_iter()
                .find(|q| q.effective_instance_id().eq_ignore_ascii_case(id))
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("qBittorrent instance '{id}' not found"))
                })?;
            (existing, true)
        } else {
            return Err(MonarrError::Parse(
                "qbit_instance_test requires either 'url' or 'instance_id'".into(),
            ));
        };

        let is_primary_instance = test_cfg
            .effective_instance_id()
            .eq_ignore_ascii_case("qbittorrent");
        let scoped_pw_keys: Vec<String> = test_cfg
            .vault_password_keys()
            .into_iter()
            .filter(|k| {
                is_primary_instance
                    || !matches!(k.as_str(), "clients.qbittorrent.password" | "qbit.password")
            })
            .collect();
        let scoped_api_keys: Vec<String> = test_cfg
            .vault_api_key_keys()
            .into_iter()
            .filter(|k| {
                is_primary_instance
                    || !matches!(k.as_str(), "clients.qbittorrent.api_key" | "qbit.api_key")
            })
            .collect();

        if allow_vault_hydration
            && (test_cfg.password.expose_secret().trim().is_empty()
                || test_cfg.password.expose_secret().trim() == "[REDACTED]")
        {
            for k in &scoped_pw_keys {
                if let Some(sec) = self.open_vault_secret_opt(k).await? {
                    test_cfg.password = sec;
                    break;
                }
            }
        }
        if let Some(raw_api_key) = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "[REDACTED]")
        {
            test_cfg.api_key = Some(SecretString::new(raw_api_key.to_string()));
        } else if allow_vault_hydration
            && test_cfg.api_key.as_ref().is_none_or(|s| {
                let t = s.expose_secret().trim();
                t.is_empty() || t == "[REDACTED]" || t.starts_with("${secret:")
            })
        {
            test_cfg.api_key = None;
            let mut api_map = std::collections::HashMap::new();
            for k in &scoped_api_keys {
                if let Some(sec) = self.open_vault_secret_opt(k).await? {
                    api_map.insert(k.clone(), sec);
                }
            }
            test_cfg.api_key =
                monarr_clients::resolve_qbit_vault_api_key(&test_cfg, |k| api_map.get(k).cloned());
        } else if !allow_vault_hydration {
            test_cfg.api_key = None;
        }
        monarr_core::validate_qbit_instance_url(&test_cfg.url)?;
        let res = QbittorrentBackend::test_connection(test_cfg).await;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_session_control(
        &self,
        instance_id: &str,
        action: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("qbit_session_control")
            .await?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        self.ensure_qbit_backend_writable(&qb, "qbit_session_control")
            .await?;
        let session_paused = match action.trim().to_ascii_lowercase().as_str() {
            "pause" => {
                qb.pause_session().await?;
                true
            }
            "resume" => {
                qb.resume_session().await?;
                false
            }
            other => {
                return Err(MonarrError::Parse(format!(
                    "invalid qbit session action '{other}'; expected 'pause' or 'resume'"
                )));
            }
        };
        Ok(json!({
            "ok": true,
            "instance_id": qb.instance_id(),
            "session_paused": session_paused,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_speed_limits_v2(
        &self,
        instance_id: &str,
        update: Option<Value>,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let limits = match update {
            None => qb.get_speed_limits_v2().await?,
            Some(v) => {
                self.ensure_mutations_allowed("qbit_speed_limits_v2")
                    .await?;
                self.ensure_qbit_backend_writable(&qb, "qbit_speed_limits_v2")
                    .await?;
                let cfg = self.find_qbit_config(qb.instance_id()).await?;
                let _serial = self.qbit_preference_writer(&cfg).await;
                if let Some(prior) = v.get("expected_current") {
                    if prior != &json!(qb.get_speed_limits_v2().await?) {
                        return Err(MonarrError::Policy(
                            "qBittorrent speed limits changed since review, preview again".into(),
                        ));
                    }
                }
                let obj = v.as_object().ok_or_else(|| {
                    MonarrError::Parse("speed limits update payload must be a JSON object".into())
                })?;
                let get_opt = |keys: &[&str]| -> Result<Option<i64>> {
                    for k in keys {
                        if let Some(val) = obj.get(*k) {
                            if val.is_null() {
                                continue;
                            }
                            let n = val.as_i64().ok_or_else(|| {
                                MonarrError::Parse(format!("speed limit '{k}' must be an integer"))
                            })?;
                            return Ok(Some(n));
                        }
                    }
                    Ok(None)
                };
                let dl = get_opt(&["dl_limit", "downloadLimit", "download"])?;
                let ul = get_opt(&["up_limit", "uploadLimit", "upload"])?;
                let alt_dl = get_opt(&["alt_dl_limit", "altDownloadLimit", "alt_download"])?;
                let alt_ul = get_opt(&["alt_up_limit", "altUploadLimit", "alt_upload"])?;
                let next = if let (Some(dl), Some(ul), Some(alt_dl), Some(alt_ul)) =
                    (dl, ul, alt_dl, alt_ul)
                {
                    monarr_core::QbitSpeedLimitsV2 {
                        dl_limit: dl,
                        up_limit: ul,
                        alt_dl_limit: alt_dl,
                        alt_up_limit: alt_ul,
                    }
                } else {
                    let cur = qb.get_speed_limits_v2().await?;
                    monarr_core::QbitSpeedLimitsV2 {
                        dl_limit: dl.unwrap_or(cur.dl_limit),
                        up_limit: ul.unwrap_or(cur.up_limit),
                        alt_dl_limit: alt_dl.unwrap_or(cur.alt_dl_limit),
                        alt_up_limit: alt_ul.unwrap_or(cur.alt_up_limit),
                    }
                };
                qb.set_speed_limits_v2(next).await?;
                let actual = qb
                    .get_speed_limits_v2()
                    .await
                    .map_err(|_| MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message:
                            "speed limits submitted but readback failed, inspect before retrying"
                                .into(),
                    })?;
                if actual != next {
                    return Err(MonarrError::Policy(
                        "qBittorrent speed limits differ after submission, inspect before retrying"
                            .into(),
                    ));
                }
                actual
            }
        };
        serde_json::to_value(limits).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_rotate_api_key(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("qbit_rotate_api_key").await?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        self.ensure_qbit_backend_writable(&qb, "qbit_rotate_api_key")
            .await?;
        let canonical_id = qb.instance_id().to_string();
        let qbit_cfg = self.find_qbit_config(&canonical_id).await.ok();
        let vault_key = qbit_cfg
            .as_ref()
            .and_then(|c| c.vault_api_key_keys().into_iter().next())
            .unwrap_or_else(|| format!("clients.qbittorrent.{canonical_id}.api_key"));

        let rotated = qb.rotate_api_key().await?;
        let label = format!("qBittorrent ({canonical_id}) API Key");
        self.seal_qbit_vault_secret(&vault_key, rotated.expose_secret(), &label)
            .await?;
        {
            let mut cfg = self.config.write().await;
            Self::update_qbit_config_api_key(&mut cfg, &canonical_id, rotated);
        }
        // SECURITY: Never return the raw rotated API key in JSON responses or logs.
        Ok(json!({
            "ok": true,
            "instance_id": canonical_id,
            "rotated": true,
            "vault_key": vault_key,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_db_health(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let (cfg_snap, qbit_cfg) = self.find_qbit_config_with_root(instance_id).await?;
        let profile_dir = Self::resolve_qbit_profile_dir(&cfg_snap, &qbit_cfg)?;
        let db_path = monarr_clients::qbit_db_guard::resolve_torrents_db_path(&profile_dir);
        let report = tokio::task::spawn_blocking(move || {
            monarr_clients::qbit_db_guard::inspect_torrents_db(&db_path)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("torrents.db inspect task failed: {e}")))??;
        let mut val =
            serde_json::to_value(&report).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "instance_id".into(),
                Value::String(qbit_cfg.effective_instance_id()),
            );
            obj.insert("path".into(), json!(report.db_path));
            obj.insert("size_bytes".into(), json!(report.db_bytes));
            obj.insert("meta_version".into(), json!(report.schema_version));
        }
        Ok(val)
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_db_backup(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("qbit_db_backup").await?;
        let (cfg_snap, qbit_cfg) = self.find_qbit_config_with_root(instance_id).await?;
        Self::ensure_qbit_cfg_writable(&qbit_cfg, "qbit_db_backup")?;
        let profile_dir = Self::resolve_qbit_profile_dir(&cfg_snap, &qbit_cfg)?;
        let db_path = monarr_clients::qbit_db_guard::resolve_torrents_db_path(&profile_dir);
        let dest_path = if let Some(raw_dest) = req
            .get("output_path")
            .or_else(|| req.get("dest_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let allowed = vec![profile_dir.clone(), cfg_snap.general.data_dir.clone()];
            validate_and_resolve_transfer_location(raw_dest, &allowed)?
        } else {
            let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
            profile_dir
                .join("backups")
                .join(format!("torrents-backup-{stamp}.db"))
        };
        let report = tokio::task::spawn_blocking(move || {
            monarr_clients::qbit_db_guard::backup_torrents_db(&db_path, &dest_path)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("torrents.db backup task failed: {e}")))??;
        let mut val =
            serde_json::to_value(&report).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ok".into(), Value::Bool(true));
            obj.insert(
                "instance_id".into(),
                Value::String(qbit_cfg.effective_instance_id()),
            );
        }
        Ok(val)
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_db_compact(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
        let (cfg_snap, qbit_cfg) = self.find_qbit_config_with_root(instance_id).await?;
        Self::ensure_qbit_cfg_writable(&qbit_cfg, "qbit_db_compact")?;
        if !dry_run {
            self.ensure_mutations_allowed("qbit_db_compact").await?;
        }
        let canonical_id = qbit_cfg.effective_instance_id();
        let profile_dir = Self::resolve_qbit_profile_dir(&cfg_snap, &qbit_cfg)?;
        let bin_path = Self::resolve_qbit_binary_path(&cfg_snap, &qbit_cfg)?;
        let db_path = monarr_clients::qbit_db_guard::resolve_torrents_db_path(&profile_dir);

        let tracker = self.qbit_sigterm_tracker.clone();
        let cid_c = canonical_id.clone();
        let bp_c = bin_path.clone();
        let pd_c = profile_dir.clone();
        let managed = tokio::task::spawn_blocking(move || {
            monarr_clients::qbit_supervisor::inspect_managed_status(
                &cid_c,
                Some(&bp_c),
                Some(&pd_c),
                Some(&tracker),
            )
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("managed inspect task failed: {e}")))?;

        let qbit_is_running = managed.running || Self::is_qbit_url_listening(&qbit_cfg.url).await;
        let report = tokio::task::spawn_blocking(move || {
            monarr_clients::qbit_db_guard::compact_torrents_db_offline(
                &db_path,
                qbit_is_running,
                dry_run,
            )
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("torrents.db compact task failed: {e}")))??;
        let mut val =
            serde_json::to_value(&report).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ok".into(), Value::Bool(true));
            obj.insert("instance_id".into(), Value::String(canonical_id));
            obj.insert("qbit_running".into(), Value::Bool(qbit_is_running));
        }
        Ok(val)
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_managed_status(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let (cfg_snap, qbit_cfg) = self.find_qbit_config_with_root(instance_id).await?;
        let canonical_id = qbit_cfg.effective_instance_id();
        let profile_dir = Self::resolve_qbit_profile_dir(&cfg_snap, &qbit_cfg)?;
        let bin_path = Self::resolve_qbit_binary_path(&cfg_snap, &qbit_cfg)?;
        let hook_secret_path = Self::resolve_qbit_hook_secret_path(&cfg_snap, &qbit_cfg)?;

        let tracker = self.qbit_sigterm_tracker.clone();
        let cid_c = canonical_id.clone();
        let bp_c = bin_path.clone();
        let pd_c = profile_dir.clone();
        let (managed, version) = tokio::task::spawn_blocking(move || {
            let st = monarr_clients::qbit_supervisor::inspect_managed_status(
                &cid_c,
                Some(&bp_c),
                Some(&pd_c),
                Some(&tracker),
            );
            let ver = if st.binary_exists {
                monarr_clients::qbit_supervisor::probe_binary_version(&bp_c).ok()
            } else {
                None
            };
            (st, ver)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("managed status task failed: {e}")))?;

        let strict_trackers = self
            .active_strict_trackers_for_instance(&canonical_id)
            .await;
        let upgrade_guard = monarr_clients::qbit_supervisor::evaluate_upgrade_guard(
            monarr_clients::qbit_supervisor::PINNED_QBIT_VERSION,
            &strict_trackers,
            monarr_clients::qbit_supervisor::PINNED_APPROVED_VERSIONS,
            Some(&bin_path),
        );
        let telem = self
            .qbit_hook_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&canonical_id.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();

        Ok(json!({
            "instance_id": canonical_id,
            "mode": qbit_cfg.mode,
            "binary_path": managed.binary_path,
            "binary_exists": managed.binary_exists,
            "installed": managed.binary_exists,
            "version": version,
            "rollback_available": managed.rollback_available,
            "profile_dir": managed.profile_dir,
            "running": managed.running,
            "pid": managed.pid,
            "adopted": managed.adopted,
            "sigterm_sent": managed.sigterm_sent,
            "draining_elapsed_secs": managed.draining_elapsed_secs,
            "rss_bytes": managed.rss_bytes,
            "pinned_version": managed.pinned_version,
            "lt_series": qbit_cfg.lt_series.clone().unwrap_or_else(|| "2.1.3".to_string()),
            "upgrade_guard": upgrade_guard,
            "hook_status": {
                "enabled": qbit_cfg.hook_enabled,
                "secret_configured": hook_secret_path.is_file(),
                "last_hook_at": telem.last_hook_at,
                "last_hook_latency_ms": telem.last_hook_latency_ms,
                "last_event": telem.last_event,
                "last_torrent_id": telem.last_torrent_id,
                "total_hooks": telem.total_hooks,
            },
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_managed_action(
        &self,
        instance_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let action = req
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'action' in qbit_managed_action".into()))?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        let overwrite = req
            .get("overwrite")
            .or_else(|| req.get("force"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let target_version = req
            .get("target_version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let lt_series = req
            .get("lt_series")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let (cfg_snap, qbit_cfg) = self.find_qbit_config_with_root(instance_id).await?;
        let canonical_id = qbit_cfg.effective_instance_id();
        let profile_dir = Self::resolve_qbit_profile_dir(&cfg_snap, &qbit_cfg)?;
        let bin_path = Self::resolve_qbit_binary_path(&cfg_snap, &qbit_cfg)?;
        let hook_secret_path = Self::resolve_qbit_hook_secret_path(&cfg_snap, &qbit_cfg)?;

        if action == "check_upgrade" {
            let strict_trackers = self
                .active_strict_trackers_for_instance(&canonical_id)
                .await;
            let target = target_version
                .as_deref()
                .unwrap_or(monarr_clients::qbit_supervisor::PINNED_QBIT_VERSION);
            let upgrade_guard = monarr_clients::qbit_supervisor::evaluate_upgrade_guard(
                target,
                &strict_trackers,
                monarr_clients::qbit_supervisor::PINNED_APPROVED_VERSIONS,
                Some(&bin_path),
            );
            return Ok(json!({
                "ok": true,
                "instance_id": canonical_id,
                "action": "check_upgrade",
                "pinned_version": monarr_clients::qbit_supervisor::PINNED_QBIT_VERSION,
                "upgrade_guard": upgrade_guard,
            }));
        }

        Self::ensure_qbit_cfg_writable(&qbit_cfg, "qbit_managed_action")?;
        if !dry_run {
            self.ensure_mutations_allowed("qbit_managed_action").await?;
        }

        match action.as_str() {
            "init_config" => {
                let (webui_address, webui_port) = Self::parse_qbit_host_port(&qbit_cfg.url);
                let hook_enabled = req
                    .get("hook_enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(qbit_cfg.hook_enabled);
                let torrenting_port = req
                    .get("torrenting_port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok());
                let monarr_bin = req
                    .get("monarr_binary_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        std::env::current_exe()
                            .ok()
                            .map(|p| p.to_string_lossy().to_string())
                    })
                    .unwrap_or_else(|| "monarr".to_string());
                let vault_key = qbit_cfg
                    .vault_api_key_keys()
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| format!("clients.qbittorrent.{canonical_id}.api_key"));

                let platform = monarr_clients::qbit_provision::QbitConfigPlatform::current();
                let preview_cfg_path = profile_dir
                    .join("qBittorrent")
                    .join("config")
                    .join(platform.config_filename());
                if dry_run {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "instance_id": canonical_id,
                        "action": "init_config",
                        "profile_dir": profile_dir,
                        "config_path": preview_cfg_path,
                        "migration_version": monarr_clients::qbit_provision::QBIT_MIGRATION_VERSION,
                        "vault_key": vault_key,
                        "hook_enabled": hook_enabled,
                        "hook_secret_path": hook_secret_path,
                        "overwrite": overwrite,
                    }));
                }

                let existing_pw = (!qbit_cfg.password.expose_secret().trim().is_empty()
                    && qbit_cfg.password.expose_secret().trim() != "[REDACTED]")
                    .then(|| qbit_cfg.password.clone());
                let opts = monarr_clients::qbit_provision::QbitProvisionOptions {
                    instance_id: canonical_id.clone(),
                    webui_address,
                    webui_port,
                    torrenting_port,
                    username: if qbit_cfg.username.trim().is_empty() {
                        "admin".to_string()
                    } else {
                        qbit_cfg.username.clone()
                    },
                    password: existing_pw,
                    api_key: None,
                    save_path: req
                        .get("save_path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    hook_enabled,
                    monarr_binary_path: monarr_bin,
                    platform,
                    ..Default::default()
                };
                let pd_c = profile_dir.clone();
                let (provisioned, rendered) = tokio::task::spawn_blocking(move || {
                    monarr_clients::qbit_provision::provision_profile_dir(&pd_c, &opts, overwrite)
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("provision task failed: {e}")))??;

                let label = format!("qBittorrent ({canonical_id}) API Key");
                self.seal_qbit_vault_secret(&vault_key, rendered.api_key.expose_secret(), &label)
                    .await?;

                let hsp_c = hook_secret_path.clone();
                let hook_secret_written = tokio::task::spawn_blocking(move || -> Result<bool> {
                    if !hsp_c.exists() || overwrite {
                        let secret = monarr_clients::qbit_hook::generate_hook_secret()?;
                        monarr_clients::qbit_hook::write_hook_secret_file(&hsp_c, &secret)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("hook secret task failed: {e}")))??;

                let next_cfg = {
                    let mut cfg = self.config.write().await;
                    Self::update_qbit_config_api_key(&mut cfg, &canonical_id, rendered.api_key);
                    Self::update_qbit_config_paths(
                        &mut cfg,
                        &canonical_id,
                        Some(profile_dir.to_string_lossy().to_string()),
                        Some(hook_secret_path.to_string_lossy().to_string()),
                        Some(hook_enabled),
                    );
                    cfg.clone()
                };
                let _ = self.reconcile_external_transfer_backends(&next_cfg).await;

                // SECURITY: Never return raw API key or raw hook HMAC secret in JSON.
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "instance_id": canonical_id,
                    "action": "init_config",
                    "profile": provisioned,
                    "vault_key": vault_key,
                    "hook_secret_path": hook_secret_path,
                    "hook_secret_written": hook_secret_written,
                }))
            }
            "install" => {
                let effective_lt = lt_series.as_deref().or(qbit_cfg.lt_series.as_deref());
                let artifact = monarr_clients::qbit_supervisor::lookup_pinned_artifact(
                    std::env::consts::ARCH,
                    effective_lt,
                )
                .ok_or_else(|| {
                    MonarrError::Config(format!(
                        "no pinned qBittorrent v5.3.1 binary artifact for arch='{}', lt_series={effective_lt:?}",
                        std::env::consts::ARCH
                    ))
                })?;
                if dry_run {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "instance_id": canonical_id,
                        "action": "install",
                        "binary_path": bin_path,
                        "artifact": artifact,
                    }));
                }
                let install = monarr_clients::qbit_supervisor::download_and_verify_binary(
                    &self.http_client,
                    &artifact.url,
                    &bin_path,
                    &artifact.sha256,
                    Some(artifact.size_bytes),
                )
                .await?;
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "instance_id": canonical_id,
                    "action": "install",
                    "artifact": artifact,
                    "install": install,
                }))
            }
            "start" => {
                let (_, webui_port) = Self::parse_qbit_host_port(&qbit_cfg.url);
                let torrenting_port = req
                    .get("torrenting_port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok());
                if dry_run {
                    let args = monarr_clients::qbit_supervisor::build_launch_args(
                        &profile_dir,
                        webui_port,
                        torrenting_port,
                        true,
                    );
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "instance_id": canonical_id,
                        "action": "start",
                        "binary_path": bin_path,
                        "binary_exists": bin_path.is_file(),
                        "profile_dir": profile_dir,
                        "webui_port": webui_port,
                        "launch_args": args,
                    }));
                }
                let bp_c = bin_path.clone();
                let pd_c = profile_dir.clone();
                let record = tokio::task::spawn_blocking(move || {
                    monarr_clients::qbit_supervisor::start_or_adopt_managed(
                        &bp_c,
                        &pd_c,
                        webui_port,
                        torrenting_port,
                    )
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("managed start task failed: {e}")))??;
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "instance_id": canonical_id,
                    "action": "start",
                    "process": record,
                }))
            }
            "stop" => {
                let tracker = self.qbit_sigterm_tracker.clone();
                let cid_c = canonical_id.clone();
                let bp_c = bin_path.clone();
                let pd_c = profile_dir.clone();
                if dry_run {
                    let st = tokio::task::spawn_blocking(move || {
                        monarr_clients::qbit_supervisor::inspect_managed_status(
                            &cid_c,
                            Some(&bp_c),
                            Some(&pd_c),
                            Some(&tracker),
                        )
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!("managed stop preview task failed: {e}"))
                    })?;
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "instance_id": canonical_id,
                        "action": "stop",
                        "running": st.running,
                        "pid": st.pid,
                        "sigterm_sent": st.sigterm_sent,
                        "draining_elapsed_secs": st.draining_elapsed_secs,
                        "single_sigterm_only": true,
                    }));
                }
                let outcome = tokio::task::spawn_blocking(move || {
                    let Some(rec) = monarr_clients::qbit_supervisor::read_pid_record(&pd_c) else {
                        return Ok(monarr_clients::qbit_supervisor::QbitStopOutcome::NotRunning {
                            pid: 0,
                        });
                    };
                    tracker.send_graceful_sigterm(rec.pid, &rec.cmdline_marker)
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("managed stop task failed: {e}")))??;
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "instance_id": canonical_id,
                    "action": "stop",
                    "stop": outcome,
                }))
            }
            "upgrade" => {
                let strict_trackers = self.active_strict_trackers_for_instance(&canonical_id).await;
                let target = target_version
                    .as_deref()
                    .unwrap_or(monarr_clients::qbit_supervisor::PINNED_QBIT_VERSION);
                let guard = monarr_clients::qbit_supervisor::evaluate_upgrade_guard(
                    target,
                    &strict_trackers,
                    monarr_clients::qbit_supervisor::PINNED_APPROVED_VERSIONS,
                    Some(&bin_path),
                );
                if !guard.allowed {
                    if dry_run {
                        return Ok(json!({
                            "ok": false,
                            "dry_run": true,
                            "instance_id": canonical_id,
                            "action": "upgrade",
                            "upgrade_guard": guard,
                        }));
                    }
                    return Err(MonarrError::Policy(format!(
                        "qBittorrent upgrade to '{target}' blocked by whitelist upgrade guard: {}",
                        guard.blocking_reasons.join("; ")
                    )));
                }
                let effective_lt = lt_series.as_deref().or(qbit_cfg.lt_series.as_deref());
                let artifact = monarr_clients::qbit_supervisor::lookup_pinned_artifact(
                    std::env::consts::ARCH,
                    effective_lt,
                )
                .ok_or_else(|| {
                    MonarrError::Config(format!(
                        "no pinned qBittorrent binary artifact for arch='{}', lt_series={effective_lt:?}",
                        std::env::consts::ARCH
                    ))
                })?;
                if dry_run {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "instance_id": canonical_id,
                        "action": "upgrade",
                        "binary_path": bin_path,
                        "rollback_path": monarr_clients::qbit_supervisor::rollback_path_for(&bin_path),
                        "upgrade_guard": guard,
                        "artifact": artifact,
                    }));
                }
                let install = monarr_clients::qbit_supervisor::download_and_verify_binary(
                    &self.http_client,
                    &artifact.url,
                    &bin_path,
                    &artifact.sha256,
                    Some(artifact.size_bytes),
                )
                .await?;
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "instance_id": canonical_id,
                    "action": "upgrade",
                    "upgrade_guard": guard,
                    "artifact": artifact,
                    "install": install,
                }))
            }
            "rollback" => {
                let prev = monarr_clients::qbit_supervisor::rollback_path_for(&bin_path);
                if dry_run {
                    return Ok(json!({
                        "ok": prev.is_file(),
                        "dry_run": true,
                        "instance_id": canonical_id,
                        "action": "rollback",
                        "binary_path": bin_path,
                        "rollback_path": prev,
                        "rollback_available": prev.is_file(),
                    }));
                }
                let bp_c = bin_path.clone();
                let restored = tokio::task::spawn_blocking(move || {
                    monarr_clients::qbit_supervisor::rollback_to_previous_binary(&bp_c)
                })
                .await
                .map_err(|e| {
                    MonarrError::Internal(format!("managed rollback task failed: {e}"))
                })??;
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "instance_id": canonical_id,
                    "action": "rollback",
                    "binary_path": restored,
                }))
            }
            other => Err(MonarrError::Parse(format!(
                "unknown qbit_managed_action '{other}'; expected init_config, install, start, stop, check_upgrade, upgrade, or rollback"
            ))),
        }
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_hook_ingest(
        &self,
        instance_id: &str,
        timestamp: &str,
        signature: &str,
        raw_body: &[u8],
    ) -> Result<Value> {
        let started = std::time::Instant::now();
        self.gate(ModuleId::BtExternal)?;
        if raw_body.len() > 64 * 1024 {
            return Err(MonarrError::Policy(
                "unauthorized: qbit hook payload exceeds 64 KiB limit".into(),
            ));
        }
        let (cfg_snap, qbit_cfg) =
            self.find_qbit_config_with_root(instance_id)
                .await
                .map_err(|_| {
                    MonarrError::Policy(format!(
                        "unauthorized: unknown qBittorrent instance '{instance_id}'"
                    ))
                })?;
        let canonical_id = qbit_cfg.effective_instance_id();
        if !qbit_cfg.hook_enabled {
            return Err(MonarrError::Policy(format!(
                "unauthorized: AutoRun webhook is disabled for instance '{canonical_id}'"
            )));
        }
        let secret_path = Self::resolve_qbit_hook_secret_path(&cfg_snap, &qbit_cfg)
            .map_err(|e| MonarrError::Policy(format!("unauthorized: {e}")))?;
        let secret = monarr_clients::qbit_hook::read_hook_secret_file(&secret_path)
            .map_err(|e| MonarrError::Policy(format!("unauthorized: {e}")))?;
        let now_secs = chrono::Utc::now().timestamp();
        monarr_clients::qbit_hook::verify_hook_signature(
            secret.expose_secret().as_bytes(),
            timestamp,
            signature,
            raw_body,
            now_secs,
            monarr_clients::qbit_hook::DEFAULT_HOOK_REPLAY_WINDOW_SECS,
        )
        .map_err(|e| MonarrError::Policy(format!("unauthorized: {e}")))?;

        let payload: monarr_clients::qbit_hook::QbitHookPayload = serde_json::from_slice(raw_body)
            .map_err(|e| MonarrError::Parse(format!("invalid qbit hook JSON payload: {e}")))?;
        let payload_inst = payload.instance_id.trim();
        if !payload_inst.is_empty() && !payload_inst.eq_ignore_ascii_case(&canonical_id) {
            return Err(MonarrError::Policy(
                "unauthorized: qbit hook payload instance_id mismatch".into(),
            ));
        }
        let event = payload.event.trim().to_ascii_lowercase();
        if !matches!(event.as_str(), "finished" | "added") {
            return Err(MonarrError::Parse(format!(
                "invalid qbit hook event '{event}'; expected 'finished' or 'added'"
            )));
        }
        let torrent_id = payload.torrent_id.trim().to_string();
        if torrent_id.is_empty() || torrent_id.chars().any(char::is_control) {
            return Err(MonarrError::Parse(
                "invalid or empty torrent_id in qbit hook payload".into(),
            ));
        }

        let synced = match self.transfers.qbit_backend(Some(&canonical_id)).await {
            Ok(qb) => match qb.sync_maindata_detailed().await {
                Ok(_) => {
                    self.globe_inputs_cache.invalidate();
                    true
                }
                Err(e) => {
                    warn!(instance = %canonical_id, event = %event, torrent_id = %torrent_id, error = %e, "qbit hook immediate sync_maindata_detailed failed");
                    false
                }
            },
            Err(_) => false,
        };

        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        {
            let mut map = self
                .qbit_hook_telemetry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(canonical_id.to_ascii_lowercase()).or_default();
            entry.last_hook_at = Some(chrono::Utc::now().to_rfc3339());
            entry.last_hook_latency_ms = Some(latency_ms);
            entry.last_event = Some(event.clone());
            entry.last_torrent_id = Some(torrent_id.clone());
            entry.total_hooks = entry.total_hooks.saturating_add(1);
        }

        Ok(json!({
            "accepted": true,
            "instance_id": canonical_id,
            "event": event,
            "torrent_id": torrent_id,
            "category": payload.category,
            "synced": synced,
            "latency_ms": latency_ms,
        }))
    }

    /// Scope both the undo record and live settings to the configured client.
    /// An instance name can be reused. Never persist its raw URL or profile.
    #[cfg(feature = "bt-external")]
    pub(super) fn qbit_tuner_key(cfg: &monarr_core::config::QbittorrentConfig) -> String {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        let id = cfg.effective_instance_id().to_ascii_lowercase();
        for field in [
            id.as_str(),
            cfg.url.trim_end_matches('/'),
            cfg.profile_dir.as_deref().unwrap_or_default(),
        ] {
            digest.update(&(field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        format!(
            "qbit:tuner:undo:v1:{}",
            hex::encode(digest.finish().as_ref())
        )
    }

    /// Called under the instance writer. A cancellation can happen at either
    /// database or network await. Always reconcile against the committed undo
    /// before returning status or permitting a new trial.
    #[cfg(feature = "bt-external")]
    pub(super) async fn load_qbit_tuner(
        &self,
        key: &str,
    ) -> Result<monarr_clients::qbit_tuner::QbitTuner> {
        let mut tuner = self
            .qbit_tuners
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or_else(|| {
                MonarrError::Policy("qBittorrent instance changed during tuner operation".into())
            })?;
        let saved = self
            .db
            .get_kv(key)
            .await?
            .filter(|value| !value.is_null())
            .map(serde_json::from_value::<monarr_clients::qbit_tuner::QbitTunerUndo>)
            .transpose()
            .map_err(|_| MonarrError::Policy("invalid qBittorrent tuner undo data".into()))?;
        if saved.as_ref() != tuner.undo_record() {
            if let Some(record) = saved {
                tuner.restore_undo(record)?;
            } else {
                // Clearing the journal committed just before interruption.
                let _ = tuner.force_rollback();
            }
        }
        Ok(tuner)
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_tuner_backend(
        &self,
        cfg: &monarr_core::config::QbittorrentConfig,
    ) -> Result<Arc<QbittorrentBackend>> {
        let qb = self
            .transfers
            .qbit_backend(Some(&cfg.effective_instance_id()))
            .await?;
        let snapshot = qb.snapshot().await;
        if snapshot.read_only || snapshot.url != cfg.url {
            return Err(MonarrError::Policy(
                "qBittorrent endpoint changed or is read-only, refusing tuner write".into(),
            ));
        }
        Ok(qb)
    }

    #[cfg(feature = "bt-external")]
    async fn patch_qbit_tuner(
        &self,
        key: &str,
        qb: &QbittorrentBackend,
        patch: &Value,
        prior_undo: Option<&monarr_clients::qbit_tuner::QbitTunerUndo>,
        apply_undo: Option<&monarr_clients::qbit_tuner::QbitTunerUndo>,
    ) -> Result<Option<monarr_core::QbitSafePreferences>> {
        let undo = apply_undo
            .or(prior_undo)
            .ok_or_else(|| MonarrError::Internal("missing tuner undo data".into()))?;
        let mut verifier = self
            .qbit_tuners
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or_else(|| MonarrError::Policy("qBittorrent instance changed".into()))?;
        verifier.restore_undo(undo.clone())?;
        // Telemetry, evaluation and the journal write can outlive our first
        // preferences read. Compare only the affected dials, including both
        // coupled watermarks. The WebAPI has no atomic compare-and-set.
        if apply_undo.is_some() {
            let original = verifier
                .force_rollback()
                .ok_or_else(|| MonarrError::Internal("missing tuner baseline".into()))?;
            self.db.set_kv(key, &json!(undo)).await?;
            // Only the exact original values authorize a new trial. Even a
            // value matching the proposal may be an independent manual edit.
            let checked = qb.get_safe_preferences().await.and_then(|prefs| {
                if monarr_clients::qbit_tuner::matches_tuner_patch(&prefs, &original) {
                    Ok(())
                } else {
                    Err(MonarrError::Policy(
                        "tuned preferences changed before apply".into(),
                    ))
                }
            });
            if let Err(err) = checked {
                // No POST was attempted. Retire this intent so a later
                // recovery cannot undo the administrator's change.
                self.db.set_kv(key, &json!(prior_undo)).await?;
                return Err(err);
            }
        } else {
            let prefs = qb.get_safe_preferences().await?;
            let Some(approved) = verifier.checked_rollback(&prefs)? else {
                // The original values were restored between the two reads.
                return Ok(None);
            };
            if &approved != patch {
                return Err(MonarrError::Policy(
                    "tuner rollback does not match journal".into(),
                ));
            }
        }
        // The journal alone cannot distinguish a pending rollback from a
        // confirmed trial in the running process. Suspend that trial before
        // either POST. Only the caller can publish the staged state after
        // verification and any required database update have succeeded.
        self.qbit_tuners
            .lock()
            .await
            .get_mut(key)
            .ok_or_else(|| MonarrError::Policy("qBittorrent instance changed".into()))?
            .restore_undo(undo.clone())?;
        let updated = qb.patch_safe_preferences(patch).await?;
        if !monarr_clients::qbit_tuner::matches_tuner_patch(&updated, patch) {
            return Err(MonarrError::Policy(
                "qBittorrent did not confirm the tuner patch".into(),
            ));
        }
        Ok(Some(updated))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn qbit_preference_writer(
        &self,
        cfg: &monarr_core::config::QbittorrentConfig,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let control = self
            .qbit_tuners
            .lock()
            .await
            .entry(Self::qbit_tuner_key(cfg))
            .or_insert_with(|| Self::default_qbit_tuner_for_cfg(cfg))
            .control_lock();
        control.lock_owned().await
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_tuner_control(
        &self,
        instance_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let action = req
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'action' in qbit_tuner_control".into()))?;
        let (cfg_snap, qbit_cfg) = self.find_qbit_config_with_root(instance_id).await?;
        Self::ensure_qbit_cfg_writable(&qbit_cfg, "qbit_tuner_control")?;
        if req.get("dry_run").is_some_and(|v| !v.is_boolean()) {
            return Err(MonarrError::Parse("dry_run must be a boolean".into()));
        }
        let req_dry_run = req.get("dry_run").and_then(Value::as_bool);
        if !matches!(
            (action.as_str(), req_dry_run),
            ("step" | "apply" | "rollback" | "abandon", Some(true))
        ) {
            self.ensure_mutations_allowed("qbit_tuner_control").await?;
        }
        let canonical_id = qbit_cfg.effective_instance_id();
        let key = Self::qbit_tuner_key(&qbit_cfg);

        use monarr_clients::qbit_tuner::{matches_tuner_patch, QbitTunerTelemetry};

        let _serial = self.qbit_preference_writer(&qbit_cfg).await;
        let _routes = self.bt_external_backends.read().await;
        let mut tuner = self.load_qbit_tuner(&key).await?;
        let prior_undo = tuner.undo_record().cloned();
        let preview = req_dry_run == Some(true) || tuner.config().dry_run;

        // Stage state changes separately so a failed HTTP call cannot discard
        // a live rollback. Only this instance is locked during network I/O.
        let response = match action.as_str() {
            "enable" | "disable" | "set_dry_run" => {
                let mut next = tuner.config().clone();
                match action.as_str() {
                    "enable" => {
                        next.enabled = true;
                        if let Some(dr) = req_dry_run {
                            next.dry_run = dr;
                        }
                        if let Some(g) = req.get("gamma").and_then(Value::as_f64) {
                            next.gamma = g;
                        }
                        if let Some(m) = req.get("keep_margin").and_then(Value::as_f64) {
                            next.keep_margin = m;
                        }
                        if let Some(w) = req.get("trial_window_secs").and_then(Value::as_u64) {
                            next.trial_window_secs = w;
                        }
                        if let Some(rss) = req.get("max_rss_bytes").and_then(Value::as_u64) {
                            next.max_rss_bytes = Some(rss);
                        }
                    }
                    "disable" => next.enabled = false,
                    _ => next.dry_run = req_dry_run.ok_or_else(|| {
                        MonarrError::Parse("set_dry_run requires boolean 'dry_run'".into())
                    })?,
                }
                tuner.update_config(next);
                json!({
                    "ok": true, "instance_id": canonical_id, "action": action,
                    "status": tuner.status(),
                })
            }
            "step" | "apply" => {
                if tuner.status().recovery_required {
                    return Err(MonarrError::Policy(
                        "an interrupted tuner trial requires rollback or abandon before further tuning".into(),
                    ));
                }
                if !tuner.config().enabled {
                    return Ok(json!({
                        "ok": false, "instance_id": canonical_id, "action": action,
                        "applied": false, "reason": "tuner disabled", "status": tuner.status(),
                    }));
                }
                let qb = self.qbit_tuner_backend(&qbit_cfg).await?;
                let prefs = qb.get_safe_preferences().await?;
                let active = tuner.status().active_trial;
                if let Some(trial) = active.as_ref() {
                    if !trial.dry_run && !matches_tuner_patch(&prefs, &trial.patch) {
                        return Err(MonarrError::Policy(
                            "tuned preferences changed, refusing to overwrite them".into(),
                        ));
                    }
                    if action == "apply" {
                        // An existing live proposal has already been sent by step/apply.
                        return Ok(json!({
                            "ok": true, "instance_id": canonical_id, "action": action,
                            "dry_run": preview, "applied": false, "patch": trial.patch,
                            "already_applied": !trial.dry_run, "status": tuner.status(),
                        }));
                    }
                }
                let fresh = qb.sync_freshness().await.state == monarr_core::QbitSyncStateKind::Fresh;
                let srv = qb.cached_server_state().await;
                let rss = tokio::task::spawn_blocking({
                    let cfg_c = cfg_snap.clone();
                    let qb_c = qbit_cfg.clone();
                    move || Self::read_managed_rss_for_cfg(&cfg_c, &qb_c)
                })
                .await
                .unwrap_or(None);
                let mut telem = QbitTunerTelemetry::from_server_state(&srv, rss);
                telem.stale_or_paused |= !fresh;
                let (proposal, evaluation, patch) = if active.is_some() {
                    let evaluation = tuner.evaluate_active_trial(&telem);
                    let patch = evaluation.rollback_patch.clone();
                    (None, Some(evaluation), patch)
                } else {
                    let proposal = tuner.propose_trial(&prefs, &telem)?;
                    let patch = proposal.as_ref().map(|p| p.patch.clone());
                    (proposal, None, patch)
                };
                if action == "apply" && !preview {
                    if let Some(expected) = req.get("expected_patch") {
                        let expected_current = req.get("expected_current");
                        let proposed_current = proposal.as_ref().map(|p| json!(p.rollback_snapshot));
                        if patch.is_none() || expected != &json!(patch)
                            || proposed_current.is_none()
                            || expected_current != proposed_current.as_ref()
                        {
                            return Err(MonarrError::Policy(
                                "Tuner proposal changed since review. Preview again.".into(),
                            ));
                        }
                    }
                }
                if action == "apply" && patch.is_none() {
                    return Ok(json!({
                        "ok": false, "dry_run": preview, "applied": false,
                        "instance_id": canonical_id, "action": action,
                        "reason": "no eligible dial or insufficient baseline telemetry",
                        "status": tuner.status(),
                    }));
                }
                if preview && (action == "apply" || req_dry_run == Some(true)
                    || active.as_ref().is_some_and(|t| !t.dry_run)) {
                    // A preview must not consume or create an active live trial.
                    let status = self.qbit_tuners.lock().await.get(&key).map(|t| t.status());
                    return Ok(json!({
                        "ok": true, "instance_id": canonical_id, "action": action,
                        "dry_run": true, "applied": false, "patch": patch,
                        "proposal": proposal, "evaluation": evaluation, "status": status,
                    }));
                }
                let updated = if let Some(patch) = patch.as_ref().filter(|_| !preview) {
                    self.patch_qbit_tuner(&key, &qb, patch, prior_undo.as_ref(), tuner.undo_record())
                        .await?
                } else {
                    None
                };
                if action == "apply" {
                    json!({
                        "ok": true, "instance_id": canonical_id, "action": action,
                        "dry_run": false, "applied": updated.is_some(), "patch": patch,
                        "preferences": updated, "status": tuner.status(),
                    })
                } else {
                    json!({
                        "ok": true, "instance_id": canonical_id, "action": action,
                        "dry_run": preview, "applied": updated.is_some(),
                        "proposal": proposal, "evaluation": evaluation, "status": tuner.status(),
                    })
                }
            }
            "abandon" => {
                let status = tuner.status();
                let pending = status.active_trial.is_some() || status.rollback_available;
                if !preview && pending {
                    // Explicitly discard the local trial and its undo record.
                    // Never send this patch to the client.
                    let _ = tuner.force_rollback();
                }
                json!({
                    "ok": true, "instance_id": canonical_id, "action": action,
                    "dry_run": preview, "applied": false, "abandoned": !preview && pending,
                    "status": tuner.status(),
                })
            }
            "rollback" => {
                let status = tuner.status();
                if preview {
                    return Ok(json!({
                        "ok": status.rollback_available, "dry_run": true, "applied": false,
                        "instance_id": canonical_id, "action": action,
                        "rollback_available": status.rollback_available, "status": status,
                    }));
                }
                let mut rollback_patch = None;
                if status.rollback_available {
                    let qb = self.qbit_tuner_backend(&qbit_cfg).await?;
                    let prefs = qb.get_safe_preferences().await?;
                    rollback_patch = tuner.checked_rollback(&prefs)?;
                    if let Some(patch) = rollback_patch.as_ref() {
                        if self.patch_qbit_tuner(&key, &qb, patch, prior_undo.as_ref(), None)
                            .await?
                            .is_none()
                        {
                            rollback_patch = None;
                        }
                    }
                }
                json!({
                    "ok": true, "instance_id": canonical_id, "action": action,
                    "dry_run": false, "applied": rollback_patch.is_some(),
                    "rollback_patch": rollback_patch, "status": tuner.status(),
                })
            }
            other => return Err(MonarrError::Parse(format!(
                "unknown qbit_tuner_control action '{other}'; expected enable, disable, set_dry_run, step, apply, rollback or abandon"
            ))),
        };
        if prior_undo.is_some() && tuner.undo_record().is_none() && !preview {
            // Only a confirmed restore, an already-restored client or an
            // explicit abandon can retire the durable rollback.
            self.db.set_kv(&key, &Value::Null).await?;
        }
        self.qbit_tuners.lock().await.insert(key, tuner);
        Ok(response)
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_transfer_set_comment(
        &self,
        hashes: &[String],
        comment: &str,
        instance_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("transfer_set_comment")
            .await?;
        let clean_hashes: Vec<String> = hashes
            .iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        if clean_hashes.is_empty() {
            return Err(MonarrError::Parse(
                "hashes cannot be empty for transfer_set_comment".into(),
            ));
        }
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_qbit_batch_targets_visible(&clean_hashes)
            .await?;
        let groups = self
            .checked_qbit_groups(&clean_hashes, instance_id, false)
            .await?;
        for (qb, _) in &groups {
            self.ensure_qbit_backend_writable(qb, "transfer_set_comment")
                .await?;
        }
        for (qb, group_hashes) in groups {
            qb.set_comment(&group_hashes, comment).await?;
        }
        Ok(json!({
            "ok": true,
            "hashes": clean_hashes,
            "comment": comment,
            "instance_id": instance_id,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_transfer_piece_availability(&self, info_hash: &str) -> Result<Value> {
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
        let availability = qb.piece_availability(info_hash).await?;
        Ok(json!({
            "info_hash": info_hash,
            "instance_id": qb.instance_id(),
            "count": availability.len(),
            "availability": availability,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_transfer_webseeds_mutate(
        &self,
        info_hash: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("transfer_webseeds_mutate")
            .await?;
        self.ensure_transfer_visible(info_hash).await?;
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        let owner = self.legacy_write_backend(info_hash).await?;
        let qb = self.qbit_for_owner(&owner).await?;
        self.ensure_qbit_backend_writable(&qb, "transfer_webseeds_mutate")
            .await?;

        let add: Vec<String> = req
            .get("add")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let remove: Vec<String> = req
            .get("remove")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let edit_pair: Option<(String, String)> =
            req.get("edit").and_then(Value::as_object).and_then(|obj| {
                let orig = obj
                    .get("orig")
                    .or_else(|| obj.get("orig_url"))
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                let next = obj
                    .get("new")
                    .or_else(|| obj.get("new_url"))
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                (!orig.is_empty() && !next.is_empty()).then_some((orig, next))
            });

        if add.is_empty() && remove.is_empty() && edit_pair.is_none() {
            return Err(MonarrError::Parse(
                "transfer_webseeds_mutate requires at least one of 'add', 'remove', or 'edit'"
                    .into(),
            ));
        }

        if !add.is_empty() {
            qb.add_web_seeds(info_hash, &add).await?;
        }
        if !remove.is_empty() {
            qb.remove_web_seeds(info_hash, &remove).await?;
        }
        let mut edited = 0usize;
        if let Some((orig, next)) = edit_pair {
            qb.edit_web_seed(info_hash, &orig, &next).await?;
            edited = 1;
        }
        let webseeds = qb.webseeds_impl(info_hash).await.unwrap_or_default();
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "instance_id": qb.instance_id(),
            "added": add.len(),
            "removed": remove.len(),
            "edited": edited,
            "webseeds": webseeds,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_transfer_add_peers(
        &self,
        hashes: &[String],
        peers: &[String],
        instance_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("transfer_add_peers").await?;
        let clean_hashes: Vec<String> = hashes
            .iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        let clean_peers: Vec<String> = peers
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if clean_hashes.is_empty() || clean_peers.is_empty() {
            return Err(MonarrError::Parse(
                "hashes and peers cannot be empty for transfer_add_peers".into(),
            ));
        }
        let mut results = serde_json::Map::new();
        #[cfg(feature = "media-library")]
        let _publication = self.media.lock_transfer_publication().await;
        self.ensure_qbit_batch_targets_visible(&clean_hashes)
            .await?;
        let groups = self
            .checked_qbit_groups(&clean_hashes, instance_id, false)
            .await?;
        for (qb, _) in &groups {
            self.ensure_qbit_backend_writable(qb, "transfer_add_peers")
                .await?;
        }
        for (qb, group_hashes) in groups {
            let resp = qb.add_peers(&group_hashes, &clean_peers).await?;
            results.insert(qb.instance_id().to_string(), resp);
        }
        Ok(json!({
            "ok": true,
            "hashes": clean_hashes,
            "peers_count": clean_peers.len(),
            "results": results,
        }))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_torrent_create(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let default_mode = if cfg!(feature = "maker") {
            "local"
        } else {
            "remote"
        };
        let mode = req
            .get("mode")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_mode.to_string());

        match mode.as_str() {
            "local" => {
                #[cfg(feature = "maker")]
                {
                    let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
                    let action = req
                        .get("action")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_else(|| "create".to_string());
                    let preflight_only = req
                        .get("preflight_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !dry_run && !preflight_only && action != "edit_preview" {
                        self.ensure_mutations_allowed("torrent_create").await?;
                    }
                    let (source_roots, output_roots, default_out_dir) = {
                        let cfg = self.config.read().await;
                        let mut src_roots = configured_download_roots_for_config(&cfg);
                        for p in cfg.storage.media_roots.iter().chain([
                            &cfg.media.tv_root,
                            &cfg.media.movie_root,
                            &cfg.media.music_root,
                            &cfg.media.book_root,
                        ]) {
                            if !p.as_os_str().is_empty() && !src_roots.contains(p) {
                                src_roots.push(p.clone());
                            }
                        }
                        let torrents_dir = cfg.general.data_dir.join("torrents");
                        let mut out_roots = vec![torrents_dir.clone()];
                        out_roots.extend(src_roots.iter().cloned());
                        (src_roots, out_roots, torrents_dir)
                    };
                    if matches!(action.as_str(), "edit" | "edit_preview") {
                        let raw_torrent_path = req
                            .get("torrent_path")
                            .or_else(|| req.get("source_path"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                MonarrError::Parse(
                                    "local torrent edit requires 'torrent_path' or 'source_path'"
                                        .into(),
                                )
                            })?;
                        let in_canon = validate_and_resolve_transfer_location(
                            raw_torrent_path,
                            &output_roots,
                        )?;
                        if !in_canon.is_file() {
                            return Err(MonarrError::NotFound(format!(
                                "torrent file '{}' does not exist",
                                in_canon.display()
                            )));
                        }
                        let raw_bytes = std::fs::read(&in_canon)?;
                        let trackers_opt: Option<Vec<String>> = req
                            .get("trackers")
                            .or_else(|| req.get("announce_urls"))
                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                        let announce_tiers: Option<Vec<Vec<String>>> = req
                            .get("announce_tiers")
                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                        let url_list: Option<Vec<String>> = req
                            .get("url_list")
                            .or_else(|| req.get("url_seeds"))
                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                        let edit_opts = monarr_maker::TorrentAnnounceEditOptions {
                            announce_urls: trackers_opt,
                            announce_tiers,
                            comment: req.get("comment").map(|v| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            }),
                            created_by: req.get("created_by").map(|v| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            }),
                            url_list,
                            set_private: req.get("private").and_then(Value::as_bool),
                            set_source_tag: req.get("source_tag").map(|v| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            }),
                            set_name: req
                                .get("name")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned),
                            set_entropy: None,
                            allow_infohash_change: req
                                .get("allow_infohash_change")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        };
                        if action == "edit_preview" || dry_run {
                            let preview =
                                monarr_maker::inspect_torrent_edit_diff(&raw_bytes, &edit_opts)?;
                            return Ok(json!({
                                "ok": true,
                                "mode": "local",
                                "action": "edit_preview",
                                "dry_run": true,
                                "torrent_path": in_canon,
                                "preview": preview,
                            }));
                        }
                        let out_path = if let Some(raw_out) = req
                            .get("output_path")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let resolved =
                                validate_and_resolve_transfer_location(raw_out, &output_roots)?;
                            if !resolved
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
                            {
                                return Err(MonarrError::Policy(
                                    "output_path must end with '.torrent'".into(),
                                ));
                            }
                            resolved
                        } else {
                            in_canon.clone()
                        };
                        let edited = monarr_maker::edit_torrent_announce(&raw_bytes, &edit_opts)?;
                        Self::write_private_file_0600(&out_path, &edited.bytes, false)?;
                        return Ok(json!({
                            "ok": true,
                            "mode": "local",
                            "action": "edit",
                            "dry_run": false,
                            "output_path": out_path,
                            "info_bytes_preserved": edited.info_bytes_preserved,
                            "infohash_changed": edited.infohash_changed,
                            "changed_info_keys": edited.changed_info_keys,
                            "original_info_hash_v1": edited.original_info_hash_v1_hex,
                            "new_info_hash_v1": edited.new_info_hash_v1_hex,
                            "original_info_hash_v2": edited.original_info_hash_v2_hex,
                            "new_info_hash_v2": edited.new_info_hash_v2_hex,
                        }));
                    }
                    let raw_source = req
                        .get("source_path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            MonarrError::Parse("torrent_create requires 'source_path'".into())
                        })?;
                    let src_canon =
                        validate_and_resolve_transfer_location(raw_source, &source_roots)?;
                    if !src_canon.exists() {
                        return Err(MonarrError::NotFound(format!(
                            "source_path '{}' does not exist",
                            src_canon.display()
                        )));
                    }

                    let trackers: Vec<String> = req
                        .get("trackers")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let maker_cfg = self.config.read().await.maker.clone();
                    let default_created_by = if maker_cfg.created_by.trim().is_empty() {
                        format!("Monarr/{}", env!("CARGO_PKG_VERSION"))
                    } else {
                        maker_cfg.created_by.trim().to_string()
                    };
                    let created_by = req
                        .get("created_by")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or(default_created_by);
                    let private = req
                        .get("private")
                        .and_then(Value::as_bool)
                        .unwrap_or(maker_cfg.default_private);
                    let piece_size = req.get("piece_size").and_then(Value::as_u64);
                    let comment = req
                        .get("comment")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let source_tag = req
                        .get("source_tag")
                        .or_else(|| req.get("source"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let run_btn_preflight = req
                        .get("btn_preflight")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let is_season_pack = req
                        .get("is_season_pack")
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| src_canon.is_dir());
                    let release_name = req
                        .get("release_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| {
                            let name = src_canon
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "release".into());
                            if src_canon.is_file() {
                                src_canon
                                    .file_stem()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or(name)
                            } else {
                                name
                            }
                        });

                    let btn_report = if run_btn_preflight {
                        let p = src_canon.clone();
                        let rn = release_name.clone();
                        let rep = tokio::task::spawn_blocking(move || {
                            monarr_maker::validate_btn_upload_preflight(&p, &rn, is_season_pack)
                        })
                        .await
                        .map_err(|e| {
                            MonarrError::Internal(format!("btn preflight task failed: {e}"))
                        })??;
                        Some(rep)
                    } else {
                        None
                    };

                    if let Some(ref rep) = btn_report {
                        if !rep.ok {
                            if preflight_only || dry_run {
                                return Ok(json!({
                                    "ok": false,
                                    "mode": "local",
                                    "dry_run": true,
                                    "source_path": src_canon,
                                    "btn_preflight": rep,
                                }));
                            }
                            return Err(MonarrError::Policy(format!(
                                "BTN upload preflight failed: {}",
                                rep.errors.join("; ")
                            )));
                        }
                    }
                    if preflight_only {
                        return Ok(json!({
                            "ok": true,
                            "mode": "local",
                            "dry_run": true,
                            "source_path": src_canon,
                            "btn_preflight": btn_report,
                        }));
                    }

                    let out_path = if let Some(raw_out) = req
                        .get("output_path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let resolved =
                            validate_and_resolve_transfer_location(raw_out, &output_roots)?;
                        let is_torrent = resolved
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
                        if !is_torrent {
                            return Err(MonarrError::Policy(
                                "output_path must end with '.torrent'".into(),
                            ));
                        }
                        resolved
                    } else {
                        let base = src_canon
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "output".into());
                        default_out_dir.join(format!("{base}.torrent"))
                    };

                    // New UI requests never replace an existing torrent. Keep the API's
                    // established replacement behavior for older callers. The open below
                    // also enforces this if another writer wins the race after preview.
                    let create_new = req
                        .get("fail_if_exists")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if create_new && out_path.try_exists()? {
                        return Err(MonarrError::Policy(
                            "A torrent already exists here. Choose a different output file.".into(),
                        ));
                    }
                    if dry_run {
                        return Ok(json!({
                            "ok": true,
                            "mode": "local",
                            "dry_run": true,
                            "source_path": src_canon,
                            "output_path": out_path,
                            "private": private,
                            "piece_size": piece_size,
                            "source_tag": source_tag,
                            "tracker_count": trackers.len(),
                            "btn_preflight": btn_report,
                        }));
                    }

                    let is_btn = run_btn_preflight
                        || source_tag
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case("BTN"))
                        || trackers.iter().any(|u| {
                            url::Url::parse(u)
                                .ok()
                                .and_then(|p| {
                                    p.host_str()
                                        .map(monarr_core::is_immutable_btn_tracker_domain)
                                })
                                .unwrap_or(false)
                        });
                    let mut opts = if is_btn && private {
                        monarr_maker::MakeTorrentOptions::btn_preset(
                            src_canon.clone(),
                            trackers,
                            created_by.clone(),
                        )
                    } else {
                        monarr_maker::MakeTorrentOptions {
                            input_path: src_canon.clone(),
                            announce_urls: trackers,
                            private,
                            piece_length: piece_size,
                            source_tag,
                            entropy: None,
                            randomize_entropy: false,
                            comment: comment.clone(),
                            created_by: created_by.clone(),
                        }
                    };
                    if piece_size.is_some() {
                        opts.piece_length = piece_size;
                    }
                    if comment.is_some() {
                        opts.comment = comment;
                    }
                    let format_str = req
                        .get("format")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("v1")
                        .to_string();
                    let allow_bep52 = req
                        .get("allow_bep52_experimental")
                        .or_else(|| req.get("allow_bep52"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let _ = monarr_maker::parse_torrent_format(&format_str)?;

                    let out_c = out_path.clone();
                    let fmt_c = format_str.clone();
                    let built = tokio::task::spawn_blocking(move || -> Result<_> {
                        let built = monarr_maker::build_torrent_with_format(
                            opts,
                            &fmt_c,
                            allow_bep52,
                            true,
                        )?;
                        Self::write_private_file_0600(&out_c, &built.bytes, create_new)?;
                        Ok(built)
                    })
                    .await
                    .map_err(|e| {
                        MonarrError::Internal(format!("make torrent task failed: {e}"))
                    })??;

                    Ok(json!({
                        "ok": true,
                        "mode": "local",
                        "dry_run": false,
                        "source_path": src_canon,
                        "output_path": out_path,
                        "protocol_version": format!("{:?}", built.metainfo.protocol_version).to_ascii_lowercase(),
                        "info_hash_v1": built.metainfo.info_hash_v1_hex,
                        "info_hash_v2": built.metainfo.info_hash_v2_hex,
                        "piece_length": built.metainfo.piece_length,
                        "pieces": built.metainfo.pieces_v1.len(),
                        "private": built.metainfo.is_private,
                        "total_size": built.metainfo.total_size,
                        "btn_preflight": btn_report,
                    }))
                }
                #[cfg(not(feature = "maker"))]
                {
                    let _ = req;
                    Err(MonarrError::ModuleUnavailable(
                        "maker feature is not compiled in this binary".into(),
                    ))
                }
            }
            "remote" => {
                let inst = req
                    .get("instance_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let qb = self.transfers.qbit_backend(inst).await?;
                let sub_action = req
                    .get("action")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                if sub_action.as_deref() == Some("status") {
                    let task_id = req
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let tasks = qb.creator_status(task_id).await?;
                    return Ok(json!({
                        "ok": true,
                        "mode": "remote",
                        "instance_id": qb.instance_id(),
                        "tasks": tasks,
                    }));
                }
                self.ensure_mutations_allowed("torrent_create").await?;
                self.ensure_qbit_backend_writable(&qb, "torrent_create")
                    .await?;
                if sub_action.as_deref() == Some("delete") {
                    let task_id = req
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            MonarrError::Parse(
                                "remote torrent_create delete requires 'task_id'".into(),
                            )
                        })?;
                    qb.creator_delete_task(task_id).await?;
                    return Ok(json!({
                        "ok": true,
                        "mode": "remote",
                        "instance_id": qb.instance_id(),
                        "deleted_task_id": task_id,
                    }));
                }

                let source_path = req
                    .get("source_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MonarrError::Parse("torrent_create requires 'source_path'".into())
                    })?
                    .to_string();
                let creator_req = monarr_core::QbitTorrentCreatorRequest {
                    source_path,
                    torrent_file_path: req
                        .get("output_path")
                        .or_else(|| req.get("torrent_file_path"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    format: req
                        .get("format")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    piece_size: req.get("piece_size").and_then(Value::as_u64),
                    private: req.get("private").and_then(Value::as_bool),
                    start_seeding: req.get("start_seeding").and_then(Value::as_bool),
                    comment: req
                        .get("comment")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    source: req
                        .get("source_tag")
                        .or_else(|| req.get("source"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    trackers: req
                        .get("trackers")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default(),
                    url_seeds: req
                        .get("url_seeds")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default(),
                    optimize_alignment: req.get("optimize_alignment").and_then(Value::as_bool),
                    padded_file_size_limit: req
                        .get("padded_file_size_limit")
                        .and_then(Value::as_i64),
                };
                let task_id = qb.creator_add_task(&creator_req).await?;
                let status = qb.creator_status(Some(&task_id)).await.ok();
                Ok(json!({
                    "ok": true,
                    "mode": "remote",
                    "instance_id": qb.instance_id(),
                    "task_id": task_id,
                    "status": status,
                }))
            }
            other => Err(MonarrError::Parse(format!(
                "invalid torrent_create mode '{other}'; expected 'local' or 'remote'"
            ))),
        }
    }
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
impl MonarrRuntime {
    pub(super) async fn load_globe_inputs_swr(
        &self,
    ) -> (
        Vec<monarr_core::TorrentPeerBatch>,
        Vec<monarr_core::ClientVersionInfo>,
    ) {
        match self.globe_inputs_cache.lookup() {
            GlobeInputsLookup::Fresh(batches, clients) => (batches, clients),
            GlobeInputsLookup::Stale(batches, clients) => {
                if let Some(guard) = self.globe_inputs_cache.try_claim_refresh() {
                    let cache = Arc::clone(&self.globe_inputs_cache);
                    let transfers = self.transfers.clone();
                    let cancel = self.core_cancel.child_token();
                    tokio::spawn(async move {
                        let _inflight = guard;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {}
                            _ = async {
                                let _refresh = cache.refresh_lock.lock().await;
                                let expected_gen = cache.current_gen();
                                let (batches_res, clients) = tokio::join!(
                                    transfers.list_all_peers(),
                                    transfers.client_versions(),
                                );
                                if let Ok(fresh_batches) = batches_res {
                                    cache.store_if_gen(expected_gen, fresh_batches, clients);
                                }
                            } => {}
                        }
                    });
                }
                (batches, clients)
            }
            GlobeInputsLookup::Miss => {
                let _refresh = self.globe_inputs_cache.refresh_lock.lock().await;
                match self.globe_inputs_cache.lookup() {
                    GlobeInputsLookup::Fresh(batches, clients)
                    | GlobeInputsLookup::Stale(batches, clients) => (batches, clients),
                    GlobeInputsLookup::Miss => {
                        let expected_gen = self.globe_inputs_cache.current_gen();
                        let (batches_res, clients) = tokio::join!(
                            self.transfers.list_all_peers(),
                            self.transfers.client_versions(),
                        );
                        match batches_res {
                            Ok(batches) => {
                                self.globe_inputs_cache.store_if_gen(
                                    expected_gen,
                                    batches.clone(),
                                    clients.clone(),
                                );
                                (batches, clients)
                            }
                            Err(_) => (Vec::new(), clients),
                        }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "media-subtitles")]
impl MonarrRuntime {
    pub(super) async fn resolve_season_episode_for_file(
        &self,
        item: &monarr_core::CatalogItem,
        mf: &monarr_db::MediaFileEntry,
    ) -> (Option<i32>, Option<i32>) {
        if item.kind != MediaKind::Tv {
            return (None, None);
        }
        if let Some(details) = self.db.get_media_file_details(&mf.id).await.ok().flatten() {
            if !details.node_ids.is_empty() {
                if let Ok(nodes) = self.db.list_catalog_nodes(&item.id).await {
                    if let Some(ep) = nodes.into_iter().find(|n| details.node_ids.contains(&n.id)) {
                        let s = ep
                            .domain_meta
                            .get("season_number")
                            .and_then(Value::as_i64)
                            .map(|v| v as i32)
                            .or(ep.secondary_index);
                        let e = ep
                            .domain_meta
                            .get("episode_number")
                            .and_then(Value::as_i64)
                            .map(|v| v as i32)
                            .or(ep.index_number);
                        if s.is_some() || e.is_some() {
                            return (s, e);
                        }
                    }
                }
            }
        }
        if let Some(stem) = mf.path.file_stem().and_then(|s| s.to_str()) {
            let parsed = monarr_scoring::parse_episode_title(stem);
            if !parsed.season_numbers.is_empty() || !parsed.episode_numbers.is_empty() {
                return (
                    parsed.season_numbers.first().copied(),
                    parsed.episode_numbers.first().copied(),
                );
            }
        }
        (None, None)
    }

    pub(super) async fn compute_wanted_subtitle_records_db(
        &self,
        kind_filter: Option<MediaKind>,
    ) -> Result<Vec<WantedSubtitleRecord>> {
        if kind_filter.is_some_and(MediaKind::is_restricted) {
            return Ok(Vec::new());
        }
        struct WantedCatalogInfo {
            rank: usize,
            title: String,
            kind: MediaKind,
            profile_idx: usize,
        }

        struct WantedFileRawRow {
            id: String,
            catalog_item_id: String,
            path: String,
            quality_label: String,
            sub_tracks_json: Option<String>,
            audio_langs_json: Option<String>,
            node_ids_json: String,
        }

        fn parse_utc_rfc3339(raw: &str) -> chrono::DateTime<chrono::Utc> {
            chrono::DateTime::parse_from_rfc3339(raw)
                .map(|d| d.with_timezone(&chrono::Utc))
                .unwrap_or_else(|_| chrono::Utc::now())
        }

        const WANTED_CHUNK: i64 = 1_000;

        struct RawSubtitleProfileRow {
            id: String,
            name: String,
            is_default: bool,
            items_json: String,
            cutoff_lang: Option<String>,
            min_score_episode: i32,
            min_score_movie: i32,
            upgrade_enabled: bool,
            upgrade_min_delta: i32,
            upgrade_days_limit: i32,
            auto_sync_enabled: bool,
            must_contain_json: String,
            must_not_contain_json: String,
            created_at: String,
            updated_at: String,
        }

        struct RawSubtitleTrackRow {
            rowid: i64,
            id: String,
            media_file_id: String,
            catalog_item_id: String,
            language: String,
            forced: bool,
            hearing_impaired: bool,
            provider: Option<String>,
            score: Option<i32>,
            hash_matched: bool,
            synced: bool,
            created_at: String,
        }

        let (profiles, profiles_by_id, bindings) = self
            .db
            .with_conn_map(
                |conn| {
                    let mut raw_profiles: Vec<RawSubtitleProfileRow> = Vec::new();
                    {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT id, name, is_default, items_json, cutoff_lang, min_score_episode,
                                        min_score_movie, upgrade_enabled, upgrade_min_delta, upgrade_days_limit,
                                        auto_sync_enabled, must_contain_json, must_not_contain_json,
                                        created_at, updated_at
                                 FROM subtitle_language_profiles
                                 ORDER BY is_default DESC, created_at ASC",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([], |row| {
                                Ok(RawSubtitleProfileRow {
                                    id: row.get(0)?,
                                    name: row.get(1)?,
                                    is_default: row.get::<_, i64>(2)? != 0,
                                    items_json: row.get(3)?,
                                    cutoff_lang: row.get(4)?,
                                    min_score_episode: row.get(5)?,
                                    min_score_movie: row.get(6)?,
                                    upgrade_enabled: row.get::<_, i64>(7)? != 0,
                                    upgrade_min_delta: row.get(8)?,
                                    upgrade_days_limit: row.get(9)?,
                                    auto_sync_enabled: row.get::<_, i64>(10)? != 0,
                                    must_contain_json: row.get(11)?,
                                    must_not_contain_json: row.get(12)?,
                                    created_at: row.get(13)?,
                                    updated_at: row.get(14)?,
                                })
                            })
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            raw_profiles
                                .push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    }
                    if raw_profiles.is_empty() {
                        return Ok((raw_profiles, Vec::new()));
                    }
                    let mut raw_bindings: Vec<(String, Option<String>, bool)> = Vec::new();
                    {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT catalog_item_id, profile_id, disabled FROM item_subtitle_profiles",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, Option<String>>(1)?,
                                    r.get::<_, i64>(2)? != 0,
                                ))
                            })
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            raw_bindings
                                .push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    }
                    Ok((raw_profiles, raw_bindings))
                },
                |(raw_profiles, raw_bindings)| {
                    let mut profiles: Vec<monarr_postprocess::SubtitleLanguageProfile> =
                        Vec::with_capacity(raw_profiles.len());
                    let mut profiles_by_id: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::with_capacity(raw_profiles.len());
                    for raw in raw_profiles {
                        let items: Vec<monarr_postprocess::LanguageProfileItem> =
                            serde_json::from_str(&raw.items_json).unwrap_or_default();
                        let only_forced = !items.is_empty() && items.iter().all(|i| i.forced);
                        let p = monarr_postprocess::SubtitleLanguageProfile {
                            id: raw.id,
                            name: raw.name,
                            is_default: raw.is_default,
                            items,
                            cutoff_lang: raw.cutoff_lang,
                            only_forced,
                            min_score_episode: raw.min_score_episode,
                            min_score_movie: raw.min_score_movie,
                            upgrade_enabled: raw.upgrade_enabled,
                            upgrade_min_delta: raw.upgrade_min_delta,
                            upgrade_days_limit: raw.upgrade_days_limit,
                            auto_sync_enabled: raw.auto_sync_enabled,
                            must_contain: serde_json::from_str(&raw.must_contain_json)
                                .unwrap_or_default(),
                            must_not_contain: serde_json::from_str(&raw.must_not_contain_json)
                                .unwrap_or_default(),
                            created_at: parse_utc_rfc3339(&raw.created_at),
                            updated_at: parse_utc_rfc3339(&raw.updated_at),
                        };
                        let idx = profiles.len();
                        profiles_by_id.insert(p.id.clone(), idx);
                        profiles.push(p);
                    }
                    let mut bindings: std::collections::HashMap<String, (Option<String>, bool)> =
                        std::collections::HashMap::with_capacity(raw_bindings.len());
                    for (cid, pid, dis) in raw_bindings {
                        bindings.insert(cid, (pid, dis));
                    }
                    Ok((profiles, profiles_by_id, bindings))
                },
            )
            .await?;
        if profiles.is_empty() {
            return Ok(Vec::new());
        }
        let default_profile_idx = profiles.iter().position(|p| p.is_default);

        let catalog_map = self
            .db
            .with_conn_map(
                move |conn| {
                    let sql = if kind_filter.is_some() {
                        "SELECT id, kind, title FROM catalog_items
                         WHERE kind = ?1 AND NOT monarr_restricted_kind(kind)
                         ORDER BY title ASC, id ASC"
                    } else {
                        "SELECT id, kind, title FROM catalog_items
                         WHERE NOT monarr_restricted_kind(kind)
                         ORDER BY title ASC, id ASC"
                    };
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mapper = |r: &monarr_db::rusqlite::Row<'_>| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    };
                    let rows = if let Some(k) = kind_filter {
                        stmt.query_map(monarr_db::rusqlite::params![k.as_str()], mapper)
                    } else {
                        stmt.query_map([], mapper)
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut raw = Vec::new();
                    for r in rows {
                        raw.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(raw)
                },
                move |raw_catalog| {
                    let mut catalog_map: std::collections::HashMap<String, WantedCatalogInfo> =
                        std::collections::HashMap::with_capacity(raw_catalog.len());
                    for (rank, (cid, kind_s, title)) in raw_catalog.into_iter().enumerate() {
                        let Some(profile_idx) = (match bindings.get(&cid) {
                            Some((_, true)) => continue,
                            Some((Some(pid), false)) => profiles_by_id.get(pid).copied(),
                            _ => default_profile_idx,
                        }) else {
                            continue;
                        };
                        let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
                        if kind.is_restricted() {
                            continue;
                        }
                        catalog_map.insert(
                            cid,
                            WantedCatalogInfo {
                                rank,
                                title,
                                kind,
                                profile_idx,
                            },
                        );
                    }
                    Ok(catalog_map)
                },
            )
            .await?;
        if catalog_map.is_empty() {
            return Ok(Vec::new());
        }

        let need_episode_coords = catalog_map
            .values()
            .any(|c| matches!(c.kind, MediaKind::Tv | MediaKind::ChannelFeed));
        let (ep_by_node_id, ep_by_file_id) = if need_episode_coords {
            self.db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT id, index_number, secondary_index,
                                    json_extract(domain_meta_json, '$.episode_file_id')
                             FROM catalog_nodes
                             WHERE node_kind = 'episode'",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<i32>>(1)?,
                                r.get::<_, Option<i32>>(2)?,
                                r.get::<_, Option<String>>(3)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut by_node = std::collections::HashMap::new();
                    let mut by_file = std::collections::HashMap::new();
                    for row in rows {
                        let (nid, s, e, fid_opt) =
                            row.map_err(|err| MonarrError::Database(err.to_string()))?;
                        let coords = (s, e);
                        by_node.insert(nid, coords);
                        if let Some(fid) = fid_opt.filter(|v| !v.trim().is_empty()) {
                            by_file.insert(fid, coords);
                        }
                    }
                    Ok((by_node, by_file))
                })
                .await
                .unwrap_or_default()
        } else {
            (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            )
        };

        let mut tracks_by_file: std::collections::HashMap<
            String,
            Vec<monarr_postprocess::SubtitleTrackRow>,
        > = std::collections::HashMap::new();
        let mut track_cursor: Option<i64> = None;
        loop {
            let cur = track_cursor;
            let (batch_len, last_rowid, decoded) = self
                .db
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT rowid, id, media_file_id, catalog_item_id, language, forced,
                                        hearing_impaired, provider, score, hash_matched, synced, created_at
                                 FROM subtitle_tracks
                                 WHERE rowid > ?1
                                 ORDER BY rowid ASC
                                 LIMIT ?2",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT rowid, id, media_file_id, catalog_item_id, language, forced,
                                        hearing_impaired, provider, score, hash_matched, synced, created_at
                                 FROM subtitle_tracks
                                 ORDER BY rowid ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mapper = |r: &monarr_db::rusqlite::Row<'_>| {
                            Ok(RawSubtitleTrackRow {
                                rowid: r.get(0)?,
                                id: r.get(1)?,
                                media_file_id: r.get(2)?,
                                catalog_item_id: r.get(3)?,
                                language: r.get(4)?,
                                forced: r.get::<_, i64>(5)? != 0,
                                hearing_impaired: r.get::<_, i64>(6)? != 0,
                                provider: r.get(7)?,
                                score: r.get(8)?,
                                hash_matched: r.get::<_, i64>(9)? != 0,
                                synced: r.get::<_, i64>(10)? != 0,
                                created_at: r.get(11)?,
                            })
                        };
                        let rows = if let Some(last_rowid) = cur {
                            stmt.query_map(
                                monarr_db::rusqlite::params![last_rowid, WANTED_CHUNK],
                                mapper,
                            )
                        } else {
                            stmt.query_map(monarr_db::rusqlite::params![WANTED_CHUNK], mapper)
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut raw = Vec::new();
                        for r in rows {
                            raw.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                        Ok(raw)
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_rowid = raw.last().map(|r| r.rowid);
                        let mut out = Vec::with_capacity(batch_len);
                        for r in raw {
                            let created_at = parse_utc_rfc3339(&r.created_at);
                            out.push(monarr_postprocess::SubtitleTrackRow {
                                id: r.id,
                                media_file_id: r.media_file_id,
                                catalog_item_id: r.catalog_item_id,
                                path: String::new(),
                                language: r.language,
                                format: String::new(),
                                forced: r.forced,
                                hearing_impaired: r.hearing_impaired,
                                provider: r.provider,
                                provider_sub_id: None,
                                release_name: None,
                                score: r.score,
                                hash_matched: r.hash_matched,
                                synced: r.synced,
                                sync_engine: String::new(),
                                sync_offset_ms: None,
                                sync_error: None,
                                size_bytes: 0,
                                sha256: None,
                                created_at,
                                updated_at: created_at,
                            });
                        }
                        Ok((batch_len, last_rowid, out))
                    },
                )
                .await?;
            for t in decoded {
                if catalog_map.contains_key(&t.catalog_item_id) {
                    tracks_by_file
                        .entry(t.media_file_id.clone())
                        .or_default()
                        .push(t);
                }
            }
            if batch_len < WANTED_CHUNK as usize {
                break;
            }
            track_cursor = last_rowid;
        }

        macro_rules! wanted_media_files_sql {
            ($tail:literal) => {
                concat!(
                    "SELECT mf.id, mf.catalog_item_id, mf.path,
                            mf.quality_label,
                            CASE
                              WHEN mfd.mediainfo_json IS NOT NULL AND json_valid(mfd.mediainfo_json) = 1
                              THEN NULLIF(json_extract(mfd.mediainfo_json, '$.subtitle_tracks'), '[]')
                              ELSE NULL
                            END,
                            CASE
                              WHEN json_valid(mfd.mediainfo_json) = 1 THEN COALESCE(
                                NULLIF(json_extract(mfd.mediainfo_json, '$.audio_tracks'), '[]'),
                                NULLIF(json_extract(mfd.mediainfo_json, '$.audio_languages'), '[]'))
                              ELSE NULL
                            END,
                            COALESCE(mfd.node_ids_json, '[]')
                     ",
                    $tail
                )
            };
        }

        let mut files: Vec<WantedFileRawRow> = Vec::new();
        let mut file_cursor: Option<String> = None;
        loop {
            let cur = file_cursor.clone();
            let batch = self
                .db
                .with_conn(move |conn| {
                    let sql = match (kind_filter.is_some(), cur.is_some()) {
                        (true, true) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND ci.kind = ?1 AND NOT monarr_restricted_kind(ci.kind) AND mf.id > ?2
                             ORDER BY mf.id ASC
                             LIMIT ?3"
                        ),
                        (true, false) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND ci.kind = ?1 AND NOT monarr_restricted_kind(ci.kind)
                             ORDER BY mf.id ASC
                             LIMIT ?2"
                        ),
                        (false, true) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND NOT monarr_restricted_kind(ci.kind) AND mf.id > ?1
                             ORDER BY mf.id ASC
                             LIMIT ?2"
                        ),
                        (false, false) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND NOT monarr_restricted_kind(ci.kind)
                             ORDER BY mf.id ASC
                             LIMIT ?1"
                        ),
                    };
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mapper = |r: &monarr_db::rusqlite::Row<'_>| {
                        Ok(WantedFileRawRow {
                            id: r.get(0)?,
                            catalog_item_id: r.get(1)?,
                            path: r.get(2)?,
                            quality_label: r.get(3)?,
                            sub_tracks_json: r.get(4)?,
                            audio_langs_json: r.get(5)?,
                            node_ids_json: r.get(6)?,
                        })
                    };
                    let rows = match (kind_filter, cur) {
                        (Some(k), Some(last_id)) => stmt.query_map(
                            monarr_db::rusqlite::params![k.as_str(), last_id, WANTED_CHUNK],
                            mapper,
                        ),
                        (Some(k), None) => stmt.query_map(
                            monarr_db::rusqlite::params![k.as_str(), WANTED_CHUNK],
                            mapper,
                        ),
                        (None, Some(last_id)) => stmt
                            .query_map(monarr_db::rusqlite::params![last_id, WANTED_CHUNK], mapper),
                        (None, None) => {
                            stmt.query_map(monarr_db::rusqlite::params![WANTED_CHUNK], mapper)
                        }
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                })
                .await?;

            let batch_len = batch.len();
            let last_id = batch.last().map(|r| r.id.clone());
            for mf in batch {
                if catalog_map.contains_key(&mf.catalog_item_id) {
                    files.push(mf);
                }
            }
            if batch_len < WANTED_CHUNK as usize {
                break;
            }
            file_cursor = last_id;
        }

        let now = chrono::Utc::now();
        let mut kept: Vec<(usize, WantedSubtitleRecord)> = Vec::new();
        for mf in files {
            let Some(cat) = catalog_map.get(&mf.catalog_item_id) else {
                continue;
            };
            let profile = &profiles[cat.profile_idx];
            let is_movie = matches!(cat.kind, MediaKind::Movie);
            let db_tracks = tracks_by_file.get(&mf.id).map(Vec::as_slice).unwrap_or(&[]);
            // Consume DB-cached embedded tracks and audio languages only; never stat/probe disk per-file here.
            let embedded_tracks = monarr_postprocess::subtitles::parse_cached_embedded_tracks_json(
                mf.sub_tracks_json.as_deref(),
            );
            let audio_langs = monarr_postprocess::subtitle_coverage::cached_audio_languages(
                mf.audio_langs_json.as_deref(),
            );
            let raw_slots: Vec<monarr_postprocess::WantedLanguageSlot> =
                monarr_postprocess::evaluate_profile_for_file(
                    profile,
                    &audio_langs,
                    &embedded_tracks,
                    db_tracks,
                    is_movie,
                    now,
                )
                .into_iter()
                .filter(|s| s.needs_download || s.is_upgrade)
                .collect();
            let slots = monarr_postprocess::subtitle_module::dedupe_wanted_slots(raw_slots);
            let unsynced_tracks: Vec<String> = db_tracks
                .iter()
                .filter(|t| !t.synced)
                .map(|t| t.id.clone())
                .collect();
            if !slots.is_empty() || !unsynced_tracks.is_empty() {
                let path = std::path::PathBuf::from(&mf.path);
                let file_name = monarr_postprocess::subtitle_module::basename_str(&path);
                let (season, episode) =
                    if matches!(cat.kind, MediaKind::Tv | MediaKind::ChannelFeed) {
                        let from_file = ep_by_file_id.get(&mf.id).copied();
                        let from_nodes = if from_file.is_some() {
                            from_file
                        } else {
                            serde_json::from_str::<Vec<String>>(&mf.node_ids_json)
                                .ok()
                                .and_then(|ids| {
                                    ids.into_iter()
                                        .find_map(|nid| ep_by_node_id.get(&nid).copied())
                                })
                        };
                        let (mut s, mut e) = from_nodes.unwrap_or((None, None));
                        if s.is_none() || e.is_none() {
                            let (ps, pe) =
                                monarr_postprocess::subtitle_module::parse_season_episode_from_path(
                                    &path,
                                );
                            s = s.or(ps);
                            e = e.or(pe);
                        }
                        (s, e)
                    } else {
                        (None, None)
                    };
                let episode_code = match (season, episode) {
                    (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
                    _ => None,
                };
                kept.push((
                    cat.rank,
                    WantedSubtitleRecord {
                        catalog_item_id: mf.catalog_item_id,
                        title: cat.title.clone(),
                        kind: cat.kind,
                        media_file_id: mf.id,
                        path,
                        file_name,
                        episode_code,
                        season,
                        episode,
                        profile_id: profile.id.clone(),
                        quality_label: mf.quality_label,
                        language_flags: monarr_postprocess::subtitle_coverage::language_flags(
                            &audio_langs,
                            &embedded_tracks,
                            db_tracks,
                            &slots,
                        ),
                        missing_slots: slots,
                        unsynced_track_ids: unsynced_tracks,
                    },
                ));
            }
        }
        kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
        Ok(kept.into_iter().map(|(_, rec)| rec).collect())
    }

    async fn restricted_catalog_item_ids(&self) -> Result<std::collections::HashSet<String>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id FROM catalog_items WHERE monarr_restricted_kind(kind)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut ids = std::collections::HashSet::new();
                for r in rows {
                    ids.insert(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(ids)
            })
            .await
    }

    pub(super) async fn compute_wanted_subtitle_slots(&self, spec: &str) -> Result<Value> {
        let (base_spec, query_spec) = spec.split_once('?').unwrap_or((spec, ""));
        let kind_filter = base_spec
            .split_once(':')
            .and_then(|(_, k)| MediaKind::parse(k.trim()));
        let mut req_offset: Option<usize> = None;
        let mut req_limit: Option<usize> = None;
        if !query_spec.is_empty() {
            for pair in query_spec.split('&') {
                let Some((k, v)) = pair.split_once('=') else {
                    continue;
                };
                match k.trim() {
                    "offset" => {
                        if let Ok(n) = v.trim().parse::<usize>() {
                            req_offset = Some(n);
                        }
                    }
                    "limit" => {
                        if let Ok(n) = v.trim().parse::<usize>() {
                            req_limit = Some(n.clamp(1, 200));
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut all_wanted: Arc<Vec<WantedSubtitleRecord>> = if kind_filter
            .is_some_and(MediaKind::is_restricted)
        {
            Arc::new(Vec::new())
        } else if let Some(cached) = self.wanted_subtitles_cache.get_fresh(kind_filter) {
            cached
        } else {
            let _build_guard = self.wanted_subtitles_cache.build_lock.lock().await;
            if let Some(cached) = self.wanted_subtitles_cache.get_fresh(kind_filter) {
                cached
            } else {
                let expected_gen = self.wanted_subtitles_cache.current_gen();
                let built = Arc::new(self.compute_wanted_subtitle_records_db(kind_filter).await?);
                self.wanted_subtitles_cache.store_if_gen(
                    expected_gen,
                    kind_filter,
                    Arc::clone(&built),
                );
                built
            }
        };

        if !all_wanted.is_empty() {
            let restricted_ids = self.restricted_catalog_item_ids().await?;
            if all_wanted.iter().any(|rec| {
                rec.kind.is_restricted() || restricted_ids.contains(&rec.catalog_item_id)
            }) {
                all_wanted = Arc::new(
                    all_wanted
                        .iter()
                        .filter(|rec| {
                            !rec.kind.is_restricted()
                                && !restricted_ids.contains(&rec.catalog_item_id)
                        })
                        .cloned()
                        .collect(),
                );
                self.wanted_subtitles_cache.invalidate();
            }
        }

        let total = all_wanted.len();
        let is_paginated = req_offset.is_some() || req_limit.is_some();
        if is_paginated {
            let offset = req_offset.unwrap_or(0);
            let limit = req_limit.unwrap_or(50);
            let items: Vec<Value> = all_wanted
                .iter()
                .skip(offset)
                .take(limit)
                .map(WantedSubtitleRecord::to_json)
                .collect();
            Ok(json!({
                "item_id": spec,
                "wanted": true,
                "paginated": true,
                "total": total,
                "count": total,
                "offset": offset,
                "limit": limit,
                "items": items,
            }))
        } else {
            let items: Vec<Value> = all_wanted
                .iter()
                .map(WantedSubtitleRecord::to_json)
                .collect();
            Ok(json!({
                "item_id": spec,
                "wanted": true,
                "total": total,
                "count": total,
                "items": items,
            }))
        }
    }

    pub(super) async fn subtitles_handle_manual_upload(&self, req: &Value) -> Result<Value> {
        let mf_id = req
            .get("media_file_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'media_file_id'".into()))?;
        let mf = self
            .db
            .get_media_file(mf_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("media file '{mf_id}' not found")))?;
        self.ensure_item_mutations_allowed(&mf.catalog_item_id, "subtitles_manual_upload")
            .await?;

        let raw_bytes: Vec<u8> = if let Some(b64) =
            req.get("content_base64").and_then(Value::as_str)
        {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| MonarrError::Parse(format!("invalid subtitle content_base64: {e}")))?
        } else if let Some(text) = req.get("content").and_then(Value::as_str) {
            text.as_bytes().to_vec()
        } else {
            return Err(MonarrError::Parse(
                "manual_upload requires 'content' or 'content_base64'".into(),
            ));
        };
        let lang = req
            .get("language")
            .or_else(|| req.get("lang"))
            .and_then(Value::as_str)
            .unwrap_or("en");
        let forced = req.get("forced").and_then(Value::as_bool).unwrap_or(false);
        let hi = req
            .get("hearing_impaired")
            .or_else(|| req.get("hi"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (content, fmt, _) = monarr_postprocess::providers::extract_subtitle_payload(
            &raw_bytes,
            Some(lang),
            None,
            None,
        )
        .map_err(|e| MonarrError::Parse(format!("invalid subtitle payload: {e}")))?;
        let ext = req
            .get("format")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fmt.as_str());
        let video_stem = mf
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let parent = mf
            .path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let fname =
            monarr_postprocess::canonical_sidecar_filename(video_stem, lang, forced, hi, ext);
        let dest = parent.join(&fname);
        let written_path =
            monarr_postprocess::subtitles::create_sidecar_atomic(&mf.path, &dest, &content)?;
        let now = chrono::Utc::now();
        let track_id = format!("{mf_id}:{fname}");
        let row = monarr_postprocess::SubtitleTrackRow {
            id: track_id.clone(),
            media_file_id: mf.id.clone(),
            catalog_item_id: mf.catalog_item_id.clone(),
            path: written_path.to_string_lossy().to_string(),
            language: lang.trim().to_ascii_lowercase(),
            format: fmt.as_str().to_string(),
            forced,
            hearing_impaired: hi,
            provider: Some("manual_upload".into()),
            provider_sub_id: None,
            release_name: req
                .get("release_name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            score: Some(100),
            hash_matched: false,
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: content.len() as i64,
            sha256: Some(hex::encode(
                ring::digest::digest(&ring::digest::SHA256, content.as_bytes()).as_ref(),
            )),
            created_at: now,
            updated_at: now,
        };
        monarr_postprocess::providers::upsert_subtitle_track(&self.db, &row).await?;
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!("sh-up-{}-{}", track_id, now.timestamp_millis()),
                catalog_item_id: Some(mf.catalog_item_id),
                media_file_id: Some(mf.id),
                action: "manual_upload".into(),
                language: row.language.clone(),
                forced,
                hearing_impaired: hi,
                provider: Some("manual_upload".into()),
                provider_sub_id: None,
                score: Some(100),
                sync_engine: Some("none".into()),
                detail_json: json!({ "path": row.path, "size_bytes": content.len() }),
                created_at: now,
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn subtitles_unblock_download(&self, req: &Value) -> Result<Value> {
        use monarr_db::rusqlite::OptionalExtension;
        let id = req
            .get("block_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing subtitle block id".into()))?
            .to_owned();
        let key = id.clone();
        let (file_id, item_id, provider, sub_id, language) = self.db.with_conn(move |conn| {
            conn.query_row(
                "SELECT b.media_file_id, b.catalog_item_id, b.provider, b.provider_sub_id, b.language
                 FROM subtitle_blacklist b JOIN media_files f
                   ON f.id = b.media_file_id AND f.catalog_item_id = b.catalog_item_id
                 WHERE b.id = ?1",
                [key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                         r.get::<_, String>(3)?, r.get::<_, String>(4)?))
            ).optional().map_err(|e| MonarrError::Database(e.to_string()))
        }).await?.ok_or_else(|| MonarrError::NotFound("This download block no longer exists. Refresh the list.".into()))?;
        self.ensure_item_mutations_allowed(&item_id, "subtitles_unblock_track")
            .await?;
        // A later block of the same provider result has a new ID. An old
        // confirmation must never remove it, even when the file is unchanged.
        let keys = [
            id.clone(),
            file_id.clone(),
            item_id.clone(),
            provider.clone(),
            sub_id.clone(),
        ];
        let removed = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM subtitle_blacklist
                 WHERE id = ?1 AND media_file_id = ?2 AND catalog_item_id = ?3
                   AND provider = ?4 AND provider_sub_id = ?5
                   AND EXISTS (SELECT 1 FROM media_files WHERE id = ?2 AND catalog_item_id = ?3)",
                    keys,
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        if removed != 1 {
            return Err(MonarrError::Policy(
                "conflict: The subtitle block changed. Refresh the list.".into(),
            ));
        }
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!("sh-unblock-{id}"),
                catalog_item_id: Some(item_id),
                media_file_id: Some(file_id),
                action: "unblocked".into(),
                language,
                forced: false,
                hearing_impaired: false,
                provider: Some(provider),
                provider_sub_id: Some(sub_id),
                score: None,
                sync_engine: None,
                detail_json: json!({"block_id":id}),
                created_at: chrono::Utc::now(),
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({"unblocked":true, "block_id":id}))
    }

    pub(super) async fn subtitles_handle_blacklist_track(&self, req: &Value) -> Result<Value> {
        if req
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("unblock_track"))
        {
            return self.subtitles_unblock_download(req).await;
        }
        // This action filters future automatic downloads. File deletion has
        // a separate endpoint, confirmation and guarded job.
        let options = &req["options"];
        let expected = options.get("expected").or_else(|| req.get("expected"));
        let track_opt = if let Some(id) = req.get("track_id").or_else(|| req.get("id")) {
            let tid = id
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("invalid subtitle track id".into()))?;
            let track = monarr_postprocess::providers::get_subtitle_track(&self.db, tid)
                .await?
                .ok_or_else(|| {
                    MonarrError::NotFound(
                        "Subtitle track no longer exists. Refresh the list.".into(),
                    )
                })?;
            if let Some(expected) = expected {
                if expected["media_file_id"].as_str() != Some(track.media_file_id.as_str())
                    || expected["provider"].as_str().is_none()
                    || expected["provider"].as_str() != track.provider.as_deref()
                    || expected["provider_sub_id"].as_str().is_none()
                    || expected["provider_sub_id"].as_str() != track.provider_sub_id.as_deref()
                {
                    return Err(MonarrError::Policy(
                        "conflict: This subtitle changed. Refresh the list before blocking a download.".into(),
                    ));
                }
            }
            Some(track)
        } else {
            None
        };
        let (mf_id, cat_id, provider, provider_sub_id, language, release_name, track_id) =
            if let Some(t) = track_opt {
                (
                    t.media_file_id,
                    t.catalog_item_id,
                    t.provider.unwrap_or_else(|| "manual".to_string()),
                    t.provider_sub_id.unwrap_or_else(|| t.id.clone()),
                    t.language,
                    t.release_name,
                    Some(t.id),
                )
            } else {
                let mf_id = req
                    .get("media_file_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        MonarrError::Parse("missing 'track_id' or 'media_file_id'".into())
                    })?
                    .to_string();
                let mf = self.db.get_media_file(&mf_id).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("media file '{mf_id}' not found"))
                })?;
                let prov = req
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("manual")
                    .to_string();
                let sub_id = req
                    .get("provider_sub_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MonarrError::Parse("missing 'provider_sub_id'".into()))?
                    .to_string();
                let lang = req
                    .get("language")
                    .and_then(Value::as_str)
                    .unwrap_or("en")
                    .to_string();
                (
                    mf_id,
                    mf.catalog_item_id,
                    prov,
                    sub_id,
                    lang,
                    req.get("release_name")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    None,
                )
            };
        self.ensure_item_mutations_allowed(&cat_id, "subtitles_blacklist_track")
            .await?;
        let reason = req
            .get("reason")
            .or_else(|| options.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("blocked by user")
            .to_string();
        let entry = monarr_postprocess::SubtitleBlacklistRow {
            id: uuid::Uuid::new_v4().to_string(),
            media_file_id: mf_id.clone(),
            catalog_item_id: cat_id.clone(),
            provider: provider.clone(),
            provider_sub_id: provider_sub_id.clone(),
            language: language.clone(),
            release_name,
            reason: reason.clone(),
            created_at: chrono::Utc::now(),
        };
        let reviewed_track_id = if expected.is_some() {
            Some(
                track_id
                    .as_deref()
                    .ok_or_else(|| MonarrError::Parse("missing reviewed subtitle track".into()))?,
            )
        } else {
            None
        };
        monarr_postprocess::providers::add_reviewed_subtitle_block(
            &self.db,
            &entry,
            reviewed_track_id,
        )
        .await?;
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!("sh-bl-{}", chrono::Utc::now().timestamp_millis()),
                catalog_item_id: Some(cat_id),
                media_file_id: Some(mf_id),
                action: "blacklisted".into(),
                language,
                forced: false,
                hearing_impaired: false,
                provider: Some(provider),
                provider_sub_id: Some(provider_sub_id),
                score: None,
                sync_engine: None,
                detail_json: json!({ "reason": reason, "track_id": track_id }),
                created_at: chrono::Utc::now(),
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(entry).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn subtitles_handle_upsert_provider(&self, req: &Value) -> Result<Value> {
        self.ensure_mutations_allowed("subtitles_upsert_provider")
            .await?;
        let provider = req
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'provider'".into()))?
            .to_ascii_lowercase();
        let enabled = req.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if let Some(api_key) = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let slot = match provider.as_str() {
                "opensubtitles" | "opensubtitles_v1" => Some("media.opensubtitles_api_key"),
                "subdl" => Some("media.subdl_api_key"),
                _ => None,
            };
            if let Some(key_name) = slot {
                let _ = self
                    .secrets_set(key_name, json!({ "value": api_key }))
                    .await?;
            }
        }
        if let Some(user) = req
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if provider.starts_with("opensubtitles") {
                let _ = self
                    .secrets_set("media.opensubtitles_username", json!({ "value": user }))
                    .await?;
            }
        }
        if let Some(pass) = req
            .get("password")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if provider.starts_with("opensubtitles") {
                let _ = self
                    .secrets_set("media.opensubtitles_password", json!({ "value": pass }))
                    .await?;
            }
        }
        let existing =
            monarr_postprocess::providers::get_subtitle_provider_state(&self.db, &provider).await?;
        let row = monarr_postprocess::SubtitleProviderStateRow {
            provider: provider.clone(),
            enabled,
            daily_remaining: existing.as_ref().and_then(|e| e.daily_remaining),
            daily_reset_at: existing.as_ref().and_then(|e| e.daily_reset_at),
            backoff_until: if enabled {
                None
            } else {
                existing.as_ref().and_then(|e| e.backoff_until)
            },
            consecutive_fails: if enabled {
                0
            } else {
                existing.as_ref().map(|e| e.consecutive_fails).unwrap_or(0)
            },
            last_error: if enabled {
                None
            } else {
                existing.and_then(|e| e.last_error)
            },
            last_success_at: None,
            updated_at: chrono::Utc::now(),
        };
        monarr_postprocess::providers::upsert_subtitle_provider_state(&self.db, &row).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn subtitles_handle_test_provider(&self, req: &Value) -> Result<Value> {
        let provider = req
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'provider'".into()))?
            .to_ascii_lowercase();
        let os_key = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| futures_config_os_key(&self.config));
        let os_user =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_username").await;
        let os_pass =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_password").await;
        let subdl_key = req
            .get("api_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or(read_vault_secret_opt(&self.db, &self.vault, "media.subdl_api_key").await);
        let prov_arc: Arc<dyn monarr_postprocess::SubtitleProvider> = match provider.as_str() {
            "opensubtitles" | "opensubtitles_v1" => Arc::new(
                monarr_postprocess::OpenSubtitlesV1Provider::new(
                    self.db.clone(),
                    self.http_pool.clone(),
                )
                .with_credentials(os_key, os_user, os_pass),
            ),
            "subdl" => Arc::new(
                monarr_postprocess::SubdlProvider::new(self.http_pool.clone())
                    .with_api_key(subdl_key),
            ),
            "podnapisi" => Arc::new(monarr_postprocess::PodnapisiProvider::new(
                self.http_pool.clone(),
            )),
            "gestdown" => Arc::new(monarr_postprocess::providers::GestdownProvider::new(
                self.http_pool.clone(),
            )),
            other => {
                return Err(MonarrError::Parse(format!(
                    "unsupported subtitle provider '{other}'"
                )));
            }
        };
        let query = monarr_postprocess::SubtitleSearchQuery::provider_probe();
        let started = std::time::Instant::now();
        let existing =
            monarr_postprocess::providers::get_subtitle_provider_state(&self.db, prov_arc.id())
                .await
                .ok()
                .flatten();
        match tokio::time::timeout(std::time::Duration::from_secs(10), prov_arc.search(&query))
            .await
        {
            Ok(Ok(out)) => {
                let now = chrono::Utc::now();
                let _ = monarr_postprocess::providers::upsert_subtitle_provider_state(
                    &self.db,
                    &monarr_postprocess::SubtitleProviderStateRow {
                        provider: prov_arc.id().to_string(),
                        enabled: existing.as_ref().is_none_or(|e| e.enabled),
                        daily_remaining: existing.as_ref().and_then(|e| e.daily_remaining),
                        daily_reset_at: existing.as_ref().and_then(|e| e.daily_reset_at),
                        backoff_until: None,
                        consecutive_fails: 0,
                        last_error: None,
                        last_success_at: Some(now),
                        updated_at: now,
                    },
                )
                .await;
                Ok(json!({
                    "ok": true,
                    "provider": prov_arc.id(),
                    "results_count": out.candidates.len(),
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            Ok(Err(e)) => {
                let err_s = e.to_string();
                let now = chrono::Utc::now();
                let _ = monarr_postprocess::providers::upsert_subtitle_provider_state(
                    &self.db,
                    &monarr_postprocess::SubtitleProviderStateRow {
                        provider: prov_arc.id().to_string(),
                        enabled: existing.as_ref().is_none_or(|e| e.enabled),
                        daily_remaining: existing.as_ref().and_then(|e| e.daily_remaining),
                        daily_reset_at: existing.as_ref().and_then(|e| e.daily_reset_at),
                        backoff_until: existing.as_ref().and_then(|e| e.backoff_until),
                        consecutive_fails: existing
                            .as_ref()
                            .map(|e| e.consecutive_fails + 1)
                            .unwrap_or(1),
                        last_error: Some(err_s.clone()),
                        last_success_at: existing.and_then(|e| e.last_success_at),
                        updated_at: now,
                    },
                )
                .await;
                Ok(json!({
                    "ok": false,
                    "provider": prov_arc.id(),
                    "error": err_s,
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            Err(_) => Ok(json!({
                "ok": false,
                "provider": prov_arc.id(),
                "error": "provider test timed out",
                "latency_ms": started.elapsed().as_millis() as u64,
            })),
        }
    }
}

#[cfg(all(test, feature = "bt-external", feature = "media-library"))]
mod tests {
    use super::*;

    #[test]
    fn category_folder_is_relative_to_the_client_and_must_still_match() {
        let root = std::env::temp_dir().join("client-default");
        let base = root.to_str();
        assert_eq!(
            MonarrRuntime::existing_category_folder("TV/Drama", Some("TV/Drama"), base).unwrap(),
            root.join("TV/Drama")
        );
        for (path, old) in [
            ("TV", Some("Movies")),
            ("TV", None),
            ("../TV", Some("../TV")),
        ] {
            assert!(MonarrRuntime::existing_category_folder(path, old, base).is_err());
        }
        assert!(MonarrRuntime::existing_category_folder("TV", Some("TV"), None).is_err());
    }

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
    async fn legacy_swarm_name_needs_a_unique_external_job_after_restart() -> Result<()> {
        let tmp = TempDirGuard::new("legacy-swarm-name");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.swarm = false;
        cfg.modules.bt_external = true;
        cfg.apply_json_patch(&json!({"clients":{"transmission_instances":[
            {"id":"MoNaRr_SwArM","url":"http://127.0.0.1:1/rpc"}
        ]}}))?;
        let rt = MonarrRuntime::build(cfg).await?;
        let hash = "a".repeat(40);
        let req = json!({"instance_id":"monarr_swarm","hashes":[hash]});
        assert!(rt.check_legacy_swarm_batch_owner(&req).await.is_err());
        let add = |driver: &'static str| {
            let hash = hash.clone();
            rt.db.with_conn(move |c| {
                c.execute(
                    "INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,target_json,
                        remote_id,created_at,accepted_at,generation)
                     VALUES(?1,?1,'monarr_swarm',?2,'null','1','1','1',1)",
                    [driver, &hash],
                )
                .unwrap();
                Ok(())
            })
        };
        add("transmission").await?;
        rt.check_legacy_swarm_batch_owner(&req).await?;
        let mut stale = req.clone();
        stale["attempt"] = json!({"job_id":"old","generation":1,"instance_id":"monarr_swarm",
            "driver":"monarr_swarm","info_hash":hash});
        assert!(rt.check_legacy_swarm_batch_owner(&stale).await.is_err());
        add("monarr_swarm").await?;
        assert!(rt.check_legacy_swarm_batch_owner(&req).await.is_err());
        rt.db
            .with_conn(|c| {
                c.execute(
                    "DELETE FROM torrent_attempts WHERE driver='transmission'",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await?;
        assert!(rt.check_legacy_swarm_batch_owner(&req).await.is_err());
        rt.shutdown(std::time::Duration::from_secs(2)).await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_add_refuses_limits_the_selected_client_cannot_set() {
        struct Client {
            kind: TransferBackendKind,
            name: &'static str,
            added: tokio::sync::Mutex<Vec<AddTransferRequest>>,
        }
        #[async_trait]
        impl monarr_core::TransferBackend for Client {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                let hash = TransferRouter::extract_info_hash_from_request(&req).unwrap();
                let info = TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    backend: self.kind,
                    instance_id: self.name.into(),
                    tags: req.tags.clone(),
                    ..Default::default()
                };
                self.added.lock().await.push(req);
                Ok(info)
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
        }
        let client = |kind, name| {
            Arc::new(Client {
                kind,
                name,
                added: Default::default(),
            })
        };

        let tmp = TempDirGuard::new("monarr-add-limits");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.bt_external = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let transmission = client(TransferBackendKind::Transmission, "tr");
        let qbit = client(TransferBackendKind::Qbittorrent, "qb");
        rt.transfers.register_backend(transmission.clone()).await;
        rt.transfers.register_backend(qbit.clone()).await;

        let request = |instance: &str, digit: &str| AddTransferRequest {
            instance_id: Some(instance.into()),
            ..AddTransferRequest::from_source(monarr_core::TransferSource::Magnet(format!(
                "magnet:?xt=urn:btih:{}",
                digit.repeat(40)
            )))
        };
        let set_limits: [fn(&mut AddTransferRequest); 6] = [
            |r| r.ratio_limit = Some(1.5),
            |r| r.ratio_limit = Some(-1.0),
            |r| r.seeding_time_limit_mins = Some(60),
            |r| r.inactive_seeding_time_limit_mins = Some(0),
            |r| r.dl_limit_bps = Some(1),
            |r| r.up_limit_bps = Some(1),
        ];
        for set_limit in set_limits {
            let mut req = request("tr", "a");
            set_limit(&mut req);
            let err = rt
                .add_manual_torrent(req, Default::default())
                .await
                .unwrap_err();
            assert!(
                matches!(&err, MonarrError::Policy(msg) if msg.contains("cannot set ratio")),
                "{err:?}"
            );
        }
        assert!(transmission.added.lock().await.is_empty());
        assert!(rt
            .db
            .torrent_attempts_for_hash(&"a".repeat(40))
            .await
            .unwrap()
            .is_empty());

        // The same torrent still goes in without limits, or with values that keep the defaults.
        rt.add_manual_torrent(request("tr", "a"), Default::default())
            .await
            .expect("add without limits");
        let mut defaults = request("tr", "b");
        defaults.ratio_limit = Some(-2.0);
        defaults.seeding_time_limit_mins = Some(-2);
        defaults.inactive_seeding_time_limit_mins = Some(-2);
        defaults.dl_limit_bps = Some(0);
        defaults.up_limit_bps = Some(0);
        rt.add_manual_torrent(defaults, Default::default())
            .await
            .expect("add with client defaults");
        assert_eq!(transmission.added.lock().await.len(), 2);

        let mut limited = request("qb", "c");
        for set_limit in set_limits {
            set_limit(&mut limited);
        }
        rt.add_manual_torrent(limited, Default::default())
            .await
            .expect("qBittorrent takes limits");
        let added = qbit.added.lock().await;
        assert_eq!(added[0].ratio_limit, Some(-1.0));
        assert_eq!(added[0].seeding_time_limit_mins, Some(60));
        assert_eq!(added[0].inactive_seeding_time_limit_mins, Some(0));
        assert_eq!(added[0].dl_limit_bps, Some(1));
        assert_eq!(added[0].up_limit_bps, Some(1));
        drop(added);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn removal_and_batch_mutations_acquire_publication_lock_before_visibility_check() {
        use std::time::Duration;

        let tmp = TempDirGuard::new("monarr-transfer-pub-lock");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.bt_external = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let restricted_item_id = "restricted-item-1";
        let restricted_root = tmp.0.join("restricted-seed");
        let restricted_root_str = restricted_root.to_string_lossy().to_string();

        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, 'movie', 'Restricted Seed', NULL, NULL, 1, 'default', ?2, 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![restricted_item_id, restricted_root_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO transfer_bindings (
                        id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                        release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                        hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                     ) VALUES (?1, ?2, ?3, '[]', 'idx-1', 'Test', 0, 0, '{}', 'snatched', 0, 0, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '')",
                    monarr_db::rusqlite::params!["tb-restricted-1", "deadbeef", restricted_item_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = ?1",
                    monarr_db::rusqlite::params![restricted_item_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("insert restricted binding");

        assert!(rt
            .transfer_hash_is_restricted("DEADBEEF")
            .await
            .expect("restricted check"));
        assert!(rt
            .restricted_transfer_hashes()
            .await
            .expect("restricted set")
            .contains("deadbeef"));

        let hashes = vec!["deadbeef".to_string()];
        let peers = vec!["127.0.0.1:6881".to_string()];

        // 1. Unreviewed calls cannot inspect a target or detach it. The
        // single-transfer preview must wait for publication before visibility.
        {
            let pub_guard = rt.media.lock_transfer_publication().await;
            let unreviewed = tokio::time::timeout(
                Duration::from_secs(3),
                rt.cp_control_transfer(
                    "deadbeef",
                    TransferAction::Remove,
                    DeletePolicy::TorrentOnly,
                ),
            )
            .await
            .expect("unreviewed removal must be rejected without reading the target");
            assert!(matches!(unreviewed, Err(MonarrError::Policy(msg)) if msg.contains("receipt")));
            let mut fut = Box::pin(rt.control_transfer_reviewed(
                "deadbeef",
                DeletePolicy::TorrentOnly,
                Some(true),
                "local-default",
                None,
                None,
                None,
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut fut)
                    .await
                    .is_err(),
                "removal preview must wait for publication lock before visibility check"
            );
            drop(pub_guard);
            let res = tokio::time::timeout(Duration::from_secs(3), fut)
                .await
                .expect("completed after lock release");
            assert!(matches!(res, Err(MonarrError::NotFound(_))), "{res:?}");
        }

        // 2. cp_transfer_batch_control Remove
        {
            let pub_guard = rt.media.lock_transfer_publication().await;
            let mut fut = Box::pin(rt.cp_transfer_batch_control(json!({
                "hashes": ["deadbeef"],
                "action": { "action": "remove", "delete_policy": "torrent_only" },
                "dry_run": true
            })));
            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut fut)
                    .await
                    .is_err(),
                "cp_transfer_batch_control Remove must wait for publication lock before visibility check"
            );
            drop(pub_guard);
            let res = tokio::time::timeout(Duration::from_secs(3), fut)
                .await
                .expect("completed after lock release");
            assert!(matches!(res, Err(MonarrError::NotFound(_))), "{res:?}");
        }

        // 3. cp_transfer_batch_control non-Remove mutation
        {
            let pub_guard = rt.media.lock_transfer_publication().await;
            let mut fut = Box::pin(rt.cp_transfer_batch_control(json!({
                "hashes": ["deadbeef"],
                "action": { "action": "add_tags", "tags": ["t"] },
                "dry_run": false
            })));
            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut fut)
                    .await
                    .is_err(),
                "cp_transfer_batch_control must wait for publication lock before visibility check"
            );
            drop(pub_guard);
            let res = tokio::time::timeout(Duration::from_secs(3), fut)
                .await
                .expect("completed after lock release");
            assert!(matches!(res, Err(MonarrError::Policy(_))), "{res:?}");
        }

        // 4. cp_transfer_set_comment
        {
            let pub_guard = rt.media.lock_transfer_publication().await;
            let mut fut = Box::pin(rt.cp_transfer_set_comment(&hashes, "note", None));
            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut fut)
                    .await
                    .is_err(),
                "cp_transfer_set_comment must wait for publication lock before visibility check"
            );
            drop(pub_guard);
            let res = tokio::time::timeout(Duration::from_secs(3), fut)
                .await
                .expect("completed after lock release");
            assert!(matches!(res, Err(MonarrError::Policy(_))), "{res:?}");
        }

        // 5. cp_transfer_add_peers
        {
            let pub_guard = rt.media.lock_transfer_publication().await;
            let mut fut = Box::pin(rt.cp_transfer_add_peers(&hashes, &peers, None));
            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut fut)
                    .await
                    .is_err(),
                "cp_transfer_add_peers must wait for publication lock before visibility check"
            );
            drop(pub_guard);
            let res = tokio::time::timeout(Duration::from_secs(3), fut)
                .await
                .expect("completed after lock release");
            assert!(matches!(res, Err(MonarrError::Policy(_))), "{res:?}");
        }
    }

    #[tokio::test]
    async fn reclassified_adult_catalog_binding_enforces_visibility_restriction() {
        let tmp = TempDirGuard::new("monarr-reclassified-adult");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.bt_external = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let item_id = "legacy-item-1";
        let root = tmp.0.join("legacy-seed");
        let root_str = root.to_string_lossy().to_string();

        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, 'movie', 'Legacy Seed', NULL, NULL, 1, 'default', ?2, 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![item_id, root_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO transfer_bindings (
                        id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                        release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                        hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                     ) VALUES (?1, ?2, ?3, '[]', 'idx-1', 'Legacy.Release', 0, 0, '{}', 'snatched', 0, 0, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '')",
                    monarr_db::rusqlite::params!["tb-legacy-1", "cafebabe", item_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed movie catalog item and binding");

        assert!(!rt
            .transfer_hash_is_restricted("CAFEBABE")
            .await
            .expect("visible before reclassification"));
        assert!(!rt
            .restricted_transfer_hashes()
            .await
            .expect("restricted set before reclassification")
            .contains("cafebabe"));

        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = ?1",
                    monarr_db::rusqlite::params![item_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("reclassify catalog item to adult");

        assert!(rt
            .transfer_hash_is_restricted("CAFEBABE")
            .await
            .expect("restricted after reclassification"));
        assert!(rt
            .restricted_transfer_hashes()
            .await
            .expect("restricted set after reclassification")
            .contains("cafebabe"));

        let rm_res = rt
            .control_transfer_reviewed(
                "cafebabe",
                DeletePolicy::TorrentOnly,
                Some(true),
                "local-default",
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(rm_res, Err(MonarrError::NotFound(_))),
            "{rm_res:?}"
        );

        let batch_res = rt
            .cp_transfer_batch_control(json!({
                "hashes": ["cafebabe"],
                "action": { "action": "add_tags", "tags": ["t"] },
                "dry_run": false
            }))
            .await;
        assert!(
            matches!(batch_res, Err(MonarrError::Policy(_))),
            "{batch_res:?}"
        );
    }

    #[cfg(all(feature = "bt-external", feature = "guardian"))]
    #[tokio::test]
    async fn w02_runtime_guardian_disabled_review_digest_and_force_delete_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dl_root = root.join("downloads");
        let lib_root = root.join("library");
        std::fs::create_dir_all(&dl_root).unwrap();
        std::fs::create_dir_all(&lib_root).unwrap();

        let file_ok = dl_root.join("ok.mkv");
        let file_claim = dl_root.join("claimed.mkv");
        std::fs::write(&file_ok, b"ok-bytes").unwrap();
        std::fs::write(&file_claim, b"claimed-bytes").unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = root.clone();
        cfg.general.db_path = Some(root.join("monarr.db"));
        cfg.storage.download_roots = vec![dl_root.clone()];
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        struct W02MockBackend {
            next_inventory: tokio::sync::Mutex<Option<Result<Vec<TransferInfo>>>>,
            transfers: tokio::sync::Mutex<Vec<TransferInfo>>,
            removed: tokio::sync::Mutex<Vec<(String, DeletePolicy)>>,
        }
        #[async_trait]
        impl monarr_core::TransferBackend for W02MockBackend {
            fn kind(&self) -> monarr_core::TransferBackendKind {
                monarr_core::TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "w02-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                if let Some(next) = self.next_inventory.lock().await.take() {
                    return next;
                }
                Ok(self.transfers.lock().await.clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
                    .lock()
                    .await
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                // Removal needs a live count of at least five other seeders.
                let mut info = self
                    .get_transfer(hash)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound("mock transfer missing".into()))?;
                info.instance_id = self.instance_id().to_owned();
                let host = info.tracker_domain.as_deref().unwrap_or("tracker.example");
                let tracker = monarr_core::TransferTrackerInfo {
                    url: format!("https://{host}/announce"),
                    status: "working".into(),
                    num_seeds: Some(6),
                    ..Default::default()
                };
                Ok(monarr_core::TransferDetailView {
                    info,
                    trackers: vec![tracker],
                    ..Default::default()
                })
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                info_hash: &str,
                action: TransferAction,
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == TransferAction::Remove {
                    self.removed
                        .lock()
                        .await
                        .push((info_hash.to_string(), delete_policy));
                    self.transfers
                        .lock()
                        .await
                        .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let h_ok = "a".repeat(40);
        let h_claim = "b".repeat(40);
        let backend = Arc::new(W02MockBackend {
            next_inventory: tokio::sync::Mutex::new(None),
            transfers: tokio::sync::Mutex::new(vec![
                TransferInfo {
                    id: h_ok.clone(),
                    info_hash: h_ok.clone(),
                    name: "OK.Movie".into(),
                    backend: monarr_core::TransferBackendKind::Qbittorrent,
                    instance_id: "w02-qbit".into(),
                    state: monarr_core::TransferState::Seeding,
                    save_path: dl_root.clone(),
                    files: vec![monarr_core::TransferFile {
                        index: 0,
                        path: file_ok.clone(),
                        size_bytes: 8,
                        progress: 1.0,
                        ..Default::default()
                    }],
                    ..TransferInfo::default()
                },
                TransferInfo {
                    id: h_claim.clone(),
                    info_hash: h_claim.clone(),
                    name: "Claimed.Book".into(),
                    backend: monarr_core::TransferBackendKind::Qbittorrent,
                    instance_id: "w02-qbit".into(),
                    state: monarr_core::TransferState::Seeding,
                    save_path: dl_root.clone(),
                    files: vec![monarr_core::TransferFile {
                        index: 0,
                        path: file_claim.clone(),
                        size_bytes: 13,
                        progress: 1.0,
                        ..Default::default()
                    }],
                    ..TransferInfo::default()
                },
            ]),
            removed: tokio::sync::Mutex::new(Vec::new()),
        });
        rt.transfers.register_backend(backend.clone()).await;

        // A successful follow-up inventory must never authorize a failed,
        // missing or stale initial observation of this same hash.
        let mut stale = backend.transfers.lock().await.clone();
        stale[0].added_at -= chrono::Duration::seconds(1);
        for initial in [
            Err(MonarrError::Network("inventory unavailable".into())),
            Ok(Vec::new()),
            Ok(stale),
        ] {
            *backend.next_inventory.lock().await = Some(initial);
            let result = rt
                .cp_transfer_batch_control(json!({
                    "hashes": [&h_ok],
                    "instance_id": "w02-qbit",
                    "action": { "action": "remove", "delete_policy": "force_delete" },
                    "principal": "bearer:alice",
                }))
                .await;
            assert!(
                result.is_err(),
                "unverified inventory issued a receipt: {result:?}"
            );
            assert!(backend.removed.lock().await.is_empty());
            assert_eq!(std::fs::read(&file_ok).unwrap(), b"ok-bytes");
        }

        // 1. Unreviewed apply without receipt fails closed, then omitted dry_run issues principal-bound preview.
        assert!(rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "bearer:alice",
            }))
            .await
            .is_err());
        let preview = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "principal": "bearer:alice",
            }))
            .await
            .unwrap();
        assert_eq!(preview["dry_run"], json!(true));
        let rd = preview["review_digest"].as_str().unwrap().to_string();
        let pd = preview["policy_digest"].as_str().unwrap().to_string();
        assert!(!rd.is_empty() && !pd.is_empty());
        assert!(backend.removed.lock().await.is_empty());

        // 2. Disabled Guardian module yields Unknown and blocks even ForceDelete before detach.
        rt.registry
            .set_enabled(ModuleId::Guardian, false)
            .await
            .unwrap();
        for policy in [DeletePolicy::SafeHardlink, DeletePolicy::ForceDelete] {
            let preview_off_err = rt
                .cp_transfer_batch_control(json!({
                    "hashes": [&h_ok],
                    "instance_id": "w02-qbit",
                    "action": { "action": "remove", "delete_policy": policy },
                    "principal": "bearer:alice",
                }))
                .await
                .unwrap_err();
            assert!(
                preview_off_err
                    .to_string()
                    .contains("guardian offline or disabled"),
                "{preview_off_err}"
            );
            let err = rt
                .cp_transfer_batch_control(json!({
                    "hashes": [&h_ok],
                    "instance_id": "w02-qbit",
                    "action": { "action": "remove", "delete_policy": policy },
                    "dry_run": false,
                    "principal": "bearer:alice",
                    "review_digest": &rd,
                    "policy_digest": &pd,
                }))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("guardian offline or disabled"),
                "{err}"
            );
        }
        assert!(backend.removed.lock().await.is_empty());
        rt.registry
            .set_enabled(ModuleId::Guardian, true)
            .await
            .unwrap();

        // 3. Active DB reader claim blocks even ForceDelete before detach.
        let claim_id = monarr_storage::StorageEngine::inspect_file(&file_claim).unwrap();
        let claim_path_s = file_claim.to_string_lossy().into_owned();
        let h_claim_db = h_claim.clone();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                     VALUES ('cat-claim','book','Claimed','/books','now','now')",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,source_info_hash,imported_at)
                     VALUES ('mf-claim','cat-claim',?1,?2,?3,?4,?5,'now')",
                    monarr_db::rusqlite::params![
                        claim_path_s,
                        claim_id.size_bytes as i64,
                        claim_id.dev as i64,
                        claim_id.ino as i64,
                        h_claim_db
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rev = [0x33u8; 32];
                let tgt = [0x44u8; 32];
                conn.execute(
                    "INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state)
                     VALUES ('mf-claim','cat-claim','book',?1,'now','done')",
                    monarr_db::rusqlite::params![rev.as_slice()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO reader_deliveries(media_file_id,target,revision,state)
                     VALUES ('mf-claim',?1,?2,'claimed')",
                    monarr_db::rusqlite::params![tgt.as_slice(), rev.as_slice()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

        let claim_err = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok, &h_claim],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "force_delete" },
                "dry_run": true,
            }))
            .await
            .unwrap_err();
        assert!(
            claim_err.to_string().contains("active reader"),
            "{claim_err}"
        );
        assert!(backend.removed.lock().await.is_empty());

        // 4. Wrong principal & stale review_digest reject WITHOUT consuming alice's receipt;
        //    valid apply succeeds once, then replay rejects as consumed.
        let bob_err = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "bearer:bob",
                "review_digest": &rd,
                "policy_digest": &pd,
            }))
            .await
            .unwrap_err();
        assert!(bob_err.to_string().contains("principal"), "{bob_err}");
        let stale_err = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "bearer:alice",
                "review_digest": "wrong-digest",
                "policy_digest": &pd,
            }))
            .await
            .unwrap_err();
        assert!(
            stale_err.to_string().contains("unknown")
                || stale_err.to_string().contains("review_digest"),
            "{stale_err}"
        );
        assert!(backend.removed.lock().await.is_empty());

        let applied = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "bearer:alice",
                "review_digest": &rd,
                "policy_digest": &pd,
            }))
            .await
            .unwrap();
        assert_eq!(applied["deleted_files"], json!(1));
        assert!(!file_ok.exists());
        assert_eq!(backend.removed.lock().await.len(), 1);
        let replay_err = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_ok],
                "instance_id": "w02-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "bearer:alice",
                "review_digest": &rd,
                "policy_digest": &pd,
            }))
            .await
            .unwrap_err();
        assert!(replay_err.to_string().contains("consumed"), "{replay_err}");
        assert_eq!(backend.removed.lock().await.len(), 1);
        let _ = rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "bt-external")]
    #[tokio::test]
    async fn wave1_download_root_containment_blocks_arbitrary_save_and_temp_paths() {
        let dir =
            std::env::temp_dir().join(format!("monarr-wave1-dlroot-{}", uuid::Uuid::new_v4()));
        let dl_root = dir.join("downloads");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&dl_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.join("data");
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.bt_external = true;
        cfg.storage.download_roots = vec![dl_root.clone()];
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        // 1. add_manual_torrent rejects save_path outside download_roots before touching backends.
        let mut req = AddTransferRequest::from_source(monarr_core::TransferSource::Magnet(
            "magnet:?xt=urn:btih:1111222233334444555566667777888899990000".into(),
        ));
        req.save_path = Some(outside.clone());
        let add_err = rt
            .add_manual_torrent(req, monarr_core::QbitAddOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(add_err, MonarrError::Policy(_)),
            "expected Policy error on out-of-root add_manual_torrent save_path, got: {add_err:?}"
        );

        // 2. cp_bt_upsert_category_with_options rejects save_path outside download_roots.
        let cat_err = rt
            .cp_bt_upsert_category_with_options(
                None,
                "tv",
                monarr_core::QbitCategoryOptions {
                    save_path: outside.to_string_lossy().to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(cat_err, MonarrError::Policy(_)),
            "expected Policy error on out-of-root category save_path, got: {cat_err:?}"
        );

        // 3. cp_qbit_instance_preferences_patch rejects save_path and temp_path outside download_roots.
        for key in ["save_path", "temp_path"] {
            let mut patch = serde_json::Map::new();
            patch.insert(
                key.to_string(),
                serde_json::json!(outside.to_string_lossy()),
            );
            let pref_err = rt
                .cp_qbit_instance_preferences_patch(
                    "default",
                    serde_json::json!({ "patch": patch, "dry_run": true }),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(pref_err, MonarrError::Policy(_)),
                "expected Policy error on out-of-root qBit preference '{key}', got: {pref_err:?}"
            );
        }

        let _ = rt.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "bt-external", feature = "guardian"))]
    #[tokio::test]
    async fn global_stream_hold_exempts_unplayable_incomplete_but_blocks_completed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dl_root = root.join("downloads");
        std::fs::create_dir_all(&dl_root).unwrap();

        let partial = dl_root.join("part.mkv.!qB");
        let done_file = dl_root.join("done.mkv");
        std::fs::write(&partial, b"partial").unwrap();
        std::fs::write(&done_file, b"complete").unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = root.clone();
        cfg.general.db_path = Some(root.join("monarr.db"));
        cfg.storage.download_roots = vec![dl_root.clone()];
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.guardian
            .set_active_reader_check(Some(Arc::new(|_| true)));
        #[cfg(feature = "plex")]
        {
            let mut plex_cfg = rt.config.read().await.clone();
            plex_cfg.plex.enabled = true;
            rt.config.write().await.plex.enabled = true;
            rt.plex.update_config(&plex_cfg);
            assert!(rt.plex.retention_stream_hold());
        }

        struct StreamHoldBackend {
            transfers: tokio::sync::Mutex<Vec<TransferInfo>>,
            removed: tokio::sync::Mutex<Vec<String>>,
        }
        #[async_trait]
        impl monarr_core::TransferBackend for StreamHoldBackend {
            fn kind(&self) -> monarr_core::TransferBackendKind {
                monarr_core::TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "stream-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.transfers.lock().await.clone())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .transfers
                    .lock()
                    .await
                    .iter()
                    .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                    .cloned())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                let mut info = self
                    .get_transfer(hash)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound("missing".into()))?;
                info.instance_id = self.instance_id().to_owned();
                let url = format!(
                    "https://{}/announce",
                    info.tracker_domain.as_deref().unwrap_or("tracker.example")
                );
                Ok(monarr_core::TransferDetailView {
                    info,
                    trackers: vec![monarr_core::TransferTrackerInfo {
                        url,
                        status: "working".into(),
                        num_seeds: Some(6),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                info_hash: &str,
                action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if action == TransferAction::Remove {
                    self.removed.lock().await.push(info_hash.to_string());
                    self.transfers
                        .lock()
                        .await
                        .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let now = chrono::Utc::now();
        let h_zero = "1".repeat(40);
        let h_part = "2".repeat(40);
        let h_done = "3".repeat(40);
        let backend = Arc::new(StreamHoldBackend {
            transfers: tokio::sync::Mutex::new(vec![
                TransferInfo {
                    id: h_zero.clone(),
                    info_hash: h_zero.clone(),
                    name: "Zero.Unalloc".into(),
                    backend: monarr_core::TransferBackendKind::Qbittorrent,
                    instance_id: "stream-qbit".into(),
                    state: monarr_core::TransferState::Paused,
                    client_state: Some("stoppedDL".into()),
                    save_path: dl_root.clone(),
                    total_bytes: 100,
                    amount_left: Some(100),
                    progress: 0.0,
                    added_at: now,
                    files: vec![monarr_core::TransferFile {
                        index: 0,
                        path: dl_root.join("unalloc.mkv"),
                        size_bytes: 100,
                        ..Default::default()
                    }],
                    ..TransferInfo::default()
                },
                TransferInfo {
                    id: h_part.clone(),
                    info_hash: h_part.clone(),
                    name: "Partial.Only".into(),
                    backend: monarr_core::TransferBackendKind::Qbittorrent,
                    instance_id: "stream-qbit".into(),
                    state: monarr_core::TransferState::Paused,
                    client_state: Some("pausedDL".into()),
                    save_path: dl_root.clone(),
                    total_bytes: 200,
                    amount_left: Some(193),
                    downloaded_bytes: 7,
                    progress: 0.04,
                    added_at: now,
                    files: vec![monarr_core::TransferFile {
                        index: 0,
                        path: dl_root.join("part.mkv"),
                        size_bytes: 200,
                        ..Default::default()
                    }],
                    ..TransferInfo::default()
                },
                TransferInfo {
                    id: h_done.clone(),
                    info_hash: h_done.clone(),
                    name: "Done.Movie".into(),
                    backend: monarr_core::TransferBackendKind::Qbittorrent,
                    instance_id: "stream-qbit".into(),
                    state: monarr_core::TransferState::Seeding,
                    save_path: dl_root.clone(),
                    total_bytes: 8,
                    downloaded_bytes: 8,
                    progress: 1.0,
                    completed_at: Some(now - chrono::Duration::hours(10)),
                    seed_time_secs: 10 * 3600,
                    added_at: now - chrono::Duration::hours(12),
                    files: vec![monarr_core::TransferFile {
                        index: 0,
                        path: done_file.clone(),
                        size_bytes: 8,
                        progress: 1.0,
                        ..Default::default()
                    }],
                    ..TransferInfo::default()
                },
            ]),
            removed: tokio::sync::Mutex::new(Vec::new()),
        });
        rt.transfers.register_backend(backend.clone()).await;

        // 0% unallocated transfer passes TorrentOnly preview+apply during active stream hold.
        let p_zero = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_zero],
                "instance_id": "stream-qbit",
                "action": { "action": "remove", "delete_policy": "torrent_only" },
                "principal": "bearer:alice",
            }))
            .await
            .expect("zero unalloc torrent_only preview");
        rt.cp_transfer_batch_control(json!({
            "hashes": [&h_zero],
            "instance_id": "stream-qbit",
            "action": { "action": "remove", "delete_policy": "torrent_only" },
            "dry_run": false,
            "principal": "bearer:alice",
            "review_digest": p_zero["review_digest"],
            "policy_digest": p_zero["policy_digest"],
        }))
        .await
        .expect("zero unalloc torrent_only apply");

        // 4% partial-only (.!qB) transfer passes SafeHardlink preview+apply during active stream hold.
        let p_part = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_part],
                "instance_id": "stream-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "principal": "bearer:alice",
            }))
            .await
            .expect("partial safe_hardlink preview");
        assert_eq!(p_part["unshared_files_to_delete"], json!(1));
        rt.cp_transfer_batch_control(json!({
            "hashes": [&h_part],
            "instance_id": "stream-qbit",
            "action": { "action": "remove", "delete_policy": "safe_hardlink" },
            "dry_run": false,
            "principal": "bearer:alice",
            "review_digest": p_part["review_digest"],
            "policy_digest": p_part["policy_digest"],
        }))
        .await
        .expect("partial safe_hardlink apply");
        assert!(!partial.exists());

        // Completed transfer with final .mkv on disk stays strictly blocked during active stream hold.
        let err_done = rt
            .cp_transfer_batch_control(json!({
                "hashes": [&h_done],
                "instance_id": "stream-qbit",
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "principal": "bearer:alice",
            }))
            .await
            .unwrap_err();
        assert!(
            err_done.to_string().to_ascii_lowercase().contains("reader"),
            "{err_done}"
        );
        assert!(done_file.exists());

        let _ = rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}
