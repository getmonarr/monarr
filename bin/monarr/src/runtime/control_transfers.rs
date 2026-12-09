#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    #[cfg(feature = "bt-external")]
    pub(crate) async fn reconcile_external_transfer_backends(
        &self,
        cfg: &MonarrConfig,
    ) -> Result<()> {
        let enabled = self.registry.is_enabled_sync(ModuleId::BtExternal);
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
                if let Ok(Some(sec)) = self.open_vault_secret_opt(&key).await {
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
                if let Ok(Some(sec)) = self.open_vault_secret_opt(&explicit_slot).await {
                    qb_cfg.api_key = Some(sec);
                }
            }
        }

        self.transfers
            .unregister_backend_kind(monarr_core::TransferBackendKind::Transmission)
            .await;

        let mut next_ext: Vec<Arc<dyn monarr_core::TransferBackend>> = Vec::new();
        if enabled {
            self.transfers.replace_qbit_instances(qbit_cfgs).await?;
            for qb in self.transfers.qbit_backends().await {
                next_ext.push(qb);
            }
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                let tr: Arc<dyn monarr_core::TransferBackend> =
                    Arc::new(TransmissionBackend::new(tr_cfg.clone())?);
                self.transfers.register_backend(Arc::clone(&tr)).await;
                next_ext.push(tr);
            }
        } else {
            self.transfers.replace_qbit_instances(Vec::new()).await?;
            for qb_cfg in qbit_cfgs {
                if let Ok(qb) = QbittorrentBackend::new(qb_cfg) {
                    next_ext.push(Arc::new(qb));
                }
            }
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                if let Ok(tr) = TransmissionBackend::new(tr_cfg.clone()) {
                    next_ext.push(Arc::new(tr));
                }
            }
        }
        *self.bt_external_backends.write().await = next_ext;
        self.globe_inputs_cache.invalidate();
        Ok(())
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
    pub(super) fn write_private_file_0600(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(not(unix))]
        {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        Ok(())
    }

    /// Unified verified `SafeHardlink` removal (supports dry-run preview and live commit):
    /// 1. Inspects all target transfers and all sibling active transfers across every backend/instance.
    /// 2. Translates remote paths -> local host paths using each instance's `path_mappings`.
    /// 3. Protects both library/cross-seed hardlinks (`nlink > 1`) AND same-file cross-seed siblings
    ///    seeded by any other transfer instance (even when `nlink == 1`).
    /// 4. On live commit, removes the torrent(s) from the client with `DeletePolicy::TorrentOnly`
    ///    (`deleteFiles=false`) and unlinks only verified `nlink == 1` unshared files confined inside
    ///    each transfer's translated save root via `StorageEngine::delete_with_policy_under_root`,
    ///    followed by best-effort empty subdirectory cleanup.
    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn execute_safe_hardlink_remove(
        &self,
        hashes: &[String],
        dry_run: bool,
    ) -> Result<Value> {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};

        let target_set: HashSet<String> = hashes
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        if target_set.is_empty() {
            return Err(MonarrError::Parse("hashes cannot be empty".into()));
        }

        let all_transfers = self.transfers.list_transfers().await.unwrap_or_default();
        let mut targets: Vec<TransferInfo> = Vec::new();
        let mut siblings: Vec<TransferInfo> = Vec::new();
        for t in all_transfers {
            if target_set.contains(&t.info_hash.trim().to_ascii_lowercase()) {
                targets.push(t);
            } else {
                siblings.push(t);
            }
        }

        // Hydrate target files if empty so SafeHardlink never misses unshared files.
        for t in &mut targets {
            if t.files.is_empty() {
                if let Ok(det) = self.transfers.inspect_transfer(&t.info_hash).await {
                    t.files = det.info.files;
                    if t.save_path.as_os_str().is_empty() {
                        t.save_path = det.info.save_path;
                    }
                    if t.instance_id.is_empty() {
                        t.instance_id = det.info.instance_id;
                    }
                }
            }
        }

        // Build cross-seed sibling protection sets across ALL active transfer instances.
        let mut sibling_paths: HashSet<PathBuf> = HashSet::new();
        let mut sibling_inodes: HashSet<(u64, u64)> = HashSet::new();
        for other in &siblings {
            let other_inst = (!other.instance_id.is_empty()).then_some(other.instance_id.as_str());
            for f in &other.files {
                let other_local = self
                    .transfers
                    .translate_remote_to_local_for_instance(other_inst, &f.path)
                    .await
                    .unwrap_or_else(|_| f.path.clone());
                let canon =
                    std::fs::canonicalize(&other_local).unwrap_or_else(|_| other_local.clone());
                sibling_paths.insert(canon);
                if let Ok(id) = StorageEngine::inspect_file(&other_local) {
                    sibling_inodes.insert((id.dev, id.ino));
                }
            }
        }

        let mut unlink_queue: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut total_files = 0usize;
        let mut preserved_hardlinks = 0usize;
        let mut preserved_siblings = 0usize;
        let mut missing_or_skipped = 0usize;

        for t in &targets {
            let inst = (!t.instance_id.is_empty()).then_some(t.instance_id.as_str());
            let local_save_root = self
                .transfers
                .translate_remote_to_local_for_instance(inst, &t.save_path)
                .await
                .unwrap_or_else(|_| t.save_path.clone());
            for f in &t.files {
                total_files += 1;
                let local_p = self
                    .transfers
                    .translate_remote_to_local_for_instance(inst, &f.path)
                    .await
                    .unwrap_or_else(|_| f.path.clone());
                let canon = std::fs::canonicalize(&local_p).unwrap_or_else(|_| local_p.clone());
                let shared_with_sibling = sibling_paths.contains(&canon)
                    || StorageEngine::inspect_file(&local_p)
                        .ok()
                        .is_some_and(|id| sibling_inodes.contains(&(id.dev, id.ino)));
                if shared_with_sibling {
                    preserved_siblings += 1;
                    continue;
                }
                match self
                    .storage
                    .delete_with_policy_under_root(
                        &local_save_root,
                        &local_p,
                        DeletePolicy::SafeHardlink,
                        true,
                    )
                    .await
                {
                    Ok(outcome) if outcome.reason.starts_with("dry_run: eligible") => {
                        unlink_queue.push((local_save_root.clone(), local_p));
                    }
                    Ok(outcome)
                        if outcome.nlink_before > 1 || outcome.reason.starts_with("protected") =>
                    {
                        preserved_hardlinks += 1;
                    }
                    Ok(_) | Err(_) => {
                        missing_or_skipped += 1;
                    }
                }
            }
        }

        if dry_run {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "delete_policy": "safe_hardlink",
                "affected_transfers": hashes.len(),
                "hashes": hashes,
                "total_files_inspected": total_files,
                "unshared_files_to_delete": unlink_queue.len(),
                "hardlinks_preserved": preserved_hardlinks,
                "crossseed_siblings_preserved": preserved_siblings,
                "missing_or_skipped": missing_or_skipped,
            }));
        }

        // Remove each torrent from its transfer backend with TorrentOnly (deleteFiles=false) first.
        for h in hashes {
            self.transfers
                .control_transfer(h, TransferAction::Remove, DeletePolicy::TorrentOnly)
                .await?;
        }

        // Now unlink only verified nlink == 1 unshared files strictly under their save root.
        let mut deleted_files = 0usize;
        let mut parent_dirs: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (save_root, path) in &unlink_queue {
            match self
                .storage
                .delete_with_policy_under_root(save_root, path, DeletePolicy::SafeHardlink, false)
                .await
            {
                Ok(outcome) if outcome.deleted => {
                    deleted_files += 1;
                    if let Some(parent) = path.parent() {
                        if parent != save_root.as_path() {
                            parent_dirs.push((save_root.clone(), parent.to_path_buf()));
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "safe_hardlink verified unlink skipped");
                }
            }
        }

        // Best-effort cleanup of empty subdirectories strictly inside save_root.
        let canon_roots: HashSet<PathBuf> = parent_dirs
            .iter()
            .map(|(r, _)| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone()))
            .collect();
        for (save_root, dir) in parent_dirs {
            let root_canon = std::fs::canonicalize(&save_root).unwrap_or(save_root);
            let _ = tokio::task::spawn_blocking(move || {
                let mut cur = Some(dir);
                while let Some(d) = cur {
                    let d_canon = std::fs::canonicalize(&d).unwrap_or_else(|_| d.clone());
                    if d_canon == root_canon || !d_canon.starts_with(&root_canon) {
                        break;
                    }
                    if std::fs::remove_dir(&d).is_err() {
                        break;
                    }
                    cur = d.parent().map(Path::to_path_buf);
                }
            })
            .await;
        }
        let _ = canon_roots;

        self.globe_inputs_cache.invalidate();
        Ok(json!({
            "ok": true,
            "dry_run": false,
            "delete_policy": "safe_hardlink",
            "affected_transfers": hashes.len(),
            "hashes": hashes,
            "deleted_files": deleted_files,
            "hardlinks_preserved": preserved_hardlinks,
            "crossseed_siblings_preserved": preserved_siblings,
        }))
    }
}

