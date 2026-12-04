use crate::McpServer;
use base64::Engine as _;
use monarr_core::{
    AddTransferRequest, DeletePolicy, MediaKind, ModuleId, MonarrError, Result, SearchQuery,
    TransferAction, TransferSource, TransferState,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use serde_json::{json, Value};

impl McpServer {
    pub(crate) async fn dispatch_tool(&self, name: &str, args: Value) -> Result<Value> {
        match name {
            "monarr_status" => self.control.status_json().await,
            "monarr_modules_list" => Ok(json!({ "modules": self.control.list_modules().await })),
            "monarr_module_toggle" => {
                let mod_str = args
                    .get("module")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'module' argument".into()))?;
                let enabled = args
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or_else(|| MonarrError::Parse("missing 'enabled' boolean".into()))?;
                let action_desc = format!("toggle:{mod_str}={enabled}");
                self.check_read_only(name, &action_desc).await?;
                let id = ModuleId::parse(mod_str)
                    .ok_or_else(|| MonarrError::Parse(format!("unknown module '{mod_str}'")))?;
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
            "monarr_config_get" => self.control.get_redacted_config().await,
            "monarr_config_patch" => {
                let patch = args
                    .get("patch")
                    .cloned()
                    .ok_or_else(|| MonarrError::Parse("missing 'patch' object".into()))?;
                let fingerprint = format!("config_patch:{patch}");
                self.check_read_only(name, "config_patch").await?;
                if let Some(preview) = self
                    .enforce_confirm_or_preview(
                        name,
                        &fingerprint,
                        &args,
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
                        Ok(v)
                    }
                    Err(e) => {
                        self.audit(name, "config_patch", false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_indexer_list" => self.control.list_indexers().await,
            "monarr_indexer_test" => {
                let id = args
                    .get("indexer_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'indexer_id'".into()))?;
                let res = self.control.test_indexer(id).await?;
                Ok(json!({ "indexer_id": id, "result": res }))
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
                Ok(self.fence_payload(res))
            }
            "monarr_transfers_list" => {
                let list = self.control.list_transfers().await?;
                Ok(self.fence_payload(json!({ "count": list.len(), "transfers": list })))
            }
            "monarr_transfer_add" => {
                self.check_read_only(name, "transfer_add").await?;
                let source = if let Some(b64) = args.get("torrent_base64").and_then(|v| v.as_str())
                {
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| MonarrError::Parse(format!("invalid base64: {e}")))?;
                    TransferSource::TorrentBytes(raw)
                } else if let Some(m) = args.get("magnet").and_then(|v| v.as_str()) {
                    TransferSource::Magnet(m.to_string())
                } else {
                    return Err(MonarrError::Parse(
                        "provide either 'magnet' or 'torrent_base64'".into(),
                    ));
                };
                match self
                    .control
                    .add_transfer(AddTransferRequest {
                        source,
                        save_path: None,
                        category: args
                            .get("category")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned),
                        tags: vec!["mcp".into()],
                        paused: args
                            .get("paused")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        skip_hash_check: false,
                        preferred_backend: None,
                        tracker_hint: args
                            .get("tracker_hint")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned),
                    })
                    .await
                {
                    Ok(added) => {
                        self.audit(name, "transfer_add", false, true, "ok", &added.info_hash)
                            .await;
                        Ok(serde_json::to_value(added).unwrap_or_default())
                    }
                    Err(e) => {
                        self.audit(name, "transfer_add", false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_transfer_control" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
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

                if action == TransferAction::Remove {
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to remove this transfer.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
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
            "monarr_transfer_inspect" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                let detail = self.control.inspect_transfer(hash).await?;
                Ok(self.fence_payload(detail))
            }
            "monarr_transfer_bind" => {
                self.check_read_only(name, "transfer_bind").await?;
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                let res = self.control.bind_transfer_files(hash, args.clone()).await?;
                self.audit(name, hash, false, true, "ok", "bound transfer file slots")
                    .await;
                Ok(self.fence_payload(res))
            }
            "monarr_node_priority" => {
                self.check_read_only(name, "node_priority").await?;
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
                Ok(self.fence_payload(res))
            }
            "monarr_transfer_tune" => {
                self.check_read_only(name, "transfer_tune").await?;
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?
                    .to_string();
                let res = self.control.tune_transfer(&hash, args.clone()).await?;
                if let Some(loc) = args.get("location").and_then(|v| v.as_str()) {
                    self.control.set_transfer_location(&hash, loc).await?;
                }
                if let (Some(ids_v), Some(prio)) = (
                    args.get("file_ids"),
                    args.get("priority")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u8::try_from(n).ok()),
                ) {
                    let file_ids: Vec<usize> = serde_json::from_value(ids_v.clone())
                        .map_err(|e| MonarrError::Parse(format!("invalid file_ids: {e}")))?;
                    self.control
                        .set_transfer_file_priority(&hash, file_ids, prio)
                        .await?;
                }
                if let Some(tr) = args.get("trackers") {
                    self.control
                        .edit_transfer_trackers(&hash, tr.clone())
                        .await?;
                }
                self.audit(name, "transfer_tune", false, true, "ok", &hash)
                    .await;
                Ok(res)
            }
            "monarr_transfer_limits" => {
                let has_update = args.get("download_limit_bps").is_some()
                    || args.get("upload_limit_bps").is_some()
                    || args.get("alt_speed_enabled").is_some();
                if has_update {
                    self.check_read_only(name, "transfer_limits").await?;
                    let res = self.control.transfer_global_limits(Some(args)).await?;
                    self.audit(name, "transfer_limits", false, true, "ok", "updated")
                        .await;
                    Ok(res)
                } else {
                    self.control.transfer_global_limits(None).await
                }
            }
            "monarr_transfer_route" => {
                let has_update = args.get("tracker").is_some()
                    || args.get("remove_tracker").is_some()
                    || args.get("default_backend").is_some();
                if has_update {
                    self.check_read_only(name, "transfer_route").await?;
                    let res = self.control.update_transfer_route(args).await?;
                    self.audit(name, "transfer_route", false, true, "ok", "updated")
                        .await;
                    Ok(res)
                } else {
                    self.control.transfer_routing_status().await
                }
            }
            "monarr_transfer_migrate" => {
                let dry_run = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !dry_run {
                    self.check_read_only(name, "transfer_migrate").await?;
                }
                let res = self.control.migrate_transfers(args).await?;
                self.audit(
                    name,
                    "transfer_migrate",
                    dry_run,
                    !dry_run,
                    "ok",
                    "completed",
                )
                .await;
                Ok(self.fence_payload(res))
            }
            "monarr_bt_telemetry" => self.control.bt_native_telemetry().await,
            "monarr_bt_telemetry_windows" => self.control.bt_native_telemetry_windows().await,
            "monarr_bt_diagnose" => self.control.bt_native_diagnose().await,
            "monarr_bt_dials_get" => self.control.bt_native_dials_get().await,
            "monarr_bt_dials_tune" => {
                self.check_read_only(name, "bt_dials_tune").await?;
                let res = self.control.bt_native_dials_patch(args.clone()).await?;
                self.audit(
                    name,
                    "bt_dials_tune",
                    false,
                    true,
                    "ok",
                    "dial_patch_applied",
                )
                .await;
                Ok(res)
            }
            "monarr_bt_dials_canary" => {
                let action = args.get("action").and_then(|v| v.as_str()).ok_or_else(|| {
                    MonarrError::Config(
                        "monarr_bt_dials_canary requires 'action' ('commit' or 'rollback')".into(),
                    )
                })?;
                self.check_read_only(name, "bt_dials_canary").await?;
                let res = match action {
                    "commit" => self.control.bt_native_dials_commit().await?,
                    "rollback" => self.control.bt_native_dials_rollback().await?,
                    other => {
                        return Err(MonarrError::Config(format!(
                        "invalid bt_dials_canary action '{other}'; expected 'commit' or 'rollback'"
                    )))
                    }
                };
                self.audit(name, "bt_dials_canary", false, true, "ok", action)
                    .await;
                Ok(res)
            }
            "monarr_bt_rl_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("status");
                if action != "status" {
                    self.check_read_only(name, "bt_rl_control").await?;
                }
                let res = self.control.bt_native_rl_control(args.clone()).await?;
                if action != "status" {
                    self.audit(name, "bt_rl_control", false, true, "ok", action)
                        .await;
                }
                Ok(res)
            }
            "monarr_bt_strict_mode" => {
                let enabled = args
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or_else(|| {
                        MonarrError::Config(
                            "monarr_bt_strict_mode requires boolean 'enabled'".into(),
                        )
                    })?;
                if !enabled {
                    self.check_read_only(name, "bt_strict_mode").await?;
                }
                let res = self.control.bt_native_set_strict_mode(enabled).await?;
                self.audit(
                    name,
                    "bt_strict_mode",
                    false,
                    true,
                    "ok",
                    if enabled {
                        "strict_enabled"
                    } else {
                        "strict_disabled"
                    },
                )
                .await;
                Ok(res)
            }
            "monarr_library_list" => {
                let kind = args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .and_then(MediaKind::parse);
                let items = self.control.list_library(kind).await?;
                Ok(json!({ "count": items.len(), "items": items }))
            }
            "monarr_library_add" => {
                self.check_read_only(name, "library_add").await?;
                match self.control.add_library_item(args).await {
                    Ok(item) => {
                        self.audit(name, "library_add", false, true, "ok", &item.id)
                            .await;
                        Ok(serde_json::to_value(item).unwrap_or_default())
                    }
                    Err(e) => {
                        self.audit(name, "library_add", false, true, "error", &e.to_string())
                            .await;
                        Err(e)
                    }
                }
            }
            "monarr_scoring_explain" => {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'title'".into()))?;
                let profile_name = args
                    .get("profile")
                    .and_then(|v| v.as_str())
                    .unwrap_or("default");
                let profile = QualityProfile::preset(profile_name);
                let explanation = evaluate_release(title, &profile);
                Ok(serde_json::to_value(explanation).unwrap_or_default())
            }
            "monarr_guardian_audit" => {
                let res = self.control.guardian_audit().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_guardian_prune" => {
                let dry_run = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let policy = args
                    .get("delete_policy")
                    .and_then(|v| v.as_str())
                    .map(|p| match p {
                        "torrent_only" => DeletePolicy::TorrentOnly,
                        "force_delete" => DeletePolicy::ForceDelete,
                        _ => DeletePolicy::SafeHardlink,
                    });
                let action_desc = format!("prune:dry_run={dry_run}:policy={policy:?}");
                if !dry_run {
                    self.check_read_only(name, &action_desc).await?;
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live guardian prune.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                match self.control.guardian_prune(Some(dry_run), policy).await {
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
                        Ok(v)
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
                let transfers = self.control.list_transfers().await?;
                let audit_val = self.control.guardian_audit().await.ok();
                let audit_entries = audit_val
                    .as_ref()
                    .and_then(|v| v.get("entries"))
                    .and_then(|v| v.as_array());

                let diagnostics: Vec<Value> = transfers
                    .into_iter()
                    .filter(|t| {
                        t.info_hash.to_ascii_lowercase() == q
                            || t.info_hash.to_ascii_lowercase().contains(&q)
                            || t.name.to_ascii_lowercase().contains(&q)
                    })
                    .take(10)
                    .map(|t| {
                        let entry = audit_entries.and_then(|entries| {
                            entries.iter().find(|e| {
                                e.get("info_hash")
                                    .and_then(|h| h.as_str())
                                    .map(|h| h.eq_ignore_ascii_case(&t.info_hash))
                                    .unwrap_or(false)
                            })
                        });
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
                        if let Some(e) = entry {
                            if let Some(cls) = e.get("classification").and_then(|v| v.as_str()) {
                                findings.push(format!("Guardian classification: {cls}"));
                            }
                            if let Some(missing) = e.get("missing_files").and_then(|v| v.as_u64()) {
                                if missing > 0 {
                                    findings.push(format!(
                                        "{missing} file(s) missing on disk"
                                    ));
                                }
                            }
                            if let Some(links) =
                                e.get("shared_hardlinks").and_then(|v| v.as_u64())
                            {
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
                        json!({
                            "transfer": t,
                            "guardian_entry": entry,
                            "findings": findings,
                        })
                    })
                    .collect();

                Ok(self.fence_payload(json!({
                    "query": query_orig,
                    "matched_count": diagnostics.len(),
                    "diagnostics": diagnostics,
                })))
            }
            "monarr_mediaserver_status" => self.control.mediaserver_status().await,
            "monarr_plex_status" => self.control.plex_status().await,
            "monarr_plex_sessions" => {
                let res = self.control.plex_sessions().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_plex_drift" => {
                let res = self.control.plex_drift().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_plex_scan" => {
                let dry_run = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let action_desc = format!(
                    "plex_scan:section={:?}:path={:?}",
                    args.get("section_key").and_then(|v| v.as_str()),
                    args.get("path").and_then(|v| v.as_str()),
                );
                if !dry_run {
                    self.check_read_only(name, &action_desc).await?;
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &action_desc,
                            &args,
                            "Re-invoke with confirm_token to execute live Plex scan.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self
                    .control
                    .plex_scan(json!({
                        "path": args.get("path").and_then(|v| v.as_str()),
                        "section_key": args.get("section_key").and_then(|v| v.as_str()),
                        "dry_run": dry_run,
                    }))
                    .await?;
                self.audit(name, &action_desc, dry_run, !dry_run, "ok", "plex_scan")
                    .await;
                Ok(res)
            }
            "monarr_metadata_status" => self.control.metadata_status().await,
            "monarr_metadata_lookup" => {
                let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("tv");
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| MonarrError::Parse("missing 'query'".into()))?;
                let year = args.get("year").and_then(|v| v.as_i64()).map(|n| n as i32);
                let res = self.control.metadata_lookup(kind, query, year).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_metadata_refresh" => {
                self.check_read_only(name, "metadata_refresh").await?;
                let res = self.control.metadata_refresh(args).await?;
                self.audit(name, "metadata_refresh", false, true, "ok", "refreshed")
                    .await;
                Ok(res)
            }
            "monarr_artwork_candidates" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let kind = args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("poster");
                let res = self.control.artwork_candidates(item_id, kind).await?;
                Ok(self.fence_payload(res))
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
                Ok(res)
            }
            "monarr_secrets_status" => self.control.secrets_list().await,
            "monarr_btn_intel" => {
                let res = self.control.guardian_btn_intel().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_crossseed_btn_hashes" => {
                let res = self.control.crossseed_btn_hashes(args).await?;
                Ok(self.fence_payload(res))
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
                self.check_read_only(name, "secrets_extract_passkey")
                    .await?;
                let payload = json!({
                    "from_transfers": true,
                    "tracker": args.get("tracker").cloned().unwrap_or(Value::Null),
                    "info_hash": args.get("info_hash").cloned().unwrap_or(Value::Null),
                    "key": args.get("key").cloned().unwrap_or(Value::Null),
                    "overwrite": args.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false),
                });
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
                        Ok(self.fence_payload(res))
                    }
                    Err(e) => {
                        let safe_err = monarr_core::redact_url_secrets(&e.to_string());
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
                Ok(self.fence_payload(res))
            }
            "monarr_arr_port" => {
                let res = self.control.port_local_arr(args).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_transition_status" => {
                let res = self.control.transition_status().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_transition_discover" => {
                let res = self.control.transition_discover(args).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_transition_parity" => {
                let res = self.control.transition_parity().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_transition_shadow" => {
                let dry = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !dry {
                    self.check_read_only(name, "transition_shadow").await?;
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            "transition_shadow",
                            &args,
                            "Re-invoke with confirm_token to execute Shadow Sync.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.transition_shadow_sync(args).await?;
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
                Ok(self.fence_payload(res))
            }
            "monarr_transition_cutover" => {
                let dry = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !dry {
                    self.check_read_only(name, "transition_cutover").await?;
                    let fp = format!("transition_cutover:{args}");
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &fp,
                            &args,
                            "Re-invoke with confirm_token to execute progressive cutover.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.transition_cutover(args).await?;
                if !dry {
                    self.audit(
                        name,
                        "transition_cutover",
                        false,
                        true,
                        "ok",
                        "cutover applied",
                    )
                    .await;
                }
                Ok(self.fence_payload(res))
            }
            "monarr_transition_rollback" => {
                let dry = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !dry {
                    self.check_read_only(name, "transition_rollback").await?;
                    let fp = format!("transition_rollback:{args}");
                    if let Some(preview) = self
                        .enforce_confirm_or_preview(
                            name,
                            &fp,
                            &args,
                            "Re-invoke with confirm_token to execute transition rollback.",
                        )
                        .await?
                    {
                        return Ok(preview);
                    }
                }
                let res = self.control.transition_rollback(args).await?;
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
                Ok(self.fence_payload(res))
            }
            "monarr_indexers_sync" => {
                let res = self.control.sync_indexers().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_library_discover" => {
                let res = self.control.discover_library(args).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_ecosystem_overview" => self.control.ecosystem_overview().await,
            "monarr_item_provenance" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.library_item_provenance(item_id).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_queue_hygiene" => {
                let dry = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let res = self.control.evaluate_queue_hygiene(dry).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_hunt_run" => {
                let exec = args
                    .get("execute_searches")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if exec {
                    self.check_read_only(name, "hunt_execute").await?;
                }
                let res = self.control.run_hunt_cycle(exec).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_subtitles_scan" => {
                let dry = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let res = self.control.scan_subtitles(dry).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_transcode_plan" => {
                let dry = args.get("dry_run").and_then(|v| v.as_bool());
                let res = self.control.plan_transcode(dry).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_integrity_scan" => {
                let res = self.control.run_integrity_check().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_collections_list" => {
                let res = self.control.evaluate_collections().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_policy_bundles" => self.control.list_policy_bundles().await,
            "monarr_policy_sync" => {
                let bundle_id = args
                    .get("bundle_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'bundle_id'".into()))?;
                let dry = args.get("dry_run").and_then(|v| v.as_bool());
                if dry == Some(false) {
                    self.check_read_only(name, "policy_sync_apply").await?;
                }
                self.control.sync_policy_bundle(bundle_id, dry).await
            }
            "monarr_requests_list" => {
                let res = self.control.list_requests().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_request_submit" => {
                self.check_read_only(name, "request_submit").await?;
                let res = self.control.submit_request(args).await?;
                self.audit(name, "request_submit", false, true, "ok", "request created")
                    .await;
                Ok(self.fence_payload(res))
            }
            "monarr_request_approve" => {
                self.check_read_only(name, "request_approve").await?;
                let req_id = args
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'request_id'".into()))?;
                let res = self.control.approve_request(req_id).await?;
                self.audit(name, "request_approve", false, true, "ok", req_id)
                    .await;
                Ok(self.fence_payload(res))
            }
            "monarr_retention_evaluate" => {
                let min_days = args
                    .get("min_unwatched_days")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok());
                let dry = args.get("dry_run").and_then(|v| v.as_bool());
                let res = self.control.evaluate_retention(min_days, dry).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_telemetry_summary" => {
                let res = self.control.telemetry_summary().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_invites_list" => self.control.list_invites().await,
            "monarr_invite_create" => {
                self.check_read_only(name, "invite_create").await?;
                let res = self.control.create_invite(args).await?;
                self.audit(name, "invite_create", false, true, "ok", "invite created")
                    .await;
                Ok(res)
            }
            "monarr_livetv_channels" => self.control.list_live_channels().await,
            "monarr_transfer_blocklist" => {
                self.check_read_only(name, "transfer_blocklist").await?;
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("mcp blocklisted");
                let res = self.control.blocklist_transfer(hash, reason).await?;
                self.audit(name, "transfer_blocklist", false, true, "ok", hash)
                    .await;
                Ok(res)
            }
            "monarr_tv_series_detail" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.tv_series_detail(item_id).await?;
                Ok(self.fence_payload(res))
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
                Ok(res)
            }
            "monarr_movie_detail" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.movie_detail(item_id).await?;
                Ok(self.fence_payload(res))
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
                Ok(self.fence_payload(res))
            }
            "monarr_wanted_list" => {
                let kind = match args.get("kind").and_then(|v| v.as_str()) {
                    Some(k) if !k.trim().is_empty() => Some(
                        monarr_core::MediaKind::parse(k)
                            .ok_or_else(|| MonarrError::Parse(format!("invalid kind '{k}'")))?,
                    ),
                    _ => None,
                };
                let mode = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("missing");
                let res = if mode.eq_ignore_ascii_case("cutoff") {
                    self.control.wanted_cutoff(kind).await?
                } else {
                    self.control.wanted_missing(kind).await?
                };
                Ok(self.fence_payload(res))
            }
            "monarr_queue_list" => {
                let res = self.control.activity_queue().await?;
                Ok(self.fence_payload(res))
            }
            "monarr_blocklist_list" => {
                let item_id = args.get("item_id").and_then(|v| v.as_str());
                let res = self.control.blocklist_list(item_id).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_rename_preview" => {
                let item_id = args
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'item_id'".into()))?;
                let res = self.control.rename_preview(item_id).await?;
                Ok(self.fence_payload(res))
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
                Ok(self.fence_payload(json!({
                    "quality_profiles": quality_profiles,
                    "custom_formats": custom_formats,
                    "delay_profiles": delay_profiles,
                    "release_profiles": release_profiles,
                    "naming": naming,
                })))
            }
            "monarr_horizon_status" => self.control.horizon_status().await,
            "monarr_horizon_recent" => {
                let res = self.control.horizon_recent(args).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_horizon_premieres" => {
                let res = self.control.horizon_premieres(args).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_horizon_next" => {
                let res = self.control.horizon_next(args).await?;
                Ok(self.fence_payload(res))
            }
            "monarr_horizon_conflicts" => {
                let status = args.get("status").and_then(|v| v.as_str());
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(50);
                let res = self.control.horizon_conflicts(status, limit).await?;
                Ok(self.fence_payload(res))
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
                Ok(res)
            }
            "monarr_horizon_curate" => {
                let dry_run = args
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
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
                Ok(self.fence_payload(res))
            }
            "monarr_horizon_resolve" => {
                let cid = args
                    .get("conflict_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'conflict_id'".into()))?;
                self.check_read_only(name, &format!("horizon_resolve:{cid}"))
                    .await?;
                let res = self
                    .control
                    .horizon_resolve_conflict(cid, args.clone())
                    .await?;
                self.audit(name, "horizon_resolve", false, true, "ok", cid)
                    .await;
                Ok(res)
            }
            "monarr_email_status" => self.control.email_status().await,
            "monarr_racer_status" => self.control.racer_status().await,
            "monarr_tv_release_metrics" => self.control.tv_release_metrics().await,
            "monarr_email_configure" => {
                self.check_read_only(name, "email_configure").await?;
                let res = self.control.email_configure(args).await?;
                self.audit(name, "email_configure", false, true, "ok", "configured")
                    .await;
                Ok(res)
            }
            "monarr_email_provision_muddlemail" => {
                self.check_read_only(name, "email_provision_muddlemail")
                    .await?;
                let res = self.control.email_provision_muddlemail(args).await?;
                self.audit(
                    name,
                    "email_provision_muddlemail",
                    false,
                    true,
                    "ok",
                    "provisioned",
                )
                .await;
                Ok(res)
            }
            "monarr_email_test" => self.control.email_test().await,
            "monarr_email_send" => {
                self.check_read_only(name, "email_send").await?;
                let res = self.control.email_send(args).await?;
                self.audit(name, "email_send", false, true, "ok", "sent")
                    .await;
                Ok(res)
            }
            "monarr_youtube_status" => self.control.youtube_status().await,
            "monarr_youtube_channels" => self.control.youtube_channels_list(args).await,
            "monarr_youtube_videos" => self.control.youtube_videos_list(args).await,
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
                Ok(res)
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
                Ok(res)
            }
            "monarr_youtube_channel_add" => {
                self.check_read_only(name, "youtube_channel_add").await?;
                let res = self.control.youtube_channel_add(args).await?;
                self.audit(name, "youtube_channel_add", false, true, "ok", "added")
                    .await;
                Ok(res)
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
                Ok(res)
            }
            "monarr_youtube_grab" => {
                self.check_read_only(name, "youtube_grab").await?;
                let mut res = self.control.youtube_video_grab(args).await?;
                monarr_core::secret::redact_json_secrets(&mut res);
                self.audit(name, "youtube_grab", false, true, "ok", "queued")
                    .await;
                Ok(res)
            }
            other => Err(MonarrError::NotFound(format!("unknown MCP tool '{other}'"))),
        }
    }
}
