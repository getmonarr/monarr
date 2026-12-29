use crate::McpServer;
use base64::Engine as _;
use monarr_core::{
    is_valid_share_limit_action, is_valid_share_limits_mode, AddTransferRequest, CatalogItem,
    DeletePolicy, MediaKind, ModuleId, MonarrError, QbitBatchTransferAction, QbitCategoryOptions,
    QbitQueuePriorityAction, Result, SearchQuery, TransferAction, TransferContentLayout,
    TransferSource, TransferState,
};
use monarr_scoring::{
    builtin_trash_custom_formats, evaluate_candidate_canonical, evaluate_download_decision,
    list_canonical_custom_formats, parse_episode_title, parse_movie_title,
    score_explanation_from_decision_with_profile, ArrQualityProfile, CustomFormat,
    DecisionEvaluationInput, DelayProfile, DomainDecisionContext, DownloadDecision, IndexerFlags,
    Language, ProperDownloadTypes, ScoreExplanation,
};
use serde_json::{json, Value};

impl McpServer {
    pub(crate) async fn dispatch_tool(&self, name: &str, args: Value) -> Result<Value> {
        match name {
            "monarr_status" => {
                let mut res = self.control.status_json().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_operations" => self.list_operations(args).await,
            "monarr_query" => self.run_operation(name, args, false).await,
            "monarr_action" => self.run_operation(name, args, true).await,
            "monarr_maintenance_triage" => self.maintenance_triage(args).await,
            "monarr_indexer_diagnose" => self.indexer_diagnosis(args).await,
            "monarr_modules_list" => {
                let (modules, eco) = tokio::join!(
                    self.control.list_modules(),
                    self.control.ecosystem_overview()
                );
                Ok(json!({
                    "modules": enrich_modules_with_ecosystem(&modules, eco.ok().as_ref())
                }))
            }
            "monarr_module_toggle" => {
                self.require_operator()?;
                let mod_str = args
                    .get("module")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'module' argument".into()))?;
                let enabled = args
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or_else(|| MonarrError::Parse("missing 'enabled' boolean".into()))?;
                let action_desc = format!("toggle:{mod_str}={enabled}");
                let id = ModuleId::parse(mod_str)
                    .ok_or_else(|| MonarrError::Parse(format!("unknown module '{mod_str}'")))?;
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to toggle this module.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                match self.control.toggle_module(id, enabled).await {
                    Ok(desc) => {
                        self.audit(name, &action_desc, false, true, "ok", "module toggled")
                            .await;
                        Ok(serde_json::to_value(desc).unwrap_or_default())
                    }
                    Err(e) => {
                        self.audit(name, &action_desc, false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_settings" => self.settings(args).await,
            "monarr_config_get" => {
                self.require_operator()?;
                crate::settings::redact_config(self.control.get_redacted_config().await?)
            }
            "monarr_config_patch" => {
                self.require_operator()?;
                self.check_read_only(name, "config_patch").await?;
                if args.as_object().is_none_or(|obj| {
                    obj.keys()
                        .any(|k| !matches!(k.as_str(), "patch" | "confirm_token"))
                }) {
                    return Err(MonarrError::Parse(
                        "expected patch and optional confirm_token".into(),
                    ));
                }
                let patch = args
                    .get("patch")
                    .cloned()
                    .ok_or_else(|| MonarrError::Parse("missing 'patch' object".into()))?;
                crate::settings::validate_patch(&patch)?;
                let masked = crate::settings::redact_config(patch.clone())?;
                let digest = monarr_core::compute_policy_digest(&patch.to_string(), None);
                let fingerprint = format!("config_patch:{digest}:{masked}");
                let mut approval = args;
                approval["patch"] = masked;
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &fingerprint,
                        &approval,
                        "Re-invoke with confirm_token to execute this config patch.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                match self.control.patch_config(patch).await {
                    Ok(v) => {
                        self.audit(name, "config_patch", false, true, "ok", "config patched")
                            .await;
                        crate::settings::redact_config(v)
                    }
                    Err(e) => {
                        self.audit(name, "config_patch", false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_indexer_list" => {
                let res = self.control.list_indexers().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_indexer_test" => {
                self.check_read_only(name, "indexer_test").await?;
                let id = crate::diagnostics::indexer_id(&args)?;
                // Never silently treat a requested dry run as a live probe.
                if args.as_object().is_none_or(|obj| {
                    obj.keys()
                        .any(|k| !matches!(k.as_str(), "indexer_id" | "confirm_token"))
                }) || args.get("confirm_token").is_some_and(|t| !t.is_string())
                {
                    return Err(MonarrError::Parse(
                        "expected indexer_id and optional confirm_token. Use monarr_indexer_diagnose for passive checks".into(),
                    ));
                }
                let revision = self.control.indexer_probe_revision(id).await?;
                let action = format!("probe_indexer:{id}:{revision}");
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action,
                        &args,
                        "Contact this provider once and update its health and circuit breaker.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let probe = self.control.test_indexer_if_current(id, &revision).await;
                let outcome = if probe.is_ok() { "ok" } else { "error" };
                self.audit(
                    name,
                    &action,
                    false,
                    args.get("confirm_token").is_some(),
                    outcome,
                    "active probe",
                )
                .await;
                // Provider replies may include private account details and URLs.
                probe.map_err(|err| match err {
                    MonarrError::Policy(_) => err,
                    err if err.is_module_unavailable() => err,
                    _ => MonarrError::Indexer {
                        indexer: id.into(),
                        message: "probe failed, review local evidence before retrying".into(),
                    },
                })?;
                Ok(self
                    .fence_payload_live(json!({ "indexer_id": id, "result": "probe_succeeded", "recovery_verified": false }))
                    .await)
            }
            "monarr_search" => {
                let query = SearchQuery {
                    text: args
                        .get("text")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                    imdb_id: args
                        .get("imdb_id")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                    tmdb_id: args.get("tmdb_id").and_then(|v| v.as_u64()),
                    limit: args
                        .get("limit")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize)
                        .or(Some(30)),
                    ..Default::default()
                };
                let res = self.control.search_indexers(query).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_transfers_list" => {
                let caller = crate::active_caller_policy();
                let list = self.control.list_transfers().await?;
                let q = opt_str(&args, "q").map(str::to_ascii_lowercase);
                let state_filter = opt_str(&args, "state").map(str::to_ascii_lowercase);
                let category_filter = opt_str(&args, "category").map(str::to_ascii_lowercase);
                let tag_filter = opt_str(&args, "tag").map(str::to_ascii_lowercase);
                let backend_filter = opt_str(&args, "backend").map(str::to_ascii_lowercase);
                let instance_filter = opt_str(&args, "instance_id").map(str::to_ascii_lowercase);
                let limit = opt_usize(&args, "limit", 50).min(250);
                let offset = opt_usize(&args, "offset", 0);
                let include_files = opt_bool(&args, "include_files", false);

                let filtered: Vec<_> = list
                    .into_iter()
                    .filter(|t| {
                        caller
                            .as_ref()
                            .is_none_or(|p| p.is_download_path_allowed(&t.save_path))
                    })
                    .filter(|t| {
                        if let Some(ref needle) = q {
                            let hit = t.name.to_ascii_lowercase().contains(needle)
                                || t.info_hash.to_ascii_lowercase().contains(needle)
                                || t.tracker_domain
                                    .as_deref()
                                    .is_some_and(|d| d.to_ascii_lowercase().contains(needle))
                                || t.category
                                    .as_deref()
                                    .is_some_and(|c| c.to_ascii_lowercase().contains(needle));
                            if !hit {
                                return false;
                            }
                        }
                        if let Some(ref st) = state_filter {
                            let state_s = serde_json::to_value(t.state)
                                .ok()
                                .and_then(|v| v.as_str().map(str::to_ascii_lowercase))
                                .unwrap_or_default();
                            let client_s = t
                                .client_state
                                .as_deref()
                                .map(str::to_ascii_lowercase)
                                .unwrap_or_default();
                            if state_s != *st && client_s != *st {
                                return false;
                            }
                        }
                        if let Some(ref cat) = category_filter {
                            if t.category
                                .as_deref()
                                .map(str::to_ascii_lowercase)
                                .as_deref()
                                != Some(cat.as_str())
                            {
                                return false;
                            }
                        }
                        if let Some(ref tag) = tag_filter {
                            if !t.tags.iter().any(|x| x.eq_ignore_ascii_case(tag)) {
                                return false;
                            }
                        }
                        if let Some(ref be) = backend_filter {
                            let be_s = serde_json::to_value(t.backend)
                                .ok()
                                .and_then(|v| v.as_str().map(str::to_ascii_lowercase))
                                .unwrap_or_default();
                            if be_s != *be {
                                return false;
                            }
                        }
                        if let Some(ref inst) = instance_filter {
                            if !t.instance_id.eq_ignore_ascii_case(inst) {
                                return false;
                            }
                        }
                        true
                    })
                    .collect();

                let total = filtered.len();
                let page: Vec<Value> = filtered
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .map(|t| {
                        let files_count = t.files.len();
                        let mut v = serde_json::to_value(t).unwrap_or(Value::Null);
                        if !include_files {
                            if let Some(obj) = v.as_object_mut() {
                                obj.remove("files");
                                obj.retain(|_, val| !val.is_null());
                                obj.insert("files_count".into(), json!(files_count));
                            }
                        }
                        v
                    })
                    .collect();
                let returned = page.len();
                Ok(self
                    .fence_payload_live(json!({
                        "total": total,
                        "count": returned,
                        "limit": limit,
                        "offset": offset,
                        "returned": returned,
                        "include_files": include_files,
                        "transfers": page
                    }))
                    .await)
            }
            "monarr_transfer_add" => {
                self.check_read_only(name, "transfer_add").await?;
                let fields = ["magnet", "torrent_base64", "nzb_base64"];
                if fields
                    .iter()
                    .filter(|field| args.get(**field).is_some())
                    .count()
                    != 1
                {
                    return Err(MonarrError::Parse(
                        "provide exactly one transfer source".into(),
                    ));
                }
                let source = if let Some(m) = opt_str(&args, "magnet") {
                    TransferSource::Magnet(m.to_string())
                } else {
                    let is_nzb = args.get("nzb_base64").is_some();
                    if is_nzb
                        && ["save_path", "tracker_hint", "auto_tmm", "content_layout"]
                            .iter()
                            .any(|key| args.get(*key).is_some())
                    {
                        return Err(MonarrError::Policy(
                            "use a category and Usenet instance for NZBs".into(),
                        ));
                    }
                    let field = if is_nzb {
                        "nzb_base64"
                    } else {
                        "torrent_base64"
                    };
                    let b64 = opt_str(&args, field)
                        .ok_or_else(|| MonarrError::Parse("expected a transfer payload".into()))?;
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(b64.trim())
                        .map_err(|_| MonarrError::Parse("invalid base64 transfer".into()))?;
                    if is_nzb {
                        if !(1..=monarr_core::JSON_NZB_LIMIT).contains(&raw.len()) {
                            return Err(MonarrError::Policy("expected an NZB up to 8 MiB".into()));
                        }
                        TransferSource::NzbBytes(raw)
                    } else {
                        TransferSource::TorrentBytes(raw)
                    }
                };
                let mut req = AddTransferRequest::from_source(source);
                req.ratio_limit = crate::qbit::ratio_limit(&args)?;
                req.seeding_time_limit_mins =
                    crate::qbit::int_limit(&args, "seeding_time_limit_mins", -2)?;
                req.inactive_seeding_time_limit_mins =
                    crate::qbit::int_limit(&args, "inactive_seeding_time_limit_mins", -2)?;
                req.dl_limit_bps = crate::qbit::int_limit(&args, "download_limit_bps", 0)?;
                req.up_limit_bps = crate::qbit::int_limit(&args, "upload_limit_bps", 0)?;
                let limits = json!({
                    "ratio_limit": req.ratio_limit,
                    "seeding_time_limit_mins": req.seeding_time_limit_mins,
                    "inactive_seeding_time_limit_mins": req.inactive_seeding_time_limit_mins,
                    "download_limit_bps": req.dl_limit_bps,
                    "upload_limit_bps": req.up_limit_bps,
                });
                if matches!(req.source, TransferSource::NzbBytes(_))
                    && limits
                        .as_object()
                        .is_some_and(|l| l.values().any(|v| !v.is_null()))
                {
                    return Err(MonarrError::Policy(
                        "ratio, seeding time and speed limits cannot be used for NZBs".into(),
                    ));
                }
                if let Some(sp) = opt_str(&args, "save_path") {
                    validate_mcp_safe_path(sp, "save_path")?;
                    req.save_path = Some(std::path::PathBuf::from(sp));
                }
                req.category = opt_str(&args, "category").map(ToOwned::to_owned);
                req.tags = args
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_else(|| vec!["mcp".into()]);
                req.paused = opt_bool(&args, "paused", false);
                req.auto_tmm = args.get("auto_tmm").and_then(Value::as_bool);
                req.tracker_hint = opt_str(&args, "tracker_hint").map(ToOwned::to_owned);
                req.instance_id = opt_str(&args, "instance_id").map(ToOwned::to_owned);
                if let Some(raw_layout) = opt_str(&args, "content_layout") {
                    let parsed = TransferContentLayout::parse(raw_layout).ok_or_else(|| {
                        MonarrError::Parse(format!(
                            "invalid content_layout '{raw_layout}'; expected Original, Subfolder, or NoSubfolder"
                        ))
                    })?;
                    req.content_layout = Some(parsed);
                }
                let has_custom_opts = crate::qbit::has_add_options(&args);
                let has_explicit_save_path = req.save_path.is_some();
                let result = if has_custom_opts || has_explicit_save_path {
                    if has_custom_opts && matches!(req.source, TransferSource::NzbBytes(_)) {
                        return Err(MonarrError::Policy(
                            "qBittorrent options cannot be used for NZBs".into(),
                        ));
                    }
                    if !self
                        .effective_cfg()
                        .await
                        .require_explicit_confirm_for_destructive
                    {
                        return Err(MonarrError::Policy(
                            "custom torrent options or explicit save_path require confirmation enabled"
                                .into(),
                        ));
                    }
                    let opts = if has_custom_opts {
                        crate::qbit::add_options(&args)?
                    } else {
                        Default::default()
                    };
                    let review = json!({
                        "instance_id": req.instance_id, "category": req.category, "paused": req.paused,
                        "save_path": req.save_path, "options": opts, "limits": limits,
                    });
                    if let Some(preview) = self.confirm_review(name, &args, &review).await? {
                        return Ok(preview);
                    }
                    if has_custom_opts {
                        self.control.add_transfer_with_options(req, opts).await
                    } else {
                        self.control.add_transfer(req).await
                    }
                } else {
                    if args.get("confirm_token").is_some() {
                        return Err(MonarrError::Policy(
                            "confirmation requires the original qBittorrent options or save_path"
                                .into(),
                        ));
                    }
                    self.control.add_transfer(req).await
                };
                match result {
                    Ok(added) => {
                        self.audit(name, "transfer_add", false, true, "ok", &added.info_hash)
                            .await;
                        Ok(self
                            .fence_payload_live(serde_json::to_value(added).unwrap_or_default())
                            .await)
                    }
                    Err(e) => {
                        self.audit(name, "transfer_add", false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_usenet_job" => self.native_usenet_job(name, args, false).await,
            "monarr_usenet_job_edit" => self.native_usenet_job(name, args, true).await,
            "monarr_usenet_queue" => self.native_usenet_queue(args).await,
            "monarr_recovery_status" => self.recovery_status(args).await,
            "monarr_transfer_recovery" => self.recover_files(name, args, false).await,
            "monarr_retention_recovery" => self.recover_files(name, args, true).await,
            "monarr_library_update" => self.library_update(name, args).await,
            "monarr_library_bulk_delete" => self.library_bulk_delete(name, args).await,
            "monarr_transfer_control" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                self.verify_transfer_hashes_in_roots(&[hash]).await?;
                let action_s = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'action'".into()))?;
                let action = match action_s {
                    "pause" => TransferAction::Pause,
                    "resume" => TransferAction::Resume,
                    "recheck" => TransferAction::Recheck,
                    "remove" => TransferAction::Remove,
                    other => return Err(MonarrError::Parse(format!("unknown action '{other}'"))),
                };
                let policy = match args.get("delete_policy").and_then(|v| v.as_str()) {
                    Some("torrent_only") => DeletePolicy::TorrentOnly,
                    Some("force_delete") => DeletePolicy::ForceDelete,
                    _ => DeletePolicy::SafeHardlink,
                };
                let action_desc = format!("{action_s}:{hash}:{policy:?}");
                self.check_read_only(name, &action_desc).await?;
                let principal = self.mcp_principal();

                if action == TransferAction::Remove {
                    if let Some(mut preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to remove this transfer.",
                        )
                        .await?
                    {
                        if let Some(obj) = preview.as_object_mut() {
                            obj.insert("delete_policy".into(), json!(policy));
                            obj.insert("principal".into(), json!(principal));
                        }
                        if preview.get("confirm_token").is_some() {
                            let plan = self
                                .control
                                .control_transfer_reviewed(
                                    hash,
                                    policy,
                                    Some(true),
                                    &principal,
                                    None,
                                    None,
                                    None,
                                )
                                .await
                                .inspect_err(|_| {
                                    self.revoke_preview_confirm_token(&preview);
                                })?;
                            let target_ctx = self.build_remove_preview_context(hash).await;
                            if let Some(obj) = preview.as_object_mut() {
                                self.bind_preview_review_digest(obj, &plan);
                                obj.insert(
                                    "reviewed_plan".into(),
                                    self.fence_payload_live(plan).await,
                                );
                                if let Some(ctx) = target_ctx {
                                    self.bind_preview_review_digest(obj, &ctx);
                                    obj.insert("target".into(), ctx);
                                }
                            }
                        }
                        return Ok(preview);
                    }
                    let rev = opt_str(&args, "review_digest");
                    let pol = opt_str(&args, "policy_digest");
                    return match self
                        .control
                        .control_transfer_reviewed(
                            hash,
                            policy,
                            Some(false),
                            &principal,
                            rev,
                            pol,
                            None,
                        )
                        .await
                    {
                        Ok(res) => {
                            self.audit(name, &action_desc, false, true, "ok", &action_desc)
                                .await;
                            Ok(json!({
                                "ok": true,
                                "info_hash": hash,
                                "action": action_s,
                                "delete_policy": policy,
                                "principal": principal,
                                "result": self.fence_payload_live(res).await,
                            }))
                        }
                        Err(e) => {
                            self.audit(name, &action_desc, false, true, "error", &e.to_string())
                                .await;
                            Err(e)
                        }
                    };
                }

                match self.control.control_transfer(hash, action, policy).await {
                    Ok(()) => {
                        self.audit(name, &action_desc, false, true, "ok", &action_desc)
                            .await;
                        Ok(
                            json!({ "ok": true, "info_hash": hash, "action": action_s, "delete_policy": policy }),
                        )
                    }
                    Err(e) => {
                        self.audit(name, &action_desc, false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_transfers_batch" => {
                let hashes: Vec<String> = args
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
                        "monarr_transfers_batch requires non-empty 'hashes' string array".into(),
                    ));
                }
                let hash_refs: Vec<&str> = hashes.iter().map(String::as_str).collect();
                self.verify_transfer_hashes_in_roots(&hash_refs).await?;
                let instance_id = opt_str(&args, "instance_id").map(ToOwned::to_owned);
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let action_val = match args.get("action") {
                    Some(v) if v.is_object() => v.clone(),
                    Some(v) if v.is_string() => args.clone(),
                    _ => {
                        return Err(MonarrError::Parse(
                            "monarr_transfers_batch requires 'action'".into(),
                        ));
                    }
                };
                let parsed_action: QbitBatchTransferAction = serde_json::from_value(action_val)
                    .map_err(|e| {
                        MonarrError::Parse(format!("invalid batch transfer 'action': {e}"))
                    })?;
                match parsed_action {
                    QbitBatchTransferAction::SetLocation { ref location } => {
                        validate_mcp_safe_path(location, "location")?;
                    }
                    QbitBatchTransferAction::SetShareLimits {
                        ref share_limits_mode,
                        ref share_limit_action,
                        ratio_limit,
                        ..
                    } => {
                        if let Some(r) = ratio_limit {
                            if !r.is_finite() {
                                return Err(MonarrError::Parse(
                                    "'ratio_limit' must be a finite number".into(),
                                ));
                            }
                        }
                        if let Some(m) = share_limits_mode.as_deref() {
                            if !is_valid_share_limits_mode(m) {
                                return Err(MonarrError::Parse(format!(
                                    "invalid 'share_limits_mode' '{m}'; expected Default, MatchAny, or MatchAll"
                                )));
                            }
                        }
                        if let Some(a) = share_limit_action.as_deref() {
                            validate_safe_share_limit_action(a)?;
                        }
                    }
                    _ => {}
                }
                let action_json = serde_json::to_value(&parsed_action)
                    .map_err(|e| MonarrError::Internal(format!("serialize batch action: {e}")))?;
                let action_desc = format!(
                    "transfers_batch:{}:{}:{}:dry_run={dry_run}",
                    instance_id.as_deref().unwrap_or("default"),
                    hashes.join(","),
                    action_json
                );
                if !dry_run {
                    self.check_read_only(name, &action_desc).await?;
                }
                let principal = self.mcp_principal();
                if matches!(
                    parsed_action,
                    QbitBatchTransferAction::Remove { .. }
                        | QbitBatchTransferAction::SetLocation { .. }
                ) && !dry_run
                {
                    if let Some(mut preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute batch transfer mutation.",
                        )
                        .await?
                    {
                        if preview.get("confirm_token").is_some() {
                            let dry_req = json!({
                                "hashes": hashes,
                                "instance_id": instance_id,
                                "action": action_json,
                                "dry_run": true,
                                "principal": principal,
                            });
                            let plan = self
                                .control
                                .transfer_batch_control(dry_req)
                                .await
                                .inspect_err(|_| {
                                    self.revoke_preview_confirm_token(&preview);
                                })?;
                            if let Some(obj) = preview.as_object_mut() {
                                self.bind_preview_review_digest(obj, &plan);
                                obj.insert("principal".into(), json!(principal));
                                obj.insert(
                                    "batch_preview".into(),
                                    self.fence_payload_live(plan).await,
                                );
                            }
                        }
                        return Ok(preview);
                    }
                }
                let mut req = json!({
                    "hashes": hashes,
                    "instance_id": instance_id,
                    "action": action_json,
                    "dry_run": dry_run,
                    "principal": principal,
                });
                if let Some(digest) = opt_str(&args, "review_digest") {
                    req["review_digest"] = json!(digest);
                }
                if let Some(policy_digest) = opt_str(&args, "policy_digest") {
                    req["policy_digest"] = json!(policy_digest);
                }
                let res = self.control.transfer_batch_control(req).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, "completed", res)
                    .await
            }
            "monarr_transfer_inspect" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                self.verify_transfer_hashes_in_roots(&[hash]).await?;
                let files_limit = opt_usize(&args, "files_limit", 50).min(500);
                let files_offset = opt_usize(&args, "files_offset", 0);
                let peers_limit = opt_usize(&args, "peers_limit", 50).min(250);
                let mut detail = self.control.inspect_transfer(hash).await?;
                project_transfer_inspect(&mut detail, files_limit, files_offset, peers_limit);
                Ok(self.fence_payload_live(detail).await)
            }
            "monarr_transfer_bind" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?
                    .to_string();
                self.verify_transfer_hashes_in_roots(&[&hash]).await?;
                let req = strip_confirm_token(&args);
                let digest = monarr_core::compute_policy_digest(&req.to_string(), None);
                let action_desc = format!("transfer_bind:{hash}:{digest}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to bind transfer file slots.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.bind_transfer_files(&hash, req).await?;
                self.audit(name, &hash, false, true, "ok", "bound transfer file slots")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_node_priority" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let node_id = args
                    .get("node_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'node_id'".into()))?;
                let prio = args
                    .get("priority")
                    .and_then(monarr_core::TransferFilePriority::from_json_value)
                    .ok_or_else(|| {
                        MonarrError::Config(
                            "missing or invalid 'priority' (expected 0/1/6/7 or skip/normal/high/maximal)".into(),
                        )
                    })?;
                let action_desc = format!("node_priority:{item_id}:{node_id}:{}", prio.as_u8());
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to update node file priority.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self
                    .control
                    .set_library_node_priority(item_id, node_id, prio.as_u8())
                    .await?;
                self.audit(
                    name,
                    &format!("{item_id}:{node_id}"),
                    false,
                    true,
                    "ok",
                    "updated node file priority",
                )
                .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_transfer_tune" => {
                self.check_read_only(name, "transfer_tune").await?;
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?
                    .to_string();
                self.verify_transfer_hashes_in_roots(&[&hash]).await?;
                let location = match args.get("location") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(raw)) => {
                        validate_mcp_safe_path(raw, "location")?;
                        Some(raw.as_str())
                    }
                    Some(_) => {
                        return Err(MonarrError::Parse("'location' must be a string".into()));
                    }
                };
                let trackers = args.get("trackers").filter(|v| !v.is_null());
                let parsed_file_prio = if let (Some(ids_v), Some(prio)) = (
                    args.get("file_ids"),
                    args.get("priority")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u8::try_from(n).ok()),
                ) {
                    let file_ids: Vec<usize> = serde_json::from_value(ids_v.clone())
                        .map_err(|e| MonarrError::Parse(format!("invalid file_ids: {e}")))?;
                    Some((file_ids, prio))
                } else {
                    None
                };
                let mut req = args.clone();
                if let Some(obj) = req.as_object_mut() {
                    obj.remove("confirm_token");
                }
                if location.is_some() || trackers.is_some() {
                    let action_desc = format!("transfer_tune:{hash}:{req}");
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to relocate transfer files or modify tracker URLs.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let tune_res = self.control.tune_transfer(&hash, req).await?;
                let mut steps = serde_json::Map::new();
                steps.insert("tune".into(), tune_res.clone());
                if let Some(loc) = location {
                    let loc_res = self.control.set_transfer_location(&hash, loc).await?;
                    steps.insert("location".into(), loc_res);
                }
                if let Some((file_ids, prio)) = parsed_file_prio {
                    let prio_res = self
                        .control
                        .set_transfer_file_priority(&hash, file_ids, prio)
                        .await?;
                    steps.insert("file_priority".into(), prio_res);
                }
                if let Some(tr) = trackers {
                    let tr_res = self
                        .control
                        .edit_transfer_trackers(&hash, tr.clone())
                        .await?;
                    steps.insert("trackers".into(), tr_res);
                }
                self.audit(name, "transfer_tune", false, true, "ok", &hash)
                    .await;
                let mut out = match tune_res {
                    Value::Object(map) => map,
                    other => {
                        let mut m = serde_json::Map::new();
                        m.insert("ok".into(), Value::Bool(true));
                        m.insert("info_hash".into(), Value::String(hash));
                        m.insert("tune".into(), other);
                        m
                    }
                };
                out.insert("steps".into(), Value::Object(steps));
                Ok(self.fence_payload_live(Value::Object(out)).await)
            }
            "monarr_transfer_limits" => self.transfer_settings(name, args).await,
            "monarr_transfer_route" => self.transfer_settings(name, args).await,
            "monarr_transfer_migrate" => {
                crate::recovery::require_unrestricted_roots()?;
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let mut req = args.clone();
                if let Some(obj) = req.as_object_mut() {
                    obj.remove("confirm_token");
                }
                let action_desc = format!("transfer_migrate:{req}");
                if !dry_run {
                    self.check_read_only(name, &action_desc).await?;
                    if ["remove_source", "skip_hash_check", "flip_tracker_route"]
                        .iter()
                        .any(|field| args[*field] == true)
                        || args["start_paused"] != true
                        || args["info_hashes"].as_array().is_none_or(Vec::is_empty)
                        || ["source_instance_id", "target_instance_id"]
                            .iter()
                            .any(|field| {
                                opt_str(&args, field).is_none_or(|id| id.trim().is_empty())
                            })
                    {
                        return Err(MonarrError::Policy(
                            "staging requires named instances, explicit hashes and start_paused=true. Source removal, route changes and skipped checks are disabled".into(),
                        ));
                    }
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Confirm pausing the source and staging a checked, stopped copy on the named target.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.migrate_transfers(req).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, "completed", res)
                    .await
            }
            "monarr_qbit_instances" => {
                let mut res = self.control.qbit_instances_list().await?;
                scrub_mcp_qbit_secrets(&mut res);
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_instance" => self.qbit_instance(args).await,
            "monarr_qbit_speed_limits" => self.qbit_speed_limits(name, args).await,
            "monarr_qbit_rotate_api_key" => self.qbit_rotate_api_key(name, args).await,
            "monarr_qbit_preferences_get" => self.qbit_preferences_get(args).await,
            "monarr_qbit_preferences_patch" => {
                self.require_operator()?;
                self.check_read_only(name, "patch_preferences").await?;
                let id = req_str(&args, "instance_id")?;
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let review = self.qbit_preferences_review(&args).await?;
                if dry_run {
                    return Ok(self.fence_payload_live(review).await);
                }
                if let Some(mut preview) = self.confirm_review(name, &args, &review).await? {
                    preview["instance_id"] = json!(id);
                    preview["validated_patch"] = review["patch"].clone();
                    return Ok(preview);
                }
                let payload = json!({
                    "patch": review["patch"],
                    "dry_run": false,
                    "expected_current": review["current"],
                });
                let result = self
                    .control
                    .qbit_instance_preferences_patch(id, payload)
                    .await;
                self.audit_and_fence(name, "patch_preferences", false, true, id, result)
                    .await
            }
            "monarr_qbit_categories" => {
                let action = req_str(&args, "action")?;
                let instance_id = opt_str(&args, "instance_id");
                match action.trim().to_ascii_lowercase().as_str() {
                    "list" => {
                        let res = self.control.bt_list_categories(instance_id).await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "upsert" => {
                        let cat_name = req_str(&args, "name")?;
                        let save_path = opt_str(&args, "save_path").unwrap_or("");
                        if !save_path.is_empty() {
                            validate_mcp_safe_path(save_path, "save_path")?;
                        }
                        let download_path = opt_str(&args, "download_path");
                        if let Some(dp) = download_path {
                            validate_mcp_safe_path(dp, "download_path")?;
                        }
                        let download_path_enabled =
                            args.get("download_path_enabled").and_then(Value::as_bool);
                        if ["download_limit_bps", "upload_limit_bps"]
                            .iter()
                            .any(|key| args.get(*key).is_some_and(|v| !v.is_null()))
                        {
                            return Err(MonarrError::Policy(
                                "qBittorrent categories have no speed limits; use monarr_transfer_tune on the transfers or monarr_qbit_speed_limits".into(),
                            ));
                        }
                        let ratio_limit = crate::qbit::ratio_limit(&args)?;
                        let seeding_time_limit =
                            match crate::qbit::int_limit(&args, "seeding_time_limit", -2)? {
                                Some(mins) => Some(mins),
                                None => {
                                    crate::qbit::int_limit(&args, "seeding_time_limit_mins", -2)?
                                }
                            };
                        let inactive_seeding_time_limit =
                            match crate::qbit::int_limit(&args, "inactive_seeding_time_limit", -2)? {
                                Some(mins) => Some(mins),
                                None => crate::qbit::int_limit(
                                    &args,
                                    "inactive_seeding_time_limit_mins",
                                    -2,
                                )?,
                            };
                        let share_limits_mode = match opt_str(&args, "share_limits_mode") {
                            Some(m) if is_valid_share_limits_mode(m) => Some(m.to_string()),
                            Some(m) => {
                                return Err(MonarrError::Parse(format!(
                                    "invalid 'share_limits_mode' '{m}'; expected Default, MatchAny, or MatchAll"
                                )));
                            }
                            None => None,
                        };
                        let share_limit_action = match opt_str(&args, "share_limit_action") {
                            Some(a) => {
                                validate_safe_share_limit_action(a)?;
                                Some(a.trim().to_string())
                            }
                            None => None,
                        };
                        let action_desc = format!(
                            "qbit_category_upsert:{}:{cat_name}:save_path={save_path}:download_path={}",
                            instance_id.unwrap_or("default"),
                            download_path.unwrap_or("")
                        );
                        self.check_read_only(name, &action_desc).await?;
                        let has_limits = ratio_limit.is_some()
                            || seeding_time_limit.is_some()
                            || inactive_seeding_time_limit.is_some()
                            || share_limits_mode.is_some()
                            || share_limit_action.is_some();
                        if has_limits {
                            self.require_category_share_limits(instance_id).await?;
                        }
                        if let Some(mut preview) = self
                            .enforce_confirm_or_preview(
                                name,
                                &action_desc,
                                &args,
                                "Re-invoke with confirm_token to upsert this qBittorrent category.",
                            )
                            .await?
                        {
                            if let Some(obj) = preview.as_object_mut() {
                                obj.insert("category".into(), json!(cat_name));
                                obj.insert("save_path".into(), json!(save_path));
                                obj.insert("download_path".into(), json!(download_path));
                            }
                            return Ok(preview);
                        }
                        let has_ext = download_path_enabled.is_some() || has_limits;
                        let res = if has_ext {
                            self.control
                                .bt_upsert_category_with_options(
                                    instance_id,
                                    cat_name,
                                    QbitCategoryOptions {
                                        write_mode: monarr_core::QbitCategoryWriteMode::Upsert,
                                        expected_current: None,
                                        save_path: save_path.to_string(),
                                        download_path: download_path.map(ToOwned::to_owned),
                                        download_path_enabled,
                                        ratio_limit,
                                        seeding_time_limit,
                                        inactive_seeding_time_limit,
                                        share_limits_mode,
                                        share_limit_action,
                                    },
                                )
                                .await
                        } else {
                            self.control
                                .bt_upsert_category(instance_id, cat_name, save_path, download_path)
                                .await
                        };
                        self.audit_and_fence(name, &action_desc, false, true, "upserted", res)
                            .await
                    }
                    "remove" => {
                        let mut names: Vec<String> = args
                            .get("names")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if names.is_empty() {
                            if let Some(single) = opt_str(&args, "name") {
                                names.push(single.to_string());
                            }
                        }
                        if names.is_empty() {
                            return Err(MonarrError::Parse(
                                "monarr_qbit_categories remove requires 'names' or 'name'".into(),
                            ));
                        }
                        let action_desc = format!(
                            "qbit_category_remove:{}:{}",
                            instance_id.unwrap_or("default"),
                            names.join(",")
                        );
                        self.check_read_only(name, &action_desc).await?;
                        if let Some(mut preview) = self
                            .enforce_confirm_or_preview(
                                name,
                                &action_desc,
                                &args,
                                "Re-invoke with confirm_token to remove these qBittorrent categories.",
                            )
                            .await?
                        {
                            if let Some(obj) = preview.as_object_mut() {
                                obj.insert("categories".into(), json!(names));
                            }
                            return Ok(preview);
                        }
                        let res = self.control.bt_remove_categories(instance_id, names).await;
                        self.audit_and_fence(name, &action_desc, false, true, "removed", res)
                            .await
                    }
                    other => Err(MonarrError::Parse(format!(
                        "invalid monarr_qbit_categories action '{other}'; expected list, upsert, or remove"
                    ))),
                }
            }
            "monarr_qbit_tags" => {
                let action = req_str(&args, "action")?;
                let instance_id = opt_str(&args, "instance_id");
                match action.trim().to_ascii_lowercase().as_str() {
                    "list" => {
                        let res = self.control.bt_list_tags(instance_id).await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "create" => {
                        let tags: Vec<String> = args
                            .get("tags")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if tags.is_empty() {
                            return Err(MonarrError::Parse(
                                "monarr_qbit_tags create requires non-empty 'tags' array".into(),
                            ));
                        }
                        let action_desc = format!(
                            "qbit_tags_create:{}:{}",
                            instance_id.unwrap_or("default"),
                            tags.join(",")
                        );
                        self.check_read_only(name, &action_desc).await?;
                        let res = self.control.bt_create_tags(instance_id, tags).await;
                        self.audit_and_fence(name, &action_desc, false, true, "created", res)
                            .await
                    }
                    "delete" => {
                        let tags: Vec<String> = args
                            .get("tags")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if tags.is_empty() {
                            return Err(MonarrError::Parse(
                                "monarr_qbit_tags delete requires non-empty 'tags' array".into(),
                            ));
                        }
                        let action_desc = format!(
                            "qbit_tags_delete:{}:{}",
                            instance_id.unwrap_or("default"),
                            tags.join(",")
                        );
                        self.check_read_only(name, &action_desc).await?;
                        if let Some(mut preview) = self
                            .enforce_confirm_or_preview(
                                name,
                                &action_desc,
                                &args,
                                "Re-invoke with confirm_token to delete these qBittorrent tags.",
                            )
                            .await?
                        {
                            if let Some(obj) = preview.as_object_mut() {
                                obj.insert("tags".into(), json!(tags));
                            }
                            return Ok(preview);
                        }
                        let res = self.control.bt_delete_tags(instance_id, tags).await;
                        self.audit_and_fence(name, &action_desc, false, true, "deleted", res)
                            .await
                    }
                    other => Err(MonarrError::Parse(format!(
                        "invalid monarr_qbit_tags action '{other}'; expected list, create, or delete"
                    ))),
                }
            }
            "monarr_qbit_rename" => {
                let info_hash = req_str(&args, "info_hash")?;
                self.verify_transfer_hashes_in_roots(&[info_hash]).await?;
                let kind = req_str(&args, "kind")?.trim().to_ascii_lowercase();
                let (action_desc, new_name_opt, old_path_opt, new_path_opt) = match kind.as_str() {
                    "torrent" => {
                        let new_name = req_str_any(&args, &["new_name", "name"])?;
                        if new_name.chars().any(|c| c.is_control()) {
                            return Err(MonarrError::Policy(
                                "'new_name' contains forbidden control characters".into(),
                            ));
                        }
                        let digest = monarr_core::compute_policy_digest(new_name, None);
                        (
                            format!("qbit_rename:torrent:{info_hash}:{digest}"),
                            Some(new_name),
                            None,
                            None,
                        )
                    }
                    "file" | "folder" => {
                        let old_path = req_str(&args, "old_path")?;
                        let new_path = req_str(&args, "new_path")?;
                        validate_mcp_safe_path(old_path, "old_path")?;
                        validate_mcp_safe_path(new_path, "new_path")?;
                        let digest = monarr_core::compute_policy_digest(
                            &format!("{old_path}\0{new_path}"),
                            None,
                        );
                        (
                            format!("qbit_rename:{kind}:{info_hash}:{digest}"),
                            None,
                            Some(old_path),
                            Some(new_path),
                        )
                    }
                    other => {
                        return Err(MonarrError::Parse(format!(
                            "invalid monarr_qbit_rename kind '{other}'; expected torrent, file, or folder"
                        )));
                    }
                };
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to rename this torrent, file, or folder.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = match kind.as_str() {
                    "torrent" => {
                        self.control
                            .transfer_rename(info_hash, new_name_opt.unwrap_or_default())
                            .await
                    }
                    "file" => {
                        self.control
                            .bt_rename_file(
                                info_hash,
                                old_path_opt.unwrap_or_default(),
                                new_path_opt.unwrap_or_default(),
                            )
                            .await
                    }
                    "folder" => {
                        self.control
                            .bt_rename_folder(
                                info_hash,
                                old_path_opt.unwrap_or_default(),
                                new_path_opt.unwrap_or_default(),
                            )
                            .await
                    }
                    _ => unreachable!(),
                };
                self.audit_and_fence(name, &action_desc, false, true, "renamed", res)
                    .await
            }
            "monarr_qbit_logs" => {
                let instance_id = req_str(&args, "instance_id")?;
                let kind = match args.get("kind") {
                    None | Some(Value::Null) => "main".to_string(),
                    Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
                    Some(_) => {
                        return Err(MonarrError::Parse("'kind' must be a string".into()));
                    }
                };
                if !matches!(kind.as_str(), "main" | "peers") {
                    return Err(MonarrError::Parse(format!(
                        "invalid log kind '{kind}'; expected 'main' or 'peers'"
                    )));
                }
                let last_known_id = args.get("last_known_id").and_then(Value::as_i64);
                let limit = opt_usize(&args, "limit", 100).clamp(1, 250);
                let mut res = self
                    .control
                    .qbit_instance_logs(instance_id, &kind, last_known_id, limit)
                    .await?;
                scrub_mcp_qbit_secrets(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_verify_paths" => {
                let instance_id = req_str(&args, "instance_id")?;
                let res = self.control.qbit_instance_verify_paths(instance_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_diagnose" => {
                let instance_id = req_str(&args, "instance_id")?;
                let mut res = self.control.qbit_instance_diagnose(instance_id).await?;
                scrub_mcp_qbit_secrets(&mut res);
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_fleet_ip_audit" => {
                let mut res = self.control.qbit_fleet_ip_audit().await?;
                scrub_mcp_qbit_secrets(&mut res);
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_session_control" => {
                let instance_id = req_str(&args, "instance_id")?;
                let action = req_str(&args, "action")?.trim().to_ascii_lowercase();
                if !matches!(action.as_str(), "pause" | "resume") {
                    return Err(MonarrError::Parse(format!(
                        "invalid monarr_qbit_session_control action '{action}'; expected pause or resume"
                    )));
                }
                let action_desc = format!("qbit_session_control:{instance_id}:{action}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to pause or resume the entire qBittorrent session.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self
                    .control
                    .qbit_session_control(instance_id, &action)
                    .await;
                self.audit_and_fence(name, &action_desc, false, true, &action, res)
                    .await
            }
            "monarr_qbit_db_health" => {
                let instance_id = req_str(&args, "instance_id")?;
                let mut res = self.control.qbit_db_health(instance_id).await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_db_backup" => {
                self.require_operator()?;
                let instance_id = req_str(&args, "instance_id")?;
                if args.get("backup_dir").is_some_and(|v| !v.is_null()) {
                    return Err(MonarrError::Parse(
                        "'backup_dir' is not supported by the runtime; pass 'output_path' with the full backup file path".into(),
                    ));
                }
                let mut req_obj = serde_json::Map::new();
                for field in ["output_path", "dest_path"] {
                    match args.get(field) {
                        None | Some(Value::Null) => {}
                        Some(Value::String(p)) => {
                            let trimmed = p.trim();
                            if !trimmed.is_empty() {
                                validate_mcp_safe_path(p, field)?;
                                req_obj.insert(field.to_string(), json!(p));
                            }
                        }
                        Some(_) => {
                            return Err(MonarrError::Parse(format!("'{field}' must be a string")));
                        }
                    }
                }
                let req_val = Value::Object(req_obj);
                let digest = monarr_core::compute_policy_digest(&req_val.to_string(), None);
                let action_desc = format!("qbit_db_backup:{instance_id}:{digest}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to create a hot torrents.db backup.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.qbit_db_backup(instance_id, req_val).await;
                self.audit_and_fence(name, &action_desc, false, true, "backed_up", res)
                    .await
            }
            "monarr_qbit_db_compact" => {
                self.require_operator()?;
                let instance_id = req_str(&args, "instance_id")?;
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let action_desc = format!("qbit_db_compact:{instance_id}");
                if !dry_run {
                    self.check_read_only(name, &action_desc).await?;
                    if let Some(mut preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with dry_run=false and confirm_token to execute offline torrents.db VACUUM compaction.",
                        )
                        .await?
                    {
                        if let Some(obj) = preview.as_object_mut() {
                            obj.insert("instance_id".into(), json!(instance_id));
                            obj.insert("dry_run".into(), json!(true));
                        }
                        return Ok(preview);
                    }
                }
                let res = self
                    .control
                    .qbit_db_compact(instance_id, json!({ "dry_run": dry_run }))
                    .await;
                let status = if dry_run { "preview" } else { "compacted" };
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, status, res)
                    .await
            }
            "monarr_qbit_managed_status" => {
                let instance_id = req_str(&args, "instance_id")?;
                let mut res = self.control.qbit_managed_status(instance_id).await?;
                scrub_mcp_qbit_secrets(&mut res);
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_qbit_managed_action" => {
                self.require_operator()?;
                let instance_id = req_str(&args, "instance_id")?;
                let action = req_str(&args, "action")?.trim().to_ascii_lowercase();
                if !matches!(
                    action.as_str(),
                    "init_config"
                        | "install"
                        | "start"
                        | "stop"
                        | "check_upgrade"
                        | "upgrade"
                        | "rollback"
                ) {
                    return Err(MonarrError::Parse(format!(
                        "invalid monarr_qbit_managed_action action '{action}'; expected init_config, install, start, stop, check_upgrade, upgrade, or rollback"
                    )));
                }
                let target_version = opt_str(&args, "target_version");
                let lt_series = opt_str(&args, "lt_series");
                for (field, val) in [("target_version", target_version), ("lt_series", lt_series)] {
                    if let Some(s) = val {
                        if s.chars().any(|c| c.is_control()) || s.contains('\0') {
                            return Err(MonarrError::Policy(format!(
                                "'{field}' contains forbidden control characters"
                            )));
                        }
                    }
                }
                for field in ["profile_dir", "binary_path", "hook_secret_path"] {
                    if let Some(p) = opt_str(&args, field) {
                        validate_mcp_safe_path(p, field)?;
                    }
                }
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let is_mutating = action != "check_upgrade" && !dry_run;
                let action_desc = format!(
                    "qbit_managed_action:{instance_id}:{action}:{}:{}",
                    target_version.unwrap_or(""),
                    lt_series.unwrap_or("")
                );
                if is_mutating {
                    self.check_read_only(name, &action_desc).await?;
                    if let Some(mut preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute this managed qbittorrent-nox lifecycle action.",
                        )
                        .await?
                    {
                        if let Some(obj) = preview.as_object_mut() {
                            obj.insert("instance_id".into(), json!(instance_id));
                            obj.insert("action".into(), json!(action));
                        }
                        return Ok(preview);
                    }
                }
                let mut payload = json!({
                    "action": action,
                    "dry_run": dry_run,
                });
                if let Some(tv) = target_version {
                    payload["target_version"] = json!(tv);
                }
                if let Some(lt) = lt_series {
                    payload["lt_series"] = json!(lt);
                }
                let res = self
                    .control
                    .qbit_managed_action(instance_id, payload)
                    .await
                    .map(|mut v| {
                        scrub_mcp_qbit_secrets(&mut v);
                        v
                    });
                self.audit_and_fence(name, &action_desc, !is_mutating, is_mutating, &action, res)
                    .await
            }
            "monarr_qbit_tuner" => {
                let instance_id = req_str(&args, "instance_id")?;
                let action = req_str(&args, "action")?.trim().to_ascii_lowercase();
                match action.as_str() {
                    "status" => {
                        let res = self.control.qbit_tuner_status(instance_id).await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "enable" | "disable" | "set_dry_run" | "step" | "apply" | "rollback" | "abandon" => {
                        let dry_run_opt = match args.get("dry_run") {
                            None | Some(Value::Null) => None,
                            Some(Value::Bool(b)) => Some(*b),
                            Some(_) => {
                                return Err(MonarrError::Parse("'dry_run' must be a boolean".into()));
                            }
                        };
                        let needs_confirmation = matches!(action.as_str(), "apply" | "step" | "rollback" | "abandon");
                        let preview_only = needs_confirmation && dry_run_opt == Some(true);
                        let action_desc = format!(
                            "qbit_tuner:{instance_id}:{action}:{}",
                            dry_run_opt.map(|b| b.to_string()).unwrap_or_default()
                        );
                        if !preview_only {
                            self.check_read_only(name, &action_desc).await?;
                        }
                        if needs_confirmation && !preview_only {
                            if let Some(mut preview) = self
                                .enforce_confirm_or_preview(
                                    name,
                                    &action_desc,
                                    &args,
                                    "Re-invoke with confirm_token to confirm this tuner action.",
                                )
                                .await?
                            {
                                if let Some(obj) = preview.as_object_mut() {
                                    obj.insert("instance_id".into(), json!(instance_id));
                                    obj.insert("action".into(), json!(action));
                                }
                                return Ok(preview);
                            }
                        }
                        let mut payload = json!({ "action": action });
                        if let Some(dr) = dry_run_opt {
                            payload["dry_run"] = json!(dr);
                        }
                        let res = self.control.qbit_tuner_control(instance_id, payload).await;
                        self.audit_and_fence(
                            name,
                            &action_desc,
                            preview_only,
                            !preview_only,
                            &action,
                            res,
                        )
                        .await
                    }
                    other => Err(MonarrError::Parse(format!(
                        "invalid monarr_qbit_tuner action '{other}'; expected status, enable, disable, set_dry_run, step, apply, or rollback"
                    ))),
                }
            }
            "monarr_qbit_create_torrent" => {
                let source_path = req_str(&args, "source_path")?;
                validate_mcp_safe_path(source_path, "source_path")?;
                let mode = match args.get("mode") {
                    None | Some(Value::Null) => "remote".to_string(),
                    Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
                    Some(_) => {
                        return Err(MonarrError::Parse("'mode' must be a string".into()));
                    }
                };
                if !matches!(mode.as_str(), "local" | "remote") {
                    return Err(MonarrError::Parse(format!(
                        "invalid monarr_qbit_create_torrent mode '{mode}'; expected local or remote"
                    )));
                }
                for field in ["output_path", "torrent_file_path"] {
                    match args.get(field) {
                        None | Some(Value::Null) => {}
                        Some(Value::String(p)) => {
                            if !p.trim().is_empty() {
                                validate_mcp_safe_path(p, field)?;
                            }
                        }
                        Some(_) => {
                            return Err(MonarrError::Parse(format!("'{field}' must be a string")));
                        }
                    }
                }
                if let Some(fmt) = opt_str(&args, "format") {
                    let f = fmt.to_ascii_lowercase();
                    if !matches!(f.as_str(), "v1" | "v2" | "hybrid") {
                        return Err(MonarrError::Parse(format!(
                            "invalid 'format' '{fmt}'; expected v1, v2, or hybrid"
                        )));
                    }
                }
                let mut req = strip_confirm_token(&args);
                if let Some(obj) = req.as_object_mut() {
                    obj.insert("mode".into(), json!(mode));
                    obj.insert("source_path".into(), json!(source_path));
                }
                let digest = monarr_core::compute_policy_digest(&req.to_string(), None);
                let action_desc = format!("qbit_create_torrent:{mode}:{digest}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to create this .torrent file.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.torrent_create(req).await;
                self.audit_and_fence(name, &action_desc, false, true, "created", res)
                    .await
            }
            "monarr_transfer_reannounce" => {
                let hash = req_str(&args, "info_hash")?;
                self.verify_transfer_hashes_in_roots(&[hash]).await?;
                let action_desc = format!("reannounce:{hash}");
                self.check_read_only(name, &action_desc).await?;
                match self.control.bt_reannounce(hash).await {
                    Ok(res) => {
                        self.audit(name, &action_desc, false, true, "ok", hash)
                            .await;
                        Ok(res)
                    }
                    Err(e) => {
                        self.audit(name, &action_desc, false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_transfer_pieces" => {
                let hash = req_str(&args, "info_hash")?;
                self.verify_transfer_hashes_in_roots(&[hash]).await?;
                let raw = self.control.bt_piece_states(hash).await?;
                let pieces: Vec<u8> = raw
                    .get("states")
                    .or_else(|| raw.get("pieces"))
                    .and_then(|v| v.as_array())
                    .or_else(|| raw.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_u64().and_then(|n| u8::try_from(n).ok()))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(rle_encode_piece_states(hash, &pieces))
            }
            "monarr_bt_peers_ban" | "monarr_qbit_peers_ban" => {
                let peers: Vec<String> = args
                    .get("peers")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let cleaned: Vec<String> = peers
                    .into_iter()
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect();
                if cleaned.is_empty() {
                    return Err(MonarrError::Parse(format!(
                        "{name} requires non-empty 'peers' string array"
                    )));
                }
                let action_desc = format!("bt_peers_ban:{}", cleaned.join(","));
                self.check_read_only(name, &action_desc).await?;
                if let Some(mut preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to ban the specified peer IPs/endpoints.",
                    )
                    .await?
                {
                    if let Some(obj) = preview.as_object_mut() {
                        obj.insert("peers".into(), json!(cleaned));
                        obj.insert("peer_count".into(), json!(cleaned.len()));
                    }
                    return Ok(preview);
                }
                match self.control.ban_transfer_peers(cleaned.clone()).await {
                    Ok(res) => {
                        self.audit(
                            name,
                            &action_desc,
                            false,
                            true,
                            "ok",
                            &format!("banned {} peer(s)", cleaned.len()),
                        )
                        .await;
                        Ok(res)
                    }
                    Err(e) => {
                        self.audit(name, &action_desc, false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_transfer_queue_priority" => {
                let hash = req_str(&args, "info_hash")?;
                self.verify_transfer_hashes_in_roots(&[hash]).await?;
                let action = req_str(&args, "action")?;
                let parsed = QbitQueuePriorityAction::parse(action)?;
                let normalized = parsed.as_str();
                let action_desc = format!("queue_priority:{hash}:{normalized}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to change transfer queue priority.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                match self.control.bt_set_queue_priority(hash, normalized).await {
                    Ok(res) => {
                        self.audit(name, &action_desc, false, true, "ok", normalized)
                            .await;
                        Ok(self.fence_payload_live(res).await)
                    }
                    Err(e) => {
                        self.audit(name, &action_desc, false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_library_list" => {
                let kind = parse_library_list_kind_filter(&args)?;
                let items = self.control.list_library(kind).await?;
                Ok(self
                    .fence_payload_live(json!({ "count": items.len(), "items": items }))
                    .await)
            }
            "monarr_library_add" => {
                crate::recovery::require_unrestricted_roots()?;
                let req = strip_confirm_token(&args);
                let digest = monarr_core::compute_policy_digest(&req.to_string(), None);
                let action_desc = format!("library_add:{digest}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to add this item to the catalog.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                match self.control.add_library_item(req).await {
                    Ok(item) => {
                        self.audit(name, "library_add", false, true, "ok", &item.id)
                            .await;
                        Ok(self
                            .fence_payload_live(serde_json::to_value(item).unwrap_or_default())
                            .await)
                    }
                    Err(e) => {
                        self.audit(name, "library_add", false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_scoring_explain" => self.scoring_explain(&args).await,
            "monarr_guardian_audit" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.guardian_audit().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_guardian_prune" => {
                let request: monarr_kernel::control::GuardianPruneRequest =
                    serde::Deserialize::deserialize(&args).map_err(|_| {
                        MonarrError::Parse("invalid guardian prune arguments".into())
                    })?;
                request.validate_selection()?;
                if crate::active_caller_policy()
                    .is_some_and(|p| !p.allowed_download_roots.is_empty())
                {
                    match request.info_hashes.as_deref() {
                        Some(hashes) if !hashes.is_empty() => {
                            let hash_refs: Vec<&str> = hashes.iter().map(String::as_str).collect();
                            self.verify_transfer_hashes_in_roots(&hash_refs).await?;
                        }
                        _ => crate::recovery::require_unrestricted_roots()?,
                    }
                }
                let dry_run = request.dry_run.unwrap_or(true);
                let policy = request.delete_policy;
                let info_hashes = request.info_hashes;
                let scope_desc = info_hashes
                    .as_ref()
                    .map(|v| v.join(","))
                    .unwrap_or_else(|| "all".to_string());
                let action_desc =
                    format!("prune:dry_run={dry_run}:policy={policy:?}:hashes={scope_desc}");
                let principal = self.mcp_principal();
                if !dry_run {
                    self.check_read_only(name, &action_desc).await?;
                    if let Some(mut preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live guardian prune.",
                        )
                        .await?
                    {
                        let plan = self
                            .control
                            .guardian_prune_selected_reviewed(
                                Some(true),
                                policy,
                                info_hashes.clone(),
                                &principal,
                                None,
                                None,
                            )
                            .await?;
                        if plan.get("safe_to_remove") == Some(&Value::Bool(false)) {
                            return Err(MonarrError::Policy(
                                "Guardian held the prune selection. Review the dry run before retrying."
                                    .into(),
                            ));
                        }
                        if let Some(obj) = preview.as_object_mut() {
                            self.bind_preview_review_digest(obj, &plan);
                            obj.insert("principal".into(), json!(principal));
                            obj.insert("prune_preview".into(), self.fence_payload_live(plan).await);
                        }
                        return Ok(preview);
                    }
                }
                match self
                    .control
                    .guardian_prune_selected_reviewed(
                        Some(dry_run),
                        policy,
                        info_hashes,
                        &principal,
                        request.review_digest.as_deref(),
                        request.policy_digest.as_deref(),
                    )
                    .await
                {
                    Ok(v) => {
                        self.audit(
                            name,
                            &action_desc,
                            dry_run,
                            !dry_run,
                            "ok",
                            "guardian prune completed",
                        )
                        .await;
                        Ok(self.fence_payload_live(v).await)
                    }
                    Err(e) => {
                        self.audit(
                            name,
                            &action_desc,
                            dry_run,
                            !dry_run,
                            "error",
                            &e.to_string(),
                        )
                        .await;
                        Err(e)
                    }
                }
            }
            "monarr_diagnose_transfer" => {
                let query_orig = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| MonarrError::Parse("missing 'query' string".into()))?;
                let q = query_orig.to_ascii_lowercase();
                let mut transfers = self.control.list_transfers().await?;
                let caller_restricted = if let Some(policy) = crate::active_caller_policy() {
                    if !policy.allowed_download_roots.is_empty() {
                        transfers.retain(|t| policy.is_download_path_allowed(&t.save_path));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                let audit_val = if caller_restricted {
                    None
                } else {
                    self.control.guardian_audit().await.ok()
                };
                let audit_entries = audit_val
                    .as_ref()
                    .and_then(|v| v.get("entries"))
                    .and_then(|v| v.as_array());

                let matched: Vec<_> = transfers
                    .into_iter()
                    .filter(|t| {
                        t.info_hash.to_ascii_lowercase() == q
                            || t.info_hash.to_ascii_lowercase().contains(&q)
                            || t.name.to_ascii_lowercase().contains(&q)
                    })
                    .take(10)
                    .collect();

                let mut diagnostics: Vec<Value> = Vec::with_capacity(matched.len());
                for t in matched {
                    let entry = audit_entries.and_then(|entries| {
                        entries.iter().find(|e| {
                            e.get("info_hash")
                                .and_then(|h| h.as_str())
                                .map(|h| h.eq_ignore_ascii_case(&t.info_hash))
                                .unwrap_or(false)
                        })
                    });
                    let bt_diag = self.control.diagnose_transfer(&t.info_hash).await.ok();
                    let mut findings = Vec::new();
                    if t.state == TransferState::Error {
                        findings.push("Transfer is in Error state".to_string());
                    } else if t.state == TransferState::Paused {
                        findings.push("Transfer is Paused".to_string());
                    }
                    if let Some(ref st) = t.tracker_status {
                        if !st.trim().is_empty() {
                            findings.push(format!("Tracker status: {st}"));
                        }
                    }
                    if let Some(ref bd) = bt_diag {
                        if let Some(cause) = bd.get("cause").and_then(|v| v.as_str()) {
                            if cause != "healthy" {
                                let summary =
                                    bd.get("summary").and_then(|v| v.as_str()).unwrap_or(cause);
                                findings.push(format!("BT diagnosis ({cause}): {summary}"));
                            }
                        }
                    }
                    if let Some(e) = entry {
                        if let Some(cls) = e.get("classification").and_then(|v| v.as_str()) {
                            findings.push(format!("Guardian classification: {cls}"));
                        }
                        if let Some(missing) = e.get("missing_files").and_then(|v| v.as_u64()) {
                            if missing > 0 {
                                findings.push(format!("{missing} file(s) missing on disk"));
                            }
                        }
                        if let Some(links) = e.get("shared_hardlinks").and_then(|v| v.as_u64()) {
                            if links > 0 {
                                findings.push(format!(
                                    "{links} file(s) share hardlinks with media library or cross-seeds"
                                ));
                            }
                        }
                    }
                    if findings.is_empty() {
                        findings.push("Healthy: no issues detected".to_string());
                    }
                    diagnostics.push(json!({
                        "transfer": t,
                        "guardian_entry": entry,
                        "bt_diagnosis": bt_diag,
                        "findings": findings,
                    }));
                }

                Ok(self
                    .fence_payload_live(json!({
                        "query": query_orig,
                        "matched_count": diagnostics.len(),
                        "diagnostics": diagnostics,
                    }))
                    .await)
            }
            "monarr_mediaserver_status" => {
                let mut res = self.control.mediaserver_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_plex_settings" => self.plex_settings(name, args).await,
            "monarr_plex_sync" => self.plex_connection(name, args, true).await,
            "monarr_plex_test" => self.plex_connection(name, args, false).await,
            "monarr_plex_library_enrichment" => self.plex_enrichment(args).await,
            "monarr_plex_history" => self.plex_history(args).await,
            "monarr_plex_status" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.plex_status().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_plex_sessions" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.plex_sessions().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_plex_drift" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.plex_drift().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_plex_scan" => self.plex_scan(name, args).await,
            "monarr_metadata_status" => {
                let mut res = self.control.metadata_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_metadata_lookup" => {
                let kind = req_str(&args, "kind")?.trim().to_ascii_lowercase();
                if !matches!(kind.as_str(), "movie" | "tv") {
                    return Err(MonarrError::Parse(format!(
                        "invalid metadata lookup kind '{kind}'; expected 'movie' or 'tv'"
                    )));
                }
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| MonarrError::Parse("missing 'query'".into()))?;
                let year = args.get("year").and_then(|v| v.as_i64()).map(|n| n as i32);
                let res = self.control.metadata_lookup(&kind, query, year).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_metadata_refresh" => {
                self.check_read_only(name, "metadata_refresh").await?;
                let res = self.control.metadata_refresh(args).await?;
                self.audit(name, "metadata_refresh", false, true, "ok", "refreshed")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_artwork_candidates" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let kind = match args.get("kind") {
                    None | Some(Value::Null) => "poster".to_string(),
                    Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
                    Some(_) => {
                        return Err(MonarrError::Parse("'kind' must be a string".into()));
                    }
                };
                if !matches!(kind.as_str(), "poster" | "fanart") {
                    return Err(MonarrError::Parse(format!(
                        "invalid artwork kind '{kind}'; expected 'poster' or 'fanart'"
                    )));
                }
                let res = self.control.artwork_candidates(item_id, &kind).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_artwork_pin" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                self.check_read_only(name, "artwork_pin").await?;
                let res = self.control.artwork_pin(&item_id, args).await?;
                self.audit(name, "artwork_pin", false, true, "ok", &item_id)
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_secrets_status" => self.control.secrets_list().await,
            "monarr_btn_intel" => {
                let res = self.control.guardian_btn_intel().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_crossseed_btn_hashes" => {
                let res = self.control.crossseed_btn_hashes(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_secret_request" => {
                let raw_key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'key'".into()))?;
                let key = monarr_core::validate_secret_key(raw_key)?;
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Required for Monarr service integration");
                let status_val = self.control.secrets_list().await.unwrap_or_default();
                let current = status_val
                    .get("secrets")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .find(|e| e.get("key").and_then(|k| k.as_str()) == Some(&key))
                    })
                    .cloned();
                let configured = current
                    .as_ref()
                    .and_then(|e| e.get("configured"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let hint = current
                    .as_ref()
                    .and_then(|e| e.get("hint"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let spec = monarr_core::lookup_known_secret(&key);
                let mut payload = json!({
                    "action": "operator_secret_entry_required",
                    "key": key,
                    "label": spec.map(|s| s.label).unwrap_or(key.as_str()),
                    "setup_hint": spec.map(|s| s.setup_hint).unwrap_or("Store secret via Web UI or CLI vault."),
                    "configured": configured,
                    "hint": hint,
                    "reason": reason,
                    "web_ui_path": "/#config",
                    "cli_command": format!("monarr secrets set {key} --verify"),
                    "security_notice": "Do NOT paste plaintext secrets into AI chat; enter them directly in the Monarr Web UI Secrets Vault (#config) or hidden-echo CLI."
                });
                if key.ends_with(".passkey") {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert(
                            "extract_cli".into(),
                            json!("monarr secrets extract-passkey --torrent <file.torrent>"),
                        );
                        obj.insert(
                            "extract_from_transfers_cli".into(),
                            json!("monarr secrets extract-passkey --from-transfers"),
                        );
                    }
                }
                Ok(payload)
            }
            "monarr_secret_extract_passkey" => {
                self.require_operator()?;
                let overwrite = parse_opt_bool(&args, "overwrite", false)?;
                let payload = json!({
                    "from_transfers": true,
                    "tracker": args.get("tracker").cloned().unwrap_or(Value::Null),
                    "info_hash": args.get("info_hash").cloned().unwrap_or(Value::Null),
                    "key": args.get("key").cloned().unwrap_or(Value::Null),
                    "overwrite": overwrite,
                });
                let digest = monarr_core::compute_policy_digest(&payload.to_string(), None);
                let action_desc = format!("secrets_extract_passkey:{digest}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to extract passkeys into the vault.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                match self.control.secrets_extract_passkey(payload).await {
                    Ok(mut res) => {
                        if let Some(items) = res.get_mut("results").and_then(|v| v.as_array_mut()) {
                            for item in items {
                                if let Some(obj) = item.as_object_mut() {
                                    if let Some(slot) = obj.remove("key") {
                                        obj.insert("vault_slot".into(), slot);
                                    }
                                }
                            }
                        }
                        let summary = format!(
                            "extracted={}, stored={}, updated={}",
                            res.get("extracted_count")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            res.get("stored_count")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            res.get("updated_count")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                        );
                        self.audit(name, "secrets_extract_passkey", false, true, "ok", &summary)
                            .await;
                        Ok(self.fence_payload_live(res).await)
                    }
                    Err(e) => {
                        let safe_err = crate::redact_text_with_qbit_tokens(&e.to_string());
                        self.audit(
                            name,
                            "secrets_extract_passkey",
                            false,
                            true,
                            "error",
                            &safe_err,
                        )
                        .await;
                        Err(e)
                    }
                }
            }
            "monarr_arr_discover" => {
                let res = self.control.discover_local_arr().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_arr_port" => {
                let dry_run = parse_opt_bool(&args, "dry_run", false)?;
                let req = strip_confirm_token(&args);
                if !dry_run {
                    let digest = monarr_core::compute_policy_digest(&req.to_string(), None);
                    let action_desc = format!("arr_port:{digest}");
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to run live local *arr porting.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.port_local_arr(req).await?;
                if !dry_run {
                    self.audit(name, "arr_port", false, true, "ok", "arr ported")
                        .await;
                }
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_transition_status" => {
                let mut res = self.control.transition_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_transition_discover" => {
                let req = strip_confirm_token(&args);
                if req.as_object().is_none_or(|fields| {
                    fields.keys().any(|k| {
                        !matches!(
                            k.as_str(),
                            "search_roots"
                                | "compose_files"
                                | "docker_socket"
                                | "docker_host"
                                | "probe_localhost"
                                | "use_default_paths"
                                | "remote_apps"
                        )
                    })
                }) {
                    return Err(MonarrError::Parse(
                        "Unsupported discovery option. Use monarr_transition_status for a passive inspection.".into(),
                    ));
                }
                if let Some(preview) = self.guard_transition(
                    name, &args, &req, "Confirm discovery, credential storage and creation of a new transition session."
                ).await? {
                    return Ok(preview);
                }
                let result = self.control.transition_discover(req).await;
                self.audit_and_fence(
                    name,
                    "transition_discover",
                    false,
                    true,
                    "saved discovery",
                    result,
                )
                .await
            }
            "monarr_transition_parity" => {
                let req = strip_confirm_token(&args);
                if req != json!({}) {
                    return Err(MonarrError::Parse(
                        "Expected only an optional confirm_token. Use monarr_transition_status for the saved scorecard.".into(),
                    ));
                }
                if let Some(preview) = self
                    .guard_transition(
                        name,
                        &args,
                        &req,
                        "Confirm saving the parity scorecard and updating the transition phase.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let result = self.control.transition_parity().await;
                self.audit_and_fence(
                    name,
                    "transition_parity",
                    false,
                    true,
                    "saved parity",
                    result,
                )
                .await
            }
            "monarr_transition_shadow" => {
                let (req, dry) = transition_request(&args)?;
                if let Some(raw_path) = args
                    .get("write_config_path")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let p = std::path::Path::new(raw_path);
                    let is_toml = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
                    if p.is_absolute()
                        || p.components()
                            .any(|c| matches!(c, std::path::Component::ParentDir))
                        || !is_toml
                    {
                        return Err(MonarrError::Policy(
                            "write_config_path must be a relative .toml path within {data_dir}/transition/exports (absolute paths and '..' are forbidden)".into(),
                        ));
                    }
                }
                if !dry {
                    if let Some(preview) = self
                        .guard_transition(
                            name,
                            &args,
                            &req,
                            "Re-invoke with confirm_token to execute Shadow Sync.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.transition_shadow_sync(req).await?;
                if !dry {
                    self.audit(
                        name,
                        "transition_shadow",
                        false,
                        true,
                        "ok",
                        "shadow sync applied",
                    )
                    .await;
                }
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_transition_cutover" => {
                self.require_operator()?;
                let (req, dry) = transition_request(&args)?;
                if req.as_object().is_none_or(|fields| {
                    fields.keys().any(|field| {
                        !matches!(
                            field.as_str(),
                            "domains"
                                | "dry_run"
                                | "enable_compat_shims"
                                | "migrate_non_whitelist_transfers"
                                | "actor"
                                | "intended_owner"
                                | "generation"
                                | "fence_evidence"
                                | "observer_url"
                        )
                    })
                }) {
                    return Err(MonarrError::Parse(
                        "Unsupported cutover field. Cutover applies to whole domains.".into(),
                    ));
                }
                if !dry && req["domains"].as_array().is_none_or(Vec::is_empty) {
                    return Err(MonarrError::Parse(
                        "Live cutover requires an explicit selection including every active domain.".into()
                    ));
                }
                if req.get("observer_url").is_some() && req.get("fence_evidence").is_some() {
                    return Err(MonarrError::Parse(
                        "Choose one source of fence evidence.".into(),
                    ));
                }
                let probe = req.get("observer_url").is_some();
                if !dry || probe {
                    let message = if dry {
                        "Confirm contacting the independent observer for this preview."
                    } else {
                        "Confirm the live switch for all selected domains."
                    };
                    if let Some(preview) = self.guard_transition(name, &args, &req, message).await?
                    {
                        return Ok(preview);
                    }
                }
                let result = self.control.transition_cutover(req).await;
                if !dry || probe {
                    return self
                        .audit_and_fence(
                            name,
                            "transition_cutover",
                            dry,
                            true,
                            if dry {
                                "observer preview"
                            } else {
                                "cutover applied"
                            },
                            result,
                        )
                        .await;
                }
                Ok(self.fence_payload_live(result?).await)
            }
            "monarr_transition_rollback" => {
                let (req, dry) = transition_request(&args)?;
                if !dry {
                    if let Some(preview) = self
                        .guard_transition(
                            name,
                            &args,
                            &req,
                            "Re-invoke with confirm_token to execute transition rollback.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.transition_rollback(req).await?;
                if !dry {
                    self.audit(
                        name,
                        "transition_rollback",
                        false,
                        true,
                        "ok",
                        "rollback applied",
                    )
                    .await;
                }
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_indexers_sync" => {
                self.check_read_only(name, "indexers_sync").await?;
                let res = self.control.sync_indexers().await?;
                self.audit(name, "indexers_sync", false, true, "ok", "synced")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_library_discover" => {
                if args
                    .get("roots")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
                {
                    crate::recovery::require_unrestricted_roots()?;
                }
                let dry_run = parse_opt_bool(&args, "dry_run", false)?;
                let req = strip_confirm_token(&args);
                if !dry_run {
                    let digest = monarr_core::compute_policy_digest(&req.to_string(), None);
                    let action_desc = format!("library_discover:{digest}");
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to run live library discovery.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.discover_library(req).await?;
                if !dry_run {
                    self.audit(name, "library_discover", false, true, "ok", "discovered")
                        .await;
                }
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_ecosystem_overview" => {
                let eco = self.control.ecosystem_overview().await?;
                Ok(match opt_str(&args, "query") {
                    Some(q) => filter_ecosystem_json(eco, q),
                    None => eco,
                })
            }
            "monarr_item_provenance" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.library_item_provenance(item_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_queue_hygiene" => {
                crate::recovery::require_unrestricted_roots()?;
                let dry = parse_opt_bool(&args, "dry_run", true)?;
                let action_desc = format!("queue_hygiene:dry_run={dry}");
                if !dry {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live queue hygiene actions.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.evaluate_queue_hygiene(dry).await;
                self.audit_and_fence(name, &action_desc, dry, !dry, "queue_hygiene", res)
                    .await
            }
            "monarr_subtitles_scan" => {
                let dry = parse_opt_bool(&args, "dry_run", true)?;
                if !dry {
                    self.check_read_only(name, "subtitles_scan").await?;
                }
                let res = self.control.scan_subtitles(dry).await?;
                if !dry {
                    self.audit(name, "subtitles_scan", false, true, "ok", "scanned")
                        .await;
                }
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_transcode_plan" => {
                let dry = match args.get("dry_run") {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(b)) => Some(*b),
                    Some(_) => {
                        return Err(MonarrError::Parse("'dry_run' must be a boolean".into()));
                    }
                };
                let live_cfg = self.effective_cfg().await;
                if dry == Some(false) {
                    self.check_read_only(name, "transcode_plan").await?;
                }
                let effective_dry = if live_cfg.read_only { Some(true) } else { dry };
                let res = self.control.plan_transcode(effective_dry).await?;
                if effective_dry == Some(false) {
                    self.audit(name, "transcode_plan", false, true, "ok", "planned")
                        .await;
                }
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_integrity_scan" => {
                let res = self.control.run_integrity_check().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_collections_list" => {
                let res = self.control.evaluate_collections().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_policy_bundles" => self.control.list_policy_bundles().await,
            "monarr_policy_sync" => {
                let bundle_id = args
                    .get("bundle_id")
                    .or_else(|| args.get("config_id"))
                    .or_else(|| args.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MonarrError::Parse("missing 'bundle_id' (or 'config_id')".into())
                    })?;
                let dry = match args.get("dry_run") {
                    Some(Value::Bool(b)) => *b,
                    None => true,
                    Some(_) => {
                        return Err(MonarrError::Parse("dry_run must be a boolean".into()));
                    }
                };
                let parse_mcp_token = |primary: &str, alias: &str| -> Result<Option<String>> {
                    let mut out = [None, None];
                    for (idx, key) in [primary, alias].into_iter().enumerate() {
                        if let Some(raw) = args.get(key) {
                            let s = raw
                                .as_str()
                                .filter(|v| monarr_scoring::is_hex64(v))
                                .ok_or_else(|| {
                                    MonarrError::Parse(format!(
                                        "invalid '{key}': expected 64-char lowercase hex token"
                                    ))
                                })?;
                            out[idx] = Some(s.to_string());
                        }
                    }
                    match (&out[0], &out[1]) {
                        (Some(a), Some(b)) if a != b => Err(MonarrError::Parse(format!(
                            "conflicting '{primary}' and '{alias}' tokens"
                        ))),
                        _ => Ok(out[0].clone().or_else(|| out[1].clone())),
                    }
                };
                let review_id = parse_mcp_token("expected_review_id", "review_id")?;
                let preview_rev =
                    parse_mcp_token("expected_preview_revision", "local_preview_revision")?;
                let content_digest = parse_mcp_token("expected_content_digest", "content_digest")?;
                let action_desc = format!(
                    "policy_sync:{bundle_id}:{}:{}:{}",
                    review_id.as_deref().unwrap_or(""),
                    preview_rev.as_deref().unwrap_or(""),
                    content_digest.as_deref().unwrap_or("")
                );
                if !dry {
                    self.check_read_only(name, "policy_sync_apply").await?;
                    if review_id.is_none() && preview_rev.is_none() {
                        return Err(MonarrError::Policy(
                            "policy preview token required; re-preview required".into(),
                        ));
                    }
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to apply this policy bundle.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self
                    .control
                    .sync_policy_bundle_reviewed(
                        bundle_id,
                        Some(dry),
                        review_id.as_deref(),
                        preview_rev.as_deref(),
                        content_digest.as_deref(),
                    )
                    .await;
                self.audit_and_fence(name, &action_desc, dry, !dry, bundle_id, res)
                    .await
            }
            "monarr_requests_list" => {
                let res = self.control.list_requests().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_request_submit" => {
                // The service route also handles internal moderation commands.
                // Only forward the fields understood by a normal submission.
                let mut req = strip_confirm_token(&args);
                validate_request_fields(
                    &req,
                    &[
                        "kind",
                        "title",
                        "external_id",
                        "tmdb_id",
                        "tvdb_id",
                        "year",
                        "is_4k",
                        "poster_url",
                        "season_numbers",
                        "idempotency_key",
                    ],
                )?;
                let kind = MediaKind::parse(req_str(&req, "kind")?)
                    .ok_or_else(|| MonarrError::Parse("invalid request kind".into()))?;
                req["kind"] = json!(kind.as_str());
                req["title"] = json!(req_str(&args, "title")?);
                if let Some(seasons) = req.get("season_numbers") {
                    if !seasons.as_array().is_some_and(|a| {
                        a.iter()
                            .all(|v| v.as_u64().is_some_and(|n| n <= i32::MAX as u64))
                    }) {
                        return Err(MonarrError::Parse("invalid season_numbers".into()));
                    }
                }
                if req.get("is_4k").is_some_and(|v| !v.is_boolean())
                    || ["year", "tmdb_id", "tvdb_id"]
                        .iter()
                        .any(|&k| req.get(k).is_some_and(|v| !v.is_u64()))
                    || ["poster_url", "external_id", "idempotency_key"]
                        .iter()
                        .any(|&k| req.get(k).is_some_and(|v| !v.is_string()))
                {
                    return Err(MonarrError::Parse("invalid request metadata".into()));
                }
                req["requested_by"] = json!("service:mcp");
                if let Some(preview) = self.confirm_review(name, &args, &req).await? {
                    return Ok(preview);
                }
                let res = self.control.submit_request(req).await;
                self.audit_and_fence(name, "request_submit", false, true, "request", res)
                    .await
            }
            "monarr_request_approve" => {
                let req_id = args
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'request_id'".into()))?;
                let action_desc = format!("request_approve:{req_id}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to approve this media request.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.approve_request(req_id).await;
                self.audit_and_fence(name, &action_desc, false, true, req_id, res)
                    .await
            }
            "monarr_retention_queue" => self.retention_queue(name, args).await,
            "monarr_retention_evaluate" => {
                let min_days = args
                    .get("min_unwatched_days")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok());
                let dry = parse_opt_bool(&args, "dry_run", true)?;
                let action_desc = format!("retention_evaluate:min_days={min_days:?}:dry_run={dry}");
                if !dry {
                    if let Some(mut preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live retention eviction.",
                        )
                        .await?
                    {
                        if preview.get("confirm_token").is_some() {
                            let plan = self
                                .control
                                .evaluate_retention(min_days, Some(true))
                                .await
                                .inspect_err(|_| {
                                    self.revoke_preview_confirm_token(&preview);
                                })?;
                            let (rev, pol) = retention_preview_digests(&plan);
                            if let Some(obj) = preview.as_object_mut() {
                                if let Some(tok) = obj
                                    .get("confirm_token")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned)
                                {
                                    self.bind_confirm_digests(&tok, Some(&rev), pol.as_deref());
                                }
                                obj.insert("review_digest".into(), Value::String(rev));
                                if let Some(p) = pol {
                                    obj.insert("policy_digest".into(), Value::String(p));
                                }
                                obj.insert(
                                    "retention_preview".into(),
                                    self.fence_payload_live(plan).await,
                                );
                            }
                        }
                        return Ok(preview);
                    }
                    let provided_rev = opt_str(&args, "review_digest").map(str::trim);
                    let provided_pol = opt_str(&args, "policy_digest").map(str::trim);
                    if provided_rev.is_some()
                        || provided_pol.is_some()
                        || args.get("confirm_token").is_some()
                    {
                        let live_plan = self
                            .control
                            .evaluate_retention(min_days, Some(true))
                            .await?;
                        let (live_rev, live_pol) = retention_preview_digests(&live_plan);
                        if provided_rev != Some(live_rev.as_str()) {
                            return Err(MonarrError::Policy(
                                "review_digest does not match live retention preview target state; re-preview required"
                                    .into(),
                            ));
                        }
                        if (live_pol.is_some() || provided_pol.is_some())
                            && provided_pol != live_pol.as_deref()
                        {
                            return Err(MonarrError::Policy(
                                "policy_digest does not match live retention preview policy state; re-preview required"
                                    .into(),
                            ));
                        }
                    }
                }
                let res = self.control.evaluate_retention(min_days, Some(dry)).await;
                self.audit_and_fence(name, &action_desc, dry, !dry, "retention_evaluate", res)
                    .await
            }
            "monarr_telemetry_summary" => {
                let res = self.control.telemetry_summary().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_invites_list" => self.invite_list(args).await,
            "monarr_invite_create" => {
                self.require_operator()?;
                if !self
                    .effective_cfg()
                    .await
                    .require_explicit_confirm_for_destructive
                {
                    return Err(MonarrError::Policy(
                        "invite creation requires confirmation enabled".into(),
                    ));
                }
                let payload = crate::invites::request(&args)?;
                if let Some(preview) = self.confirm_review(name, &args, &payload).await? {
                    return Ok(preview);
                }
                let result = self
                    .control
                    .create_invite(payload)
                    .await
                    .map(|row| crate::invites::public_invite(&row));
                self.audit_and_fence(name, "invite_create", false, true, "invite", result)
                    .await
            }
            "monarr_livetv_channels" => {
                let has_filters = args.as_object().is_some_and(|m| {
                    m.contains_key("search")
                        || m.contains_key("group_id")
                        || m.contains_key("profile_id")
                        || m.contains_key("enabled_only")
                        || m.contains_key("limit")
                        || m.contains_key("offset")
                });
                let res = if has_filters {
                    self.control.livetv_list_channels_page(args).await?
                } else {
                    self.control.list_live_channels().await?
                };
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_livetv_status" => {
                let mut res = self.control.livetv_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_livetv_sources" => {
                let res = self.control.livetv_list_sources().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_livetv_sessions" => {
                let res = self.control.livetv_list_sessions().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_livetv_epg_now" => {
                let res = self.control.livetv_epg_now(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_livetv_clients" => {
                let res = self.control.livetv_list_clients().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_livetv_source_sync" => {
                let source_id = req_str(&args, "source_id")?.to_string();
                let action_desc = format!("livetv_source_sync:{source_id}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to trigger Live TV source sync.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.livetv_sync_source(&source_id).await;
                self.audit_and_fence(name, &action_desc, false, true, &source_id, res)
                    .await
            }
            "monarr_livetv_rules_apply" => {
                let mut req = args.clone();
                if let Some(obj) = req.as_object_mut() {
                    obj.remove("confirm_token");
                }
                let action_desc = format!("livetv_rules_apply:{req}");
                if let Some(mut preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to apply Live TV curation rules.",
                    )
                    .await?
                {
                    if preview.get("confirm_token").is_some() {
                        let plan =
                            self.control
                                .livetv_rules_preview(req)
                                .await
                                .inspect_err(|_| {
                                    self.revoke_preview_confirm_token(&preview);
                                })?;
                        if let Some(obj) = preview.as_object_mut() {
                            self.bind_preview_review_digest(obj, &plan);
                            obj.insert("rules_preview".into(), self.fence_payload_live(plan).await);
                        }
                    }
                    return Ok(preview);
                }
                let res = self.control.livetv_rules_apply(req).await;
                self.audit_and_fence(name, &action_desc, false, true, "rules_apply", res)
                    .await
            }
            "monarr_livetv_epg_automatch" => {
                let mut req = args.clone();
                if let Some(obj) = req.as_object_mut() {
                    obj.remove("confirm_token");
                }
                let action_desc = format!("livetv_epg_automatch:{req}");
                if let Some(mut preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to apply EPG auto-match assignments.",
                    )
                    .await?
                {
                    if preview.get("confirm_token").is_some() {
                        let plan = self
                            .control
                            .livetv_epg_automatch_preview(req)
                            .await
                            .inspect_err(|_| {
                                self.revoke_preview_confirm_token(&preview);
                            })?;
                        if let Some(obj) = preview.as_object_mut() {
                            self.bind_preview_review_digest(obj, &plan);
                            obj.insert(
                                "automatch_preview".into(),
                                self.fence_payload_live(plan).await,
                            );
                        }
                    }
                    return Ok(preview);
                }
                let res = self.control.livetv_epg_automatch_apply(req).await;
                self.audit_and_fence(name, &action_desc, false, true, "epg_automatch", res)
                    .await
            }
            "monarr_livetv_channel_streams_set" => {
                let channel_id = req_str(&args, "channel_id")?.to_string();
                let streams = args
                    .get("streams")
                    .filter(|v| v.is_array())
                    .cloned()
                    .ok_or_else(|| MonarrError::Parse("missing 'streams' array".into()))?;
                let req = json!({ "streams": streams });
                let action_desc = format!("livetv_channel_streams_set:{channel_id}:{req}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to update channel failover stream bindings.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self
                    .control
                    .livetv_set_channel_streams(&channel_id, req)
                    .await;
                self.audit_and_fence(name, &action_desc, false, true, &channel_id, res)
                    .await
            }
            "monarr_livetv_session_control" => {
                let action = req_str(&args, "action")?.to_ascii_lowercase();
                let target = match action.as_str() {
                    "kick" => req_str(&args, "session_id")?.to_string(),
                    "failover" | "reconnect" => req_str(&args, "channel_id")?.to_string(),
                    other => {
                        return Err(MonarrError::Parse(format!(
                            "unsupported session control action '{other}' (expected kick, failover, or reconnect)"
                        )));
                    }
                };
                let action_desc = format!("livetv_session_control:{action}:{target}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to execute Live TV session control action.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = match action.as_str() {
                    "kick" => self.control.livetv_session_kick(&target).await,
                    "failover" => self.control.livetv_session_failover(&target).await,
                    "reconnect" => self.control.livetv_session_reconnect(&target).await,
                    _ => unreachable!(),
                };
                self.audit_and_fence(name, &action_desc, false, true, &target, res)
                    .await
            }
            "monarr_livetv_client_revoke" => {
                let client_id = req_str(&args, "client_id")?.to_string();
                let action_desc = format!("livetv_client_revoke:{client_id}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to revoke this Live TV client token immediately.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.livetv_revoke_client(&client_id).await;
                self.audit_and_fence(name, &action_desc, false, true, &client_id, res)
                    .await
            }
            "monarr_transfer_blocklist" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                self.verify_transfer_hashes_in_roots(&[hash]).await?;
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("mcp blocklisted");
                let action_desc = format!("transfer_blocklist:{hash}:{reason}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to blocklist and remove this transfer.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.blocklist_transfer(hash, reason).await;
                self.audit_and_fence(name, &action_desc, false, true, hash, res)
                    .await
            }
            "monarr_tv_series_detail" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.tv_series_detail(item_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_tv_monitor" => {
                self.check_read_only(name, "tv_monitor").await?;
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let monitor_type = args
                    .get("monitor_type")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'monitor_type'".into()))?;
                let res = self
                    .control
                    .tv_apply_monitoring(item_id, monitor_type)
                    .await?;
                self.audit(
                    name,
                    "tv_monitor",
                    false,
                    true,
                    "ok",
                    &format!("{item_id}:{monitor_type}"),
                )
                .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_movie_detail" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.movie_detail(item_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_interactive_search" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let mut req = json!({ "user_invoked": true });
                if let Some(obj) = req.as_object_mut() {
                    if let Some(v) = args.get("node_id") {
                        obj.insert("node_id".into(), v.clone());
                    }
                    if let Some(v) = args.get("season") {
                        obj.insert("season".into(), v.clone());
                    }
                    if let Some(v) = args.get("profile") {
                        obj.insert("profile".into(), v.clone());
                    }
                }
                let res = self.control.interactive_search(item_id, req).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_wanted_list" => {
                let kind = parse_strict_opt_media_kind(&args, "kind")?;
                if let Some(k) = kind {
                    k.ensure_public_catalog()?;
                }
                let mode = match args.get("mode") {
                    None | Some(Value::Null) => "missing".to_string(),
                    Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
                    Some(_) => {
                        return Err(MonarrError::Parse("'mode' must be a string".into()));
                    }
                };
                let res = match mode.as_str() {
                    "cutoff" => self.control.wanted_cutoff(kind).await?,
                    "missing" => self.control.wanted_missing(kind).await?,
                    other => {
                        return Err(MonarrError::Parse(format!(
                            "invalid wanted list mode '{other}'; expected 'missing' or 'cutoff'"
                        )));
                    }
                };
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_queue_list" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.activity_queue().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_blocklist_list" => {
                let item_id = args.get("item_id").and_then(|v| v.as_str());
                let res = self.control.blocklist_list(item_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_rename_preview" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.rename_preview(item_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_profiles_list" => {
                let kind = match args.get("kind").and_then(|v| v.as_str()) {
                    Some(k) if !k.trim().is_empty() => Some(
                        monarr_core::MediaKind::parse(k)
                            .ok_or_else(|| MonarrError::Parse(format!("invalid kind '{k}'")))?,
                    ),
                    _ => None,
                };
                let quality_profiles = self.control.quality_profiles_list(kind).await?;
                let custom_formats = self.control.custom_formats_list(kind).await?;
                let delay_profiles = self.control.delay_profiles_list(kind).await?;
                let release_profiles = self.control.release_profiles_list(kind).await?;
                let naming = match kind {
                    Some(k) => self
                        .control
                        .naming_config_get(k)
                        .await
                        .unwrap_or(Value::Null),
                    None => json!({
                        "tv": self.control.naming_config_get(monarr_core::MediaKind::Tv).await.unwrap_or(Value::Null),
                        "movie": self.control.naming_config_get(monarr_core::MediaKind::Movie).await.unwrap_or(Value::Null),
                    }),
                };
                Ok(self
                    .fence_payload_live(json!({
                        "quality_profiles": quality_profiles,
                        "custom_formats": custom_formats,
                        "delay_profiles": delay_profiles,
                        "release_profiles": release_profiles,
                        "naming": naming,
                    }))
                    .await)
            }
            "monarr_horizon_status" => {
                let mut res = self.control.horizon_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_recent" => {
                let res = self.control.horizon_recent(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_premieres" => {
                let res = self.control.horizon_premieres(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_next" => {
                let res = self.control.horizon_next(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_conflicts" => {
                let status = args.get("status").and_then(|v| v.as_str());
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(50);
                let res = self.control.horizon_conflicts(status, limit).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_sync" => {
                self.check_read_only(name, "horizon_sync").await?;
                let sources = args.get("sources").and_then(|v| v.as_array()).map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                });
                let res = self.control.horizon_sync(sources).await?;
                self.audit(name, "horizon_sync", false, true, "ok", "sync complete")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_curate" => {
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                if !dry_run {
                    self.check_read_only(name, "horizon_curate_apply").await?;
                }
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
                let backend = args
                    .get("backend")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let res = self.control.horizon_curate(dry_run, limit, backend).await?;
                self.audit(name, "horizon_curate", dry_run, !dry_run, "ok", "curated")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_horizon_resolve" => {
                let cid = args
                    .get("conflict_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'conflict_id'".into()))?
                    .to_string();
                let req = strip_confirm_token(&args);
                let action_desc = format!("horizon_resolve:{req}");
                self.check_read_only(name, &action_desc).await?;
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to resolve this Horizon conflict.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.horizon_resolve_conflict(&cid, req).await?;
                self.audit(name, &action_desc, false, true, "ok", &cid)
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_email_status" => {
                let mut res = self.control.email_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_racer_status" => {
                let include_defs = args
                    .get("include_definitions")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let include_announces = args
                    .get("include_announces")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mut status = self.control.racer_status().await?;
                let defs = if include_defs {
                    self.control.racer_definitions().await.ok()
                } else {
                    None
                };
                let announces = if include_announces {
                    let query = json!({
                        "tracker_key": args.get("tracker_key").cloned().unwrap_or(Value::Null),
                        "decision": args.get("decision").cloned().unwrap_or(Value::Null),
                        "filter_id": args.get("filter_id").cloned().unwrap_or(Value::Null),
                        "q": args.get("q").cloned().unwrap_or(Value::Null),
                        "limit": args.get("limit").cloned().unwrap_or_else(|| json!(25)),
                        "offset": args.get("offset").cloned().unwrap_or_else(|| json!(0)),
                    });
                    self.control.racer_query_announces(query).await.ok()
                } else {
                    None
                };
                if let Some(obj) = status.as_object_mut() {
                    if let Some(d) = defs {
                        obj.insert("definitions".into(), d);
                    }
                    if let Some(a) = announces {
                        obj.insert("recent_announces".into(), a);
                    }
                }
                crate::ensure_observed_at(&mut status);
                Ok(self.fence_payload_live(status).await)
            }
            "monarr_tv_release_metrics" => {
                let res = self.control.tv_release_metrics().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_email_configure" => {
                let req = strip_confirm_token(&args);
                self.check_read_only(name, name).await?;
                self.require_operator()?;
                crate::settings::validate_mail_request(name, &req)?;
                let action_desc = format!(
                    "email_configure:{}",
                    monarr_core::compute_policy_digest(&req.to_string(), None)
                );
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to save email configuration.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.email_configure(req).await?;
                self.audit(name, &action_desc, false, true, "ok", "configured")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_email_provision_muddlemail" => {
                let req = strip_confirm_token(&args);
                self.check_read_only(name, name).await?;
                self.require_operator()?;
                crate::settings::validate_mail_request(name, &req)?;
                let action_desc = format!(
                    "email_provision_muddlemail:{}",
                    monarr_core::compute_policy_digest(&req.to_string(), None)
                );
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to provision MuddleMail account.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.email_provision_muddlemail(req).await?;
                self.audit(name, &action_desc, false, true, "ok", "provisioned")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_email_test" => {
                self.require_operator()?;
                self.check_read_only(name, "email_test").await?;
                if args != json!({}) {
                    return Err(MonarrError::Parse("email_test takes no arguments".into()));
                }
                let res = self.control.email_test().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_email_send" => {
                self.require_operator()?;
                if args.as_object().is_none_or(|obj| {
                    obj.keys()
                        .any(|k| !matches!(k.as_str(), "subject" | "body" | "confirm_token"))
                }) {
                    return Err(MonarrError::Policy(
                        "monarr_email_send only accepts 'subject', 'body', and optional 'confirm_token' (recipients are restricted to privately configured notify_to; 'to' and 'html' are forbidden)".into(),
                    ));
                }
                let req = strip_confirm_token(&args);
                let action_desc = format!("email_send:{req}");
                self.check_read_only(name, &action_desc).await?;
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to send outbound email.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.email_send(req).await?;
                self.audit(name, &action_desc, false, true, "ok", "sent")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_status" => {
                let mut res = self.control.youtube_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_channels" => {
                let res = self.control.youtube_channels_list(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_videos" => {
                let res = self.control.youtube_videos_list(args).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_sync_subscriptions" => {
                self.check_read_only(name, "youtube_sync_subscriptions")
                    .await?;
                let res = self.control.youtube_sync_subscriptions().await?;
                self.audit(
                    name,
                    "youtube_sync_subscriptions",
                    false,
                    true,
                    "ok",
                    "synced",
                )
                .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_channel_select" => {
                self.check_read_only(name, "youtube_channel_select").await?;
                let res = if let Some(cid) = args
                    .get("channel_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    self.control.youtube_channel_update(&cid, args).await?
                } else {
                    self.control.youtube_channels_bulk_select(args).await?
                };
                self.audit(
                    name,
                    "youtube_channel_select",
                    false,
                    true,
                    "ok",
                    "selected",
                )
                .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_channel_add" => {
                self.check_read_only(name, "youtube_channel_add").await?;
                let res = self.control.youtube_channel_add(args).await?;
                self.audit(name, "youtube_channel_add", false, true, "ok", "added")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_poll" => {
                self.check_read_only(name, "youtube_poll").await?;
                let cid = args.get("channel_id").and_then(Value::as_str);
                let backfill = args
                    .get("backfill_limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let res = self.control.youtube_channel_poll(cid, backfill).await?;
                self.audit(name, "youtube_poll", false, true, "ok", "polled")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_youtube_grab" => {
                let req = strip_confirm_token(&args);
                let action_desc = format!("youtube_grab:{req}");
                self.check_read_only(name, &action_desc).await?;
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to queue YouTube video download.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.youtube_video_grab(req).await?;
                self.audit(name, &action_desc, false, true, "ok", "queued")
                    .await;
                Ok(self.fence_payload_live(res).await)
            }
            // ---- Stage 3E Parity Read-Only Query Tools ----
            "monarr_library_wall" => {
                let kind = parse_strict_opt_media_kind(&args, "kind")?.unwrap_or(MediaKind::Tv);
                kind.ensure_public_catalog()?;
                let res = self.control.list_catalog_wall_items(kind).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_delete_preview" => {
                let item_id = req_str_any(&args, &["item_id", "id"])?;
                let res = self.control.catalog_delete_preview(item_id).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_import_lists" => {
                let kind = parse_opt_media_kind(&args, "kind")?;
                let res = self.control.list_import_lists(kind).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_indexer_telemetry" => {
                let res = self.control.indexer_telemetry_summary().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_crossseed_status" => {
                let status = self.control.crossseed_status().await?;
                let filter = json!({
                    "tracker": args.get("tracker").cloned().unwrap_or(Value::Null),
                    "injected": args.get("injected").cloned().unwrap_or(Value::Null),
                    "partial_only": args.get("partial_only").cloned().unwrap_or(Value::Null),
                    "trigger_source": args.get("trigger_source").cloned().unwrap_or(Value::Null),
                    "q": args.get("q").cloned().unwrap_or(Value::Null),
                    "limit": args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50),
                    "offset": args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0),
                });
                let matches = self.control.crossseed_matches(filter).await.ok();
                let link_safety = self.control.crossseed_diagnose_links().await.ok();
                let mut out = json!({
                    "status": status,
                    "matches": matches,
                    "link_safety": link_safety,
                });
                crate::ensure_observed_at(&mut out);
                Ok(self.fence_payload_live(out).await)
            }
            "monarr_guardian_rules" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.guardian_rules_list().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_guardian_orphans" => {
                crate::recovery::require_unrestricted_roots()?;
                let res = self.control.guardian_scan_orphans().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_cleanuperr_history" => {
                crate::recovery::require_unrestricted_roots()?;
                let limit = opt_usize(&args, "limit", 50);
                let res = self.control.cleanuperr_history(limit).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_subtitles_profiles" => {
                let mut profiles = self.control.subtitles_list_profiles().await?;
                // The browser needs the picker catalog. Keep routine agent reads
                // small and expose an optional, paginated language lookup.
                if let Some(obj) = profiles.as_object_mut() {
                    let catalog = obj.remove("language_catalog").unwrap_or(Value::Null);
                    if let Some(raw) = args.get("language_query").and_then(Value::as_str) {
                        let query = raw.trim().to_lowercase();
                        let offset = opt_usize(&args, "language_offset", 0);
                        let mut matches = catalog
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|row| {
                                let is_code = |code: &str| code.eq_ignore_ascii_case(&query);
                                query.is_empty()
                                    || row["code"].as_str().is_some_and(is_code)
                                    || row["name"]
                                        .as_str()
                                        .is_some_and(|n| n.to_lowercase().contains(&query))
                                    || row["aliases"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .any(|a| a.as_str().is_some_and(is_code))
                            })
                            .collect::<Vec<_>>();
                        matches.sort_by_key(|r| {
                            !(r["code"] == query
                                || r["name"]
                                    .as_str()
                                    .is_some_and(|n| n.eq_ignore_ascii_case(&query))
                                || r["aliases"]
                                    .as_array()
                                    .is_some_and(|aliases| aliases.iter().any(|x| x == &query)))
                        });
                        obj.insert("language_total".into(), json!(matches.len()));
                        obj.insert(
                            "language_catalog".into(),
                            Value::Array(
                                matches.into_iter().skip(offset).take(50).cloned().collect(),
                            ),
                        );
                    }
                }
                let item_tracks = match opt_str(&args, "item_id") {
                    Some(id) => self.control.subtitles_item_tracks(id).await.ok(),
                    None => None,
                };
                let history_limit = opt_usize(&args, "history_limit", 25);
                let history = self.control.subtitles_history(history_limit).await.ok();
                Ok(self
                    .fence_payload_live(json!({
                        "profiles": profiles,
                        "item_tracks": item_tracks,
                        "history": history,
                    }))
                    .await)
            }
            "monarr_postprocess_jobs" => {
                let status = opt_str(&args, "status");
                let limit = opt_usize(&args, "limit", 50);
                let res = self.control.postprocess_list_jobs(status, limit).await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_issues_list" => {
                let mut filter = serde_json::Map::new();
                for k in [
                    "status",
                    "issue_type",
                    "catalog_item_id",
                    "reported_by_user_id",
                    "limit",
                ] {
                    if let Some(v) = args.get(k) {
                        if !v.is_null() {
                            filter.insert(k.into(), v.clone());
                        }
                    }
                }
                let res = self
                    .control
                    .seerr_list_issues(Value::Object(filter))
                    .await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_bt_categories_tags" | "monarr_qbit_categories_tags" => {
                let instance_id = opt_str(&args, "instance_id");
                let categories = self.control.bt_list_categories(instance_id).await?;
                let tags = self.control.bt_list_tags(instance_id).await?;
                Ok(self
                    .fence_payload_live(json!({
                        "categories": categories,
                        "tags": tags,
                    }))
                    .await)
            }
            "monarr_collections_rules" => {
                let res = self.control.kometa_list_rules().await?;
                Ok(self.fence_payload_live(res).await)
            }
            "monarr_collections_overlay_status" => {
                let mut res = self.control.kometa_overlay_status().await?;
                crate::ensure_observed_at(&mut res);
                Ok(self.fence_payload_live(res).await)
            }
            // ---- Stage 3E Parity Mutating / Action Tools ----
            "monarr_delete_catalog_item" => {
                crate::recovery::require_unrestricted_roots()?;
                let item_id = req_str_any(&args, &["item_id", "id"])?.to_string();
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let mut prev = self.control.catalog_delete_preview(&item_id).await?;
                crate::sanitize_restricted_catalog_output(&mut prev)?;
                if dry_run {
                    self.audit(
                        name,
                        &format!("delete_preview:{item_id}"),
                        true,
                        false,
                        "ok",
                        &item_id,
                    )
                    .await;
                    return Ok(self
                        .fence_payload_live(json!({
                            "dry_run": true,
                            "item_id": item_id,
                            "delete_preview": prev,
                        }))
                        .await);
                }
                let delete_files = opt_bool(&args, "delete_files", false);
                let delete_empty_folder = opt_bool(&args, "delete_empty_folder", false);
                let remove_transfers = opt_bool(&args, "remove_transfers", false);
                let add_import_exclusion = opt_bool(&args, "add_import_exclusion", false);
                let force_delete_protected = opt_bool(&args, "force_delete_protected", false);
                let action_desc = format!(
                    "delete_catalog_item:{item_id}:files={delete_files}:empty_dir={delete_empty_folder}:transfers={remove_transfers}:excl={add_import_exclusion}:force={force_delete_protected}"
                );
                self.check_read_only(name, &action_desc).await?;
                if let Some(mut preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to delete this catalog item.",
                    )
                    .await?
                {
                    if let Some(obj) = preview.as_object_mut() {
                        self.bind_preview_review_digest(obj, &prev);
                        obj.insert("delete_preview".into(), self.fence_payload_live(prev).await);
                    }
                    return Ok(preview);
                }
                if let Some(current) = prev.get("review_digest").and_then(Value::as_str) {
                    if current.is_empty() || opt_str(&args, "review_digest") != Some(current) {
                        return Err(MonarrError::Policy(
                            "catalog removal requires the current review_digest".into(),
                        ));
                    }
                }
                let mut opts = json!({
                    "delete_files": delete_files,
                    "delete_empty_folder": delete_empty_folder,
                    "remove_transfers": remove_transfers,
                    "add_import_exclusion": add_import_exclusion,
                    "force_delete_protected": force_delete_protected,
                });
                if let Some(digest) = opt_str(&args, "review_digest") {
                    opts["review_digest"] = json!(digest);
                }
                let res = self.control.delete_catalog_item(&item_id, opts).await;
                self.audit_and_fence(name, &action_desc, false, true, &item_id, res)
                    .await
            }
            "monarr_import_recyclarr_yaml" => {
                let yaml = req_str(&args, "yaml")?;
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let digest = monarr_core::compute_policy_digest(yaml, None);
                let action_desc = format!(
                    "import_recyclarr_yaml:dry_run={dry_run}:len={}:hash={digest}",
                    yaml.len()
                );
                if !dry_run {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to import Recyclarr YAML policies.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.import_recyclarr_yaml(yaml, dry_run).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, &digest, res)
                    .await
            }
            "monarr_crossseed_search" => {
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let force_ignore_recent = parse_opt_bool(&args, "force_ignore_recent", false)?;
                let limit = args.get("limit").and_then(|v| v.as_u64());
                match args.get("path") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(p)) => {
                        if !p.trim().is_empty() {
                            validate_mcp_safe_path(p, "path")?;
                        }
                    }
                    Some(_) => {
                        return Err(MonarrError::Parse("'path' must be a string".into()));
                    }
                }
                let (mode_val, mode_label) = match args.get("mode") {
                    Some(Value::Object(obj)) => {
                        if obj
                            .keys()
                            .any(|k| !matches!(k.as_str(), "mode" | "info_hash" | "path"))
                        {
                            return Err(MonarrError::Parse(
                                "crossseed search mode object only accepts 'mode', 'info_hash', and 'path'".into(),
                            ));
                        }
                        let m = obj
                            .get("mode")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .ok_or_else(|| {
                                MonarrError::Parse("mode object requires string 'mode'".into())
                            })?;
                        if !matches!(m, "all_due" | "transfer" | "data_dir") {
                            return Err(MonarrError::Parse(format!(
                                "invalid crossseed search mode '{m}' (expected all_due|transfer|data_dir)"
                            )));
                        }
                        let has_path = match obj.get("path") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(p)) => {
                                validate_mcp_safe_path(p, "path")?;
                                Some(p.as_str())
                            }
                            Some(_) => {
                                return Err(MonarrError::Parse("'path' must be a string".into()));
                            }
                        };
                        let has_hash = match obj.get("info_hash") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(ih)) => {
                                self.verify_transfer_hashes_in_roots(&[ih]).await?;
                                Some(ih.as_str())
                            }
                            Some(_) => {
                                return Err(MonarrError::Parse(
                                    "'info_hash' must be a string".into(),
                                ));
                            }
                        };
                        if has_path.is_none() && has_hash.is_none() {
                            crate::recovery::require_unrestricted_roots()?;
                        }
                        (Value::Object(obj.clone()), m.to_string())
                    }
                    None | Some(Value::Null) | Some(Value::String(_)) => {
                        let mode_str = opt_str(&args, "mode").unwrap_or("all_due");
                        match mode_str {
                            "all_due" => {
                                crate::recovery::require_unrestricted_roots()?;
                                (json!({ "mode": "all_due" }), "all_due".to_string())
                            }
                            "transfer" => {
                                let ih = req_str(&args, "info_hash")?;
                                self.verify_transfer_hashes_in_roots(&[ih]).await?;
                                (
                                    json!({ "mode": "transfer", "info_hash": ih }),
                                    format!("transfer:{ih}"),
                                )
                            }
                            "data_dir" => {
                                let p = req_str(&args, "path")?;
                                validate_mcp_safe_path(p, "path")?;
                                (
                                    json!({ "mode": "data_dir", "path": p }),
                                    format!("data_dir:{p}"),
                                )
                            }
                            other => {
                                return Err(MonarrError::Parse(format!(
                                    "invalid crossseed search mode '{other}' (expected all_due|transfer|data_dir)"
                                )));
                            }
                        }
                    }
                    Some(_) => {
                        return Err(MonarrError::Parse(
                            "'mode' must be a string or mode object".into(),
                        ));
                    }
                };
                let action_desc = format!(
                    "crossseed_search:{mode_label}:dry_run={dry_run}:force={force_ignore_recent}"
                );
                if !dry_run {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to run live Cross-Seed search scan.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let req = json!({
                    "mode": mode_val,
                    "dry_run": dry_run,
                    "force_ignore_recent": force_ignore_recent,
                    "limit": limit,
                });
                let res = self.control.crossseed_search_scan(req).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, &mode_label, res)
                    .await
            }
            "monarr_crossseed_plan_season_pack" => {
                let info_hash = opt_str(&args, "info_hash");
                let torrent_b64 = opt_str(&args, "torrent_base64");
                if info_hash.is_none() && torrent_b64.is_none() {
                    return Err(MonarrError::Parse(
                        "provide 'info_hash' or 'torrent_base64'".into(),
                    ));
                }
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let target_desc = if let Some(ih) = info_hash {
                    format!("ih:{ih}")
                } else {
                    let b64 = torrent_b64.unwrap_or_default();
                    format!("b64:{}", monarr_core::compute_policy_digest(b64, None))
                };
                let action_desc =
                    format!("crossseed_plan_season_pack:{target_desc}:dry_run={dry_run}");
                if !dry_run {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to apply Cross-Seed season-pack migration.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let req = json!({
                    "info_hash": info_hash,
                    "torrent_base64": torrent_b64,
                    "dry_run": dry_run,
                });
                let res = self.control.crossseed_plan_season_pack(req).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, &target_desc, res)
                    .await
            }
            "monarr_guardian_run_automation" => {
                crate::recovery::require_unrestricted_roots()?;
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let action_desc = format!("guardian_run_automation:dry_run={dry_run}");
                if !dry_run {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live Guardian transfer automation.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.guardian_run_automation(Some(dry_run)).await;
                self.audit_and_fence(
                    name,
                    &action_desc,
                    dry_run,
                    !dry_run,
                    "guardian_automation",
                    res,
                )
                .await
            }
            "monarr_cleanuperr_execute" => {
                crate::recovery::require_unrestricted_roots()?;
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let action_desc = format!("cleanuperr_execute:dry_run={dry_run}");
                if !dry_run {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live Cleanuperr queue hygiene.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.cleanuperr_execute(Some(dry_run)).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, "cleanuperr", res)
                    .await
            }
            "monarr_subtitles_search" => {
                let item_id = req_str(&args, "item_id")?.to_string();
                let file_id = opt_str(&args, "file_id").map(ToOwned::to_owned);
                let action_desc = format!(
                    "subtitles_search:{item_id}:{}",
                    file_id.as_deref().unwrap_or("*")
                );
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to search external subtitle providers.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self
                    .control
                    .subtitles_search_item(&item_id, file_id.as_deref())
                    .await;
                self.audit_and_fence(name, &action_desc, false, true, &item_id, res)
                    .await
            }
            "monarr_subtitles_sync" => {
                let video_path = req_str(&args, "video_path")?.to_string();
                let sidecar_path = req_str(&args, "sidecar_path")?.to_string();
                validate_mcp_safe_path(&video_path, "video_path")?;
                validate_mcp_safe_path(&sidecar_path, "sidecar_path")?;
                let mut payload = json!({
                    "video_path": video_path,
                    "sidecar_path": sidecar_path,
                });
                let mut action_desc = format!(
                    "subtitles_sync:{}:{}",
                    monarr_core::compute_policy_digest(&video_path, None),
                    monarr_core::compute_policy_digest(&sidecar_path, None)
                );
                if let Some(value) = args.get("audio_stream_index").filter(|v| !v.is_null()) {
                    let index = value
                        .as_u64()
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or_else(|| MonarrError::Parse("invalid audio_stream_index".into()))?;
                    payload["audio_stream_index"] = json!(index);
                    action_desc.push_str(&format!(":audio={index}"));
                }
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to synchronize sidecar subtitle timing.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.subtitles_sync(payload).await;
                self.audit_and_fence(name, &action_desc, false, true, &sidecar_path, res)
                    .await
            }
            "monarr_postprocess_retry" => {
                let job_id = req_str_any(&args, &["job_id", "id"])?.to_string();
                let action_desc = format!("postprocess_retry:{job_id}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to retry this post-processing job.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.postprocess_retry_job(&job_id).await;
                self.audit_and_fence(name, &action_desc, false, true, &job_id, res)
                    .await
            }
            "monarr_request_approve_rich" => {
                let req_id = req_str_any(&args, &["request_id", "id"])?.to_string();
                let expected_revision = parse_opt_rfc3339(&args, "expected_revision")?;
                let quality_profile = opt_str(&args, "quality_profile");
                let root_path = match args.get("root_path") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(rp)) => {
                        let trimmed = rp.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            validate_mcp_safe_path(rp, "root_path")?;
                            Some(rp.as_str())
                        }
                    }
                    Some(_) => {
                        return Err(MonarrError::Parse("'root_path' must be a string".into()));
                    }
                };
                if root_path.is_none() {
                    crate::recovery::require_unrestricted_roots()?;
                }
                let override_exclusion = opt_bool(&args, "override_exclusion", false);
                let mut opts = json!({
                    "approved_by": "mcp",
                    "quality_profile": quality_profile,
                    "root_path": root_path,
                    "override_exclusion": override_exclusion,
                });
                if let Some(rev) = expected_revision {
                    if let Some(obj) = opts.as_object_mut() {
                        obj.insert("expected_revision".into(), Value::String(rev));
                    }
                }
                let action_desc = format!("request_approve_rich:{req_id}:{opts}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to approve this media request.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.seerr_approve_request_rich(&req_id, opts).await;
                self.audit_and_fence(name, &action_desc, false, true, &req_id, res)
                    .await
            }
            "monarr_issue_report" => {
                validate_request_fields(
                    &strip_confirm_token(&args),
                    &[
                        "catalog_item_id",
                        "kind",
                        "title",
                        "tmdb_id",
                        "season_number",
                        "episode_number",
                        "issue_type",
                        "message",
                    ],
                )?;
                let kind_str = req_str(&args, "kind")?;
                let kind = MediaKind::parse(kind_str)
                    .ok_or_else(|| MonarrError::Parse(format!("invalid kind '{kind_str}'")))?;
                let title = req_str(&args, "title")?.to_string();
                let raw_type = req_str(&args, "issue_type")?;
                let issue_type = match raw_type.to_ascii_lowercase().as_str() {
                    "video" => "video",
                    "audio" => "audio",
                    "subtitle" | "subtitles" => "subtitle",
                    "other" => "other",
                    other => {
                        return Err(MonarrError::Parse(format!(
                            "invalid issue_type '{other}' (expected video|audio|subtitle|other)"
                        )));
                    }
                };
                let message = req_str(&args, "message")?.to_string();
                let req = json!({
                    "catalog_item_id": opt_str(&args, "catalog_item_id"),
                    "kind": kind.as_str(),
                    "title": title,
                    "tmdb_id": args.get("tmdb_id").and_then(|v| v.as_u64()),
                    "season_number": args.get("season_number").and_then(|v| v.as_i64()),
                    "episode_number": args.get("episode_number").and_then(|v| v.as_i64()),
                    "issue_type": issue_type,
                    "message": message,
                    "reported_by_name": "service:mcp",
                });
                if let Some(preview) = self.confirm_review(name, &args, &req).await? {
                    return Ok(preview);
                }
                let res = self.control.seerr_report_issue(req).await;
                self.audit_and_fence(name, "issue_report", false, true, "issue", res)
                    .await
            }
            "monarr_issue_resolve" => {
                let issue_id = req_str_any(&args, &["issue_id", "id"])?.to_string();
                let resolved_by = "mcp";
                let action_desc = format!("issue_resolve:{issue_id}:{resolved_by}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to resolve this media issue.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self
                    .control
                    .seerr_resolve_issue(&issue_id, resolved_by)
                    .await;
                self.audit_and_fence(name, &action_desc, false, true, &issue_id, res)
                    .await
            }
            "monarr_collections_sync" => {
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let rule_ids: Option<Vec<String>> =
                    args.get("rule_ids").and_then(|v| v.as_array()).map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    });
                let section_key = opt_str(&args, "section_key").map(ToOwned::to_owned);
                let force_during_streams = opt_bool(&args, "force_during_streams", false);
                let rules_desc = rule_ids
                    .as_ref()
                    .map(|r| r.join(","))
                    .unwrap_or_else(|| "ALL".into());
                let action_desc = format!(
                    "collections_sync:dry_run={dry_run}:section={}:rules={rules_desc}",
                    section_key.as_deref().unwrap_or("ALL")
                );
                if dry_run {
                    let res = if section_key.is_none() && !force_during_streams {
                        self.control.kometa_dry_run(rule_ids).await
                    } else {
                        self.control
                            .kometa_sync_plex(json!({
                                "dry_run": true,
                                "rule_ids": rule_ids,
                                "section_key": section_key,
                                "force_during_streams": force_during_streams,
                            }))
                            .await
                    };
                    return self
                        .audit_and_fence(name, &action_desc, true, false, &rules_desc, res)
                        .await;
                }
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to sync Kometa collections to Plex.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self
                    .control
                    .kometa_sync_plex(json!({
                        "dry_run": false,
                        "rule_ids": rule_ids,
                        "section_key": section_key,
                        "force_during_streams": force_during_streams,
                    }))
                    .await;
                self.audit_and_fence(name, &action_desc, false, true, &rules_desc, res)
                    .await
            }
            "monarr_collections_overlay_apply" => {
                let dry_run = parse_opt_bool(&args, "dry_run", true)?;
                let item_id = opt_str(&args, "item_id").map(ToOwned::to_owned);
                let rating_key = opt_str(&args, "rating_key").map(ToOwned::to_owned);
                let target = item_id
                    .as_deref()
                    .or(rating_key.as_deref())
                    .unwrap_or("ALL");
                let action_desc = format!("collections_overlay_apply:{target}:dry_run={dry_run}");
                if !dry_run {
                    if let Some(preview) = self
                        .guard_live_mutation(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to render and upload Plex poster overlays.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let mut req = json!({ "dry_run": dry_run });
                if let Some(obj) = req.as_object_mut() {
                    if let Some(ref id) = item_id {
                        obj.insert("item_id".into(), json!(id));
                    }
                    if let Some(ref rk) = rating_key {
                        obj.insert("rating_key".into(), json!(rk));
                    }
                    if let Some(style) = args.get("style").filter(|v| v.is_object()) {
                        obj.insert("style".into(), style.clone());
                    }
                }
                let res = self.control.kometa_overlay_apply(req).await;
                self.audit_and_fence(name, &action_desc, dry_run, !dry_run, target, res)
                    .await
            }
            "monarr_collections_overlay_reset" => {
                let item_id = opt_str(&args, "item_id").map(ToOwned::to_owned);
                let target = item_id.as_deref().unwrap_or("ALL").to_string();
                let action_desc = format!("collections_overlay_reset:{target}");
                if let Some(preview) = self
                    .guard_live_mutation(
                        name,
                        &action_desc,
                        &args,
                        "Re-invoke with confirm_token to revert Plex poster overlays back to clean originals.",
                    )
                    .await?
                {
                    return Ok(preview);
                }
                let res = self.control.kometa_overlay_reset(item_id.as_deref()).await;
                self.audit_and_fence(name, &action_desc, false, true, &target, res)
                    .await
            }
            "monarr_requests_manage" => {
                let action = req_str(&args, "action")?.to_ascii_lowercase();
                let payload = match args.get("payload") {
                    None | Some(Value::Null) => json!({}),
                    Some(v) if v.is_object() => v.clone(),
                    Some(_) => {
                        return Err(MonarrError::Parse("'payload' must be an object".into()));
                    }
                };
                crate::operations::validate_input(&payload)?;
                match action.as_str() {
                    "watchlist_list" => {
                        let user_id = req_str(&args, "user_id")?;
                        let res = self.control.seerr_watchlist_list(user_id).await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "rules_list" => {
                        let res = self.control.seerr_override_rules_list().await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "blocklist_list" => {
                        let res = self.control.seerr_blocklist_list().await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "edit" | "retry" | "watchlist_add" | "watchlist_remove" | "rule_create"
                    | "rule_update" | "rule_delete" | "blocklist_add" | "blocklist_remove" => {
                        let cleaned = strip_confirm_token(&args);
                        let action_desc = format!(
                            "requests_manage:{action}:{}",
                            monarr_core::compute_policy_digest(&cleaned.to_string(), None)
                        );
                        if let Some(preview) = self
                            .guard_live_mutation(
                                name,
                                &action_desc,
                                &args,
                                "Re-invoke with confirm_token to execute this native Requests mutation.",
                            )
                            .await?
                        {
                            return Ok(preview);
                        }
                        let res: Result<Value> = match action.as_str() {
                            "edit" => {
                                let req_id = req_str(&args, "request_id")?;
                                self.control.seerr_edit_request(req_id, payload).await
                            }
                            "retry" => {
                                let req_id = req_str(&args, "request_id")?;
                                self.control.seerr_retry_request(req_id, payload).await
                            }
                            "watchlist_add" => {
                                let user_id = req_str(&args, "user_id")?;
                                self.control.seerr_watchlist_add(user_id, payload).await
                            }
                            "watchlist_remove" => {
                                let user_id = req_str(&args, "user_id")?;
                                let tmdb_id = args
                                    .get("tmdb_id")
                                    .and_then(Value::as_u64)
                                    .filter(|&n| n > 0)
                                    .ok_or_else(|| {
                                        MonarrError::Parse("missing positive 'tmdb_id'".into())
                                    })?;
                                let kind = match opt_str(&args, "kind") {
                                    Some("movie") => Some(MediaKind::Movie),
                                    Some("tv") => Some(MediaKind::Tv),
                                    Some(_) => {
                                        return Err(MonarrError::Parse(
                                            "kind must be movie or tv".into(),
                                        ))
                                    }
                                    None => None,
                                };
                                self.control
                                    .seerr_watchlist_remove(user_id, tmdb_id, kind)
                                    .await
                                    .map(
                                        |removed| json!({ "removed": removed, "tmdb_id": tmdb_id }),
                                    )
                            }
                            "rule_create" => self.control.seerr_override_rule_create(payload).await,
                            "rule_update" => {
                                let rule_id = args
                                    .get("rule_id")
                                    .and_then(Value::as_u64)
                                    .filter(|&n| n > 0)
                                    .ok_or_else(|| {
                                        MonarrError::Parse("missing positive 'rule_id'".into())
                                    })?;
                                self.control
                                    .seerr_override_rule_update(rule_id, payload)
                                    .await
                            }
                            "rule_delete" => {
                                let rule_id = args
                                    .get("rule_id")
                                    .and_then(Value::as_u64)
                                    .filter(|&n| n > 0)
                                    .ok_or_else(|| {
                                        MonarrError::Parse("missing positive 'rule_id'".into())
                                    })?;
                                self.control.seerr_override_rule_delete(rule_id).await.map(
                                    |deleted| json!({ "deleted": deleted, "rule_id": rule_id }),
                                )
                            }
                            "blocklist_add" => self.control.seerr_blocklist_add(payload).await,
                            "blocklist_remove" => {
                                let tmdb_id = args
                                    .get("tmdb_id")
                                    .and_then(Value::as_u64)
                                    .filter(|&n| n > 0)
                                    .ok_or_else(|| {
                                        MonarrError::Parse("missing positive 'tmdb_id'".into())
                                    })?;
                                let kind = match opt_str(&args, "kind") {
                                    Some(raw) => Some(
                                        MediaKind::parse(raw)
                                            .filter(|k| !k.is_restricted())
                                            .ok_or_else(|| {
                                                MonarrError::Parse(format!("invalid kind '{raw}'"))
                                            })?,
                                    ),
                                    None => None,
                                };
                                self.control
                                    .seerr_blocklist_remove(tmdb_id, kind)
                                    .await
                                    .map(
                                        |removed| json!({ "removed": removed, "tmdb_id": tmdb_id }),
                                    )
                            }
                            _ => unreachable!(),
                        };
                        self.audit_and_fence(name, &action_desc, false, true, &action, res)
                            .await
                    }
                    other => Err(MonarrError::Parse(format!(
                        "unsupported monarr_requests_manage action '{other}'"
                    ))),
                }
            }
            "monarr_usenet_policy" => {
                let action = req_str(&args, "action")?.to_ascii_lowercase();
                match action.as_str() {
                    "status" => {
                        let res = self.control.usenet_native_status().await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "quotas_get" => {
                        let res = self.control.usenet_quotas_get().await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "schedule_get" => {
                        let res = self.control.usenet_schedule_get().await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "quotas_put" | "schedule_put" | "pause" | "resume" | "speed_limit" => {
                        crate::recovery::require_unrestricted_roots()?;
                        crate::usenet::validate_policy_edit(&action, &args)?;
                        let cleaned = strip_confirm_token(&args);
                        let action_desc = format!(
                            "usenet_policy:{action}:{}",
                            monarr_core::compute_policy_digest(&cleaned.to_string(), None)
                        );
                        if let Some(preview) = self
                            .guard_live_mutation(
                                name,
                                &action_desc,
                                &args,
                                "Re-invoke with confirm_token to apply this native Usenet policy change.",
                            )
                            .await?
                        {
                            return Ok(preview);
                        }
                        let res = match action.as_str() {
                            "quotas_put" => {
                                let body = args.get("body").cloned().ok_or_else(|| {
                                    MonarrError::Parse("missing 'body' object".into())
                                })?;
                                self.control.usenet_quotas_put(body).await
                            }
                            "schedule_put" => {
                                let body = args.get("body").cloned().ok_or_else(|| {
                                    MonarrError::Parse("missing 'body' object".into())
                                })?;
                                self.control.usenet_schedule_put(body).await
                            }
                            "pause" => {
                                let duration = args.get("duration_secs").and_then(Value::as_u64);
                                self.control.usenet_pause_set(true, duration, false).await
                            }
                            "resume" => {
                                let clear_manual = opt_bool(&args, "clear_manual", true);
                                self.control
                                    .usenet_pause_set(false, None, clear_manual)
                                    .await
                            }
                            "speed_limit" => {
                                let bps = args.get("bytes_per_second").and_then(Value::as_u64);
                                self.control.usenet_speed_limit_set(bps).await
                            }
                            _ => unreachable!(),
                        };
                        self.audit_and_fence(name, &action_desc, false, true, &action, res)
                            .await
                    }
                    other => Err(MonarrError::Parse(format!(
                        "unsupported monarr_usenet_policy action '{other}'"
                    ))),
                }
            }
            "monarr_library_files_edit" => {
                let action = req_str(&args, "action")?.to_ascii_lowercase();
                let catalog_item_id = opt_str(&args, "catalog_item_id").map(ToOwned::to_owned);
                let domain = match opt_str(&args, "domain") {
                    Some(raw) => {
                        let lower = raw.to_ascii_lowercase();
                        if !matches!(lower.as_str(), "tv" | "movie" | "music") {
                            return Err(MonarrError::Parse(format!(
                                "unsupported domain '{raw}'; expected tv, movie, or music"
                            )));
                        }
                        Some(lower)
                    }
                    None => None,
                };
                match action.as_str() {
                    "list" => {
                        let res = self
                            .control
                            .native_library_files_list(
                                catalog_item_id.as_deref(),
                                domain.as_deref(),
                            )
                            .await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "verify_audio" => {
                        let item_id = req_str(&args, "catalog_item_id")?;
                        let file_id = req_str(&args, "file_id")?;
                        let res = self
                            .control
                            .native_verify_audio_file(item_id, file_id)
                            .await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "edit" => {
                        crate::recovery::require_unrestricted_roots()?;
                        let raw_updates = args
                            .get("updates")
                            .and_then(Value::as_array)
                            .ok_or_else(|| {
                                MonarrError::Parse("missing 'updates' array for edit".into())
                            })?;
                        if raw_updates.is_empty() || raw_updates.len() > 200 {
                            return Err(MonarrError::Parse(
                                "'updates' must contain between 1 and 200 items".into(),
                            ));
                        }
                        let mut parsed_updates: Vec<(u64, Value)> =
                            Vec::with_capacity(raw_updates.len());
                        for entry in raw_updates {
                            let obj = entry.as_object().ok_or_else(|| {
                                MonarrError::Parse("each update must be a JSON object".into())
                            })?;
                            for forbidden in [
                                "path",
                                "relativePath",
                                "relative_path",
                                "originalFilePath",
                                "original_file_path",
                                "file_path",
                                "size",
                                "size_bytes",
                            ] {
                                if obj.contains_key(forbidden) {
                                    return Err(MonarrError::Policy(format!(
                                        "mutating immutable file field '{forbidden}' is forbidden"
                                    )));
                                }
                            }
                            let fid = obj
                                .get("id")
                                .or_else(|| obj.get("file_id"))
                                .and_then(Value::as_u64)
                                .filter(|&n| n > 0)
                                .ok_or_else(|| {
                                    MonarrError::Parse(
                                        "each update requires a positive integer 'id'".into(),
                                    )
                                })?;
                            parsed_updates.push((fid, entry.clone()));
                        }
                        let cleaned = strip_confirm_token(&args);
                        let action_desc = format!(
                            "library_files_edit:{}",
                            monarr_core::compute_policy_digest(&cleaned.to_string(), None)
                        );
                        if let Some(preview) = self
                            .guard_live_mutation(
                                name,
                                &action_desc,
                                &args,
                                "Re-invoke with confirm_token to apply atomic library file metadata edits.",
                            )
                            .await?
                        {
                            return Ok(preview);
                        }
                        let res = self
                            .control
                            .native_library_files_edit(
                                catalog_item_id.as_deref(),
                                domain.as_deref(),
                                parsed_updates,
                            )
                            .await;
                        self.audit_and_fence(name, &action_desc, false, true, "edit", res)
                            .await
                    }
                    other => Err(MonarrError::Parse(format!(
                        "unsupported monarr_library_files_edit action '{other}'"
                    ))),
                }
            }
            "monarr_books_catalog" => self.catalog_tool(name, args).await,
            "monarr_comics_catalog" => self.catalog_tool(name, args).await,
            "monarr_music_catalog" => self.music_tool(name, args).await,
            "monarr_transition_offline_import" => {
                let action = req_str(&args, "action")?.to_ascii_lowercase();
                match action.as_str() {
                    "evaluate_variants" => {
                        let payload = args
                            .get("payload")
                            .cloned()
                            .unwrap_or_else(|| strip_confirm_token(&args));
                        let res = self.control.books_evaluate_variants(payload).await?;
                        Ok(self.fence_payload_live(res).await)
                    }
                    "books_preview" | "books_stage" | "comics_preview" | "comics_stage" => {
                        crate::recovery::require_unrestricted_roots()?;
                        let app = req_str(&args, "app")?.to_ascii_lowercase();
                        let snap = req_str(&args, "snapshot_path")?;
                        validate_mcp_safe_path(snap, "snapshot_path")?;
                        let is_books = action.starts_with("books_");
                        let allowed = if is_books {
                            matches!(app.as_str(), "readarr" | "chaptarr" | "listenarr")
                        } else {
                            matches!(app.as_str(), "kapowarr" | "mylar3" | "suwayomi" | "kaizoku")
                        };
                        if !allowed {
                            return Err(MonarrError::Parse(format!(
                                "unsupported offline import app '{app}' for action '{action}'"
                            )));
                        }
                        let stage = action.ends_with("_stage");
                        let req = json!({
                            "app": app,
                            "snapshot_path": snap,
                            "stage": stage,
                        });
                        if stage {
                            let cleaned = strip_confirm_token(&args);
                            let action_desc = format!(
                                "transition_offline_import:{action}:{}",
                                monarr_core::compute_policy_digest(&cleaned.to_string(), None)
                            );
                            if let Some(preview) = self
                                .guard_live_mutation(
                                    name,
                                    &action_desc,
                                    &args,
                                    "Re-invoke with confirm_token to stage this offline shadow catalog import (zero disk moves).",
                                )
                                .await?
                            {
                                return Ok(preview);
                            }
                            let res = if is_books {
                                self.control.transition_import_books(req).await
                            } else {
                                self.control.transition_import_comics(req).await
                            };
                            self.audit_and_fence(name, &action_desc, false, true, &action, res)
                                .await
                        } else {
                            let res = if is_books {
                                self.control.transition_import_books(req).await?
                            } else {
                                self.control.transition_import_comics(req).await?
                            };
                            Ok(self.fence_payload_live(res).await)
                        }
                    }
                    other => Err(MonarrError::Parse(format!(
                        "unsupported monarr_transition_offline_import action '{other}'"
                    ))),
                }
            }
            "monarr_swarm_status" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_standing" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_tree" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_requests_list" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_ingest_preview" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_invite" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_request_create" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_flag_submit" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_ingest_policy_set" => self.dispatch_swarm_tool(name, args).await,
            "monarr_swarm_voucher_redeem" => self.dispatch_swarm_tool(name, args).await,
            other => Err(MonarrError::NotFound(format!("unknown MCP tool '{other}'"))),
        }
    }

    async fn build_remove_preview_context(&self, hash: &str) -> Option<Value> {
        let mut ctx = serde_json::Map::new();
        ctx.insert("info_hash".into(), Value::String(hash.to_string()));

        if let Ok(detail) = self.control.inspect_transfer(hash).await {
            let info = detail.get("info").unwrap_or(&detail);
            if let Some(v) = info.get("name") {
                ctx.insert("name".into(), v.clone());
            }
            if let Some(v) = info
                .get("total_bytes")
                .or_else(|| info.get("size_bytes"))
                .or_else(|| info.get("size"))
            {
                ctx.insert("size_bytes".into(), v.clone());
            }
            if let Some(v) = info.get("backend") {
                ctx.insert("backend".into(), v.clone());
            }
            if let Some(v) = info.get("state") {
                ctx.insert("state".into(), v.clone());
            }
            if let Some(v) = info.get("is_private") {
                ctx.insert("is_private".into(), v.clone());
            }
            if let Some(v) = info.get("tracker_domain") {
                ctx.insert("tracker_domain".into(), v.clone());
            }
            if let Some(v) = info.get("ratio") {
                ctx.insert("ratio".into(), v.clone());
            }
            if let Some(v) = info.get("seed_time_secs") {
                ctx.insert("seed_time_secs".into(), v.clone());
            }
            for extra_key in [
                "shared_hardlinks",
                "hardlinks",
                "hnr_status",
                "classification",
                "provenance",
            ] {
                if let Some(v) = detail.get(extra_key).or_else(|| info.get(extra_key)) {
                    ctx.insert(extra_key.into(), v.clone());
                }
            }
        } else if let Ok(transfers) = self.control.list_transfers().await {
            if let Some(t) = transfers
                .into_iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(hash))
            {
                ctx.insert("name".into(), Value::String(t.name));
                ctx.insert("size_bytes".into(), json!(t.total_bytes));
                ctx.insert("backend".into(), json!(t.backend));
                ctx.insert("state".into(), json!(t.state));
                ctx.insert("is_private".into(), json!(t.is_private));
                if let Some(dom) = t.tracker_domain {
                    ctx.insert("tracker_domain".into(), Value::String(dom));
                }
                ctx.insert("ratio".into(), json!(t.ratio));
                ctx.insert("seed_time_secs".into(), json!(t.seed_time_secs));
            }
        }

        if let Ok(audit) = self.control.guardian_audit().await {
            if let Some(entry) =
                audit
                    .get("entries")
                    .and_then(Value::as_array)
                    .and_then(|entries| {
                        entries.iter().find(|e| {
                            e.get("info_hash")
                                .and_then(Value::as_str)
                                .is_some_and(|h| h.eq_ignore_ascii_case(hash))
                        })
                    })
            {
                if let Some(v) = entry.get("classification") {
                    ctx.entry("hnr_classification".to_string())
                        .or_insert_with(|| v.clone());
                }
                if let Some(v) = entry.get("shared_hardlinks") {
                    ctx.entry("shared_hardlinks".to_string())
                        .or_insert_with(|| v.clone());
                }
                if let Some(v) = entry.get("missing_files") {
                    ctx.entry("missing_files".to_string())
                        .or_insert_with(|| v.clone());
                }
            }
        }

        if ctx.len() <= 1 {
            return None;
        }
        Some(self.fence_payload_live(Value::Object(ctx)).await)
    }

    pub(super) fn bind_preview_review_digest(
        &self,
        preview_obj: &mut serde_json::Map<String, Value>,
        source: &Value,
    ) {
        let rev = source
            .get("review_digest")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let pol = source
            .get("policy_digest")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let principal = source
            .get("principal")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if rev.is_none() && pol.is_none() {
            return;
        }
        if let Some(tok) = preview_obj.get("confirm_token").and_then(Value::as_str) {
            self.bind_confirm_digests(tok, rev, pol);
        }
        if let Some(digest) = rev {
            preview_obj.insert("review_digest".into(), Value::String(digest.to_string()));
        }
        if let Some(policy_digest) = pol {
            preview_obj.insert(
                "policy_digest".into(),
                Value::String(policy_digest.to_string()),
            );
        }
        if let Some(p) = principal {
            preview_obj.insert("principal".into(), Value::String(p.to_string()));
        }
    }

    async fn transfer_settings(&self, name: &str, args: Value) -> Result<Value> {
        crate::recovery::require_unrestricted_roots()?;
        let limits = name == "monarr_transfer_limits";
        let mut req = strip_confirm_token(&args);
        let fields = req
            .as_object_mut()
            .ok_or_else(|| MonarrError::Parse("expected transfer settings".into()))?;
        let preview = fields.remove("dry_run");
        let instance = fields.remove("instance_id");
        let id = instance.as_ref().and_then(Value::as_str);
        let invalid = || MonarrError::Parse("invalid transfer settings or confirmation".into());
        if instance.is_some() && (!limits || id.is_none_or(|v| v.is_empty() || v.trim() != v)) {
            return Err(invalid());
        }
        if fields.is_empty() {
            if preview.is_some() || args.get("confirm_token").is_some() {
                return Err(invalid());
            }
            return if limits {
                self.control
                    .transfer_global_limits_for_instance(id, None)
                    .await
            } else {
                self.control.transfer_routing_status().await
            };
        }
        self.require_operator()?;
        self.check_read_only(name, name).await?;
        let dry = crate::recovery::dry_run(&args)?;
        if fields.iter().any(|(key, v)| !match (limits, key.as_str()) {
            (true, "download_limit_bps" | "upload_limit_bps") => {
                v.as_u64().is_some_and(|n| n <= i64::MAX as u64)
            }
            (true, "alt_speed_enabled") => v.is_boolean(),
            (false, "default_backend" | "backend") => {
                matches!(v.as_str(), Some("qbittorrent" | "transmission" | "usenet"))
            }
            (false, "tracker" | "remove_tracker") => v.as_str().is_some_and(|s| {
                !s.trim().is_empty() && s.trim() == s && !s.chars().any(char::is_control)
            }),
            _ => false,
        }) || fields.contains_key("tracker") != fields.contains_key("backend")
            || (fields.contains_key("tracker") && fields.contains_key("remove_tracker"))
        {
            return Err(invalid());
        }
        crate::operations::validate_input(&req)?;
        let current = if limits {
            self.control
                .transfer_global_limits_for_instance(id, None)
                .await?
        } else {
            self.control.transfer_routing_status().await?
        };
        let review = json!({"dry_run":true,"instance_id":id,"current":current,"changes":req});
        if dry {
            return Ok(self.fence_payload_live(review).await);
        }
        if let Some(answer) = self.confirm_review(name, &args, &review).await? {
            return Ok(answer);
        }
        let result = if limits {
            self.control
                .transfer_global_limits_for_instance(id, Some(req))
                .await
        } else {
            self.control.update_transfer_route(req).await
        };
        self.audit_and_fence(
            name,
            name,
            false,
            true,
            "reviewed transfer settings",
            result,
        )
        .await
    }

    async fn guard_transition(
        &self,
        name: &str,
        args: &Value,
        request: &Value,
        message: &str,
    ) -> Result<Option<Value>> {
        self.require_operator()?;
        if crate::active_caller_policy().is_some_and(|p| !p.allowed_download_roots.is_empty()) {
            return Err(MonarrError::Policy(
                "A folder-limited credential cannot authorize a whole-instance transition.".into(),
            ));
        }
        // Bind every argument while keeping private paths and observer data out of audit text.
        let digest = monarr_core::compute_policy_digest(&request.to_string(), None);
        self.guard_live_mutation(name, &format!("{name}:{digest}"), args, message)
            .await
    }

    async fn verify_transfer_hashes_in_roots(&self, hashes: &[&str]) -> Result<()> {
        let Some(policy) = crate::active_caller_policy() else {
            return Ok(());
        };
        if policy.allowed_download_roots.is_empty() {
            return Ok(());
        }
        let transfers = self.control.list_transfers().await?;
        for &raw_hash in hashes {
            let target = raw_hash.trim();
            if target.is_empty() {
                return Err(MonarrError::Policy(
                    "transfer hash is required under allowed_download_roots policy".into(),
                ));
            }
            let mut matched = transfers
                .iter()
                .filter(|t| t.info_hash.eq_ignore_ascii_case(target));
            let Some(first) = matched.next() else {
                return Err(MonarrError::Policy(format!(
                    "transfer '{target}' is not visible inside caller allowed_download_roots"
                )));
            };
            if !policy.is_download_path_allowed(&first.save_path)
                || matched.any(|t| !policy.is_download_path_allowed(&t.save_path))
            {
                return Err(MonarrError::Policy(format!(
                    "transfer '{target}' save_path is outside caller allowed_download_roots"
                )));
            }
        }
        Ok(())
    }

    pub(super) async fn guard_live_mutation(
        &self,
        tool: &str,
        action_desc: &str,
        args: &Value,
        confirm_msg: &str,
    ) -> Result<Option<Value>> {
        self.check_read_only(tool, action_desc).await?;
        self.enforce_confirm_or_preview(tool, action_desc, args, confirm_msg)
            .await
    }

    pub(super) async fn guard_live_mutation_outcome(
        &self,
        tool: &str,
        action_desc: &str,
        args: &Value,
        confirm_msg: &str,
    ) -> Result<crate::ConfirmOutcome> {
        self.check_read_only(tool, action_desc).await?;
        self.enforce_confirm_or_preview_outcome(tool, action_desc, args, confirm_msg)
            .await
    }

    pub(super) async fn audit_and_fence(
        &self,
        tool: &str,
        action_desc: &str,
        dry_run: bool,
        confirmed: bool,
        detail: &str,
        res: Result<Value>,
    ) -> Result<Value> {
        match res {
            Ok(val) => {
                self.audit(tool, action_desc, dry_run, confirmed, "ok", detail)
                    .await;
                Ok(self.fence_payload_live(val).await)
            }
            Err(e) => {
                let safe_err = monarr_core::secret::redact_audit_detail(&e.to_string());
                self.audit(tool, action_desc, dry_run, confirmed, "error", &safe_err)
                    .await;
                Err(e)
            }
        }
    }

    async fn scoring_explain(&self, args: &Value) -> Result<Value> {
        let title = req_str(args, "title")?;
        let size_bytes = args.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
        let item_id = opt_str(args, "item_id").or_else(|| opt_str(args, "catalog_item_id"));
        let explicit_kind = parse_opt_media_kind(args, "kind")?;

        let db_item =
            if let (Some(db), Some(cid)) = (self.db.as_ref(), item_id) {
                Some(db.get_catalog_item(cid).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("catalog item '{cid}' not found"))
                })?)
            } else {
                None
            };

        let kind = explicit_kind
            .or_else(|| db_item.as_ref().map(|it| it.kind))
            .unwrap_or_else(|| {
                let ep = parse_episode_title(title);
                if !ep.season_numbers.is_empty() || !ep.episode_numbers.is_empty() {
                    MediaKind::Tv
                } else {
                    MediaKind::Movie
                }
            });

        let inline_profile_val: Option<Value> = args
            .get("profile_json")
            .cloned()
            .or_else(|| args.get("profile").filter(|v| v.is_object()).cloned())
            .or_else(|| {
                opt_str(args, "profile")
                    .filter(|s| s.starts_with('{'))
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
            });

        let profile_name = opt_str(args, "profile")
            .filter(|s| !s.starts_with('{'))
            .or_else(|| db_item.as_ref().map(|i| i.quality_profile.as_str()))
            .unwrap_or("default")
            .to_string();

        let (decision, explanation) = if let Some(raw_profile) = inline_profile_val {
            let profile = ArrQualityProfile::from_canonical_or_legacy_json(
                &raw_profile,
                "",
                &profile_name,
                kind,
            )
            .map_err(MonarrError::Parse)?;
            let cfs: Vec<CustomFormat> = if let Some(db) = self.db.as_ref() {
                list_canonical_custom_formats(db, Some(kind))
                    .await?
                    .into_iter()
                    .map(|r| r.to_custom_format())
                    .collect()
            } else {
                builtin_trash_custom_formats(kind)
                    .into_iter()
                    .map(|c| c.format)
                    .collect()
            };
            evaluate_canonical_with_profile(
                title,
                kind,
                size_bytes,
                &profile,
                &cfs,
                db_item.as_ref(),
            )
        } else if let Some(db) = self.db.as_ref() {
            let mut item =
                db_item.unwrap_or_else(|| synthetic_catalog_item(title, kind, &profile_name));
            if let Some(explicit_profile) = opt_str(args, "profile").filter(|s| !s.starts_with('{'))
            {
                item.quality_profile = explicit_profile.to_string();
            }
            item.kind = kind;
            evaluate_candidate_canonical(db, &item, title, size_bytes).await?
        } else {
            let profile = ArrQualityProfile::preset(&profile_name, kind);
            let cfs: Vec<CustomFormat> = builtin_trash_custom_formats(kind)
                .into_iter()
                .map(|c| c.format)
                .collect();
            evaluate_canonical_with_profile(title, kind, size_bytes, &profile, &cfs, None)
        };

        Ok(format_scoring_explain_output(kind, &decision, &explanation))
    }
}

fn synthetic_catalog_item(title: &str, kind: MediaKind, quality_profile: &str) -> CatalogItem {
    let now = chrono::Utc::now();
    CatalogItem {
        id: format!("mcp-explain-{}", kind.as_str()),
        kind,
        title: title.to_string(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: quality_profile.to_string(),
        root_path: std::path::PathBuf::new(),
        status: "wanted".to_string(),
        metadata_json: Value::Null,
        created_at: now,
        updated_at: now,
    }
}

fn evaluate_canonical_with_profile(
    release_title: &str,
    kind: MediaKind,
    size_bytes: u64,
    profile: &ArrQualityProfile,
    custom_formats: &[CustomFormat],
    item: Option<&CatalogItem>,
) -> (DownloadDecision, ScoreExplanation) {
    let item_tags: Vec<String> = item
        .and_then(|i| i.metadata_json.get("tags"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let original_language = item
        .and_then(|i| i.metadata_json.get("original_language"))
        .and_then(Value::as_str)
        .map(Language::from_name);
    let runtime_mins = item
        .and_then(|i| {
            i.metadata_json
                .get("runtime_mins")
                .or_else(|| i.metadata_json.get("runtime"))
        })
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let delay_profile = DelayProfile::default();

    let decision = if kind == MediaKind::Movie {
        let parsed = parse_movie_title(release_title);
        evaluate_download_decision(&DecisionEvaluationInput {
            release_title: release_title.to_string(),
            protocol: "torrent".to_string(),
            size_bytes,
            seeders: None,
            peers: None,
            min_seeders: 0,
            age_minutes: 9999.0,
            indexer_id: String::new(),
            indexer_priority: 25,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: true,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: monarr_scoring::DecisionRules::new(profile, custom_formats, &delay_profile, &[]),
            item_tags: &item_tags,
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Movie {
                parsed: &parsed,
                runtime_mins,
                movie_is_available: true,
                availability_label: "released",
                allow_hardcoded_subs: true,
                whitelisted_hardcoded_subs: Vec::new(),
                original_language,
            },
        })
    } else {
        let parsed = parse_episode_title(release_title);
        let ep_runtimes = if runtime_mins > 0 {
            vec![runtime_mins]
        } else {
            Vec::new()
        };
        evaluate_download_decision(&DecisionEvaluationInput {
            release_title: release_title.to_string(),
            protocol: "torrent".to_string(),
            size_bytes,
            seeders: None,
            peers: None,
            min_seeders: 0,
            age_minutes: 9999.0,
            indexer_id: String::new(),
            indexer_priority: 25,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: true,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: monarr_scoring::DecisionRules::new(profile, custom_formats, &delay_profile, &[]),
            item_tags: &item_tags,
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Tv {
                parsed: &parsed,
                is_anime: item
                    .and_then(|i| i.metadata_json.get("series_type"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("anime")),
                episode_runtimes_mins: ep_runtimes,
                episode_air_dates: Vec::new(),
                allow_multi_season: true,
                allow_split_episode: false,
                season_pack_only: false,
                original_language,
            },
        })
    };

    let explanation =
        score_explanation_from_decision_with_profile(&decision, profile, release_title);
    (decision, explanation)
}

fn format_scoring_explain_output(
    kind: MediaKind,
    decision: &DownloadDecision,
    explanation: &ScoreExplanation,
) -> Value {
    let mut out = serde_json::to_value(explanation).unwrap_or_else(|_| json!({}));
    if let Some(obj) = out.as_object_mut() {
        obj.insert("kind".to_string(), json!(kind.as_str()));
        obj.insert(
            "quality".to_string(),
            serde_json::to_value(&decision.quality).unwrap_or(Value::Null),
        );
        obj.insert(
            "matched_custom_formats".to_string(),
            serde_json::to_value(&decision.matched_custom_formats).unwrap_or(Value::Null),
        );
        obj.insert(
            "rejections".to_string(),
            serde_json::to_value(&decision.rejections).unwrap_or(Value::Null),
        );
        obj.insert(
            "canonical_decision".to_string(),
            serde_json::to_value(decision).unwrap_or(Value::Null),
        );
    }
    out
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn module_dependencies_fallback(id: ModuleId) -> &'static [&'static str] {
    match id {
        ModuleId::CrossSeed | ModuleId::Guardian => &["bt-external"],
        _ => &[],
    }
}

fn module_qualification_fallback(id: ModuleId) -> (&'static str, bool) {
    match id {
        ModuleId::Usenet => ("experimental", false),
        ModuleId::MediaMusic => ("shadow_preview", false),
        ModuleId::MediaBooks | ModuleId::MediaIllustrated => ("preview_only", false),
        ModuleId::Retention => ("guarded_preview", false),
        ModuleId::MediaFeeds => ("preview_timers", false),
        _ => ("qualified", true),
    }
}

fn enrich_modules_with_ecosystem(
    modules: &[monarr_core::ModuleDescriptor],
    eco: Option<&Value>,
) -> Vec<Value> {
    let mut eco_by_id = std::collections::HashMap::<String, Value>::new();
    if let Some(arches) = eco
        .and_then(|v| v.get("archetypes"))
        .and_then(Value::as_array)
    {
        for arch in arches {
            if let Some(mods) = arch.get("modules").and_then(Value::as_array) {
                for m in mods {
                    if let Some(id) = m.get("id").and_then(Value::as_str) {
                        eco_by_id.insert(id.to_string(), m.clone());
                    }
                }
            }
        }
    }
    let enabled_lookup: std::collections::HashMap<&str, bool> = modules
        .iter()
        .map(|m| (m.id.as_str(), m.compiled && m.enabled))
        .collect();

    modules
        .iter()
        .map(|desc| {
            let mut val = serde_json::to_value(desc).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                if let Some(eco_entry) = eco_by_id.get(desc.id.as_str()).and_then(Value::as_object)
                {
                    for (k, v) in eco_entry {
                        obj.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                let healthy = desc.compiled
                    && desc.enabled
                    && desc.state == monarr_core::ModuleState::Running;
                let (qual_status, op_qual) = module_qualification_fallback(desc.id);
                let deps = module_dependencies_fallback(desc.id);
                let blocked_deps: Vec<&str> = deps
                    .iter()
                    .copied()
                    .filter(|dep| enabled_lookup.get(dep) != Some(&true))
                    .collect();
                let dep_ok = blocked_deps.is_empty();
                let restart_required = desc.id == ModuleId::Web && desc.compiled && !desc.enabled;

                obj.entry("archetype".to_string())
                    .or_insert_with(|| json!(desc.id.archetype().as_str()));
                obj.entry("archetype_display_name".to_string())
                    .or_insert_with(|| json!(desc.id.archetype().display_name()));
                obj.entry("healthy".to_string())
                    .or_insert_with(|| json!(healthy));
                obj.entry("operationally_qualified".to_string())
                    .or_insert_with(|| json!(op_qual));
                obj.entry("qualification_status".to_string())
                    .or_insert_with(|| json!(qual_status));
                obj.entry("dependencies".to_string())
                    .or_insert_with(|| json!(deps));
                obj.entry("blocked_dependencies".to_string())
                    .or_insert_with(|| json!(blocked_deps));
                obj.entry("dependency_satisfied".to_string())
                    .or_insert_with(|| json!(dep_ok));
                obj.entry("restart_required".to_string())
                    .or_insert_with(|| json!(restart_required));
                obj.entry("runtime_toggleable".to_string())
                    .or_insert_with(|| json!(!matches!(desc.id, ModuleId::Web | ModuleId::Swarm)));
                obj.entry("stop_requires_daemon_shutdown".to_string())
                    .or_insert_with(|| json!(matches!(desc.id, ModuleId::Web | ModuleId::Swarm)));
                obj.entry("available_actions".to_string())
                    .or_insert_with(|| json!(desc.compiled && desc.enabled && dep_ok));
            }
            val
        })
        .collect()
}

fn filter_ecosystem_json(mut eco: Value, query: &str) -> Value {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return eco;
    }
    let mut total = 0usize;
    if let Some(arches) = eco.get_mut("archetypes").and_then(Value::as_array_mut) {
        for arch in arches.iter_mut() {
            let arch_name = arch
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let arch_slug = arch
                .get("archetype")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let arch_matches = arch_name.contains(&q) || arch_slug.contains(&q);
            let mut kept_len = 0usize;
            if let Some(mods) = arch.get_mut("modules").and_then(Value::as_array_mut) {
                mods.retain(|m| {
                    if arch_matches {
                        return true;
                    }
                    let str_hit = ["id", "display_name", "shared_foundation", "archetype"]
                        .iter()
                        .any(|k| {
                            m.get(*k)
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                        });
                    let arr_hit = ["aliases", "upstream_projects", "supported_kinds"]
                        .iter()
                        .any(|k| {
                            m.get(*k).and_then(Value::as_array).is_some_and(|arr| {
                                arr.iter().any(|item| {
                                    item.as_str()
                                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                                })
                            })
                        });
                    str_hit || arr_hit
                });
                kept_len = mods.len();
            }
            total += kept_len;
            if let Some(obj) = arch.as_object_mut() {
                obj.insert("module_count".into(), json!(kept_len));
            }
        }
    }
    if let Some(obj) = eco.as_object_mut() {
        obj.insert("total_modules".into(), json!(total));
        obj.insert("query".into(), json!(query.trim()));
    }
    eco
}

// MCP grants are service credentials, not authenticated portal sessions.
// Reject supplied identities and nested internal commands before review.
fn validate_request_fields(payload: &Value, allowed: &[&str]) -> Result<()> {
    if payload.as_object().is_none_or(|fields| {
        fields.iter().any(|(k, v)| {
            !allowed.contains(&k.as_str())
                || v.is_object()
                || (v.is_array() && k != "season_numbers")
        })
    }) {
        return Err(MonarrError::Policy(
            "unrecognized request fields or caller identity override".into(),
        ));
    }
    crate::operations::validate_input(payload)
}

fn transition_request(args: &Value) -> Result<(Value, bool)> {
    let dry = match args.get("dry_run") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(MonarrError::Parse("dry_run must be a boolean".into())),
    };
    let mut req = strip_confirm_token(args);
    req["dry_run"] = json!(dry);
    Ok((req, dry))
}

pub(super) fn strip_confirm_token(args: &Value) -> Value {
    let mut cleaned = args.clone();
    if let Some(obj) = cleaned.as_object_mut() {
        obj.remove("confirm_token");
    }
    cleaned
}

pub(super) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(args, key).ok_or_else(|| MonarrError::Parse(format!("missing '{key}'")))
}

fn req_str_any<'a>(args: &'a Value, keys: &[&str]) -> Result<&'a str> {
    for key in keys {
        if let Some(s) = opt_str(args, key) {
            return Ok(s);
        }
    }
    Err(MonarrError::Parse(format!(
        "missing '{}'",
        keys.first().copied().unwrap_or("argument")
    )))
}

fn opt_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

pub(super) fn parse_opt_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(MonarrError::Parse(format!("'{key}' must be a boolean"))),
    }
}

fn opt_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(|v| v.as_u64())
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(default)
}

fn parse_opt_media_kind(args: &Value, key: &str) -> Result<Option<MediaKind>> {
    match opt_str(args, key) {
        Some(raw) => MediaKind::parse(raw)
            .map(Some)
            .ok_or_else(|| MonarrError::Parse(format!("invalid {key} '{raw}'"))),
        None => Ok(None),
    }
}

fn parse_strict_opt_media_kind(args: &Value, key: &str) -> Result<Option<MediaKind>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => MediaKind::parse(raw)
            .map(Some)
            .ok_or_else(|| MonarrError::Parse(format!("invalid {key} '{raw}'"))),
        Some(_) => Err(MonarrError::Parse(format!(
            "invalid {key}: expected string"
        ))),
    }
}

fn parse_library_list_kind_filter(args: &Value) -> Result<Option<MediaKind>> {
    let kind = parse_strict_opt_media_kind(args, "kind")?;
    let media_kind = parse_strict_opt_media_kind(args, "media_kind")?;
    let resolved = match (kind, media_kind) {
        (Some(k), Some(mk)) if k != mk => {
            return Err(MonarrError::Parse(format!(
                "conflicting 'kind' ('{}') and 'media_kind' ('{}') filters",
                k.as_str(),
                mk.as_str()
            )));
        }
        (Some(k), _) => Some(k),
        (None, Some(mk)) => Some(mk),
        (None, None) => None,
    };
    if let Some(k) = resolved {
        k.ensure_public_catalog()?;
    }
    Ok(resolved)
}

fn parse_opt_rfc3339(args: &Value, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(MonarrError::Parse(format!(
                    "'{key}' must be a non-empty RFC3339 timestamp"
                )));
            }
            let parsed = chrono::DateTime::parse_from_rfc3339(trimmed).map_err(|_| {
                MonarrError::Parse(format!(
                    "invalid '{key}' '{trimmed}': expected RFC3339 timestamp"
                ))
            })?;
            Ok(Some(
                parsed
                    .with_timezone(&chrono::Utc)
                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            ))
        }
        Some(_) => Err(MonarrError::Parse(format!(
            "'{key}' must be an RFC3339 string"
        ))),
    }
}

fn canonical_json_for_digest(v: &Value) -> String {
    fn canonicalize(val: &Value) -> Value {
        match val {
            Value::Object(map) => {
                let mut sorted = std::collections::BTreeMap::new();
                for (k, inner) in map {
                    sorted.insert(k.clone(), canonicalize(inner));
                }
                let mut out = serde_json::Map::new();
                for (k, inner) in sorted {
                    out.insert(k, inner);
                }
                Value::Object(out)
            }
            Value::Array(arr) => Value::Array(arr.iter().map(canonicalize).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&canonicalize(v)).unwrap_or_default()
}

fn retention_preview_digests(plan: &Value) -> (String, Option<String>) {
    let rev = plan
        .get("review_digest")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            monarr_core::compute_policy_digest(&canonical_json_for_digest(plan), None)
        });
    let pol = plan
        .get("policy_digest")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    (rev, pol)
}

fn validate_safe_share_limit_action(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("Remove") || trimmed.eq_ignore_ascii_case("RemoveWithContent") {
        return Err(MonarrError::Policy(format!(
            "share_limit_action '{trimmed}' is forbidden by Monarr safety policy (bypasses Guardian H&R and safe_hardlink protection); expected Default, Stop, or EnableSuperSeeding"
        )));
    }
    if !is_valid_share_limit_action(trimmed) {
        return Err(MonarrError::Parse(format!(
            "invalid 'share_limit_action' '{trimmed}'; expected Default, Stop, or EnableSuperSeeding"
        )));
    }
    Ok(())
}

pub(super) fn validate_mcp_safe_path(raw: &str, field: &str) -> Result<()> {
    if raw.contains('\0') || raw.chars().any(|c| c.is_control()) {
        return Err(MonarrError::Policy(format!(
            "'{field}' contains forbidden NUL or control characters"
        )));
    }
    if raw != raw.trim() {
        return Err(MonarrError::Policy(format!(
            "'{field}' must not contain leading or trailing whitespace"
        )));
    }
    if std::path::Path::new(raw)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(MonarrError::Policy(format!(
            "'{field}' cannot contain '..' traversal segments"
        )));
    }
    Ok(())
}

fn scrub_mcp_qbit_api_key_tokens(raw: &str) -> String {
    crate::scrub_inline_qbit_tokens(raw)
}

pub(super) fn scrub_mcp_qbit_secrets(value: &mut Value) {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(map) => {
                map.retain(|k, val| {
                    let lk = k.to_ascii_lowercase();
                    if lk == "vault_key" {
                        return val.as_str().is_none_or(|s| !s.trim().starts_with("qbt_"));
                    }
                    !matches!(
                        lk.as_str(),
                        "api_key"
                            | "apikey"
                            | "raw_api_key"
                            | "raw_key"
                            | "new_api_key"
                            | "hook_secret"
                            | "secret"
                            | "password"
                    )
                });
                for val in map.values_mut() {
                    walk(val);
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    walk(item);
                }
            }
            Value::String(s) if s.contains("qbt_") => {
                *s = scrub_mcp_qbit_api_key_tokens(s);
            }
            _ => {}
        }
    }
    walk(value);
    monarr_core::secret::redact_json_secrets(value);
}

fn project_transfer_inspect(
    val: &mut Value,
    files_limit: usize,
    files_offset: usize,
    peers_limit: usize,
) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };

    let mut files_total = 0usize;
    let mut files_returned = 0usize;
    if let Some(Value::Array(files)) = obj.get_mut("files") {
        files_total = files.len();
        let sliced: Vec<Value> = files
            .iter()
            .skip(files_offset)
            .take(files_limit)
            .cloned()
            .collect();
        files_returned = sliced.len();
        *files = sliced;
    }
    if let Some(info_obj) = obj.get_mut("info").and_then(Value::as_object_mut) {
        if let Some(Value::Array(info_files)) = info_obj.get_mut("files") {
            let info_total = info_files.len();
            if files_total == 0 {
                files_total = info_total;
            }
            let sliced: Vec<Value> = info_files
                .iter()
                .skip(files_offset)
                .take(files_limit)
                .cloned()
                .collect();
            if files_returned == 0 {
                files_returned = sliced.len();
            }
            *info_files = sliced;
        }
    }
    obj.insert("files_total".into(), json!(files_total));
    obj.insert("files_offset".into(), json!(files_offset));
    obj.insert("files_limit".into(), json!(files_limit));
    obj.insert("files_returned".into(), json!(files_returned));

    let mut peers_total = 0usize;
    let mut peers_returned = 0usize;
    if let Some(Value::Array(peers)) = obj.get_mut("peers") {
        peers_total = peers.len();
        peers.truncate(peers_limit);
        peers_returned = peers.len();
    }
    obj.insert("peers_total".into(), json!(peers_total));
    obj.insert("peers_limit".into(), json!(peers_limit));
    obj.insert("peers_returned".into(), json!(peers_returned));
}

fn rle_encode_piece_states(info_hash: &str, pieces: &[u8]) -> Value {
    const MAX_RLE_RUNS: usize = 512;
    let mut have = 0usize;
    let mut downloading = 0usize;
    let mut missing = 0usize;
    let mut runs: Vec<[u64; 2]> = Vec::new();
    let mut runs_truncated = false;

    for &state in pieces {
        match state {
            2 => have += 1,
            1 => downloading += 1,
            _ => missing += 1,
        }
        let code = u64::from(state.min(2));
        if let Some(last) = runs.last_mut() {
            if last[0] == code {
                last[1] += 1;
                continue;
            }
        }
        if runs.len() < MAX_RLE_RUNS {
            runs.push([code, 1]);
        } else {
            runs_truncated = true;
        }
    }

    let total = pieces.len();
    let completion_pct = if total == 0 {
        0.0
    } else {
        ((have as f64 / total as f64) * 10_000.0).round() / 100.0
    };

    json!({
        "info_hash": info_hash,
        "total": total,
        "have": have,
        "downloading": downloading,
        "missing": missing,
        "completion_pct": completion_pct,
        "encoding": "rle",
        "state_legend": { "0": "missing", "1": "downloading", "2": "have" },
        "runs_count": runs.len(),
        "runs_truncated": runs_truncated,
        "runs": runs,
    })
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::tools::toolset_for_tool;
    use async_trait::async_trait;
    use monarr_core::config::McpConfig;
    use monarr_core::{ModuleDescriptor, ModuleId, MonarrConfig};
    use monarr_db::Database;
    use monarr_kernel::ControlPlane;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct ParityControl {
        live_mutations: AtomicUsize,
        probe_revision: AtomicUsize,
        dry_runs: AtomicUsize,
    }

    #[async_trait]
    impl ControlPlane for ParityControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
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
            MonarrConfig::default().to_redacted_json()
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }

        // Read-only parity implementations
        async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
            Ok(
                json!({ "kind": kind.as_str(), "count": 1, "items": [{ "id": "tv-1", "title": "Show\u{202E} One" }] }),
            )
        }
        async fn catalog_delete_preview(&self, id: &str) -> Result<Value> {
            Ok(
                json!({ "item_id": id, "files": [{ "path": "/media/show.mkv", "nlink": 2, "hnr_locked": true, "safe_to_delete": false }] }),
            )
        }
        async fn delete_catalog_item(&self, id: &str, opts: Value) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "deleted": true, "item_id": id, "opts": opts }))
        }
        async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
            Ok(
                json!({ "kind": kind.map(|k| k.as_str()), "items": [{ "id": "il-1", "name": "Trakt" }] }),
            )
        }
        async fn indexer_telemetry_summary(&self) -> Result<Value> {
            Ok(json!({ "total_queries": 42, "indexers": [] }))
        }
        async fn indexer_probe_revision(&self, _id: &str) -> Result<String> {
            Ok(self.probe_revision.load(Ordering::SeqCst).to_string())
        }
        async fn test_indexer_if_current(&self, id: &str, revision: &str) -> Result<()> {
            assert_eq!(self.indexer_probe_revision(id).await?, revision);
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn import_recyclarr_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
            if dry_run {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            } else {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "dry_run": dry_run, "bytes": yaml.len(), "profiles_imported": 1 }))
        }
        async fn racer_status(&self) -> Result<Value> {
            Ok(json!({ "listen_only": true, "networks_connected": 2 }))
        }
        async fn racer_definitions(&self) -> Result<Value> {
            Ok(json!({ "count": 1, "definitions": [{ "id": "btn" }] }))
        }
        async fn racer_query_announces(&self, query: Value) -> Result<Value> {
            Ok(
                json!({ "count": 1, "query": query, "announces": [{ "title": "Show.S01E01\u{0007}" }] }),
            )
        }
        async fn crossseed_status(&self) -> Result<Value> {
            Ok(json!({ "enabled": true }))
        }
        async fn crossseed_matches(&self, filter: Value) -> Result<Value> {
            Ok(json!({ "total": 1, "filter": filter, "matches": [] }))
        }
        async fn crossseed_diagnose_links(&self) -> Result<Value> {
            Ok(json!({ "same_fs": true }))
        }
        async fn crossseed_search_scan(&self, req: Value) -> Result<Value> {
            if req.get("dry_run").and_then(Value::as_bool) == Some(false) {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            } else {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "scanned": true, "req": req }))
        }
        async fn crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
            if req.get("dry_run").and_then(Value::as_bool) == Some(false) {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            } else {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "planned": true, "req": req }))
        }
        async fn guardian_rules_list(&self) -> Result<Value> {
            Ok(json!({ "tracker_rules": [], "share_limit_rules": [], "automation_rules": [] }))
        }
        async fn guardian_scan_orphans(&self) -> Result<Value> {
            Ok(json!({ "orphans": [] }))
        }
        async fn guardian_run_automation(&self, dry_run: Option<bool>) -> Result<Value> {
            let dry = dry_run.unwrap_or(true);
            if dry {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            } else {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "dry_run": dry, "updated": 0 }))
        }
        async fn cleanuperr_history(&self, limit: usize) -> Result<Value> {
            Ok(json!({ "limit": limit, "items": [] }))
        }
        async fn cleanuperr_execute(&self, dry_run: Option<bool>) -> Result<Value> {
            let dry = dry_run.unwrap_or(true);
            if dry {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            } else {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "dry_run": dry, "actions": [] }))
        }
        async fn subtitles_list_profiles(&self) -> Result<Value> {
            Ok(json!({ "count": 1, "profiles": [{ "id": "en-default" }],
                "language_catalog":[{"code":"ja","name":"Japanese","aliases":["jpn"]},{"code":"te","name":"Telugu","aliases":["tel"]}] }))
        }
        async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
            Ok(json!({ "item_id": item_id, "files": [] }))
        }
        async fn subtitles_history(&self, limit: usize) -> Result<Value> {
            Ok(json!({ "limit": limit, "items": [] }))
        }
        async fn subtitles_search_item(
            &self,
            item_id: &str,
            file_id: Option<&str>,
        ) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "item_id": item_id, "file_id": file_id, "candidates": [] }))
        }
        async fn subtitles_sync(&self, req: Value) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "synced": true, "req": req }))
        }
        async fn postprocess_list_jobs(&self, status: Option<&str>, limit: usize) -> Result<Value> {
            Ok(json!({ "status": status, "limit": limit, "jobs": [] }))
        }
        async fn postprocess_retry_job(&self, id: &str) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "id": id, "status": "queued" }))
        }
        async fn list_requests(&self) -> Result<Value> {
            Ok(json!({ "requests": [] }))
        }
        async fn seerr_approve_request_rich(&self, id: &str, opts: Value) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "id": id, "approved": true, "opts": opts }))
        }
        async fn seerr_list_issues(&self, filter: Value) -> Result<Value> {
            Ok(json!({ "filter": filter, "issues": [] }))
        }
        async fn submit_request(&self, req: Value) -> Result<Value> {
            assert_eq!(req["requested_by"], "service:mcp");
            assert!(req.get("user_id").is_none() && req.get("confirm_token").is_none());
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"id":"req-1","req":req}))
        }
        async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
            assert_eq!(req["reported_by_name"], "service:mcp");
            assert!(req.get("reported_by_user_id").is_none());
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "id": "iss-1", "req": req }))
        }
        async fn seerr_resolve_issue(&self, issue_id: &str, resolved_by: &str) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "id": issue_id, "resolved_by": resolved_by, "status": "resolved" }))
        }
        async fn bt_list_categories(&self, _instance_id: Option<&str>) -> Result<Value> {
            Ok(json!({ "count": 1, "categories": [{ "name": "tv-sonarr" }] }))
        }
        async fn bt_list_tags(&self, _instance_id: Option<&str>) -> Result<Value> {
            Ok(json!({ "count": 1, "tags": [{ "name": "cross-seed" }] }))
        }
        async fn kometa_list_rules(&self) -> Result<Value> {
            Ok(json!({ "count": 1, "rules": [{ "id": "r-1" }] }))
        }
        async fn kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
            self.dry_runs.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "dry_run": true, "rule_ids": rule_ids }))
        }
        async fn kometa_sync_plex(&self, req: Value) -> Result<Value> {
            if req.get("dry_run").and_then(Value::as_bool) == Some(false) {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            } else {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "synced": true, "req": req }))
        }
        async fn kometa_overlay_status(&self) -> Result<Value> {
            Ok(json!({ "total": 2, "applied_count": 1 }))
        }
        async fn kometa_overlay_apply(&self, req: Value) -> Result<Value> {
            if req.get("dry_run").and_then(Value::as_bool) == Some(false) {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            } else {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "applied": true, "req": req }))
        }
        async fn kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
            self.live_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "reverted": 1, "item_id": item_id }))
        }
        async fn sync_policy_bundle(
            &self,
            bundle_id: &str,
            dry_run: Option<bool>,
        ) -> Result<Value> {
            let dry = dry_run.unwrap_or(true);
            if dry {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            } else {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "bundle_id": bundle_id, "dry_run": dry }))
        }
        async fn sync_policy_bundle_reviewed(
            &self,
            bundle_id: &str,
            dry_run: Option<bool>,
            expected_review_id: Option<&str>,
            expected_preview_revision: Option<&str>,
            expected_content_digest: Option<&str>,
        ) -> Result<Value> {
            let dry = dry_run.unwrap_or(true);
            if dry {
                self.dry_runs.fetch_add(1, Ordering::SeqCst);
            } else {
                self.live_mutations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({
                "bundle_id": bundle_id,
                "dry_run": dry,
                "review_id": expected_review_id,
                "local_preview_revision": expected_preview_revision,
                "content_digest": expected_content_digest,
            }))
        }
    }

    #[test]
    fn parity_tool_schemas_annotations_and_toolsets_are_valid() {
        let defs = McpServer::tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must be array");
        assert_eq!(arr.len(), crate::EXPECTED_TOOL_COUNT);

        let mut seen = HashSet::new();
        for t in arr {
            let name = t["name"].as_str().expect("tool name");
            assert!(seen.insert(name.to_string()), "duplicate tool '{name}'");
            assert!(
                t["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "empty description on '{name}'"
            );
            let schema = &t["inputSchema"];
            assert_eq!(
                schema["type"], "object",
                "invalid inputSchema type on {name}"
            );
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("missing properties object on {name}"));
            if let Some(req) = schema.get("required").and_then(Value::as_array) {
                for r in req {
                    let key = r.as_str().expect("required key string");
                    assert!(
                        props.contains_key(key),
                        "required property '{key}' missing from properties on {name}"
                    );
                }
            }
            assert!(
                t["annotations"].is_object(),
                "missing annotations on {name}"
            );
        }

        for ro in [
            "monarr_library_wall",
            "monarr_delete_preview",
            "monarr_import_lists",
            "monarr_indexer_telemetry",
            "monarr_racer_status",
            "monarr_crossseed_status",
            "monarr_guardian_rules",
            "monarr_guardian_orphans",
            "monarr_cleanuperr_history",
            "monarr_subtitles_profiles",
            "monarr_postprocess_jobs",
            "monarr_requests_list",
            "monarr_issues_list",
            "monarr_bt_categories_tags",
            "monarr_collections_rules",
            "monarr_collections_overlay_status",
        ] {
            let tool = arr.iter().find(|t| t["name"] == ro).expect(ro);
            assert_eq!(tool["annotations"]["readOnlyHint"], true, "{ro}");
            assert_eq!(tool["annotations"]["destructiveHint"], false, "{ro}");
        }

        for mutating in [
            "monarr_delete_catalog_item",
            "monarr_import_recyclarr_yaml",
            "monarr_crossseed_search",
            "monarr_crossseed_plan_season_pack",
            "monarr_guardian_run_automation",
            "monarr_cleanuperr_execute",
            "monarr_subtitles_search",
            "monarr_subtitles_sync",
            "monarr_postprocess_retry",
            "monarr_request_approve_rich",
            "monarr_issue_report",
            "monarr_issue_resolve",
            "monarr_collections_sync",
            "monarr_collections_overlay_apply",
            "monarr_collections_overlay_reset",
        ] {
            let tool = arr.iter().find(|t| t["name"] == mutating).expect(mutating);
            assert_eq!(tool["annotations"]["readOnlyHint"], false, "{mutating}");
            assert!(
                tool["inputSchema"]["properties"]
                    .as_object()
                    .unwrap()
                    .contains_key("confirm_token"),
                "missing confirm_token schema on {mutating}"
            );
        }

        assert_eq!(toolset_for_tool("monarr_library_wall"), "media");
        assert_eq!(toolset_for_tool("monarr_delete_catalog_item"), "media");
        assert_eq!(toolset_for_tool("monarr_subtitles_profiles"), "media");
        assert_eq!(toolset_for_tool("monarr_postprocess_jobs"), "media");
        assert_eq!(toolset_for_tool("monarr_crossseed_status"), "guardian");
        assert_eq!(toolset_for_tool("monarr_cleanuperr_history"), "guardian");
        assert_eq!(toolset_for_tool("monarr_bt_categories_tags"), "qbit");
        assert!(crate::tools::is_tool_allowed_for_sets(
            "monarr_bt_categories_tags",
            &["qbit".to_string()]
        ));
        assert!(crate::tools::is_tool_allowed_for_sets(
            "monarr_bt_categories_tags",
            &["bt".to_string()]
        ));
        assert_eq!(toolset_for_tool("monarr_collections_rules"), "ecosystem");
    }

    #[tokio::test]
    async fn indexer_probe_requires_write_access_while_telemetry_stays_passive() {
        let ctrl = Arc::new(ParityControl::default());
        let rw = McpServer::new(ctrl.clone());
        let ro = McpServer::with_config(
            ctrl.clone(),
            McpConfig {
                read_only: true,
                ..Default::default()
            },
        );
        let mut policy = crate::McpCallerPolicy {
            allowed_tools: vec![
                "monarr_indexer_test".into(),
                "monarr_indexer_telemetry".into(),
            ],
            ..Default::default()
        };
        let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
        let call = |name: &str, args: Value| {
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": name, "arguments": args }
            })
        };
        let probe = call("monarr_indexer_test", json!({"indexer_id":"btn"}));
        let readonly = ro.handle_jsonrpc(list.clone()).await.unwrap();
        assert!(readonly["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["name"] != "monarr_indexer_test"));
        let telemetry = call("monarr_indexer_telemetry", json!({}));
        let scoped = rw
            .handle_jsonrpc_with_policy(list.clone(), Some(&policy))
            .await
            .unwrap();
        let visible = scoped["result"]["tools"].as_array().unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0]["name"], "monarr_indexer_telemetry");
        let passive = rw
            .handle_jsonrpc_with_policy(telemetry, Some(&policy))
            .await
            .unwrap();
        assert_eq!(passive["result"]["structuredContent"]["total_queries"], 42);
        let blocked = rw
            .handle_jsonrpc_with_policy(probe.clone(), Some(&policy))
            .await
            .unwrap();
        assert_eq!(blocked["result"]["isError"], true);
        let blocked = ro.handle_jsonrpc(probe.clone()).await.unwrap();
        assert_eq!(blocked["result"]["isError"], true);
        let preview = call(
            "monarr_indexer_test",
            json!({"indexer_id":"btn","dry_run":true}),
        );
        assert_eq!(
            rw.handle_jsonrpc(preview).await.unwrap()["result"]["isError"],
            true
        );
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);

        policy.allow_destructive = true;
        let allowed = rw
            .handle_jsonrpc_with_policy(list, Some(&policy))
            .await
            .unwrap();
        let active = allowed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "monarr_indexer_test")
            .unwrap();
        assert_eq!(active["annotations"]["readOnlyHint"], false);
        assert_eq!(active["annotations"]["idempotentHint"], false);
        assert_eq!(active["annotations"]["openWorldHint"], true);
        let preview = rw
            .handle_jsonrpc_with_policy(probe.clone(), Some(&policy))
            .await
            .unwrap();
        let preview = &preview["result"]["structuredContent"];
        assert_eq!(preview["confirmation_required"], true);
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);
        let mut confirmed = probe.clone();
        confirmed["params"]["arguments"]["confirm_token"] = preview["confirm_token"].clone();
        ctrl.probe_revision.fetch_add(1, Ordering::SeqCst);
        let stale = rw
            .handle_jsonrpc_with_policy(confirmed.clone(), Some(&policy))
            .await
            .unwrap();
        assert_eq!(stale["result"]["isError"], true);
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);
        let fresh = rw
            .handle_jsonrpc_with_policy(probe, Some(&policy))
            .await
            .unwrap();
        confirmed["params"]["arguments"]["confirm_token"] =
            fresh["result"]["structuredContent"]["confirm_token"].clone();
        let ok = rw
            .handle_jsonrpc_with_policy(confirmed.clone(), Some(&policy))
            .await
            .unwrap();
        assert_eq!(
            ok["result"]["structuredContent"]["result"],
            "probe_succeeded"
        );
        assert_eq!(
            ok["result"]["structuredContent"]["recovery_verified"],
            false
        );
        let replay = rw
            .handle_jsonrpc_with_policy(confirmed, Some(&policy))
            .await
            .unwrap();
        assert_eq!(replay["result"]["isError"], true);
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn parity_read_tools_and_dry_runs_succeed_in_read_only_mode_and_fence() {
        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: true,
                fence_untrusted_data: true,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db,
        );

        let read_calls = [
            ("monarr_library_wall", json!({ "kind": "movie" })),
            ("monarr_delete_preview", json!({ "item_id": "tv-1" })),
            ("monarr_import_lists", json!({ "kind": "tv" })),
            ("monarr_indexer_telemetry", json!({})),
            ("monarr_racer_status", json!({ "limit": 10 })),
            ("monarr_crossseed_status", json!({ "tracker": "btn" })),
            ("monarr_guardian_rules", json!({})),
            ("monarr_guardian_orphans", json!({})),
            ("monarr_cleanuperr_history", json!({ "limit": 20 })),
            ("monarr_subtitles_profiles", json!({ "item_id": "tv-1" })),
            ("monarr_postprocess_jobs", json!({ "status": "failed" })),
            ("monarr_requests_list", json!({})),
            (
                "monarr_issues_list",
                json!({ "status": "open", "issue_type": "subtitle" }),
            ),
            ("monarr_bt_categories_tags", json!({})),
            ("monarr_collections_rules", json!({})),
            ("monarr_collections_overlay_status", json!({})),
        ];

        for (idx, (tool, args)) in read_calls.into_iter().enumerate() {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 1000 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{tool} failed: {resp}");
            assert_eq!(
                resp["result"]["structuredContent"]["untrusted_external_data"], true,
                "{tool} must be fenced"
            );
        }

        let language = mcp.handle_jsonrpc(json!({
            "jsonrpc": "2.0", "id": 1099, "method": "tools/call",
            "params": { "name": "monarr_subtitles_profiles", "arguments":{"language_query":"TEL"} }
        })).await.unwrap();
        let result = &language["result"]["structuredContent"]["profiles"];
        assert_eq!(result["language_catalog"][0]["code"], "te");
        assert_eq!(result["language_total"], 1);

        // Verify enriched composite responses
        let racer = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0", "id": 1100, "method": "tools/call",
                "params": { "name": "monarr_racer_status", "arguments": {} }
            }))
            .await
            .unwrap();
        let racer_sc = &racer["result"]["structuredContent"];
        assert!(racer_sc["definitions"].is_object());
        assert!(racer_sc["recent_announces"].is_object());
        assert!(!racer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains('\u{0007}'));

        let xseed = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0", "id": 1101, "method": "tools/call",
                "params": { "name": "monarr_crossseed_status", "arguments": {} }
            }))
            .await
            .unwrap();
        assert_eq!(
            xseed["result"]["structuredContent"]["link_safety"]["same_fs"],
            true
        );

        // Dry-run defaults also succeed in read_only mode without live mutations
        for (idx, (tool, args)) in [
            (
                "monarr_delete_catalog_item",
                json!({ "item_id": "tv-1", "dry_run": true }),
            ),
            (
                "monarr_import_recyclarr_yaml",
                json!({ "yaml": "sonarr: {}" }),
            ),
            ("monarr_crossseed_search", json!({ "mode": "all_due" })),
            (
                "monarr_crossseed_plan_season_pack",
                json!({ "info_hash": "abcd1234" }),
            ),
            ("monarr_guardian_run_automation", json!({})),
            ("monarr_cleanuperr_execute", json!({})),
            ("monarr_collections_sync", json!({})),
            (
                "monarr_collections_overlay_apply",
                json!({ "item_id": "tv-1" }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 1200 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(
                resp["result"]["isError"], false,
                "{tool} dry_run failed: {resp}"
            );
        }
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);
        assert_eq!(ctrl.dry_runs.load(Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn request_tools_reject_impersonation_and_internal_commands_before_review() {
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::new(ctrl.clone());
        for name in ["monarr_request_submit", "monarr_issue_report"] {
            let mut base = json!({"kind":"movie","title":"Example"});
            if name == "monarr_issue_report" {
                base["message"] = json!("Missing sound");
                base["issue_type"] = json!("audio");
            }
            let policy = crate::McpCallerPolicy {
                allowed_tools: vec![name.into()],
                ..Default::default()
            };
            let denied=mcp.handle_jsonrpc_with_policy(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":base}}),Some(&policy)).await.unwrap();
            assert_eq!(
                denied["result"]["structuredContent"]["code"],
                "CAPABILITY_DESTRUCTIVE_DENIED"
            );
            for field in [
                "requested_by",
                "user_id",
                "reported_by_name",
                "reported_by_user_id",
                "__action",
                "__discover",
                "actor_user_id",
                "is_admin",
            ] {
                let mut args = base.clone();
                args[field] = json!("delete_as");
                assert!(
                    mcp.dispatch_tool(name, args).await.is_err(),
                    "{name} accepted {field}"
                );
            }
        }
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn parity_mutating_tools_enforce_readonly_and_two_phase_confirmation() {
        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());

        let mutating_cases: Vec<(&str, Value)> = vec![
            (
                "monarr_delete_catalog_item",
                json!({ "item_id": "tv-1", "delete_files": true, "dry_run": false }),
            ),
            (
                "monarr_import_recyclarr_yaml",
                json!({ "yaml": "sonarr: {}", "dry_run": false }),
            ),
            (
                "monarr_crossseed_search",
                json!({ "mode": "transfer", "info_hash": "abcd1234", "dry_run": false }),
            ),
            (
                "monarr_crossseed_plan_season_pack",
                json!({ "info_hash": "abcd1234", "dry_run": false }),
            ),
            (
                "monarr_guardian_run_automation",
                json!({ "dry_run": false }),
            ),
            ("monarr_cleanuperr_execute", json!({ "dry_run": false })),
            ("monarr_subtitles_search", json!({ "item_id": "tv-1" })),
            (
                "monarr_subtitles_sync",
                json!({ "video_path": "/v.mkv", "sidecar_path": "/v.en.srt" }),
            ),
            ("monarr_postprocess_retry", json!({ "job_id": "job-1" })),
            (
                "monarr_request_approve_rich",
                json!({ "request_id": "req-1", "quality_profile": "uhd" }),
            ),
            (
                "monarr_request_submit",
                json!({"kind":"movie","title":"Arrival"}),
            ),
            (
                "monarr_issue_report",
                json!({ "kind": "movie", "title": "Arrival", "issue_type": "audio", "message": "out of sync" }),
            ),
            ("monarr_issue_resolve", json!({ "issue_id": "iss-1" })),
            ("monarr_collections_sync", json!({ "dry_run": false })),
            (
                "monarr_collections_overlay_apply",
                json!({ "item_id": "tv-1", "dry_run": false }),
            ),
            (
                "monarr_collections_overlay_reset",
                json!({ "item_id": "tv-1" }),
            ),
        ];

        // 1. Read-only server rejects all live mutations
        let ro_mcp = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: true,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db.clone(),
        );
        for (idx, (tool, args)) in mutating_cases.iter().enumerate() {
            let denied = ro_mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 2000 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(
                denied["result"]["isError"], true,
                "{tool} must fail in read_only"
            );
        }
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);

        // 2. Read-write server with explicit confirmation enforces preview -> token -> single-use exec
        let rw_mcp = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: false,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db.clone(),
        );

        for (idx, (tool, base_args)) in mutating_cases.iter().enumerate() {
            // Phase 1: missing token -> confirmation_required preview
            let prev = rw_mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 3000 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": base_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                prev["result"]["isError"], false,
                "{tool} preview failed: {prev}"
            );
            assert_eq!(
                prev["result"]["structuredContent"]["confirmation_required"], true,
                "{tool} must require confirmation"
            );
            if *tool == "monarr_delete_catalog_item" {
                assert_eq!(
                    prev["result"]["structuredContent"]["delete_preview"]["item_id"],
                    "tv-1"
                );
            }
            let tok = prev["result"]["structuredContent"]["confirm_token"]
                .as_str()
                .expect("confirm_token")
                .to_string();
            assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), idx);

            // Bad token must be rejected
            let mut bad_args = base_args.clone();
            bad_args["confirm_token"] = json!("invalid-token");
            let bad = rw_mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 4000 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": bad_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                bad["result"]["isError"], true,
                "{tool} accepted invalid token"
            );

            // Phase 2: valid token -> executes once
            let mut exec_args = base_args.clone();
            exec_args["confirm_token"] = json!(tok.clone());
            let exec = rw_mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 5000 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": exec_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                exec["result"]["isError"], false,
                "{tool} exec failed: {exec}"
            );
            assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), idx + 1);

            // Replay same token -> rejected
            let replay = rw_mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 6000 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": exec_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                replay["result"]["isError"], true,
                "{tool} allowed token replay"
            );
            assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), idx + 1);
        }

        // Cross-argument binding check for monarr_delete_catalog_item
        let del_prev = rw_mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 7000,
                "method": "tools/call",
                "params": { "name": "monarr_delete_catalog_item", "arguments": { "item_id": "tv-1", "delete_files": false, "dry_run": false } }
            }))
            .await
            .unwrap();
        let del_tok = del_prev["result"]["structuredContent"]["confirm_token"]
            .as_str()
            .unwrap();
        let escalated = rw_mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 7001,
                "method": "tools/call",
                "params": { "name": "monarr_delete_catalog_item", "arguments": { "item_id": "tv-1", "delete_files": true, "dry_run": false, "confirm_token": del_tok } }
            }))
            .await
            .unwrap();
        assert_eq!(
            escalated["result"]["isError"], true,
            "token for delete_files=false must not authorize delete_files=true"
        );
    }

    #[tokio::test]
    async fn scoring_explain_uses_canonical_profile_and_db_evaluation() {
        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: false,
                ..McpConfig::default()
            },
            db.clone(),
        );

        // 1. Canonical DB-backed evaluation against an explicit profile_json (high min_format_score rejects)
        let rej_resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8001,
                "method": "tools/call",
                "params": {
                    "name": "monarr_scoring_explain",
                    "arguments": {
                        "title": "Dune.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR",
                        "kind": "movie",
                        "profile_json": {
                            "name": "Strict UHD",
                            "cutoff": "Remux-2160p",
                            "min_format_score": 5000
                        }
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(rej_resp["result"]["isError"], false, "{rej_resp}");
        let sc_rej = &rej_resp["result"]["structuredContent"];
        assert_eq!(sc_rej["accepted"], false);
        assert_eq!(sc_rej["kind"], "movie");
        assert!(sc_rej["canonical_decision"].is_object());
        assert!(!sc_rej["rejections"].as_array().unwrap().is_empty());

        // 2. DB-backed catalog item evaluation via evaluate_candidate_canonical
        let item = CatalogItem {
            id: "mv-explain-1".into(),
            kind: MediaKind::Movie,
            title: "Interstellar".into(),
            year: Some(2014),
            external_id: Some("tmdb:157336".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let db_resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8002,
                "method": "tools/call",
                "params": {
                    "name": "monarr_scoring_explain",
                    "arguments": {
                        "title": "Interstellar.2014.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-GRP",
                        "item_id": "mv-explain-1"
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(db_resp["result"]["isError"], false, "{db_resp}");
        assert_eq!(db_resp["result"]["structuredContent"]["accepted"], true);
        assert_eq!(
            db_resp["result"]["structuredContent"]["profile"],
            "uhd-remux"
        );

        // 3. monarr_policy_sync accepts both bundle_id and config_id
        let ps1 = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8003,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": { "bundle_id": "trash-uhd-bluray-web", "dry_run": true }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ps1["result"]["isError"], false, "{ps1}");
        assert_eq!(
            ps1["result"]["structuredContent"]["bundle_id"],
            "trash-uhd-bluray-web"
        );

        let ps2 = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8004,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": { "config_id": "cfg-recyclarr-1", "dry_run": true }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ps2["result"]["isError"], false, "{ps2}");
        assert_eq!(
            ps2["result"]["structuredContent"]["bundle_id"],
            "cfg-recyclarr-1"
        );

        // Omitted dry_run defaults to true cleanly and non-boolean fails closed.
        let ps_default = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8005,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": { "bundle_id": "trash-uhd-bluray-web" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ps_default["result"]["isError"], false, "{ps_default}");

        let ps_bad_type = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8006,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": { "bundle_id": "trash-uhd-bluray-web", "dry_run": "false" }
                }
            }))
            .await
            .unwrap();
        assert!(ps_bad_type["error"].is_object() || ps_bad_type["result"]["isError"] == true);

        // read_only refuses dry_run=false even cleanly upfront, while allowing omitted preview.
        let ro_mcp = McpServer::with_config_and_db(
            Arc::new(ParityControl::default()),
            McpConfig {
                read_only: true,
                ..McpConfig::default()
            },
            Database::open_in_memory().unwrap(),
        );
        let ro_preview = ro_mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8007,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": { "bundle_id": "trash-uhd-bluray-web" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ro_preview["result"]["isError"], false, "{ro_preview}");
        let ro_live = ro_mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8008,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": { "bundle_id": "trash-uhd-bluray-web", "dry_run": false }
                }
            }))
            .await
            .unwrap();
        assert!(ro_live["error"].is_object() || ro_live["result"]["isError"] == true);

        let tok_a = "a".repeat(64);
        let tok_b = "b".repeat(64);
        let tok_c = "c".repeat(64);
        for (id, args) in [
            (
                8009,
                json!({ "bundle_id": "trash-uhd-bluray-web", "dry_run": false }),
            ),
            (
                8010,
                json!({
                    "bundle_id": "trash-uhd-bluray-web",
                    "dry_run": false,
                    "review_id": "bad"
                }),
            ),
            (
                8011,
                json!({
                    "bundle_id": "trash-uhd-bluray-web",
                    "dry_run": false,
                    "review_id": tok_a,
                    "expected_review_id": tok_b
                }),
            ),
        ] {
            let rej = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": "monarr_policy_sync", "arguments": args }
                }))
                .await
                .unwrap();
            assert!(
                rej["error"].is_object() || rej["result"]["isError"] == true,
                "expected rejection for id={id}: {rej}"
            );
        }

        let ro_live_tok = ro_mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8012,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": {
                        "bundle_id": "trash-uhd-bluray-web",
                        "dry_run": false,
                        "review_id": tok_a,
                        "local_preview_revision": tok_b,
                        "content_digest": tok_c
                    }
                }
            }))
            .await
            .unwrap();
        assert!(ro_live_tok["error"].is_object() || ro_live_tok["result"]["isError"] == true);

        let ps_prev = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8013,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": {
                        "bundle_id": "trash-uhd-bluray-web",
                        "dry_run": false,
                        "review_id": tok_a,
                        "local_preview_revision": tok_b,
                        "content_digest": tok_c
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ps_prev["result"]["isError"], false, "{ps_prev}");
        assert_eq!(
            ps_prev["result"]["structuredContent"]["confirmation_required"],
            true
        );
        let ps_tok = ps_prev["result"]["structuredContent"]["confirm_token"]
            .as_str()
            .unwrap()
            .to_string();
        let ps_reviewed = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 8014,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": {
                        "bundle_id": "trash-uhd-bluray-web",
                        "dry_run": false,
                        "review_id": tok_a,
                        "local_preview_revision": tok_b,
                        "content_digest": tok_c,
                        "confirm_token": ps_tok
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ps_reviewed["result"]["isError"], false, "{ps_reviewed}");
        assert_eq!(ps_reviewed["result"]["structuredContent"]["dry_run"], false);
        assert_eq!(
            ps_reviewed["result"]["structuredContent"]["review_id"],
            tok_a
        );
        assert_eq!(
            ps_reviewed["result"]["structuredContent"]["local_preview_revision"],
            tok_b
        );
        assert_eq!(
            ps_reviewed["result"]["structuredContent"]["content_digest"],
            tok_c
        );
    }

    #[tokio::test]
    async fn mcp_transition_shadow_rejects_traversal_absolute_and_non_toml_paths() {
        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::with_config_and_db(ctrl, McpConfig::default(), db);

        for bad in ["../escape.toml", "/tmp/outside.toml", "config.txt"] {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9001,
                    "method": "tools/call",
                    "params": {
                        "name": "monarr_transition_shadow",
                        "arguments": {
                            "dry_run": true,
                            "write_config_path": bad
                        }
                    }
                }))
                .await
                .unwrap();
            assert_eq!(
                resp["result"]["isError"], true,
                "MCP transition_shadow must reject unsafe write_config_path: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn mcp_tool_definitions_and_dispatch_have_exact_1_to_1_parity() {
        let defs = McpServer::tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must be array");
        assert_eq!(arr.len(), crate::EXPECTED_TOOL_COUNT);

        let defined_names: HashSet<String> = arr
            .iter()
            .map(|t| t["name"].as_str().expect("tool name").to_string())
            .collect();
        assert_eq!(defined_names.len(), crate::EXPECTED_TOOL_COUNT);
        assert!(!defined_names.contains("monarr_hunt_run"));

        // Verify zero orphan handlers by extracting match-arm tool names from dispatch_tool().
        let src = include_str!("dispatch.rs");
        let fn_start = src
            .find("pub(crate) async fn dispatch_tool")
            .expect("dispatch_tool fn start");
        let fn_end = src[fn_start..]
            .find("_ => Err(MonarrError::NotFound")
            .map(|rel| fn_start + rel)
            .expect("dispatch_tool fallback arm");
        let dispatch_body = &src[fn_start..fn_end];
        let mut dispatched_names = HashSet::new();
        for line in dispatch_body.lines() {
            let trimmed = line.trim().trim_start_matches('|').trim_start();
            if trimmed.starts_with("\"monarr_")
                && (trimmed.contains("=>") || trimmed.ends_with('|'))
            {
                let mut rest = trimmed;
                while let Some(start) = rest.find("\"monarr_") {
                    let after_open = &rest[start + 1..];
                    let Some(end_q) = after_open.find('"') else {
                        break;
                    };
                    let candidate = &after_open[..end_q];
                    let tail = after_open[end_q + 1..].trim_start();
                    if tail.starts_with("=>") || tail.starts_with('|') {
                        dispatched_names.insert(candidate.to_string());
                    }
                    rest = &after_open[end_q + 1..];
                }
            }
        }
        let orphan_defs: Vec<&String> = defined_names.difference(&dispatched_names).collect();
        let orphan_handlers: Vec<&String> = dispatched_names.difference(&defined_names).collect();
        assert!(
            orphan_defs.is_empty(),
            "tool_definitions missing from dispatch_tool: {orphan_defs:?}"
        );
        assert!(
            orphan_handlers.is_empty(),
            "dispatch_tool handlers missing from tool_definitions: {orphan_handlers:?}"
        );

        // Execute every defined tool name through dispatch_tool and verify none hits Unknown tool.
        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::with_config_and_db(ctrl, McpConfig::default(), db);
        for name in &defined_names {
            if let Err(MonarrError::NotFound(msg)) = mcp.dispatch_tool(name, json!({})).await {
                assert!(
                    !msg.starts_with("unknown MCP tool"),
                    "defined tool '{name}' hit unknown-tool fallback: {msg}"
                );
            }
        }
        let retired = mcp.dispatch_tool("monarr_hunt_run", json!({})).await;
        assert!(
            matches!(retired, Err(MonarrError::NotFound(ref m)) if m.starts_with("unknown MCP tool")),
            "retired tool monarr_hunt_run must hit unknown-tool fallback, got: {retired:?}"
        );
    }

    #[tokio::test]
    async fn mcp_confirm_token_enforcing_tools_declare_optional_string_in_tools_list() {
        let src = include_str!("dispatch.rs");
        let fn_start = src
            .find("pub(crate) async fn dispatch_tool")
            .expect("dispatch_tool fn start");
        let fn_end = src[fn_start..]
            .find("other => Err(MonarrError::NotFound")
            .map(|rel| fn_start + rel)
            .expect("dispatch_tool fallback arm");
        let dispatch_body = &src[fn_start..fn_end];

        let mut current_tool: Option<String> = None;
        let mut enforcing_tools: HashSet<String> = HashSet::new();
        for line in dispatch_body.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("\"monarr_") {
                if let Some(end_q) = rest.find('"') {
                    let after_q = rest[end_q + 1..].trim_start();
                    if after_q.starts_with("=>") || after_q.starts_with('|') {
                        current_tool = Some(format!("monarr_{}", &rest[..end_q]));
                    }
                }
            }
            if let Some(ref tool_name) = current_tool {
                if trimmed.contains("enforce_confirm_or_preview")
                    || trimmed.contains("guard_live_mutation")
                    || trimmed.contains("confirm_review")
                    || trimmed.contains("confirm_token")
                {
                    enforcing_tools.insert(tool_name.clone());
                }
            }
        }

        // Guard against parser regressions and ensure all 6 F-005 tools are checked.
        let expected_fixed_required: &[(&str, &[&str])] = &[
            ("monarr_transfer_tune", &["info_hash"]),
            (
                "monarr_transfer_migrate",
                &["source_backend", "target_backend"],
            ),
            ("monarr_qbit_preferences_patch", &["instance_id", "patch"]),
            ("monarr_transfers_batch", &["hashes", "action"]),
            ("monarr_queue_hygiene", &[]),
            ("monarr_retention_evaluate", &[]),
            ("monarr_transfer_blocklist", &["info_hash"]),
        ];
        for (tool, _) in expected_fixed_required {
            assert!(
                enforcing_tools.contains(*tool),
                "expected '{tool}' to be detected as enforcing confirm_token in dispatch_tool"
            );
        }

        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::with_config_and_db(
            ctrl,
            McpConfig {
                read_only: false,
                ..McpConfig::default()
            },
            db,
        );
        let resp = mcp
            .handle_jsonrpc(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .await
            .expect("tools/list response");
        let tools = resp["result"]["tools"]
            .as_array()
            .expect("tools/list must return tools array");

        for tool_name in &enforcing_tools {
            let tool = tools
                .iter()
                .find(|t| t["name"].as_str() == Some(tool_name.as_str()))
                .unwrap_or_else(|| panic!("enforcing tool '{tool_name}' missing from tools/list"));
            let schema = &tool["inputSchema"];
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("missing properties object on '{tool_name}'"));
            let ct = props.get("confirm_token").unwrap_or_else(|| {
                panic!(
                    "tool '{tool_name}' enforces confirm_token in dispatch_tool but omits confirm_token from inputSchema.properties"
                )
            });
            assert_eq!(
                ct["type"], "string",
                "confirm_token on '{tool_name}' must have type 'string', got: {ct}"
            );
            let req: Vec<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            assert!(
                !req.contains(&"confirm_token"),
                "confirm_token on '{tool_name}' must be optional (not in required): {req:?}"
            );
        }

        for (tool_name, expected_req) in expected_fixed_required {
            let tool = tools
                .iter()
                .find(|t| t["name"].as_str() == Some(*tool_name))
                .unwrap_or_else(|| panic!("tool '{tool_name}' missing from tools/list"));
            let actual_req: Vec<&str> = tool["inputSchema"]
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            assert_eq!(
                actual_req, *expected_req,
                "required fields regression on '{tool_name}'"
            );
        }
    }

    #[tokio::test]
    async fn livetv_mcp_tools_enforce_toolset_fencing_and_confirm_tokens() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct LiveTvMcpMockControl {
            mutations: AtomicUsize,
        }
        #[async_trait]
        impl ControlPlane for LiveTvMcpMockControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn control_transfer_reviewed(
                &self,
                info_hash: &str,
                policy: DeletePolicy,
                dry_run: Option<bool>,
                _principal: &str,
                _review_digest: Option<&str>,
                _policy_digest: Option<&str>,
                _attempt: Option<&monarr_core::TransferAttemptRef>,
            ) -> Result<Value> {
                Ok(json!({
                    "info_hash": info_hash,
                    "policy": format!("{policy:?}"),
                    "dry_run": dry_run.unwrap_or(true),
                    "review_digest": "rev-hardening-1",
                }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Ok(monarr_core::ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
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
            async fn list_live_channels(&self) -> Result<Value> {
                Ok(json!({
                    "channels": [{
                        "id": "ch-1",
                        "name": "ESPN",
                        "url": "http://provider.example/live/alice/supersecret/101.ts"
                    }]
                }))
            }
            async fn livetv_status(&self) -> Result<Value> {
                Ok(json!({
                    "active_channels": 1,
                    "hint": "http://iptv.example/livetv/stream/ltv_secretToken999/ch-1"
                }))
            }
            async fn livetv_list_sources(&self) -> Result<Value> {
                Ok(json!({
                    "sources": [{
                        "id": "src-1",
                        "url_hint": "http://iptv.example/get.php?username=bob&password=topsecretpassword"
                    }]
                }))
            }
            async fn livetv_list_sessions(&self) -> Result<Value> {
                Ok(json!({ "sessions": [{ "id": "sess-1", "channel_id": "ch-1" }] }))
            }
            async fn livetv_epg_now(&self, _query: Value) -> Result<Value> {
                Ok(json!({ "programmes": [{ "title": "SportsCenter" }] }))
            }
            async fn livetv_list_clients(&self) -> Result<Value> {
                Ok(json!({ "clients": [{ "id": "cli-1", "token_prefix": "ltv_ab12" }] }))
            }
            async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "synced": id,
                    "source_url": "http://iptv.example/live/alice/topsecret/1.ts"
                }))
            }
            async fn livetv_rules_preview(&self, _req: Value) -> Result<Value> {
                Ok(json!({ "plan_hash": "hash-123", "would_create": 2 }))
            }
            async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "applied": true, "req": req }))
            }
            async fn livetv_epg_automatch_preview(&self, _req: Value) -> Result<Value> {
                Ok(json!({ "matched": 3 }))
            }
            async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "applied": true, "req": req }))
            }
            async fn livetv_set_channel_streams(
                &self,
                channel_id: &str,
                req: Value,
            ) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "channel_id": channel_id, "updated": req }))
            }
            async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "kicked": session_id }))
            }
            async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "failed_over": channel_id }))
            }
            async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "reconnected": channel_id }))
            }
            async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "revoked": id }))
            }
        }

        let read_only_tools = [
            "monarr_livetv_channels",
            "monarr_livetv_status",
            "monarr_livetv_sources",
            "monarr_livetv_sessions",
            "monarr_livetv_epg_now",
            "monarr_livetv_clients",
        ];
        let mutating_tools = [
            "monarr_livetv_source_sync",
            "monarr_livetv_rules_apply",
            "monarr_livetv_epg_automatch",
            "monarr_livetv_channel_streams_set",
            "monarr_livetv_session_control",
            "monarr_livetv_client_revoke",
        ];

        // 1. Verify all 12 tools belong to the "livetv" toolset with expected annotations.
        let defs = crate::tools::tool_definitions_for_sets(&["livetv".to_string()]);
        let arr = defs.as_array().unwrap();
        assert_eq!(arr.len(), 12, "expected exactly 12 livetv MCP tools");
        for name in read_only_tools {
            assert_eq!(toolset_for_tool(name), "livetv");
            let def = arr.iter().find(|t| t["name"] == name).unwrap();
            assert_eq!(def["annotations"]["readOnlyHint"], true);
        }
        for name in mutating_tools {
            assert_eq!(toolset_for_tool(name), "livetv");
            let def = arr.iter().find(|t| t["name"] == name).unwrap();
            assert_eq!(def["annotations"]["readOnlyHint"], false);
        }

        let ctrl = Arc::new(LiveTvMcpMockControl {
            mutations: AtomicUsize::new(0),
        });
        let mcp = McpServer::with_config(
            Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            monarr_core::config::McpConfig {
                read_only: false,
                require_explicit_confirm_for_destructive: true,
                toolsets: vec!["livetv".into()],
                ..Default::default()
            },
        );

        // 2. Verify all 6 read-only tools execute and fence/redact secrets.
        for (i, tool) in read_only_tools.iter().enumerate() {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9000 + i,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": {} }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{tool}: {resp}");
            let serialized = resp.to_string();
            assert!(
                serialized.contains("untrusted_external_data"),
                "{tool} output must pass through fence_payload: {serialized}"
            );
            assert!(
                !serialized.contains("supersecret")
                    && !serialized.contains("topsecretpassword")
                    && !serialized.contains("ltv_secretToken999"),
                "{tool} leaked unredacted secret: {serialized}"
            );
        }
        assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);

        // 3. Verify all 6 mutating tools enforce 2-phase confirm_token:
        //    missing -> preview (no mutation), bogus -> error, mismatched args -> error,
        //    matching token -> executes once & fences/redacts, replayed token -> error!
        let cases: Vec<(&str, Value, Value)> = vec![
            (
                "monarr_livetv_source_sync",
                json!({ "source_id": "src-1" }),
                json!({ "source_id": "src-2" }),
            ),
            (
                "monarr_livetv_rules_apply",
                json!({ "plan_hash": "hash-123" }),
                json!({ "plan_hash": "hash-999" }),
            ),
            (
                "monarr_livetv_epg_automatch",
                json!({ "min_confidence": 0.9 }),
                json!({ "min_confidence": 0.5 }),
            ),
            (
                "monarr_livetv_channel_streams_set",
                json!({ "channel_id": "ch-1", "streams": [{ "stream_id": "st-1", "priority": 0 }] }),
                json!({ "channel_id": "ch-2", "streams": [{ "stream_id": "st-1", "priority": 0 }] }),
            ),
            (
                "monarr_livetv_session_control",
                json!({ "action": "kick", "session_id": "sess-1" }),
                json!({ "action": "failover", "channel_id": "ch-1" }),
            ),
            (
                "monarr_livetv_client_revoke",
                json!({ "client_id": "cli-1" }),
                json!({ "client_id": "cli-2" }),
            ),
        ];

        for (idx, (tool, base_args, mismatched_args)) in cases.into_iter().enumerate() {
            let before = ctrl.mutations.load(Ordering::SeqCst);

            // (a) Missing confirm_token -> dry-run preview with confirm_token, 0 mutations
            let prev = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9100 + idx * 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": base_args }
                }))
                .await
                .unwrap();
            assert_eq!(prev["result"]["isError"], false, "{tool} preview: {prev}");
            let sc = &prev["result"]["structuredContent"];
            let payload = sc.get("untrusted_data").unwrap_or(sc);
            assert_eq!(payload["confirmation_required"], true, "{tool}: {prev}");
            let tok = payload["confirm_token"]
                .as_str()
                .expect("confirm_token")
                .to_string();
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before);

            // (b) Invalid confirm_token -> rejected
            let mut bad_args = base_args.clone();
            bad_args["confirm_token"] = json!("bogus-token");
            let bad = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9101 + idx * 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": bad_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                bad["result"]["isError"], true,
                "{tool} bogus token must fail"
            );
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before);

            // (c) Mismatched arguments with a valid token -> rejected (and burns that token)
            let prev_mis = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9102 + idx * 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": base_args }
                }))
                .await
                .unwrap();
            let tok_mis = prev_mis["result"]["structuredContent"]["confirm_token"]
                .as_str()
                .expect("confirm_token")
                .to_string();
            let mut mis_args = mismatched_args;
            mis_args["confirm_token"] = json!(tok_mis);
            let mis = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9103 + idx * 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": mis_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                mis["result"]["isError"], true,
                "{tool} mismatched args must fail"
            );
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before);

            // (d) Matching confirm_token -> succeeds once, fenced & redacted
            let mut ok_args = base_args.clone();
            ok_args["confirm_token"] = json!(tok);
            let ok_resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9104 + idx * 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": ok_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                ok_resp["result"]["isError"], false,
                "{tool} confirm: {ok_resp}"
            );
            let ok_str = ok_resp.to_string();
            assert!(
                ok_str.contains("untrusted_external_data"),
                "{tool} must fence output"
            );
            assert!(
                !ok_str.contains("topsecret"),
                "{tool} leaked secret in output: {ok_str}"
            );
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before + 1);

            // (e) Replayed confirm_token -> rejected
            let replay = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9105 + idx * 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": ok_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                replay["result"]["isError"], true,
                "{tool} replayed token must fail"
            );
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before + 1);
        }
    }

    #[tokio::test]
    async fn mcp_fencing_readonly_and_confirm_fingerprints_hardening() {
        use monarr_core::{TransferBackendKind, TransferInfo, TransferState};

        struct HardeningControl {
            mutations: AtomicUsize,
            dry_runs: AtomicUsize,
        }

        #[async_trait]
        impl ControlPlane for HardeningControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn control_transfer_reviewed(
                &self,
                info_hash: &str,
                policy: DeletePolicy,
                dry_run: Option<bool>,
                _principal: &str,
                _review_digest: Option<&str>,
                _policy_digest: Option<&str>,
                _attempt: Option<&monarr_core::TransferAttemptRef>,
            ) -> Result<Value> {
                Ok(json!({
                    "info_hash": info_hash,
                    "policy": format!("{policy:?}"),
                    "dry_run": dry_run.unwrap_or(true),
                    "review_digest": "rev-hardening-1",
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
            async fn qbit_instance_diagnose(&self, instance_id: &str) -> Result<Value> {
                Ok(
                    json!({ "instance_id": instance_id, "status": "healthy", "note": "evil\u{E0001}\u{202E}" }),
                )
            }
            async fn indexer_probe_revision(&self, _id: &str) -> Result<String> {
                Ok("current".into())
            }
            async fn test_indexer_if_current(&self, _id: &str, revision: &str) -> Result<()> {
                assert_eq!(revision, "current");
                Ok(())
            }
            async fn sync_indexers(&self) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "synced": 1 }))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Ok(vec![CatalogItem {
                    id: "tv-1".into(),
                    kind: MediaKind::Tv,
                    title: "Show\u{E0001}\u{202E}".into(),
                    year: Some(2025),
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: std::path::PathBuf::from("/tv"),
                    status: "continuing".into(),
                    metadata_json: Value::Null,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                }])
            }
            async fn add_library_item(&self, _req: Value) -> Result<CatalogItem> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(CatalogItem {
                    id: "tv-2".into(),
                    kind: MediaKind::Tv,
                    title: "Added\u{E0100}".into(),
                    year: Some(2025),
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: std::path::PathBuf::from("/tv"),
                    status: "continuing".into(),
                    metadata_json: Value::Null,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                })
            }
            async fn discover_library(&self, req: Value) -> Result<Value> {
                if req.get("dry_run").and_then(Value::as_bool) == Some(true) {
                    self.dry_runs.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.mutations.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!({ "discovered": 0 }))
            }
            async fn port_local_arr(&self, req: Value) -> Result<Value> {
                if req.get("dry_run").and_then(Value::as_bool) == Some(true) {
                    self.dry_runs.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.mutations.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!({ "ported": true }))
            }
            async fn scan_subtitles(&self, dry_run: bool) -> Result<Value> {
                if dry_run {
                    self.dry_runs.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.mutations.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!({ "dry_run": dry_run }))
            }
            async fn plan_transcode(&self, dry_run: Option<bool>) -> Result<Value> {
                if dry_run == Some(false) {
                    self.mutations.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.dry_runs.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!({ "dry_run": dry_run.unwrap_or(true) }))
            }
            async fn guardian_prune(
                &self,
                dry_run: Option<bool>,
                _policy: Option<DeletePolicy>,
            ) -> Result<Value> {
                Ok(json!({ "dry_run": dry_run.unwrap_or(true), "title": "Prune\u{202E}" }))
            }
            async fn email_test(&self) -> Result<Value> {
                Ok(json!({ "ok": true, "banner": "IMAP\u{E0001}" }))
            }
            async fn email_provision_muddlemail(&self, req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "provisioned": true, "req": req }))
            }
            async fn email_send(&self, _req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "sent": true }))
            }
            async fn youtube_channels_list(&self, _q: Value) -> Result<Value> {
                Ok(json!({ "items": [{ "title": "YT\u{202E}" }] }))
            }
            async fn youtube_videos_list(&self, _q: Value) -> Result<Value> {
                Ok(json!({ "items": [{ "title": "Vid\u{E007F}" }] }))
            }
            async fn youtube_channel_add(&self, _req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "added": true, "title": "Ch\u{202E}" }))
            }
            async fn youtube_channel_poll(
                &self,
                _cid: Option<&str>,
                _backfill: Option<usize>,
            ) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "polled": true, "note": "Poll\u{E0100}" }))
            }
            async fn youtube_video_grab(&self, _req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "queued": true, "title": "Grab\u{202E}" }))
            }
            async fn transition_status(&self) -> Result<Value> {
                Ok(json!({"phase":"idle"}))
            }
            async fn transition_discover(&self, req: Value) -> Result<Value> {
                assert!(req.get("confirm_token").is_none());
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"phase":"discovered"}))
            }
            async fn transition_parity(&self) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"phase":"parity_verified"}))
            }
            async fn transition_shadow_sync(&self, req: Value) -> Result<Value> {
                assert!(req.get("confirm_token").is_none());
                if req["dry_run"] == true {
                    self.dry_runs.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.mutations.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!({ "shadow": true }))
            }
            async fn transition_cutover(&self, req: Value) -> Result<Value> {
                if req["dry_run"] == true && req.get("observer_url").is_none() {
                    self.dry_runs.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.mutations.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!({ "cutover": true }))
            }
            async fn transition_rollback(&self, _req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "rollback": true }))
            }
            async fn horizon_resolve_conflict(&self, _cid: &str, _req: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "resolved": true }))
            }
            async fn seerr_approve_request_rich(&self, _id: &str, _opts: Value) -> Result<Value> {
                self.mutations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "approved": true }))
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(vec![TransferInfo {
                    id: "t-1".into(),
                    info_hash: "aaaa1111bbbb2222cccc3333dddd4444eeee5555".into(),
                    name: "External\u{E0001}\u{202E}Release".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "qbit-main".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("tracker.test".into()),
                    tracker_status: None,
                    category: None,
                    tags: vec![],
                    save_path: std::path::PathBuf::from("/dl"),
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 1.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: chrono::Utc::now(),
                    completed_at: None,
                    files: vec![],
                    ..Default::default()
                }])
            }
        }

        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(HardeningControl {
            mutations: AtomicUsize::new(0),
            dry_runs: AtomicUsize::new(0),
        });

        // 1. Read-only mode blocks live mutations and external observer probes.
        let ro = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: true,
                fence_untrusted_data: true,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db.clone(),
        );
        for (id, tool, args) in [
            (1, "monarr_arr_port", json!({})),
            (2, "monarr_arr_port", json!({ "dry_run": false })),
            (3, "monarr_indexers_sync", json!({})),
            (4, "monarr_library_discover", json!({})),
            (5, "monarr_library_discover", json!({ "dry_run": false })),
            (6, "monarr_subtitles_scan", json!({ "dry_run": false })),
            (7, "monarr_transcode_plan", json!({ "dry_run": false })),
            (8, "monarr_transition_discover", json!({})),
            (9, "monarr_transition_parity", json!({})),
            (10, "monarr_transition_shadow", json!({"dry_run":"false"})),
            (
                11,
                "monarr_transition_cutover",
                json!({"observer_url":"http://127.0.0.1:1234"}),
            ),
        ] {
            let resp = ro
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(
                resp["result"]["isError"], true,
                "{tool} must fail in read_only"
            );
        }
        assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);

        for (id, tool, args) in [
            (10, "monarr_arr_port", json!({ "dry_run": true })),
            (11, "monarr_library_discover", json!({ "dry_run": true })),
            (12, "monarr_subtitles_scan", json!({ "dry_run": true })),
            (13, "monarr_transcode_plan", json!({ "dry_run": true })),
            (14, "monarr_transcode_plan", json!({})),
            (15, "monarr_transition_status", json!({})),
            (16, "monarr_transition_shadow", json!({})),
            (17, "monarr_transition_cutover", json!({})),
        ] {
            let resp = ro
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(
                resp["result"]["isError"], false,
                "{tool} dry_run failed: {resp}"
            );
        }
        assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);

        // 2. Read-write server verifies fencing on all 12 specified outputs/previews
        let rw = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: false,
                fence_untrusted_data: true,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db.clone(),
        );
        let probe = rw
            .handle_jsonrpc(json!({
                "jsonrpc":"2.0","id":19,"method":"tools/call",
                "params":{"name":"monarr_indexer_test","arguments":{"indexer_id":"btn"}}
            }))
            .await
            .unwrap();
        let token = &probe["result"]["structuredContent"]["confirm_token"];
        assert!(token.is_string());
        let lib_prev = rw
            .handle_jsonrpc(json!({
                "jsonrpc":"2.0","id":190,"method":"tools/call",
                "params":{"name":"monarr_library_add","arguments":{"title":"Show"}}
            }))
            .await
            .unwrap();
        let lib_token = &lib_prev["result"]["structuredContent"]["confirm_token"];
        assert!(lib_token.is_string());
        for (id, tool, args) in [
            (
                20,
                "monarr_qbit_diagnose",
                json!({ "instance_id": "qbit-main" }),
            ),
            (
                21,
                "monarr_indexer_test",
                json!({ "indexer_id": "btn", "confirm_token":token }),
            ),
            (22, "monarr_library_list", json!({})),
            (
                23,
                "monarr_library_add",
                json!({ "title": "Show", "confirm_token": lib_token }),
            ),
            (24, "monarr_guardian_prune", json!({ "dry_run": true })),
            (25, "monarr_email_test", json!({})),
            (26, "monarr_youtube_channels", json!({})),
            (27, "monarr_youtube_videos", json!({})),
            (28, "monarr_youtube_channel_add", json!({ "input": "@ch" })),
            (29, "monarr_youtube_poll", json!({})),
        ] {
            let resp = rw
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{tool}: {resp}");
            assert_eq!(
                resp["result"]["structuredContent"]["untrusted_external_data"], true,
                "{tool} must be fenced"
            );
            let txt = resp["result"]["content"][0]["text"].as_str().unwrap();
            assert!(txt.starts_with(crate::UNTRUSTED_TEXT_BANNER), "{tool}");
            assert!(!txt.contains('\u{202E}'), "{tool}");
            assert!(!txt.contains('\u{E0001}'), "{tool}");
            assert!(!txt.contains('\u{E007F}'), "{tool}");
            assert!(!txt.contains('\u{E0100}'), "{tool}");
        }

        // monarr_transfer_control(remove) preview containing external `target` triggers banner & fencing
        let rm_prev = rw
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0", "id": 30, "method": "tools/call",
                "params": { "name": "monarr_transfer_control", "arguments": { "info_hash": "aaaa1111bbbb2222cccc3333dddd4444eeee5555", "action": "remove" } }
            }))
            .await
            .unwrap();
        assert_eq!(
            rm_prev["result"]["structuredContent"]["target"]["untrusted_external_data"],
            true
        );
        assert!(rm_prev["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(crate::UNTRUSTED_TEXT_BANNER));
        assert!(!rm_prev.to_string().contains('\u{E0001}'));

        // 3. Confirm fingerprint fixes for cutover, rollback, shadow, email_send, muddlemail, horizon_resolve, request_approve_rich, youtube_grab
        for (tool, args) in [
            ("monarr_transition_discover", json!({})),
            ("monarr_transition_parity", json!({})),
            (
                "monarr_transition_cutover",
                json!({"observer_url":"http://127.0.0.1:1234"}),
            ),
        ] {
            let policy = crate::McpCallerPolicy {
                allowed_tools: vec!["*".into()],
                allow_destructive: false,
                ..Default::default()
            };
            let denied = rw
                .handle_jsonrpc_with_policy(
                    json!({
                        "jsonrpc":"2.0", "id":96, "method":"tools/call",
                        "params":{"name":tool,"arguments":args}
                    }),
                    Some(&policy),
                )
                .await
                .unwrap();
            assert_eq!(denied["result"]["isError"], true, "{tool}");
        }
        for req in [
            json!({"domains":["movies"],"root":"/movies/one"}),
            json!({"domains":["movies"],"category":"one","dry_run":false}),
            json!({"dry_run":false,"domains":[]}),
        ] {
            assert!(rw
                .dispatch_tool("monarr_transition_cutover", req)
                .await
                .is_err());
        }
        let before = ctrl.mutations.load(Ordering::SeqCst);
        let parity_preview = rw
            .dispatch_tool("monarr_transition_parity", json!({}))
            .await
            .unwrap();
        let parity_approval = json!({"confirm_token":parity_preview["confirm_token"]});
        assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before);
        rw.dispatch_tool("monarr_transition_parity", parity_approval.clone())
            .await
            .unwrap();
        assert!(rw
            .dispatch_tool("monarr_transition_parity", parity_approval)
            .await
            .is_err());
        assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before + 1);
        let confirm_cases: Vec<(&str, Value, Value, bool)> = vec![
            (
                "monarr_transition_discover",
                json!({ "search_roots": ["/pw_secret_value"], "probe_localhost":false }),
                json!({ "search_roots": ["/pw_secret_value"], "probe_localhost":true }),
                true,
            ),
            (
                "monarr_transition_cutover",
                json!({ "observer_url":"http://127.0.0.1:1234", "generation":1 }),
                json!({ "observer_url":"http://127.0.0.1:1234", "generation":2 }),
                true,
            ),
            (
                "monarr_transition_cutover",
                json!({ "dry_run": false, "domains": ["tv"] }),
                json!({ "dry_run": false, "domains": ["movies"] }),
                false,
            ),
            (
                "monarr_transition_rollback",
                json!({ "dry_run": false, "reason": "a" }),
                json!({ "dry_run": false, "reason": "b" }),
                false,
            ),
            (
                "monarr_transition_shadow",
                json!({ "dry_run": false, "write_config_path": "a.toml" }),
                json!({ "dry_run": false, "write_config_path": "b.toml" }),
                false,
            ),
            (
                "monarr_email_send",
                json!({ "subject": "hi", "body": "body-1" }),
                json!({ "subject": "hi", "body": "body-2" }),
                false,
            ),
            (
                "monarr_email_provision_muddlemail",
                json!({ "address": "u@a.test" }),
                json!({ "address": "u@b.test" }),
                false,
            ),
            (
                "monarr_horizon_resolve",
                json!({ "conflict_id": "c-1", "decision": "pick_observation", "chosen_observation_id": "obs-1" }),
                json!({ "conflict_id": "c-1", "decision": "pick_observation", "chosen_observation_id": "obs-2" }),
                false,
            ),
            (
                "monarr_request_approve_rich",
                json!({ "request_id": "req-1", "quality_profile": "uhd", "root_path": "/tv" }),
                json!({ "request_id": "req-1", "quality_profile": "uhd", "root_path": "/movies" }),
                false,
            ),
            (
                "monarr_youtube_grab",
                json!({ "url": "https://youtube.com/watch?v=1", "quality": "1080p" }),
                json!({ "url": "https://youtube.com/watch?v=1", "quality": "2160p" }),
                true,
            ),
        ];

        for (idx, (tool, base_args, alt_args, expect_fenced)) in
            confirm_cases.into_iter().enumerate()
        {
            let before = ctrl.mutations.load(Ordering::SeqCst);
            let prev = rw
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0", "id": 100 + idx * 10, "method": "tools/call",
                    "params": { "name": tool, "arguments": base_args }
                }))
                .await
                .unwrap();
            assert_eq!(prev["result"]["isError"], false, "{tool} preview: {prev}");
            let planned = prev["result"]["structuredContent"]["planned_action"]
                .as_str()
                .unwrap();
            assert!(
                !planned.contains("pw_secret_value"),
                "{tool} leaked secret in planned_action"
            );
            let tok = prev["result"]["structuredContent"]["confirm_token"]
                .as_str()
                .unwrap()
                .to_string();

            // Tampering any bound param must fail
            let mut tampered = alt_args;
            tampered["confirm_token"] = json!(tok.clone());
            let mis = rw
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0", "id": 101 + idx * 10, "method": "tools/call",
                    "params": { "name": tool, "arguments": tampered }
                }))
                .await
                .unwrap();
            assert_eq!(
                mis["result"]["isError"], true,
                "{tool} accepted tampered params"
            );
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before);

            // Matching params + confirm_token must succeed once
            let mut ok_args = base_args;
            ok_args["confirm_token"] = json!(tok);
            let ok = rw
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0", "id": 102 + idx * 10, "method": "tools/call",
                    "params": { "name": tool, "arguments": ok_args }
                }))
                .await
                .unwrap();
            assert_eq!(
                ok["result"]["isError"], false,
                "{tool} confirm failed: {ok}"
            );
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before + 1);
            if expect_fenced {
                assert_eq!(
                    ok["result"]["structuredContent"]["untrusted_external_data"],
                    true
                );
            }
        }

        // Audit rows must not retain raw password from email_provision_muddlemail
        let audits = db.list_mcp_audit(50).await.unwrap();
        assert!(audits.iter().all(
            |r| !r.action.contains("pw_secret_value") && !r.detail.contains("pw_secret_value")
        ));
    }

    #[tokio::test]
    async fn request_approve_rich_binds_expected_revision_and_fixes_actor_mcp() {
        let defs = McpServer::tool_definitions();
        let tool = defs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "monarr_request_approve_rich")
            .expect("monarr_request_approve_rich schema");
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(props["expected_revision"]["type"], "string");
        assert!(
            props["approved_by"]["description"]
                .as_str()
                .is_some_and(|d| d.contains("mcp") && d.to_ascii_lowercase().contains("ignored")),
            "approved_by schema description must document fixed mcp actor"
        );
        assert!(!props.contains_key("moderator_user_id"));

        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(ParityControl::default());
        let mcp = McpServer::with_config_and_db(
            ctrl.clone(),
            McpConfig {
                read_only: false,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db.clone(),
        );

        // 1. Malformed or non-string expected_revision is rejected without mutation.
        for bad_rev in [
            Value::Null,
            json!(12345),
            json!(true),
            json!(""),
            json!("2026-12-12"),
            json!("not-rfc3339"),
        ] {
            let err = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9200,
                    "method": "tools/call",
                    "params": {
                        "name": "monarr_request_approve_rich",
                        "arguments": {
                            "request_id": "req-1",
                            "expected_revision": bad_rev
                        }
                    }
                }))
                .await
                .unwrap();
            assert_eq!(err["result"]["isError"], true, "must reject {bad_rev}");
        }
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);

        // 2. Valid RFC3339 expected_revision binds preview/confirm/audit and ignores caller actor fields.
        let rev = "2026-12-12T18:00:00Z";
        let prev = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 9201,
                "method": "tools/call",
                "params": {
                    "name": "monarr_request_approve_rich",
                    "arguments": {
                        "request_id": "req-1",
                        "expected_revision": rev,
                        "approved_by": "attacker",
                        "moderator_user_id": "user-999",
                        "quality_profile": "uhd"
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(prev["result"]["isError"], false, "preview: {prev}");
        let planned = prev["result"]["structuredContent"]["planned_action"]
            .as_str()
            .unwrap();
        assert!(
            planned.contains(rev),
            "planned_action must bind revision: {planned}"
        );
        assert!(
            planned.contains("\"approved_by\":\"mcp\""),
            "planned_action must fix actor mcp: {planned}"
        );
        assert!(!planned.contains("attacker") && !planned.contains("user-999"));
        let tok = prev["result"]["structuredContent"]["confirm_token"]
            .as_str()
            .unwrap()
            .to_string();

        // Tampering or omitting expected_revision with the same token must fail.
        for tampered_args in [
            json!({
                "request_id": "req-1",
                "expected_revision": "2026-12-12T19:00:00Z",
                "quality_profile": "uhd",
                "confirm_token": tok
            }),
            json!({
                "request_id": "req-1",
                "quality_profile": "uhd",
                "confirm_token": tok
            }),
        ] {
            let mis = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 9202,
                    "method": "tools/call",
                    "params": {
                        "name": "monarr_request_approve_rich",
                        "arguments": tampered_args
                    }
                }))
                .await
                .unwrap();
            assert_eq!(mis["result"]["isError"], true);
        }
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 0);

        // Matching confirm_token forwards expected_revision and fixed actor mcp.
        let ok = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 9203,
                "method": "tools/call",
                "params": {
                    "name": "monarr_request_approve_rich",
                    "arguments": {
                        "request_id": "req-1",
                        "expected_revision": rev,
                        "approved_by": "attacker",
                        "moderator_user_id": "user-999",
                        "quality_profile": "uhd",
                        "confirm_token": tok
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ok["result"]["isError"], false, "confirm: {ok}");
        let opts = &ok["result"]["structuredContent"]["opts"];
        assert_eq!(opts["expected_revision"], rev);
        assert_eq!(opts["approved_by"], "mcp");
        assert!(opts.get("moderator_user_id").is_none());
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 1);

        let audits = db.list_mcp_audit(10).await.unwrap();
        let req_audits: Vec<_> = audits
            .iter()
            .filter(|a| a.tool == "monarr_request_approve_rich")
            .collect();
        assert!(req_audits
            .iter()
            .any(|a| a.outcome == "confirmation_required" && a.action.contains(rev)));
        assert!(req_audits.iter().any(|a| a.outcome == "ok"
            && a.action.contains(rev)
            && a.action.contains("\"approved_by\":\"mcp\"")));

        // 3. Omitted expected_revision preserves existing behavior without inserting expected_revision.
        let prev_omitted = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 9204,
                "method": "tools/call",
                "params": {
                    "name": "monarr_request_approve_rich",
                    "arguments": { "request_id": "req-2", "approved_by": "caller" }
                }
            }))
            .await
            .unwrap();
        let tok_omitted = prev_omitted["result"]["structuredContent"]["confirm_token"]
            .as_str()
            .unwrap()
            .to_string();
        let ok_omitted = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 9205,
                "method": "tools/call",
                "params": {
                    "name": "monarr_request_approve_rich",
                    "arguments": { "request_id": "req-2", "approved_by": "caller", "confirm_token": tok_omitted }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ok_omitted["result"]["isError"], false);
        assert!(ok_omitted["result"]["structuredContent"]["opts"]
            .get("expected_revision")
            .is_none());
        assert_eq!(
            ok_omitted["result"]["structuredContent"]["opts"]["approved_by"],
            "mcp"
        );
        assert_eq!(ctrl.live_mutations.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn monarr_library_list_strict_kind_and_media_kind_filter_parsing() {
        struct LibraryFilterControl {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl ControlPlane for LibraryFilterControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn control_transfer_reviewed(
                &self,
                info_hash: &str,
                policy: DeletePolicy,
                dry_run: Option<bool>,
                _principal: &str,
                _review_digest: Option<&str>,
                _policy_digest: Option<&str>,
                _attempt: Option<&monarr_core::TransferAttemptRef>,
            ) -> Result<Value> {
                Ok(json!({
                    "info_hash": info_hash,
                    "policy": format!("{policy:?}"),
                    "dry_run": dry_run.unwrap_or(true),
                    "review_digest": "rev-hardening-1",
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
            async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let now = chrono::Utc::now();
                let all = vec![
                    CatalogItem {
                        id: "tv-1".into(),
                        kind: MediaKind::Tv,
                        title: "Public TV".into(),
                        year: Some(2025),
                        external_id: None,
                        monitored: true,
                        quality_profile: "default".into(),
                        root_path: std::path::PathBuf::from("/tv"),
                        status: "continuing".into(),
                        metadata_json: Value::Null,
                        created_at: now,
                        updated_at: now,
                    },
                    CatalogItem {
                        id: "mv-1".into(),
                        kind: MediaKind::Movie,
                        title: "Public Movie".into(),
                        year: Some(2025),
                        external_id: None,
                        monitored: true,
                        quality_profile: "default".into(),
                        root_path: std::path::PathBuf::from("/movies"),
                        status: "released".into(),
                        metadata_json: Value::Null,
                        created_at: now,
                        updated_at: now,
                    },
                    CatalogItem {
                        id: "ad-1".into(),
                        kind: MediaKind::Adult,
                        title: "Restricted Canary".into(),
                        year: Some(2025),
                        external_id: None,
                        monitored: false,
                        quality_profile: "default".into(),
                        root_path: std::path::PathBuf::from("/restricted"),
                        status: "wanted".into(),
                        metadata_json: Value::Null,
                        created_at: now,
                        updated_at: now,
                    },
                ];
                Ok(all
                    .into_iter()
                    .filter(|it| kind.is_none_or(|k| it.kind == k))
                    .collect())
            }
        }

        let db = Database::open_in_memory().unwrap();
        let ctrl = Arc::new(LibraryFilterControl {
            calls: AtomicUsize::new(0),
        });
        let mcp = McpServer::with_config_and_db(ctrl.clone(), McpConfig::default(), db);

        // 1. Absent filter, null filter, and unrelated args preserve all-public behavior + count correction.
        for (id, args) in [
            (1, json!({})),
            (2, json!({ "unrelated_arg": "keep-ignored" })),
            (3, json!({ "kind": null, "media_kind": null })),
        ] {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": "monarr_library_list", "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{args}: {resp}");
            assert_eq!(resp["result"]["structuredContent"]["count"], 2);
            let items = resp["result"]["structuredContent"]["items"]
                .as_array()
                .unwrap();
            assert_eq!(items.len(), 2);
        }

        // 2. Mixed-case and whitespace for allowed kind, media_kind, and agreeing aliases.
        for (id, args, expected_id) in [
            (10, json!({ "kind": "  Tv " }), "tv-1"),
            (11, json!({ "media_kind": "  MoViE\t" }), "mv-1"),
            (
                12,
                json!({ "kind": " TV ", "media_kind": "  series " }),
                "tv-1",
            ),
        ] {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": "monarr_library_list", "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{args}: {resp}");
            assert_eq!(resp["result"]["structuredContent"]["count"], 1);
            assert_eq!(
                resp["result"]["structuredContent"]["items"][0]["id"],
                expected_id
            );
        }

        let calls_before_invalid = ctrl.calls.load(Ordering::SeqCst);

        // 3. Unknown, empty, non-string, and conflicting filters must fail strictly with INVALID_ARGUMENT
        //    and never broaden to all.
        for (id, args) in [
            (20, json!({ "kind": "unknown_kind" })),
            (21, json!({ "media_kind": "bogus" })),
            (22, json!({ "kind": "" })),
            (23, json!({ "media_kind": "   " })),
            (24, json!({ "kind": 123 })),
            (25, json!({ "media_kind": true })),
            (26, json!({ "kind": "tv", "media_kind": "movie" })),
            (27, json!({ "kind": "tv", "media_kind": "bogus" })),
        ] {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": "monarr_library_list", "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], true, "must reject {args}");
            assert_eq!(
                resp["result"]["structuredContent"]["code"],
                "INVALID_ARGUMENT"
            );
        }

        // 4. Restricted aliases (mixed-case and whitespace) fail with POLICY_BLOCKED before dispatch.
        for (id, args) in [
            (30, json!({ "kind": "  AdUlT " })),
            (31, json!({ "media_kind": " XxX " })),
            (32, json!({ "mediaKind": "  ADULT " })),
        ] {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": "monarr_library_list", "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], true, "must deny {args}");
            assert_eq!(
                resp["result"]["structuredContent"]["code"],
                "POLICY_BLOCKED"
            );
        }

        assert_eq!(ctrl.calls.load(Ordering::SeqCst), calls_before_invalid);
    }

    struct NativeWave18McpControl {
        mutations: AtomicUsize,
    }

    #[async_trait]
    impl ControlPlane for NativeWave18McpControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn seerr_override_rules_list(&self) -> Result<Value> {
            Ok(json!([{ "id": 1, "name": "4K Rule", "api_key": "SECRET-REQ-KEY" }]))
        }
        async fn seerr_retry_request(&self, request_id: &str, _opts: Value) -> Result<Value> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "retried": request_id }))
        }
        async fn usenet_native_status(&self) -> Result<Value> {
            Ok(json!({
                "pause_state": "running",
                "password": "SECRET-NNTP-PASSWORD"
            }))
        }
        async fn usenet_pause_set(
            &self,
            paused: bool,
            duration_secs: Option<u64>,
            clear_manual: bool,
        ) -> Result<Value> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({
                "paused": paused,
                "duration_secs": duration_secs,
                "clear_manual": clear_manual
            }))
        }
        async fn native_library_files_list(
            &self,
            catalog_item_id: Option<&str>,
            domain: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "catalog_item_id": catalog_item_id,
                "domain": domain,
                "files": [{ "id": 10, "releaseGroup": "NTb" }]
            }))
        }
        async fn native_library_files_edit(
            &self,
            _catalog_item_id: Option<&str>,
            _domain: Option<&str>,
            updates: Vec<(u64, Value)>,
        ) -> Result<Value> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "updated": updates.len() }))
        }
        async fn native_verify_audio_file(
            &self,
            catalog_item_id: &str,
            file_id: &str,
        ) -> Result<Value> {
            Ok(json!({
                "catalog_item_id": catalog_item_id,
                "file_id": file_id,
                "codec": "flac",
                "consecutive_frames_verified": 3
            }))
        }
        async fn music_catalog_snapshot(&self, artist_id: Option<u64>) -> Result<Value> {
            Ok(json!({
                "artist_id": artist_id,
                "artists": [{ "id": 1, "name": "Aphex Twin" }]
            }))
        }
        async fn music_albums_monitor(
            &self,
            album_ids: Vec<String>,
            monitored: bool,
        ) -> Result<Value> {
            self.mutations.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "updated": album_ids.len(), "monitored": monitored }))
        }
        async fn transition_import_books(&self, req: Value) -> Result<Value> {
            if req.get("stage").and_then(Value::as_bool) == Some(true) {
                self.mutations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "files_moved": 0, "stage": req.get("stage") }))
        }
        async fn books_evaluate_variants(&self, _req: Value) -> Result<Value> {
            Ok(json!({ "satisfied": true }))
        }
    }

    #[tokio::test]
    async fn p18_native_mcp_tools_enforce_read_only_confirm_token_redaction_and_delegate_control_plane(
    ) {
        let ctrl = Arc::new(NativeWave18McpControl {
            mutations: AtomicUsize::new(0),
        });
        let db = Database::open_in_memory().unwrap();
        let mcp = McpServer::with_config_and_db(
            Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            McpConfig {
                read_only: false,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
            db,
        );

        // 1. Read actions across all 5 tools execute, fence untrusted data, and redact secrets.
        for (id, tool, args) in [
            (
                1,
                "monarr_requests_manage",
                json!({ "action": "rules_list" }),
            ),
            (2, "monarr_usenet_policy", json!({ "action": "status" })),
            (
                3,
                "monarr_library_files_edit",
                json!({ "action": "verify_audio", "catalog_item_id": "mus-1", "file_id": "f-1" }),
            ),
            (4, "monarr_music_catalog", json!({ "action": "snapshot" })),
            (
                5,
                "monarr_transition_offline_import",
                json!({ "action": "books_preview", "app": "readarr", "snapshot_path": "/backups/readarr.db" }),
            ),
            (
                6,
                "monarr_transition_offline_import",
                json!({ "action": "evaluate_variants", "payload": { "requested": "ebook" } }),
            ),
        ] {
            let resp = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], false, "{tool}: {resp}");
            let s = resp.to_string();
            assert!(s.contains("untrusted_external_data"), "{tool} not fenced");
            assert!(
                !s.contains("SECRET-REQ-KEY"),
                "{tool} leaked request secret"
            );
            assert!(
                !s.contains("SECRET-NNTP-PASSWORD"),
                "{tool} leaked NNTP secret"
            );
        }
        assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);

        // 2. Validation blocks immutable path mutation & '..' traversal before dispatch.
        let bad_edit = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "monarr_library_files_edit",
                    "arguments": { "action": "edit", "updates": [{ "id": 10, "path": "/etc/passwd" }] }
                }
            }))
            .await
            .unwrap();
        assert_eq!(bad_edit["result"]["isError"], true);

        let bad_path = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "monarr_transition_offline_import",
                    "arguments": { "action": "books_preview", "app": "readarr", "snapshot_path": "/tmp/../etc/passwd" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(bad_path["result"]["isError"], true);

        // 3. Mutating actions enforce 2-phase confirm_token: missing -> preview (0 mutations), matching -> executes once.
        for (idx, (tool, base_args)) in [
            (
                "monarr_requests_manage",
                json!({ "action": "retry", "request_id": "req-1" }),
            ),
            (
                "monarr_usenet_policy",
                json!({ "action": "pause", "duration_secs": 300 }),
            ),
            (
                "monarr_library_files_edit",
                json!({ "action": "edit", "domain": "tv", "updates": [{ "id": 10, "releaseGroup": "FLUX" }] }),
            ),
            (
                "monarr_music_catalog",
                json!({ "action": "monitor_albums", "album_ids": ["alb-1"], "monitored": true }),
            ),
            (
                "monarr_transition_offline_import",
                json!({ "action": "books_stage", "app": "readarr", "snapshot_path": "/backups/readarr.db" }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let before = ctrl.mutations.load(Ordering::SeqCst);
            let prev = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 100 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": base_args }
                }))
                .await
                .unwrap();
            assert_eq!(prev["result"]["isError"], false, "{tool} preview: {prev}");
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before);
            let token = prev["result"]["structuredContent"]["confirm_token"]
                .as_str()
                .expect("confirm_token")
                .to_string();

            let mut confirmed = base_args.clone();
            confirmed
                .as_object_mut()
                .unwrap()
                .insert("confirm_token".into(), Value::String(token));
            let exec = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 200 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": confirmed }
                }))
                .await
                .unwrap();
            assert_eq!(exec["result"]["isError"], false, "{tool} exec: {exec}");
            assert_eq!(ctrl.mutations.load(Ordering::SeqCst), before + 1);
        }

        // 4. Read-only MCP mode blocks mutating actions outright.
        let ro_mcp = McpServer::with_config(
            Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            McpConfig {
                read_only: true,
                ..Default::default()
            },
        );
        let denied = ro_mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 300,
                "method": "tools/call",
                "params": {
                    "name": "monarr_usenet_policy",
                    "arguments": { "action": "pause", "duration_secs": 60 }
                }
            }))
            .await
            .unwrap();
        assert_eq!(denied["result"]["isError"], true);
    }
}