impl MonarrRuntime {
    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_add_transfer_with_options(
        &self,
        req: AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("add_transfer_with_options")
            .await?;
        let non_qbit = matches!(
            req.preferred_backend,
            Some(TransferBackendKind::Transmission | TransferBackendKind::Usenet)
        );
        let res = if !non_qbit && opts != monarr_core::QbitAddOptions::default() {
            let inst = req
                .instance_id
                .as_deref()
                .or(req.preferred_backend_name.as_deref());
            let qb = self.transfers.qbit_backend(inst).await?;
            qb.add_transfer_with_options(req, opts).await?
        } else {
            self.transfers.add_transfer(req).await?
        };
        self.globe_inputs_cache.invalidate();
        Ok(res)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub(super) async fn cp_control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("control_transfer").await?;
        if action == TransferAction::Remove && delete_policy == DeletePolicy::SafeHardlink {
            self.execute_safe_hardlink_remove(&[info_hash.to_string()], false)
                .await?;
            return Ok(());
        }
        self.transfers
            .control_transfer(info_hash, action, delete_policy)
            .await?;
        self.globe_inputs_cache.invalidate();
        Ok(())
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
        let download_roots = {
            let cfg = self.config.read().await;
            configured_download_roots_for_config(&cfg)
        };
        let resolved = validate_and_resolve_transfer_location(trimmed, &download_roots)?;
        let inst = self
            .transfers
            .get_transfer(info_hash)
            .await
            .ok()
            .flatten()
            .map(|t| t.instance_id)
            .filter(|s| !s.is_empty());
        let remote_loc = self
            .transfers
            .translate_local_to_remote_for_instance(inst.as_deref(), &resolved)
            .await?;
        self.transfers.set_location(info_hash, &remote_loc).await?;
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
        self.transfers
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

        if tier.is_some() {
            let orig = replace_orig.ok_or_else(|| {
                MonarrError::Parse("tracker tier edit requires 'replace.orig' or 'url'".into())
            })?;
            if !add.is_empty() || !remove.is_empty() {
                self.transfers
                    .edit_trackers(info_hash, &add, &remove, None)
                    .await?;
            }
            let qb = self
                .transfers
                .find_qbit_backend_for_transfer(info_hash)
                .await?;
            if qb.snapshot().await.read_only {
                return Err(MonarrError::Policy(format!(
                    "qBittorrent instance '{}' is configured read_only; edit_transfer_trackers refused",
                    qb.instance_id()
                )));
            }
            qb.edit_tracker_with_tier(info_hash, orig, replace_new, tier)
                .await?;
        } else {
            let replace_pair = match (replace_orig, replace_new) {
                (Some(orig), Some(new_u)) => Some((orig, new_u)),
                _ => None,
            };
            self.transfers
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
    pub(super) async fn cp_diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        let needle = info_hash.trim();
        if needle.is_empty() {
            return Err(MonarrError::Parse("missing 'info_hash'".into()));
        }
        let transfers = self.list_transfers().await?;
        let info = transfers
            .into_iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(needle))
            .ok_or_else(|| MonarrError::NotFound(format!("transfer '{needle}' not found")))?;
        let detail = self.inspect_transfer(&info.info_hash).await.ok();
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
        if let Some(def_val) = req.get("default_backend") {
            let kind: TransferBackendKind = serde_json::from_value(def_val.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid default_backend: {e}")))?;
            self.transfers.set_default_backend(kind);
        }
        if let Some(rm) = req.get("remove_tracker").and_then(|v| v.as_str()) {
            self.transfers.remove_tracker_route(rm);
        }
        if let Some(tracker) = req.get("tracker").and_then(|v| v.as_str()) {
            let backend_val = req
                .get("backend")
                .ok_or_else(|| MonarrError::Parse("missing 'backend' for tracker route".into()))?;
            let kind: TransferBackendKind = serde_json::from_value(backend_val.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid backend: {e}")))?;
            self.transfers
                .try_set_tracker_route(tracker.to_string(), kind)?;
        }
        if let Some(routes_val) = req.get("tracker_routes") {
            let map: std::collections::BTreeMap<String, TransferBackendKind> =
                serde_json::from_value(routes_val.clone())
                    .map_err(|e| MonarrError::Parse(format!("invalid tracker_routes: {e}")))?;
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
        if !parsed.dry_run {
            self.ensure_mutations_allowed("migrate_transfers").await?;
        }
        let report = self.transfers.migrate_transfers(&parsed).await?;
        if !report.flipped_routes.is_empty() {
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
        }
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_bt_upsert_category_with_options(
        &self,
        instance_id: Option<&str>,
        name: &str,
        opts: monarr_core::QbitCategoryOptions,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_upsert_category").await?;
        let qb = self.transfers.qbit_backend(instance_id).await?;
        self.ensure_qbit_backend_writable(&qb, "bt_upsert_category")
            .await?;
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
        let mapped = match prio {
            0 => TransferFilePriority::DoNotDownload,
            6 => TransferFilePriority::High,
            7 => TransferFilePriority::Maximal,
            _ => TransferFilePriority::Normal,
        };
        self.transfers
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
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        let action_val = req.get("action").cloned().ok_or_else(|| {
            MonarrError::Parse("missing 'action' in transfer_batch_control".into())
        })?;
        let mut action: monarr_core::QbitBatchTransferAction =
            serde_json::from_value(action_val)
                .map_err(|e| MonarrError::Parse(format!("invalid batch transfer action: {e}")))?;

        if let monarr_core::QbitBatchTransferAction::Remove {
            delete_policy: DeletePolicy::SafeHardlink,
        } = &action
        {
            if !dry_run {
                self.ensure_mutations_allowed("transfer_batch_control")
                    .await?;
            }
            return self.execute_safe_hardlink_remove(&hashes, dry_run).await;
        }

        if let monarr_core::QbitBatchTransferAction::SetLocation { ref mut location } = action {
            let download_roots = {
                let cfg = self.config.read().await;
                configured_download_roots_for_config(&cfg)
            };
            let resolved = validate_and_resolve_transfer_location(location, &download_roots)?;
            let remote = self
                .transfers
                .translate_local_to_remote_for_instance(instance_id.as_deref(), &resolved)
                .await?;
            *location = remote.display().to_string();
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

        self.ensure_mutations_allowed("transfer_batch_control")
            .await?;

        if let Some(ref inst) = instance_id {
            let qb = self.transfers.qbit_backend(Some(inst)).await?;
            qb.batch_control_impl(&hashes, &action).await?;
        } else {
            let mut grouped: std::collections::BTreeMap<
                String,
                (Arc<QbittorrentBackend>, Vec<String>),
            > = std::collections::BTreeMap::new();
            for h in &hashes {
                let qb = self.transfers.find_qbit_backend_for_transfer(h).await?;
                let id_key = qb.instance_id().to_ascii_lowercase();
                grouped
                    .entry(id_key)
                    .or_insert_with(|| (qb, Vec::new()))
                    .1
                    .push(h.clone());
            }
            for (_, (qb, group_hashes)) in grouped {
                qb.batch_control_impl(&group_hashes, &action).await?;
            }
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

    #[cfg(feature = "bt-external")]
    pub(super) async fn cp_qbit_instance_preferences_patch(
        &self,
        instance_id: &str,
        patch: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let dry_run = patch
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_patch = if let Some(inner) = patch.get("patch") {
            inner.clone()
        } else if let Some(obj) = patch.as_object() {
            let mut cloned = obj.clone();
            cloned.remove("dry_run");
            Value::Object(cloned)
        } else {
            patch
        };
        let validated = monarr_core::validate_safe_qbit_preferences_json(&raw_patch)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        if dry_run {
            let snap = qb.snapshot().await;
            if snap.read_only {
                return Err(MonarrError::Policy(
                    "backend is configured read_only; preferences mutation refused".into(),
                ));
            }
            let current = qb.get_safe_preferences().await.ok();
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "instance_id": qb.instance_id(),
                "patch": validated,
                "current": current,
            }));
        }
        self.ensure_mutations_allowed("qbit_instance_preferences_patch")
            .await?;
        let updated = qb.patch_safe_preferences(&raw_patch).await?;
        Ok(json!({
            "ok": true,
            "dry_run": false,
            "instance_id": qb.instance_id(),
            "applied": validated,
            "preferences": updated,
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
        if kind.trim().eq_ignore_ascii_case("peers") {
            let mut entries = qb.logs_peers(since).await?;
            if entries.len() > cap {
                let start = entries.len() - cap;
                entries.drain(0..start);
            }
            Ok(json!({
                "instance_id": qb.instance_id(),
                "kind": "peers",
                "count": entries.len(),
                "entries": entries,
            }))
        } else {
            let mut entries = qb.logs_main(since, true, true, true, true).await?;
            if entries.len() > cap {
                let start = entries.len() - cap;
                entries.drain(0..start);
            }
            Ok(json!({
                "instance_id": qb.instance_id(),
                "kind": "main",
                "count": entries.len(),
                "entries": entries,
            }))
        }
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

        let mut test_cfg = if let Some(raw_url) = req
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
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
            monarr_core::config::QbittorrentConfig {
                id: inst_id.map(ToOwned::to_owned),
                display_name,
                url: raw_url.to_string(),
                username,
                password: SecretString::new(password),
                path_mappings,
                ..Default::default()
            }
        } else if let Some(id) = inst_id {
            let cfg = self.config.read().await;
            cfg.clients
                .all_qbittorrent_configs()
                .into_iter()
                .find(|q| q.effective_instance_id().eq_ignore_ascii_case(id))
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("qBittorrent instance '{id}' not found"))
                })?
        } else {
            return Err(MonarrError::Parse(
                "qbit_instance_test requires either 'url' or 'instance_id'".into(),
            ));
        };

        if test_cfg.password.expose_secret().trim().is_empty()
            || test_cfg.password.expose_secret().trim() == "[REDACTED]"
        {
            for k in test_cfg.vault_password_keys() {
                if let Some(sec) = self.open_vault_secret_opt(&k).await? {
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
        } else if test_cfg.api_key.as_ref().is_none_or(|s| {
            let t = s.expose_secret().trim();
            t.is_empty() || t == "[REDACTED]" || t.starts_with("${secret:")
        }) {
            test_cfg.api_key = None;
            let mut api_map = std::collections::HashMap::new();
            for k in test_cfg.vault_api_key_keys() {
                if let Some(sec) = self.open_vault_secret_opt(&k).await? {
                    api_map.insert(k, sec);
                }
            }
            test_cfg.api_key =
                monarr_clients::resolve_qbit_vault_api_key(&test_cfg, |k| api_map.get(k).cloned());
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
                qb.set_speed_limits_v2(next).await?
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
        let req_dry_run = req.get("dry_run").and_then(Value::as_bool);
        if !matches!(
            (action.as_str(), req_dry_run),
            ("apply" | "rollback", Some(true))
        ) {
            self.ensure_mutations_allowed("qbit_tuner_control").await?;
        }
        let canonical_id = qbit_cfg.effective_instance_id();
        let key = canonical_id.to_ascii_lowercase();

        match action.as_str() {
            "enable" => {
                let status = {
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key)
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    let mut next = tuner.config().clone();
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
                    tuner.update_config(next);
                    tuner.status()
                };
                Ok(json!({
                    "ok": true,
                    "instance_id": canonical_id,
                    "action": "enable",
                    "status": status,
                }))
            }
            "disable" => {
                let status = {
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key)
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    let mut next = tuner.config().clone();
                    next.enabled = false;
                    tuner.update_config(next);
                    tuner.status()
                };
                Ok(json!({
                    "ok": true,
                    "instance_id": canonical_id,
                    "action": "disable",
                    "status": status,
                }))
            }
            "set_dry_run" => {
                let dr = req_dry_run.ok_or_else(|| {
                    MonarrError::Parse("set_dry_run requires boolean 'dry_run'".into())
                })?;
                let status = {
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key)
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    let mut next = tuner.config().clone();
                    next.dry_run = dr;
                    tuner.update_config(next);
                    tuner.status()
                };
                Ok(json!({
                    "ok": true,
                    "instance_id": canonical_id,
                    "action": "set_dry_run",
                    "status": status,
                }))
            }
            "step" => {
                let qb = self.transfers.qbit_backend(Some(&canonical_id)).await?;
                self.ensure_qbit_backend_writable(&qb, "qbit_tuner_control")
                    .await?;
                let prefs = qb.get_safe_preferences().await?;
                let srv = qb.cached_server_state().await;
                let rss = Self::read_managed_rss_for_cfg(&cfg_snap, &qbit_cfg);
                let telem =
                    monarr_clients::qbit_tuner::QbitTunerTelemetry::from_server_state(&srv, rss);

                let (proposal, evaluation, patch_to_apply, status) = {
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key)
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    let is_dry = tuner.config().dry_run;
                    if tuner.status().active_trial.is_some() {
                        let eval = tuner.evaluate_active_trial(&telem);
                        let rb = if !is_dry {
                            eval.rollback_patch.clone()
                        } else {
                            None
                        };
                        (None, Some(eval), rb, tuner.status())
                    } else {
                        let prop = tuner.propose_trial(&prefs, &telem)?;
                        let p = if !is_dry {
                            prop.as_ref().map(|x| x.patch.clone())
                        } else {
                            None
                        };
                        (prop, None, p, tuner.status())
                    }
                };
                let applied = if let Some(ref patch) = patch_to_apply {
                    qb.patch_safe_preferences(patch).await?;
                    true
                } else {
                    false
                };
                Ok(json!({
                    "ok": true,
                    "instance_id": canonical_id,
                    "action": "step",
                    "applied": applied,
                    "proposal": proposal,
                    "evaluation": evaluation,
                    "status": status,
                }))
            }
            "apply" => {
                let qb = self.transfers.qbit_backend(Some(&canonical_id)).await?;
                self.ensure_qbit_backend_writable(&qb, "qbit_tuner_control")
                    .await?;
                let preview_only = req_dry_run.unwrap_or(false);
                let existing_patch = {
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key.clone())
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    tuner.status().active_trial.map(|t| t.patch)
                };
                let (patch_opt, status) = if let Some(patch) = existing_patch {
                    let st = self
                        .qbit_tuners
                        .lock()
                        .await
                        .get(&key)
                        .map(|t| t.status());
                    (Some(patch), st)
                } else {
                    let prefs = qb.get_safe_preferences().await?;
                    let srv = qb.cached_server_state().await;
                    let rss = Self::read_managed_rss_for_cfg(&cfg_snap, &qbit_cfg);
                    let telem = monarr_clients::qbit_tuner::QbitTunerTelemetry::from_server_state(
                        &srv, rss,
                    );
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key)
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    let prop = tuner.propose_trial(&prefs, &telem)?;
                    (prop.map(|p| p.patch), Some(tuner.status()))
                };
                let Some(patch) = patch_opt else {
                    return Ok(json!({
                        "ok": false,
                        "dry_run": preview_only,
                        "applied": false,
                        "instance_id": canonical_id,
                        "action": "apply",
                        "reason": "no pending tuner proposal (enable tuner or clear RSS pressure first)",
                        "status": status,
                    }));
                };
                if preview_only {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "applied": false,
                        "instance_id": canonical_id,
                        "action": "apply",
                        "patch": patch,
                        "status": status,
                    }));
                }
                let updated = qb.patch_safe_preferences(&patch).await?;
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "applied": true,
                    "instance_id": canonical_id,
                    "action": "apply",
                    "patch": patch,
                    "preferences": updated,
                    "status": status,
                }))
            }
            "rollback" => {
                let preview_only = req_dry_run.unwrap_or(false);
                if preview_only {
                    let guard = self.qbit_tuners.lock().await;
                    let st = guard.get(&key).map(|t| t.status());
                    let avail = st.as_ref().is_some_and(|s| s.rollback_available);
                    return Ok(json!({
                        "ok": avail,
                        "dry_run": true,
                        "applied": false,
                        "instance_id": canonical_id,
                        "action": "rollback",
                        "rollback_available": avail,
                        "status": st,
                    }));
                }
                let (rb_patch, status) = {
                    let mut guard = self.qbit_tuners.lock().await;
                    let tuner = guard
                        .entry(key)
                        .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
                    let patch = tuner.force_rollback();
                    (patch, tuner.status())
                };
                let applied = if let Some(ref patch) = rb_patch {
                    let qb = self.transfers.qbit_backend(Some(&canonical_id)).await?;
                    self.ensure_qbit_backend_writable(&qb, "qbit_tuner_control")
                        .await?;
                    qb.patch_safe_preferences(patch).await?;
                    true
                } else {
                    false
                };
                Ok(json!({
                    "ok": true,
                    "dry_run": false,
                    "applied": applied,
                    "instance_id": canonical_id,
                    "action": "rollback",
                    "rollback_patch": rb_patch,
                    "status": status,
                }))
            }
            other => Err(MonarrError::Parse(format!(
                "unknown qbit_tuner_control action '{other}'; expected enable, disable, set_dry_run, step, apply, or rollback"
            ))),
        }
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
        if let Some(inst) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            let qb = self.transfers.qbit_backend(Some(inst)).await?;
            self.ensure_qbit_backend_writable(&qb, "transfer_set_comment")
                .await?;
            qb.set_comment(&clean_hashes, comment).await?;
        } else {
            let mut grouped: std::collections::BTreeMap<
                String,
                (Arc<QbittorrentBackend>, Vec<String>),
            > = std::collections::BTreeMap::new();
            for h in &clean_hashes {
                let qb = self.transfers.find_qbit_backend_for_transfer(h).await?;
                self.ensure_qbit_backend_writable(&qb, "transfer_set_comment")
                    .await?;
                grouped
                    .entry(qb.instance_id().to_ascii_lowercase())
                    .or_insert_with(|| (qb, Vec::new()))
                    .1
                    .push(h.clone());
            }
            for (_, (qb, group_hashes)) in grouped {
                qb.set_comment(&group_hashes, comment).await?;
            }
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
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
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
        if let Some(inst) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            let qb = self.transfers.qbit_backend(Some(inst)).await?;
            self.ensure_qbit_backend_writable(&qb, "transfer_add_peers")
                .await?;
            let resp = qb.add_peers(&clean_hashes, &clean_peers).await?;
            results.insert(qb.instance_id().to_string(), resp);
        } else {
            let mut grouped: std::collections::BTreeMap<
                String,
                (Arc<QbittorrentBackend>, Vec<String>),
            > = std::collections::BTreeMap::new();
            for h in &clean_hashes {
                let qb = self.transfers.find_qbit_backend_for_transfer(h).await?;
                self.ensure_qbit_backend_writable(&qb, "transfer_add_peers")
                    .await?;
                grouped
                    .entry(qb.instance_id().to_ascii_lowercase())
                    .or_insert_with(|| (qb, Vec::new()))
                    .1
                    .push(h.clone());
            }
            for (_, (qb, group_hashes)) in grouped {
                let id = qb.instance_id().to_string();
                let resp = qb.add_peers(&group_hashes, &clean_peers).await?;
                results.insert(id, resp);
            }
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
                    let preflight_only = req
                        .get("preflight_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !dry_run && !preflight_only {
                        self.ensure_mutations_allowed("torrent_create").await?;
                    }
                    let raw_source = req
                        .get("source_path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            MonarrError::Parse("torrent_create requires 'source_path'".into())
                        })?;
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
                    let private = req.get("private").and_then(Value::as_bool).unwrap_or(true);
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
                            format!("Monarr/{}", env!("CARGO_PKG_VERSION")),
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
                            created_by: format!("Monarr/{}", env!("CARGO_PKG_VERSION")),
                        }
                    };
                    if piece_size.is_some() {
                        opts.piece_length = piece_size;
                    }
                    if comment.is_some() {
                        opts.comment = comment;
                    }

                    let out_c = out_path.clone();
                    let built = tokio::task::spawn_blocking(move || -> Result<_> {
                        let built = monarr_maker::build_torrent(&opts)?;
                        Self::write_private_file_0600(&out_c, &built.bytes)?;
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
                        "info_hash_v1": built.metainfo.info_hash_v1_hex,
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
            langs_json: Option<String>,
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
        let default_profile_idx = 0usize;

        let catalog_map = self
            .db
            .with_conn_map(
                move |conn| {
                    let sql = if kind_filter.is_some() {
                        "SELECT id, kind, title FROM catalog_items WHERE kind = ?1 ORDER BY title ASC, id ASC"
                    } else {
                        "SELECT id, kind, title FROM catalog_items ORDER BY title ASC, id ASC"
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
                        let profile_idx = match bindings.get(&cid) {
                            Some((_, true)) => continue,
                            Some((Some(pid), false)) => profiles_by_id
                                .get(pid)
                                .copied()
                                .unwrap_or(default_profile_idx),
                            _ => default_profile_idx,
                        };
                        let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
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
                            NULLIF(NULLIF(mfd.languages_json, ''), '[]'),
                            CASE
                              WHEN mfd.mediainfo_json IS NOT NULL AND json_valid(mfd.mediainfo_json) = 1
                              THEN NULLIF(json_extract(mfd.mediainfo_json, '$.subtitle_tracks'), '[]')
                              ELSE NULL
                            END,
                            CASE
                              WHEN (mfd.languages_json IS NULL OR mfd.languages_json IN ('', '[]'))
                                   AND mfd.mediainfo_json IS NOT NULL AND json_valid(mfd.mediainfo_json) = 1
                              THEN NULLIF(json_extract(mfd.mediainfo_json, '$.audio_languages'), '[]')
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
                             WHERE mf.superseded = 0 AND ci.kind = ?1 AND mf.id > ?2
                             ORDER BY mf.id ASC
                             LIMIT ?3"
                        ),
                        (true, false) => wanted_media_files_sql!(
                            "FROM media_files mf
                             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND ci.kind = ?1
                             ORDER BY mf.id ASC
                             LIMIT ?2"
                        ),
                        (false, true) => wanted_media_files_sql!(
                            "FROM media_files mf
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0 AND mf.id > ?1
                             ORDER BY mf.id ASC
                             LIMIT ?2"
                        ),
                        (false, false) => wanted_media_files_sql!(
                            "FROM media_files mf
                             LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                             WHERE mf.superseded = 0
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
                            langs_json: r.get(3)?,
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
            let audio_langs = monarr_postprocess::subtitles::parse_cached_audio_languages_json(
                mf.langs_json.as_deref().or(mf.audio_langs_json.as_deref()),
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
                        missing_slots: slots,
                        unsynced_track_ids: unsynced_tracks,
                    },
                ));
            }
        }
        kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
        Ok(kept.into_iter().map(|(_, rec)| rec).collect())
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

        let all_wanted: Arc<Vec<WantedSubtitleRecord>> = if let Some(cached) =
            self.wanted_subtitles_cache.get_fresh(kind_filter)
        {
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

    pub(super) async fn subtitles_handle_delete_track(&self, req: &Value) -> Result<Value> {
        let track_id = req
            .get("track_id")
            .or_else(|| req.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'track_id'".into()))?;
        let track = monarr_postprocess::providers::get_subtitle_track(&self.db, track_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("subtitle track '{track_id}' not found"))
            })?;
        self.ensure_item_mutations_allowed(&track.catalog_item_id, "subtitles_delete_track")
            .await?;
        let deleted =
            monarr_postprocess::providers::delete_subtitle_track(&self.db, track_id).await?;
        let p = std::path::Path::new(&track.path);
        let is_sub_ext = p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub"
            )
        });
        let mut file_removed = false;
        if is_sub_ext && p.exists() {
            file_removed = tokio::fs::remove_file(p).await.is_ok();
        }
        let _ = monarr_postprocess::providers::record_subtitle_history(
            &self.db,
            &monarr_postprocess::SubtitleHistoryRow {
                id: format!(
                    "sh-del-{}-{}",
                    track.id,
                    chrono::Utc::now().timestamp_millis()
                ),
                catalog_item_id: Some(track.catalog_item_id),
                media_file_id: Some(track.media_file_id),
                action: "deleted".into(),
                language: track.language,
                forced: track.forced,
                hearing_impaired: track.hearing_impaired,
                provider: track.provider,
                provider_sub_id: track.provider_sub_id,
                score: track.score,
                sync_engine: Some(track.sync_engine),
                detail_json: json!({ "path": track.path, "file_removed": file_removed }),
                created_at: chrono::Utc::now(),
            },
        )
        .await;
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({ "deleted": deleted, "track_id": track_id, "file_removed": file_removed }))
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
        let written_path = monarr_postprocess::write_sidecar_atomic(&mf.path, &dest, &content)?;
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
            sha256: None,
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

    pub(super) async fn subtitles_handle_blacklist_track(&self, req: &Value) -> Result<Value> {
        let track_opt = if let Some(tid) = req
            .get("track_id")
            .or_else(|| req.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            monarr_postprocess::providers::get_subtitle_track(&self.db, tid).await?
        } else {
            None
        };
        let (
            mf_id,
            cat_id,
            provider,
            provider_sub_id,
            language,
            release_name,
            sidecar_path,
            track_id,
        ) = if let Some(t) = track_opt {
            (
                t.media_file_id,
                t.catalog_item_id,
                t.provider.unwrap_or_else(|| "manual".to_string()),
                t.provider_sub_id.unwrap_or_else(|| t.id.clone()),
                t.language,
                t.release_name,
                Some(t.path),
                Some(t.id),
            )
        } else {
            let mf_id = req
                .get("media_file_id")
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing 'track_id' or 'media_file_id'".into()))?
                .to_string();
            let mf =
                self.db.get_media_file(&mf_id).await?.ok_or_else(|| {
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
                None,
            )
        };
        self.ensure_item_mutations_allowed(&cat_id, "subtitles_blacklist_track")
            .await?;
        let reason = req
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("blacklisted by user")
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
        monarr_postprocess::providers::add_to_subtitle_blacklist(&self.db, &entry).await?;
        if let Some(ref tid) = track_id {
            let _ = monarr_postprocess::providers::delete_subtitle_track(&self.db, tid).await;
        }
        if let Some(ref path_s) = sidecar_path {
            let p = std::path::Path::new(path_s);
            if p.exists() {
                let _ = tokio::fs::remove_file(p).await;
            }
        }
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
        let query = monarr_postprocess::SubtitleSearchQuery {
            media_file_id: "probe".into(),
            catalog_item_id: "probe".into(),
            media_kind: MediaKind::Movie,
            title: "The Matrix".into(),
            year: Some(1999),
            season: None,
            episode: None,
            imdb_id: Some("tt0133093".into()),
            tmdb_id: Some(603),
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: monarr_postprocess::HearingImpairedPolicy::Include,
            moviehash: None,
            moviebytesize: None,
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        };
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
