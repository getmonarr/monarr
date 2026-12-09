#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    pub(super) async fn cp_status_json(&self) -> Result<Value> {
        let (instance_name, lock_runtime_mutations, compat_shims) = {
            let cfg = self.config.read().await;
            (
                cfg.general.instance_name.clone(),
                cfg.general.lock_runtime_mutations,
                json!({
                    "sonarr": cfg.web.enable_sonarr_compat,
                    "radarr": cfg.web.enable_radarr_compat,
                    "seerr": cfg.web.enable_seerr_compat,
                    "torznab": cfg.web.enable_torznab_proxy,
                    "prowlarr": true,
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
            feature = "collections"
        ));
        let postprocess_available = postprocess_worker_compiled
            && monarr_core::POSTPROCESS_CAPABLE_MODULES
                .iter()
                .any(|&id| self.registry.is_enabled_sync(id));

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
            "runtime_mutations_locked": lock_runtime_mutations,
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
            status["clients"] = serde_json::to_value(self.transfers.client_versions().await)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
        }

        Ok(status)
    }

    pub(super) async fn cp_patch_config(&self, patch: Value) -> Result<Value> {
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
        let (
            mut redacted,
            prev_modules,
            module_toggles,
            plex_snapshot_opt,
            proxy_cfg_opt,
            torznab_enabled_opt,
            crossseed_cfg_opt,
            disable_share_limits_now,
        ) = {
            let mut cfg = self.config.write().await;
            let prev_modules = cfg.modules.clone();
            let mut candidate = cfg.clone();
            candidate.apply_json_patch(&patch)?;
            validate_config_patch_policy(&cfg, &candidate, &patch)?;
            *cfg = candidate;
            let mut module_toggles: Vec<(ModuleId, bool)> = Vec::new();
            if patch.get("modules").is_some() {
                for &id in ModuleId::ALL {
                    let prev_enabled = prev_modules.is_enabled(id);
                    let next_enabled = cfg.modules.is_enabled(id);
                    if id == ModuleId::Web && !next_enabled {
                        cfg.modules = prev_modules;
                        return Err(MonarrError::Policy(
                            "cannot disable core 'web' module at runtime; stop the daemon or set [modules] web = false before boot".into(),
                        ));
                    }
                    if !self.registry.is_compiled_sync(id) {
                        if !prev_enabled && next_enabled {
                            cfg.modules = prev_modules;
                            return Err(MonarrError::ModuleNotCompiled(id));
                        }
                        continue;
                    }
                    if prev_enabled != next_enabled
                        || self.registry.is_enabled_sync(id) != next_enabled
                    {
                        module_toggles.push((id, next_enabled));
                    }
                }
            }
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            if patch.get("media").is_some() {
                self.media.update_media_config(cfg.media.clone());
            }
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            if patch.get("general").is_some() {
                self.media
                    .set_mutation_policy(cfg.general.mutation_policy());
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
            #[cfg(feature = "plex")]
            self.plex.update_config(&cfg);
            #[cfg(feature = "requests")]
            self.seerr.update_config(cfg.arr.requests.clone());
            #[cfg(feature = "policy-sync")]
            self.recyclarr.update_config(cfg.arr.policy_sync.clone());
            #[cfg(feature = "retention")]
            self.maintainerr.update_config(cfg.arr.retention.clone());
            #[cfg(feature = "media-subtitles")]
            self.bazarr.update_config(
                cfg.media.subtitle_languages.clone(),
                cfg.media
                    .opensubtitles_api_key
                    .as_ref()
                    .map(|s| s.expose_secret().to_string()),
            );
            let plex_rt = if patch.get("plex").is_some() {
                Some(json!({
                    "enabled": cfg.plex.enabled,
                    "url": cfg.plex.url,
                    "machine_id": cfg.plex.machine_id,
                    "sections": cfg.plex.sections,
                    "path_mappings": cfg.plex.path_mappings,
                    "artwork_mode": cfg.plex.artwork_mode,
                    "defer_maintenance_during_streams": cfg.plex.defer_maintenance_during_streams,
                }))
            } else {
                None
            };
            let proxy_cfg_opt = patch
                .get("indexers_proxy")
                .map(|_| cfg.indexers_proxy.clone());
            let torznab_enabled_opt = patch
                .get("web")
                .and_then(|w| w.get("enable_torznab_proxy"))
                .map(|_| cfg.web.enable_torznab_proxy);
            let crossseed_cfg_opt = patch.get("crossseed").map(|_| cfg.crossseed.clone());
            let disable_share_limits_now = patch.get("guardian").is_some()
                && cfg.guardian.disable_qbt_default_share_limits
                && !cfg.guardian.dry_run
                && !cfg.general.lock_runtime_mutations;
            if patch.get("web").is_some() {
                *self.live_web_cfg.write().await = cfg.web.clone();
            }
            (
                cfg.to_redacted_json()?,
                prev_modules,
                module_toggles,
                plex_rt,
                proxy_cfg_opt,
                torznab_enabled_opt,
                crossseed_cfg_opt,
                disable_share_limits_now,
            )
        };
        if !module_toggles.is_empty() {
            let mut applied: Vec<ModuleId> = Vec::new();
            for (id, next_enabled) in module_toggles {
                if let Err(err) = self.apply_module_toggle(id, next_enabled).await {
                    for prev_id in applied.into_iter().rev() {
                        let _ = self
                            .apply_module_toggle(prev_id, prev_modules.is_enabled(prev_id))
                            .await;
                    }
                    self.config.write().await.modules = prev_modules;
                    return Err(err);
                }
                applied.push(id);
            }
            redacted = self.config.read().await.to_redacted_json()?;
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
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        if patch.get("clients").is_some() {
            let hydrated_cfg = {
                let mut cfg = self.config.write().await;
                crate::transition::hydrate_vault_secrets_into_config(
                    &self.db,
                    &self.vault,
                    &mut cfg,
                )
                .await;
                cfg.clone()
            };
            self.transfers.update_cfg(hydrated_cfg.clients.clone());
            #[cfg(feature = "bt-external")]
            {
                self.reconcile_external_transfer_backends(&hydrated_cfg)
                    .await?;
            }
            redacted = hydrated_cfg.to_redacted_json()?;
        }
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
        if let Some(plex_rt) = plex_snapshot_opt {
            let _ = self.db.set_kv("plex:runtime_config", &plex_rt).await;
        }
        let sanitized_patch = sanitize_config_patch_for_overlay(&patch);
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
        if patch.get("clients").is_some() || patch.get("globe").is_some() {
            self.globe_inputs_cache.invalidate();
        }
        #[cfg(feature = "media-subtitles")]
        if patch.get("subtitles").is_some()
            || patch.get("arr").is_some()
            || patch.get("modules").is_some()
        {
            self.wanted_subtitles_cache.invalidate();
        }
        Ok(redacted)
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

        let url = req
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                req_preset_spec
                    .as_ref()
                    .map(|p| p.default_url)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| MonarrError::Parse("indexer `url` is required".into()))?
            .to_string();
        let lower_url = url.to_ascii_lowercase();
        if !(lower_url.starts_with("http://") || lower_url.starts_with("https://")) {
            return Err(MonarrError::Parse(
                "indexer `url` must start with `http://` or `https://`".into(),
            ));
        }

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
        let roots = if requested_roots.is_empty() {
            self.configured_scan_roots().await
        } else {
            requested_roots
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
                id: "sonarr",
                name: "Sonarr",
                default_port: 8989,
                ping_path: "/ping",
                recommended_modules: &["media-tv"],
            },
            TargetSpec {
                id: "radarr",
                name: "Radarr",
                default_port: 7878,
                ping_path: "/ping",
                recommended_modules: &["media-movies"],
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
                    probe_url_http(&http_no_proxy, &url).await
                } else if let Some(ref base) = plex_url_opt {
                    if parse_loopback_port(base).is_none() {
                        let url = format!("{}{}", base.trim_end_matches('/'), spec.ping_path);
                        probe_url_http(&http_no_proxy, &url).await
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

        let discovery = self.discover_local_arr().await?;

        #[cfg(feature = "indexers")]
        let indexers_sync = match self.sync_indexers().await {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(feature = "indexers"))]
        let indexers_sync = json!({
            "available": false,
            "reason": "indexers feature not compiled"
        });

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let library_discover = match self
            .discover_library(json!({
                "roots": parsed.roots,
                "sync_arr": true,
                "dry_run": parsed.dry_run,
            }))
            .await
        {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        let library_discover = json!({
            "available": false,
            "reason": "media feature not compiled"
        });

        let mut modules_toggled: Vec<String> = Vec::new();
        let mut module_toggle_skipped_reason: Option<String> = None;

        if parsed.enable_matching_modules {
            let locked = self.config.read().await.general.lock_runtime_mutations;
            if locked {
                module_toggle_skipped_reason =
                    Some("runtime mutations are locked in shadow mode; modules not toggled".into());
            } else if let Some(recs) = discovery
                .get("recommended_modules")
                .and_then(|v| v.as_array())
            {
                for slug in recs.iter().filter_map(|v| v.as_str()) {
                    if let Some(id) = ModuleId::parse(slug) {
                        if self.registry.set_enabled(id, true).await.is_ok() {
                            self.config.write().await.modules.set_enabled(id, true);
                            modules_toggled.push(id.as_str().to_string());
                        }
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
                self.http_client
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

        Ok(json!({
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
                "guardian_dry_run": cfg.guardian.lock_dry_run || cfg.guardian.dry_run,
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

    pub(super) async fn cp_secrets_list(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let stored = self.db.list_vault_secrets_meta().await?;
        let mut by_key: std::collections::HashMap<String, monarr_db::VaultSecretMeta> =
            stored.into_iter().map(|m| (m.key.clone(), m)).collect();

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
        let mut custom: Vec<_> = by_key.into_values().collect();
        custom.sort_by(|a, b| a.key.cmp(&b.key));
        for meta in custom {
            entries.push(SecretCatalogEntry {
                key: meta.key,
                label: meta.label,
                description: "Custom vault credential".to_string(),
                setup_hint: "Referenced via `${secret:<key>}` or API.".to_string(),
                configured: true,
                hint: Some(meta.hint),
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
        let hidden_slots = self.load_hidden_vault_slots().await;
        let shown_slots = self.load_shown_vault_slots().await;
        Ok(json!({
            "secrets": entries,
            "hidden_slots": hidden_slots,
            "shown_slots": shown_slots,
            "encryption": "aes-256-gcm",
            "write_only": true,
            "btn_rpc_wired": btn_wired,
        }))
    }

    pub(super) async fn cp_secrets_set(&self, key: &str, req: Value) -> Result<Value> {
        let key = validate_secret_key(key)?;
        let raw_value = req
            .get("value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse("missing or empty `value` field in secret request".into())
            })?;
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

        let hint = mask_secret_hint(raw_value);
        let (ciphertext, nonce) = self.vault.seal(&key, raw_value)?;
        self.db
            .upsert_vault_secret(&key, &ciphertext, &nonce, &label, &hint)
            .await?;

        let wired = if key == "btn.api_key" {
            let btn_wired = self.wire_btn_secret().await?;
            let _ = self.load_native_indexers_from_db().await?;
            btn_wired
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
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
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
            let cfg_snap = {
                let mut cfg = self.config.write().await;
                crate::transition::rehydrate_vault_secrets_with_keys(
                    &self.db,
                    &self.vault,
                    &mut cfg,
                    Some(&force_keys),
                )
                .await;
                cfg.clone()
            };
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
        } else if key == "web.seerr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.seerr_compat_api_key =
                Some(monarr_core::SecretString::new(raw_value.to_string()));
            *self.live_web_cfg.write().await = cfg.web.clone();
            true
        } else {
            false
        };

        let verify_result = if !verify {
            None
        } else {
            Some(self.verify_vault_secret_live(&key).await?)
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
        let deleted = self.db.delete_vault_secret(&key).await?;
        if key == "btn.api_key" {
            let _ = self.wire_btn_secret().await;
            let _ = self.load_native_indexers_from_db().await;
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
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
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
        } else if key == "web.sonarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.sonarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "web.radarr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.radarr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
        } else if key == "qbit.password"
            || key == "clients.qbittorrent.password"
            || (key.starts_with("clients.qbittorrent.") && key.ends_with(".password"))
            || key == "qbit.api_key"
            || key == "clients.qbittorrent.api_key"
            || (key.starts_with("clients.qbittorrent.") && key.ends_with(".api_key"))
        {
            #[allow(unused_variables)]
            let cfg_snap = {
                let mut cfg = self.config.write().await;
                if let Some(ref mut qb) = cfg.clients.qbittorrent {
                    if qb.vault_password_keys().iter().any(|k| k == &key) {
                        qb.password = monarr_core::SecretString::new(String::new());
                    }
                    if qb.vault_api_key_keys().iter().any(|k| k == &key)
                        || key
                            == format!("clients.qbittorrent.{}.api_key", qb.effective_instance_id())
                    {
                        qb.api_key = None;
                    }
                }
                for qb in &mut cfg.clients.qbittorrent_instances {
                    if qb.vault_password_keys().iter().any(|k| k == &key) {
                        qb.password = monarr_core::SecretString::new(String::new());
                    }
                    if qb.vault_api_key_keys().iter().any(|k| k == &key)
                        || key
                            == format!("clients.qbittorrent.{}.api_key", qb.effective_instance_id())
                    {
                        qb.api_key = None;
                    }
                }
                crate::transition::hydrate_vault_secrets_into_config(
                    &self.db,
                    &self.vault,
                    &mut cfg,
                )
                .await;
                cfg.clone()
            };
            #[cfg(feature = "bt-external")]
            {
                let _ = self.reconcile_external_transfer_backends(&cfg_snap).await;
            }
        } else if key == "web.seerr_compat_api_key" {
            let mut cfg = self.config.write().await;
            cfg.web.seerr_compat_api_key = None;
            *self.live_web_cfg.write().await = cfg.web.clone();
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
        let (batches, clients) = self.load_globe_inputs_swr().await;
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
        let hash_opt = info_hash.map(|s| s.to_string());
        let backend_opt = crate::globe::parse_backend_filter(backend)
            .map(|k| crate::globe::backend_key(k).to_string());
        if mode.eq_ignore_ascii_case("timelapse") {
            let res = self
                .db
                .query_globe_timelapse(range, hash_opt, backend_opt, home)
                .await?;
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
        } else {
            let res = self
                .db
                .query_globe_cumulative(range, hash_opt, backend_opt, home)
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
        let (media_roots_exist, plex_mappings_valid, rss_mib) =
            tokio::task::spawn_blocking(move || {
                let roots_ok = !configured_media_roots.is_empty()
                    && configured_media_roots.iter().all(|p| p.exists());
                let mappings_ok = mapping_checks.iter().all(|(monarr_p, plex_p)| {
                    !monarr_p.is_empty()
                        && !plex_p.is_empty()
                        && std::path::Path::new(monarr_p).exists()
                });
                let rss_mib = read_linux_rss_mib();
                (roots_ok, mappings_ok, rss_mib)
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
        let guardian_locked = cfg.guardian.dry_run || cfg.guardian.lock_dry_run;
        let qbit_instance_count = cfg.clients.all_qbittorrent_configs().len();

        let mut checks = Vec::new();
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
            "label": "HnR Guardian Dry-Run Guard",
            "status": if guardian_locked { "ok" } else { "warn" },
            "detail": format!("dry_run={}, lock_dry_run={}", cfg.guardian.dry_run, cfg.guardian.lock_dry_run)
        }));
        checks.push(json!({
            "id": "bt_whitelist",
            "label": "qBittorrent External Client Whitelist",
            "status": if qbit_instance_count > 0 { "ok" } else { "warn" },
            "detail": format!("qBittorrent fleet instances configured: {qbit_instance_count} (BTN/PTP external client version verification enforced)")
        }));
        checks.push(json!({
            "id": "memory_headroom",
            "label": "Container RSS Headroom",
            "status": match rss_mib {
                Some(v) if v >= 180.0 => "block",
                Some(v) if v >= 140.0 => "warn",
                _ => "ok",
            },
            "detail": match rss_mib {
                Some(v) => format!("{v:.1} MiB RSS (target <= 180 MiB inside 256 MiB limit)"),
                None => "RSS metric sampled via /proc/self/statm on Linux container".to_string(),
            }
        }));

        Ok(json!({
            "mode": mode,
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
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let api_key = query_params.get("apikey").cloned();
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
            apikey: api_key.clone(),
            extended: query_params.get("extended").and_then(|s| s.parse().ok()),
        };
        let target_id = indexer_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("all");
        let download_prefix = "";
        let resp = self
            .indexers
            .torznab_service()
            .handle_api_request(target_id, &req, download_prefix, api_key.as_deref())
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
        let payload = self
            .indexers
            .torznab_service()
            .handle_download_request(indexer_id, token)
            .await?;
        Ok((
            payload.bytes,
            payload
                .content_type
                .unwrap_or_else(|| "application/x-bittorrent".to_string()),
            payload
                .filename
                .unwrap_or_else(|| "release.torrent".to_string()),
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

    pub(super) async fn build_library_artwork_enrichment(&self) -> Result<Value> {
        let plex_cfg = self.config.read().await.effective_plex_config();
        let plex_mode = if self.registry.is_enabled_sync(ModuleId::Plex) {
            plex_cfg.artwork_mode.to_ascii_lowercase()
        } else {
            "off".to_string()
        };
        let catalog_items = {
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            {
                self.media.list_items(None).await.unwrap_or_default()
            }
            #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
            {
                self.db.list_catalog_items(None).await.unwrap_or_default()
            }
        };
        let artwork_rows = self.db.list_all_catalog_artwork().await.unwrap_or_default();
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();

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
            let cid = it.id;
            let px_opt = plex_map.get(&cid);

            let resolve_slot =
                |kind: &str, meta_key: &str| -> (Option<String>, Option<String>, bool) {
                    let row_opt = art_map.get(&(cid.clone(), kind.to_string()));
                    let px_has = px_opt.is_some_and(|p| {
                        if kind == "fanart" {
                            p.art_path.as_deref().is_some_and(|s| !s.is_empty())
                        } else {
                            p.thumb_path.as_deref().is_some_and(|s| !s.is_empty())
                        }
                    });
                    let meta_has = it
                        .metadata_json
                        .get(meta_key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());

                    if let Some(row) = row_opt {
                        if row.pinned {
                            let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                            return (Some(signed), Some(row.source.clone()), true);
                        }
                        if plex_mode == "prefer_plex" && px_has {
                            let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                            return (Some(signed), Some("plex".to_string()), false);
                        }
                        if row.source == "plex" && plex_mode == "off" && !meta_has {
                            return (None, None, false);
                        }
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some(row.source.clone()), false);
                    }
                    if plex_mode == "prefer_plex" && px_has {
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some("plex".to_string()), false);
                    }
                    if meta_has {
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some("native".to_string()), false);
                    }
                    if plex_mode != "off" && px_has {
                        let signed = self.artwork_store.sign_url_for(&cid, kind, -1);
                        return (Some(signed), Some("plex".to_string()), false);
                    }
                    (None, None, false)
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
                #[cfg(any(feature = "media-tv", feature = "media-movies"))]
                {
                    match self.media.verify_tmdb_api_key().await {
                        Ok(msg) => Ok(json!({ "ok": true, "message": msg })),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
                {
                    Ok(json!({ "ok": false, "error": "media features disabled in build" }))
                }
            }
            "plex.token" => {
                #[cfg(feature = "plex")]
                {
                    let vault_tok = self.open_vault_secret_opt("plex.token").await?;
                    let (plex_url, cfg_tok) = {
                        let cfg = self.config.read().await;
                        (cfg.plex.url.clone(), cfg.plex.token.clone())
                    };
                    if plex_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none()
                    {
                        return Ok(json!({
                            "ok": false,
                            "error": "Plex server URL not configured yet — use Sign in with Plex to auto-discover & connect."
                        }));
                    }
                    let tok = vault_tok.or(cfg_tok);
                    if tok
                        .as_ref()
                        .map(|s| s.expose_secret().trim())
                        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
                        .is_none()
                    {
                        return Ok(json!({
                            "ok": false,
                            "error": "Plex token not set — sign in with Plex or save `plex.token` first."
                        }));
                    }
                    match self
                        .plex
                        .test_connection_and_mappings(
                            None,
                            tok.as_ref().map(|s| s.expose_secret()),
                            None,
                        )
                        .await
                    {
                        Ok(rep) => {
                            let server_name = rep
                                .pointer("/identity/friendly_name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("Plex Media Server");
                            let sections_count = rep
                                .get("sections")
                                .and_then(Value::as_array)
                                .map(|a| a.len())
                                .unwrap_or(0);
                            Ok(json!({
                                "ok": true,
                                "message": format!("Connected to Plex ({server_name}, {sections_count} sections)"),
                                "details": rep,
                            }))
                        }
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                #[cfg(not(feature = "plex"))]
                {
                    Ok(json!({ "ok": false, "error": "plex feature disabled in build" }))
                }
            }
            k if k == "qbit.password"
                || k == "clients.qbittorrent.password"
                || (k.starts_with("clients.qbittorrent.") && k.ends_with(".password")) =>
            {
                let qb_opt = {
                    let cfg = self.config.read().await;
                    let all = cfg.clients.all_qbittorrent_configs();
                    if let Some(inst_id) = k
                        .strip_prefix("clients.qbittorrent.")
                        .and_then(|s| s.strip_suffix(".password"))
                    {
                        all.iter()
                            .find(|q| q.effective_instance_id().eq_ignore_ascii_case(inst_id))
                            .cloned()
                            .or_else(|| all.into_iter().next())
                    } else {
                        all.into_iter().next()
                    }
                };
                let Some(qb) = qb_opt else {
                    return Ok(json!({
                        "ok": false,
                        "error": "No qBittorrent URL configured in monarr.toml."
                    }));
                };
                let base = qb.url.trim().trim_end_matches('/');
                if base.is_empty() {
                    return Ok(json!({
                        "ok": false,
                        "error": "No qBittorrent URL configured in monarr.toml."
                    }));
                }
                let http = &self.http_client_no_proxy;

                let ver_url = format!("{base}/api/v2/app/version");
                match http
                    .get(&ver_url)
                    .timeout(std::time::Duration::from_secs(10))
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        let ver = resp.text().await.unwrap_or_default();
                        let trimmed = ver.trim();
                        if !trimmed.is_empty() && !trimmed.starts_with('<') {
                            return Ok(json!({
                                "ok": true,
                                "message": format!("qBittorrent {trimmed} reachable (LAN auth bypass active — password optional)"),
                            }));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return Ok(json!({
                            "ok": false,
                            "error": format!("Failed to reach qBittorrent at {base}: {e}"),
                        }));
                    }
                }

                let mut vault_pass = self.open_vault_secret_opt(k).await?;
                if vault_pass.is_none() {
                    for candidate_key in qb.vault_password_keys() {
                        if let Some(sec) = self.open_vault_secret_opt(&candidate_key).await? {
                            vault_pass = Some(sec);
                            break;
                        }
                    }
                }
                let cfg_pass = {
                    let raw = qb.password.expose_secret().trim();
                    if raw.is_empty() || raw.starts_with("${secret:") || raw == "[REDACTED]" {
                        None
                    } else {
                        Some(qb.password.clone())
                    }
                };
                let Some(pass) = vault_pass.or(cfg_pass) else {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("qBittorrent requires WebUI login — save {k} first.")
                    }));
                };

                let login_url = format!("{base}/api/v2/auth/login");
                let login_resp = http
                    .post(&login_url)
                    .timeout(std::time::Duration::from_secs(10))
                    .form(&[
                        ("username", qb.username.as_str()),
                        ("password", pass.expose_secret()),
                    ])
                    .send()
                    .await;
                match login_resp {
                    Ok(resp) if resp.status().is_success() => {
                        let cookie_hdr = resp
                            .headers()
                            .get_all(reqwest::header::SET_COOKIE)
                            .iter()
                            .filter_map(|hv| hv.to_str().ok())
                            .filter_map(|raw| raw.split(';').next().map(str::trim))
                            .filter(|kv| !kv.is_empty())
                            .collect::<Vec<_>>()
                            .join("; ");
                        let body = resp.text().await.unwrap_or_default();
                        if body.trim() == "Ok." {
                            let mut ver_req = http
                                .get(&ver_url)
                                .timeout(std::time::Duration::from_secs(10));
                            if !cookie_hdr.is_empty() {
                                ver_req = ver_req.header(reqwest::header::COOKIE, cookie_hdr);
                            }
                            let ver = match ver_req.send().await {
                                Ok(vresp) if vresp.status().is_success() => {
                                    vresp.text().await.unwrap_or_default()
                                }
                                _ => String::new(),
                            };
                            let ver_label = ver.trim();
                            let msg = if ver_label.is_empty() {
                                "qBittorrent login verified".to_string()
                            } else {
                                format!("qBittorrent {ver_label} login verified")
                            };
                            Ok(json!({ "ok": true, "message": msg }))
                        } else {
                            Ok(json!({
                                "ok": false,
                                "error": "qBittorrent WebUI login rejected (check username/password)"
                            }))
                        }
                    }
                    Ok(resp) => Ok(json!({
                        "ok": false,
                        "error": format!("qBittorrent WebUI login rejected (HTTP {})", resp.status())
                    })),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error": format!("qBittorrent WebUI login error: {e}")
                    })),
                }
            }
            "prowlarr.api_key" => {
                let prowlarr_src = {
                    let cfg = self.config.read().await;
                    cfg.arr_sync
                        .iter()
                        .find(|s| {
                            s.kind == monarr_core::config::ArrAppKind::Prowlarr
                                || s.name.to_ascii_lowercase().contains("prowlarr")
                        })
                        .cloned()
                };
                let Some(src) = prowlarr_src else {
                    return Ok(json!({
                        "ok": false,
                        "error": "No Prowlarr URL configured in arr_sync (optional when using native indexers)."
                    }));
                };
                let base = src.url.trim().trim_end_matches('/');
                if base.is_empty() {
                    return Ok(json!({
                        "ok": false,
                        "error": "No Prowlarr URL configured in arr_sync (optional when using native indexers)."
                    }));
                }
                let vault_key = self.open_vault_secret_opt("prowlarr.api_key").await?;
                let cfg_key = {
                    let raw = src.api_key.expose_secret().trim();
                    if raw.is_empty() || raw.starts_with("${secret:") || raw == "[REDACTED]" {
                        None
                    } else {
                        Some(src.api_key.clone())
                    }
                };
                let Some(api_key) = vault_key.or(cfg_key) else {
                    return Ok(json!({
                        "ok": false,
                        "error": "Save `prowlarr.api_key` first to verify live."
                    }));
                };
                let status_url = format!("{base}/api/v1/system/status");
                match self
                    .http_client_no_proxy
                    .get(&status_url)
                    .timeout(std::time::Duration::from_secs(10))
                    .header("X-Api-Key", api_key.expose_secret())
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                        let ver = body
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("ok");
                        Ok(json!({
                            "ok": true,
                            "message": format!("Prowlarr {ver} verified"),
                        }))
                    }
                    Ok(resp) => Ok(json!({
                        "ok": false,
                        "error": format!("Prowlarr verification failed (HTTP {})", resp.status())
                    })),
                    Err(e) => Ok(json!({
                        "ok": false,
                        "error": format!("Prowlarr request failed: {e}")
                    })),
                }
            }
            "btn.api_key" | "ptp.api_user" | "ptp.api_key" | "hdbits.username"
            | "hdbits.passkey" | "bhd.api_key" | "bhd.rss_key" | "filelist.username"
            | "filelist.passkey" => {
                Ok(self
                    .verify_indexer_secret_live(key)
                    .await?
                    .unwrap_or_else(|| {
                        json!({
                            "ok": false,
                            "supported": false,
                            "error": format!("Live verification is not supported for `{key}`.")
                        })
                    }))
            }
            _ => Ok(json!({
                "ok": false,
                "supported": false,
                "error": format!("Live verification is not supported for `{key}`.")
            })),
        }
    }

    pub(super) async fn verify_indexer_secret_live(&self, key: &str) -> Result<Option<Value>> {
        let is_verifiable_indexer_key = matches!(
            key,
            "btn.api_key"
                | "ptp.api_user"
                | "ptp.api_key"
                | "hdbits.username"
                | "hdbits.passkey"
                | "bhd.api_key"
                | "bhd.rss_key"
                | "filelist.username"
                | "filelist.passkey"
        );
        if !is_verifiable_indexer_key {
            return Ok(None);
        }

        #[cfg(not(feature = "indexers"))]
        {
            Ok(Some(json!({
                "ok": false,
                "error": "indexers feature disabled in build"
            })))
        }
        #[cfg(feature = "indexers")]
        {
            match key {
                "btn.api_key" => match self.indexers.test_indexer("btn-rpc").await {
                    Ok(msg) => Ok(Some(json!({ "ok": true, "message": msg }))),
                    Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                },
                "ptp.api_user" | "ptp.api_key" => {
                    let user = self.open_vault_secret_opt("ptp.api_user").await?;
                    let api_key = self.open_vault_secret_opt("ptp.api_key").await?;
                    match (user, api_key) {
                        (Some(u), Some(k)) => {
                            match monarr_indexers::ptp::PtpAdapter::verify_credentials(
                                &self.http_client_no_proxy,
                                u.expose_secret(),
                                k.expose_secret(),
                                None,
                            )
                            .await
                            {
                                Ok(info) => Ok(Some(format_verify_ok(
                                    "PassThePopcorn credentials verified",
                                    info,
                                ))),
                                Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                            }
                        }
                        _ => Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `ptp.api_user` and `ptp.api_key` to verify live."
                        }))),
                    }
                }
                "hdbits.username" | "hdbits.passkey" => {
                    let user = self.open_vault_secret_opt("hdbits.username").await?;
                    let passkey = self.open_vault_secret_opt("hdbits.passkey").await?;
                    match (user, passkey) {
                        (Some(u), Some(p)) => {
                            match monarr_indexers::hdbits::HdbitsAdapter::verify_credentials(
                                &self.http_client_no_proxy,
                                u.expose_secret(),
                                p.expose_secret(),
                                None,
                            )
                            .await
                            {
                                Ok(info) => {
                                    Ok(Some(format_verify_ok("HDBits credentials verified", info)))
                                }
                                Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                            }
                        }
                        _ => Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `hdbits.username` and `hdbits.passkey` to verify live."
                        }))),
                    }
                }
                "bhd.api_key" | "bhd.rss_key" => {
                    let api_key = self.open_vault_secret_opt("bhd.api_key").await?;
                    let rss_key = self.open_vault_secret_opt("bhd.rss_key").await?;
                    match api_key {
                        Some(k) => match monarr_indexers::bhd::BeyondHdAdapter::verify_credentials(
                            &self.http_client_no_proxy,
                            k.expose_secret(),
                            rss_key.as_ref().map(|s| s.expose_secret()),
                            None,
                        )
                        .await
                        {
                            Ok(info) => Ok(Some(format_verify_ok(
                                "BeyondHD credentials verified",
                                info,
                            ))),
                            Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                        },
                        None => Ok(Some(json!({
                            "ok": false,
                            "error": "Save `bhd.api_key` to verify live."
                        }))),
                    }
                }
                "filelist.username" | "filelist.passkey" => {
                    let user = self.open_vault_secret_opt("filelist.username").await?;
                    let passkey = self.open_vault_secret_opt("filelist.passkey").await?;
                    match (user, passkey) {
                        (Some(u), Some(p)) => {
                            match monarr_indexers::filelist::FileListAdapter::verify_credentials(
                                &self.http_client_no_proxy,
                                u.expose_secret(),
                                p.expose_secret(),
                                None,
                            )
                            .await
                            {
                                Ok(info) => Ok(Some(format_verify_ok(
                                    "FileList credentials verified",
                                    info,
                                ))),
                                Err(e) => Ok(Some(json!({ "ok": false, "error": e.to_string() }))),
                            }
                        }
                        _ => Ok(Some(json!({
                            "ok": false,
                            "error": "Save both `filelist.username` and `filelist.passkey` to verify live."
                        }))),
                    }
                }
                _ => Ok(None),
            }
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
            let raw = monarr_core::Zeroizing::new(self.transfers.export_torrent(hash).await?);
            return monarr_core::extract_passkeys_from_torrent(&raw);
        }

        let transfers = self.transfers.list_transfers().await?;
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
