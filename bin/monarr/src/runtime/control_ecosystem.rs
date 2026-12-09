#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    #[cfg(feature = "crossseed")]
    pub(super) async fn cp_crossseed_btn_hashes(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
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
        let rep = if !hashes.is_empty() {
            self.crossseed.lookup_btn_hashes(&hashes).await?
        } else {
            let tracker = req
                .get("tracker")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = req
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(50);
            self.crossseed
                .scan_local_transfers_against_btn(tracker, limit)
                .await?
        };
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    pub(super) async fn cp_guardian_btn_account(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let configured = self.guardian.has_btn_rpc_client().await;
        let horizon_btn_configured = {
            #[cfg(feature = "horizon")]
            {
                self.horizon.has_btn_rpc_client().await
            }
            #[cfg(not(feature = "horizon"))]
            {
                false
            }
        };
        let crossseed_btn_configured = {
            #[cfg(feature = "crossseed")]
            {
                self.crossseed.has_btn_rpc_client().await
            }
            #[cfg(not(feature = "crossseed"))]
            {
                false
            }
        };
        let account = self.guardian.get_btn_account_state().await?;
        let recent_snatches_count = self
            .db
            .list_tracker_snatches("broadcasthe.net")
            .await
            .map(|rows| rows.len())
            .unwrap_or(0);
        Ok(json!({
            "tracker_domain": "broadcasthe.net",
            "configured": configured,
            "horizon_btn_configured": horizon_btn_configured,
            "crossseed_btn_configured": crossseed_btn_configured,
            "account": account,
            "recent_snatches_count": recent_snatches_count,
        }))
    }

    pub(super) async fn cp_ecosystem_overview(&self) -> Result<Value> {
        let live = self.registry.list().await;
        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-feeds",
            feature = "transcode",
            feature = "integrity",
            feature = "collections",
            feature = "policy-sync",
            feature = "requests",
            feature = "retention",
            feature = "notifications"
        ))]
        {
            Ok(monarr_arr::ArrEcosystemRegistry::ecosystem_json(&live))
        }
        #[cfg(not(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-feeds",
            feature = "transcode",
            feature = "integrity",
            feature = "collections",
            feature = "policy-sync",
            feature = "requests",
            feature = "retention",
            feature = "notifications"
        )))]
        {
            Ok(json!({
                "total_modules": live.len(),
                "archetypes": [],
                "modules": live,
            }))
        }
    }

    #[cfg(feature = "transcode")]
    pub(super) async fn cp_execute_transcode_job(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Transcode)?;
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("execute_transcode_job")
                .await?;
        }
        let job: monarr_core::TranscodeJob = if req.get("source_path").is_some() {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid transcode job payload: {e}")))?
        } else if let Some(job_id) = req.get("job_id").and_then(|v| v.as_str()) {
            let rows = self.db.list_postprocess_jobs(None).await?;
            let row = rows
                .into_iter()
                .find(|r| r.id == job_id && r.job_kind == "transcode")
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("transcode job '{job_id}' not found"))
                })?;
            let mf_id = row.media_file_id.clone().ok_or_else(|| {
                MonarrError::Parse(format!("transcode job '{job_id}' missing media_file_id"))
            })?;
            let mf =
                self.db.get_media_file(&mf_id).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("media file '{mf_id}' not found"))
                })?;
            monarr_core::TranscodeJob {
                id: row.id,
                media_file_id: mf.id,
                source_path: mf.path,
                target_codec: self.config.read().await.arr.transcode.target_codec.clone(),
                copy_on_write_required: row
                    .detail_json
                    .get("copy_on_write_required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                dry_run: dry_run.unwrap_or(row.dry_run),
                status: row.status,
            }
        } else {
            return Err(MonarrError::Parse(
                "execute_transcode_job requires either full TranscodeJob or 'job_id'".to_string(),
            ));
        };
        let outcome = self
            .tdarr
            .execute_transcode_job(&job, None, dry_run)
            .await?;
        serde_json::to_value(outcome).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "integrity")]
    pub(super) async fn cp_run_integrity_check_with_options(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        #[cfg(feature = "plex")]
        if let Some(reason) = self.plex.should_defer_maintenance() {
            return Ok(json!({
                "deferred": true,
                "reason": reason,
                "scanned": 0,
                "total_library_files": 0,
                "healthy": 0,
                "corrupt": 0,
                "results": [],
            }));
        }
        let eff_limit = limit.unwrap_or(100).clamp(1, 2000);
        let eff_budget = time_budget_ms.unwrap_or(4_000).clamp(250, 10_000);
        let rep = self
            .checkrr
            .scan_bounded(Some(eff_limit), Some(eff_budget))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "integrity")]
    pub(super) async fn cp_run_integrity_check_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        use_ffprobe: bool,
        include_sha256: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        #[cfg(feature = "plex")]
        if let Some(reason) = self.plex.should_defer_maintenance() {
            return Ok(json!({
                "deferred": true,
                "reason": reason,
                "scanned": 0,
                "total_library_files": 0,
                "healthy": 0,
                "corrupt": 0,
                "results": [],
            }));
        }
        let eff_limit = limit.unwrap_or(25).clamp(1, 500);
        let eff_budget = time_budget_ms.unwrap_or(5_000).clamp(250, 15_000);
        let ffprobe = if use_ffprobe {
            Some(std::path::Path::new("ffprobe"))
        } else {
            None
        };
        let rep = self
            .checkrr
            .scan_detailed(Some(eff_limit), Some(eff_budget), ffprobe, include_sha256)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    pub(super) async fn cp_sync_collections_to_plex(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        let effective_dry_run = {
            let cfg = self.config.read().await;
            dry_run.unwrap_or(cfg.arr.collections.dry_run)
        };
        if !effective_dry_run {
            self.ensure_mutations_allowed("sync_collections_to_plex")
                .await?;
        }
        let (plex_url, plex_token, section_id) = {
            let cfg = self.config.read().await;
            let (plex_url, plex_token) = cfg
                .plex
                .url
                .as_deref()
                .zip(cfg.plex.token.as_ref())
                .map(|(u, t)| (u.trim().to_string(), t.expose_secret().trim().to_string()))
                .filter(|(u, t)| !u.is_empty() && !t.is_empty())
                .or_else(|| {
                    cfg.media
                        .plex_refresh_url
                        .as_deref()
                        .zip(cfg.media.plex_token.as_ref())
                        .map(|(u, t)| (u.trim().to_string(), t.expose_secret().trim().to_string()))
                })
                .filter(|(u, t)| !u.is_empty() && !t.is_empty())
                .ok_or_else(|| {
                    MonarrError::Config(
                        "Plex URL and token must be configured to sync collections".into(),
                    )
                })?;
            let section_id = req
                .get("section_id")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .or_else(|| {
                    cfg.media
                        .resolved_plex_movie_section_ids()
                        .into_iter()
                        .next()
                })
                .or_else(|| cfg.media.resolved_plex_tv_section_ids().into_iter().next())
                .ok_or_else(|| {
                    MonarrError::Config(
                        "No Plex section_id provided or configured in [media]".into(),
                    )
                })?;
            (plex_url, plex_token, section_id)
        };
        let rep = self
            .kometa
            .sync_collections_to_plex(&plex_url, &plex_token, section_id, Some(effective_dry_run))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    pub(super) async fn cp_submit_request(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        if req.get("__discover").is_some()
            || req.get("__action").and_then(Value::as_str) == Some("discover")
        {
            return self.seerr_discover_impl(&req).await;
        }
        if let Some(action) = req.get("__action").and_then(Value::as_str) {
            match action {
                "sync_availability" => {
                    self.ensure_mutations_allowed("seerr_sync_availability")
                        .await?;
                    let cid = req.get("catalog_item_id").and_then(Value::as_str);
                    let rep = self.seerr.reconcile_availability(cid).await?;
                    return serde_json::to_value(rep)
                        .map_err(|e| MonarrError::Internal(e.to_string()));
                }
                "decline_with_reason" | "decline_request" => {
                    self.ensure_mutations_allowed("decline_request").await?;
                    let id = req
                        .get("request_id")
                        .or_else(|| req.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| MonarrError::Parse("missing 'request_id'".into()))?;
                    let actor = req.get("actor").and_then(Value::as_str);
                    let reason = req.get("reason").and_then(Value::as_str);
                    let rec = self
                        .seerr
                        .decline_request_with_reason(id, actor, reason)
                        .await?;
                    return serde_json::to_value(rec)
                        .map_err(|e| MonarrError::Internal(e.to_string()));
                }
                "delete_as" => {
                    self.ensure_mutations_allowed("delete_request").await?;
                    let id = req
                        .get("request_id")
                        .or_else(|| req.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| MonarrError::Parse("missing 'request_id'".into()))?;
                    let existing = self.seerr.get_request(id).await?.ok_or_else(|| {
                        MonarrError::NotFound(format!("request '{id}' not found"))
                    })?;
                    let is_admin = req
                        .get("is_admin")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let actor_uid = req.get("actor_user_id").and_then(Value::as_str);
                    let actor_name = req.get("actor_username").and_then(Value::as_str);
                    let owns_uid = actor_uid
                        .zip(existing.user_id.as_deref())
                        .is_some_and(|(a, b)| a == b);
                    let owns_name =
                        actor_name.is_some_and(|a| a.eq_ignore_ascii_case(&existing.requested_by));
                    let has_manager_perm = if let Some(uid) = actor_uid {
                        self.auth_service
                            .get_user_by_id(uid)
                            .await?
                            .is_some_and(|u| {
                                u.permissions.contains(
                                    monarr_arr::ops::seerr::auth::Permission::ManageRequests,
                                )
                            })
                    } else {
                        false
                    };
                    if !is_admin && !has_manager_perm && !owns_uid && !owns_name {
                        return Err(MonarrError::Policy(
                            "unauthorized: insufficient permissions to delete this request".into(),
                        ));
                    }
                    let deleted = self.seerr.delete_request(id).await?;
                    return Ok(json!({ "deleted": deleted, "id": id }));
                }
                "seerr_compat_request" => {
                    self.ensure_mutations_allowed("seerr_compat_request")
                        .await?;
                    return self.seerr_compat_request_impl(&req).await;
                }
                _ => {}
            }
        }
        self.ensure_mutations_allowed("submit_request").await?;
        let kind_s = req.get("kind").and_then(|v| v.as_str()).unwrap_or("movie");
        let kind = monarr_core::MediaKind::parse(kind_s)
            .ok_or_else(|| MonarrError::Parse(format!("unknown media kind '{kind_s}'")))?;
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'title'".into()))?
            .to_string();
        let requested_by = req
            .get("requested_by")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        let external_id = req
            .get("external_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                req.get("tmdb_id")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .map(|id| format!("tmdb:{id}"))
            });
        let rec = self
            .seerr
            .submit_request(SubmitRequestInput {
                kind,
                title,
                external_id,
                requested_by,
            })
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    pub(super) async fn cp_retention_rule_upsert(&self, rule: Value) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        self.ensure_mutations_allowed("retention_rule_upsert")
            .await?;
        let name = rule
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing retention rule 'name'".into()))?
            .to_string();
        let kind_s = rule
            .get("media_kind")
            .and_then(Value::as_str)
            .unwrap_or("movie");
        let media_kind = MediaKind::parse(kind_s)
            .ok_or_else(|| MonarrError::Parse(format!("unknown media_kind '{kind_s}'")))?;
        let row = monarr_db::RetentionRuleRow {
            id: rule
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("")
                .to_string(),
            name,
            media_kind,
            min_unwatched_days: u32::try_from(
                rule.get("min_unwatched_days")
                    .and_then(Value::as_u64)
                    .unwrap_or(180),
            )
            .unwrap_or(180),
            grace_days: u32::try_from(rule.get("grace_days").and_then(Value::as_u64).unwrap_or(7))
                .unwrap_or(7),
            respect_hnr_lock: rule
                .get("respect_hnr_lock")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            respect_hardlinks: rule
                .get("respect_hardlinks")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            dry_run: rule.get("dry_run").and_then(Value::as_bool).unwrap_or(true),
            enabled: rule.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            updated_at: chrono::Utc::now(),
        };
        let saved = self.maintainerr.upsert_rule(row).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_record_watch_event(&self, req: Value) -> Result<Value> {
        let catalog_item_id = req
            .get("catalog_item_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        let media_file_id = req
            .get("media_file_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let profile_name = req
            .get("profile_name")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let position_secs = req
            .get("position_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let duration_secs = req
            .get("duration_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let completed = req
            .get("completed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let ev = monarr_core::WatchTelemetryEvent {
            id: uuid::Uuid::new_v4().to_string(),
            catalog_item_id: catalog_item_id.to_string(),
            media_file_id: media_file_id.to_string(),
            profile_name: profile_name.to_string(),
            position_secs,
            duration_secs,
            completed,
            watched_at: chrono::Utc::now(),
        };
        self.db.insert_watch_event(&ev).await?;
        self.events
            .publish(monarr_core::MonarrEvent::WatchEventRecorded {
                catalog_item_id: ev.catalog_item_id.clone(),
                media_file_id: ev.media_file_id.clone(),
                profile_name: ev.profile_name.clone(),
                completed: ev.completed,
                at: ev.watched_at,
            });
        serde_json::to_value(ev).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_telemetry_summary(&self) -> Result<Value> {
        let agg = self.db.watch_telemetry_summary(50).await?;
        let top_users: Vec<Value> = agg
            .top_users
            .into_iter()
            .map(|(profile_name, plays)| json!({ "profile_name": profile_name, "plays": plays }))
            .collect();
        let top_items: Vec<Value> = agg
            .top_items
            .into_iter()
            .map(|(catalog_item_id, title, plays)| {
                json!({
                    "catalog_item_id": catalog_item_id,
                    "title": title,
                    "plays": plays,
                })
            })
            .collect();
        Ok(json!({
            "total_events": agg.total_events,
            "completed_plays": agg.completed_plays,
            "unique_items_watched": agg.unique_items_watched,
            "top_users": top_users,
            "top_items": top_items,
            "recent_events": agg.recent_events,
        }))
    }

    #[cfg(feature = "notifications")]
    pub(super) async fn cp_send_test_notification(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("send_test_notification")
                .await?;
        }
        let channel = req
            .get("channel")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Monarr Test Notification");
        let message = req
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Test event from Monarr Notifiarr module");
        let res = self
            .notifiarr
            .dispatch(channel, "manual_test", title, message, dry_run)
            .await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    pub(super) async fn cp_create_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("create_invite").await?;
        let default_expiry_hours = {
            let cfg = self.config.read().await;
            cfg.arr.invites.default_expiry_hours.max(1)
        };
        let created_by_label = req
            .get("created_by_label")
            .or_else(|| req.get("created_by"))
            .and_then(|v| v.as_str())
            .unwrap_or("admin")
            .to_string();
        let created_by_user_id = req
            .get("created_by_user_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let assigned_role = req
            .get("assigned_role")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let movie_quota_limit = req
            .get("movie_quota_limit")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let tv_quota_limit = req
            .get("tv_quota_limit")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let allow_4k_requests = req
            .get("allow_4k_requests")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_uses = req
            .get("max_uses")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let expiry_hours = Some(
            req.get("expiry_hours")
                .and_then(|v| v.as_u64())
                .unwrap_or(default_expiry_hours),
        );
        let note = req
            .get("note")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let inv = self
            .auth_service
            .create_invite(monarr_arr::ops::seerr::auth::CreateInviteInput {
                created_by_user_id,
                created_by_label,
                assigned_role,
                movie_quota_limit,
                tv_quota_limit,
                allow_4k_requests,
                max_uses,
                expiry_hours,
                note,
            })
            .await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    pub(super) async fn cp_redeem_invite_with_user(
        &self,
        code: &str,
        username: Option<&str>,
        email: Option<&str>,
    ) -> Result<Value> {
        self.ensure_mutations_allowed("redeem_invite_with_user")
            .await?;
        let inv = self.consume_invite_code_via_auth_service(code).await?;
        match (
            username.map(str::trim).filter(|s| !s.is_empty()),
            email.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            (Some(u), Some(e)) => {
                let remaining_uses = inv.max_uses.saturating_sub(inv.uses);
                Ok(json!({
                    "invite": inv,
                    "username": u,
                    "email": e,
                    "redeemed_at": chrono::Utc::now(),
                    "remaining_uses": remaining_uses,
                }))
            }
            _ => serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string())),
        }
    }

    #[cfg(feature = "horizon")]
    pub(super) async fn cp_horizon_next(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let kind = query
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let milestone = query
            .get("milestone")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let in_library_only = query
            .get("in_library")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let days = query.get("days").and_then(Value::as_u64).map(|d| d as u16);
        let q = query.get("q").and_then(Value::as_str).map(str::to_string);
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

        let (items, total) = self
            .horizon
            .list_next(kind, milestone, in_library_only, days, q, limit, offset)
            .await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "limit": limit,
            "offset": offset,
            "items": items,
        }))
    }

    #[cfg(feature = "horizon")]
    pub(super) async fn cp_horizon_recent(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        use monarr_db::horizon::HorizonRecentQuery;
        let q_struct = HorizonRecentQuery {
            kind: query
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            premiere_kind: query
                .get("premiere_kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genre: query
                .get("genre")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            network: query
                .get("network")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            in_library_only: query
                .get("in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hide_in_library: query
                .get("hide_in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            include_ignored: query
                .get("include_ignored")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            q: query.get("q").and_then(Value::as_str).map(str::to_string),
            sort: query
                .get("sort")
                .and_then(Value::as_str)
                .map(str::to_string),
            limit: query
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(48),
            offset: query
                .get("offset")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0),
        };
        let (items, total, networks, genres) = self.horizon.list_recent_additions(q_struct).await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "items": items,
            "available_networks": networks,
            "available_genres": genres,
        }))
    }

    #[cfg(feature = "horizon")]
    pub(super) async fn cp_horizon_premieres(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        use chrono::Datelike;
        use monarr_db::horizon::HorizonPremieresQuery;
        let now = chrono::Utc::now();
        let (year, month) = if let Some(m_str) = query.get("month").and_then(Value::as_str) {
            let parts: Vec<&str> = m_str.trim().split('-').collect();
            if parts.len() == 2 {
                let y = parts[0]
                    .parse::<i32>()
                    .map_err(|_| MonarrError::Parse(format!("invalid month '{m_str}'")))?;
                let m = parts[1]
                    .parse::<u32>()
                    .map_err(|_| MonarrError::Parse(format!("invalid month '{m_str}'")))?;
                (y, m)
            } else {
                (now.year(), now.month())
            }
        } else {
            (now.year(), now.month())
        };
        let pq = HorizonPremieresQuery {
            year,
            month,
            kind: query
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            milestone: query
                .get("milestone")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            network: query
                .get("network")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genre: query
                .get("genre")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            hide_in_library: query
                .get("hide_in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            sort: query
                .get("sort")
                .and_then(Value::as_str)
                .map(str::to_string),
            q: query.get("q").and_then(Value::as_str).map(str::to_string),
        };
        let view = self.horizon.list_monthly_premieres(pq).await?;
        serde_json::to_value(view).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    pub(super) async fn cp_horizon_track_title(&self, title_id: &str) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_track_title").await?;
        let t = self.horizon.get_title(title_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("horizon title '{title_id}' not found"))
        })?;
        if let Some(ref existing_cat) = t.catalog_item_id {
            return Ok(json!({
                "already_tracked": true,
                "title_id": t.id,
                "catalog_item_id": existing_cat,
            }));
        }
        let external_id = if t.kind == "tv" {
            t.tvdb_id
                .map(|id| format!("tvdb:{id}"))
                .or_else(|| t.imdb_id.as_ref().map(|id| format!("imdb:{id}")))
                .or_else(|| t.tmdb_id.map(|id| format!("tmdb:{id}")))
        } else {
            t.tmdb_id
                .map(|id| format!("tmdb:{id}"))
                .or_else(|| t.imdb_id.as_ref().map(|id| format!("imdb:{id}")))
        };
        let item = self
            .add_library_item(json!({
                "kind": t.kind,
                "title": t.title,
                "year": t.year,
                "external_id": external_id,
                "monitored": true,
            }))
            .await?;
        self.horizon.link_title_to_catalog(&t.id, &item.id).await?;
        Ok(json!({
            "tracked": true,
            "title_id": t.id,
            "catalog_item_id": item.id,
            "item": item,
        }))
    }

    #[cfg(feature = "racer")]
    pub(super) async fn cp_upsert_racer_filter(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("upsert_racer_filter").await?;
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing racer filter 'name'".into()))?
            .to_string();
        let filter_cfg: monarr_core::config::RacerFilterConfig =
            serde_json::from_value(body.get("filter").cloned().unwrap_or_else(|| body.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid racer filter config: {e}")))?;
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let priority = body
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0);
        let row = monarr_db::RacerFilterRow {
            id,
            name: name.clone(),
            enabled: filter_cfg.enabled,
            priority,
            filter_json: serde_json::to_value(&filter_cfg)
                .map_err(|e| MonarrError::Internal(e.to_string()))?,
            updated_at: chrono::Utc::now(),
        };
        self.db.upsert_racer_filter(&row).await?;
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
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    pub(super) async fn cp_youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channels_bulk_select")
            .await?;
        let channel_ids: Vec<String> = req
            .get("channel_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let download_enabled = req
            .get("download_enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| MonarrError::Parse("missing 'download_enabled' boolean".into()))?;
        let set_cutoff_if_empty = req
            .get("set_cutoff_if_empty")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.youtube
            .bulk_select_channels(&channel_ids, download_enabled, set_cutoff_if_empty)
            .await
    }

    #[cfg(feature = "media-feeds")]
    pub(super) async fn cp_youtube_grab_wanted(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_grab_wanted").await?;
        let catalog_item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        let node_id = req
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let video_url = req
            .get("video_url")
            .or_else(|| req.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'video_url'".into()))?;
        self.youtube
            .grab_wanted_video(catalog_item_id, node_id, video_url)
            .await
    }

    #[cfg(feature = "plex")]
    pub(super) async fn cp_plex_auth_pin_check(
        &self,
        pin_id: u64,
        apply: bool,
        server_url: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let auth = PlexAuthClient::new(None)?;
        let check = auth.check_pin(self.plex.client_id(), pin_id).await?;
        let mut applied = false;
        let mut chosen_url: Option<String> = None;
        if apply && check.authenticated {
            self.ensure_mutations_allowed("plex_auth_pin_apply").await?;
            if let Some(ref secret) = check.auth_token {
                let target_url = server_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| check.servers.iter().find_map(|s| s.recommended_url.clone()));
                let machine_id = check
                    .servers
                    .iter()
                    .find(|s| {
                        target_url.as_ref().is_some_and(|u| {
                            s.connections.iter().any(|c| &c.uri == u)
                                || s.recommended_url.as_ref() == Some(u)
                        })
                    })
                    .or_else(|| check.servers.first())
                    .map(|s| s.machine_id.clone());

                let hint = mask_secret_hint(secret.expose_secret());
                let (ciphertext, nonce) = self.vault.seal("plex.token", secret.expose_secret())?;
                self.db
                    .upsert_vault_secret(
                        "plex.token",
                        &ciphertext,
                        &nonce,
                        "Plex X-Plex-Token",
                        &hint,
                    )
                    .await?;

                let rt_snapshot = {
                    let mut cfg = self.config.write().await;
                    cfg.plex.enabled = true;
                    cfg.plex.token = Some(secret.clone());
                    if let Some(ref u) = target_url {
                        cfg.plex.url = Some(u.clone());
                    }
                    if let Some(ref mid) = machine_id {
                        cfg.plex.machine_id = Some(mid.clone());
                    }
                    self.plex.update_config(&cfg);
                    json!({
                        "enabled": cfg.plex.enabled,
                        "url": cfg.plex.url,
                        "machine_id": cfg.plex.machine_id,
                        "sections": cfg.plex.sections,
                        "path_mappings": cfg.plex.path_mappings,
                        "artwork_mode": cfg.plex.artwork_mode,
                        "defer_maintenance_during_streams": cfg.plex.defer_maintenance_during_streams,
                    })
                };
                let _ = self.db.set_kv("plex:runtime_config", &rt_snapshot).await;
                chosen_url = target_url;
                applied = true;
            }
        }
        Ok(json!({
            "authenticated": check.authenticated,
            "expires_at": check.expires_at,
            "servers": check.servers,
            "applied": applied,
            "applied_url": chosen_url,
        }))
    }

    #[cfg(feature = "plex")]
    pub(super) async fn cp_plex_library_enrichment(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let cfg = self.config.read().await.effective_plex_config();
        if cfg.artwork_mode.eq_ignore_ascii_case("off") && !cfg.enabled {
            return Ok(json!({ "artwork_mode": cfg.artwork_mode, "items": {} }));
        }
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();
        let cache = self.plex.artwork_cache();
        let mut map = serde_json::Map::new();
        for p in plex_items {
            let Some(cid) = p.catalog_item_id else {
                continue;
            };
            if !matches!(p.item_type.as_str(), "show" | "movie") {
                continue;
            }
            let signed_artwork_url = p
                .thumb_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|_| cache.sign_url(&cid));
            map.insert(
                cid,
                json!({
                    "matched": true,
                    "rating_key": p.rating_key,
                    "section_key": p.section_key,
                    "match_confidence": p.match_confidence,
                    "view_count": p.view_count,
                    "last_viewed_at": p.last_viewed_at,
                    "signed_artwork_url": signed_artwork_url,
                }),
            );
        }
        Ok(json!({
            "artwork_mode": cfg.artwork_mode,
            "items": Value::Object(map),
        }))
    }

    #[cfg(feature = "policy-sync")]
    pub(super) async fn cp_upsert_policy_config(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        self.ensure_mutations_allowed("upsert_policy_config")
            .await?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let row = monarr_scoring::PolicySyncConfigRow {
            id,
            name,
            kind,
            enabled: req.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            source_repo: req
                .get("source_repo")
                .and_then(Value::as_str)
                .unwrap_or("recyclarr/config-templates")
                .to_string(),
            source_branch: req
                .get("source_branch")
                .and_then(Value::as_str)
                .unwrap_or("master")
                .to_string(),
            delete_old_custom_formats: req
                .get("delete_old_custom_formats")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            replace_existing_custom_formats: req
                .get("replace_existing_custom_formats")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            quality_definition_type: req
                .get("quality_definition_type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            naming_preset_json: req
                .get("naming_preset_json")
                .cloned()
                .unwrap_or_else(|| json!({})),
            quality_profiles_json: req
                .get("quality_profiles_json")
                .cloned()
                .unwrap_or_else(|| json!([])),
            custom_formats_json: req
                .get("custom_formats_json")
                .cloned()
                .unwrap_or_else(|| json!([])),
            raw_yaml: req
                .get("raw_yaml")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            updated_at: chrono::Utc::now(),
        };
        self.recyclarr.upsert_policy_config(&row).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    pub(super) async fn cp_racer_upsert_filter(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_filter").await?;
        let mut fc: monarr_racer::AutobrrFilterConfig =
            serde_json::from_value(req.get("filter").cloned().unwrap_or_else(|| req.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid autobrr filter config: {e}")))?;
        if let Some(name) = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            fc.name = name.to_string();
        }
        if fc.name.trim().is_empty() {
            return Err(MonarrError::Parse("missing racer filter 'name'".into()));
        }
        if let Some(enabled) = req.get("enabled").and_then(Value::as_bool) {
            fc.enabled = enabled;
        }
        if let Some(prio) = req
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
        {
            fc.priority = prio;
        }
        monarr_racer::compile_filters(&[fc.clone()])?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .or(fc.id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let row = monarr_db::RacerFilterRow {
            id,
            name: fc.name.clone(),
            enabled: fc.enabled,
            priority: fc.priority,
            filter_json: serde_json::to_value(&fc)
                .map_err(|e| MonarrError::Internal(e.to_string()))?,
            updated_at: chrono::Utc::now(),
        };
        self.racer_store.upsert_filter(&row).await?;
        self.racer.reload_from_store().await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    pub(super) async fn cp_racer_test_filter(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        if let Some(action_id) = req
            .get("__probe_action_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self.probe_racer_action(action_id, &req).await;
        }
        if let Some(raw_line) = req.get("raw_line").and_then(Value::as_str) {
            let def_id = req
                .get("definition_id")
                .and_then(Value::as_str)
                .or_else(|| req.get("tracker").and_then(Value::as_str))
                .unwrap_or("generic");
            let net_cfg = monarr_core::config::IrcNetworkConfig {
                name: def_id.to_string(),
                tracker_preset: Some(def_id.to_string()),
                ..Default::default()
            };
            let ann =
                monarr_racer::parse_announce_for_network(&net_cfg, raw_line).ok_or_else(|| {
                    MonarrError::Parse("raw_line did not match announce format".into())
                })?;
            let res = self.racer.test_filters(&ann);
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let ann: monarr_racer::IrcAnnounce =
            serde_json::from_value(req.get("announce").cloned().unwrap_or(req))
                .map_err(|e| MonarrError::Parse(format!("invalid test announce payload: {e}")))?;
        let res = self.racer.test_filters(&ann);
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    pub(super) async fn cp_racer_replay_announce(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_replay_announce")
            .await?;
        let row = self
            .racer_store
            .get_announce(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("racer announce '{id}' not found")))?;
        let ann = monarr_racer::IrcAnnounce {
            tracker: row.tracker_key.clone(),
            title: row.title.clone(),
            download_url: row.download_locator.clone(),
            size_bytes: row.size_bytes,
            is_freeleech: row.is_freeleech,
            metadata: None,
        };
        let matched = self.racer.process_parsed_announce(
            &row.channel,
            &row.sender,
            monarr_racer::ParsedAnnounce {
                announce: ann,
                tracker_key: row.tracker_key,
                raw_secret_url: None,
            },
        );
        Ok(json!({
            "replayed_announce_id": id,
            "matched": matched.is_some(),
            "match": matched,
        }))
    }

    #[cfg(feature = "crossseed")]
    pub(super) async fn cp_crossseed_matches(&self, filter: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let status_filter = filter
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let mut parsed: monarr_crossseed::CrossSeedMatchFilter =
            serde_json::from_value(filter.clone()).unwrap_or_default();
        if parsed.limit == 0 {
            parsed.limit = 50;
        }
        if parsed.q.as_deref().is_none_or(|s| s.trim().is_empty()) {
            if let Some(ih) = filter
                .get("info_hash")
                .or_else(|| filter.get("infoHash"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parsed.q = Some(ih.to_string());
            }
        }
        if status_filter.as_deref() == Some("season_pack_candidate") {
            let (rows, total) = monarr_crossseed::list_crossseed_records(&self.db, &parsed).await?;
            let pack_rows: Vec<_> = rows
                .into_iter()
                .filter(|r| {
                    let parsed_ep = monarr_scoring::parse_episode_title(&r.candidate_name);
                    r.partial_match
                        || r.trigger_source.eq_ignore_ascii_case("season_pack")
                        || parsed_ep.full_season
                        || parsed_ep.is_multi_season
                })
                .collect();
            let mut candidates: Vec<Value> = pack_rows
                .iter()
                .filter_map(|r| serde_json::to_value(r).ok())
                .collect();
            if candidates.is_empty() {
                if let Ok(transfers) = self.transfers.list_transfers().await {
                    for t in transfers.into_iter().take(parsed.limit) {
                        let parsed_ep = monarr_scoring::parse_episode_title(&t.name);
                        if parsed_ep.full_season || parsed_ep.is_multi_season {
                            candidates.push(json!({
                                "info_hash": t.info_hash,
                                "name": t.name,
                                "size_bytes": t.total_bytes,
                                "category": t.category,
                                "state": format!("{:?}", t.state),
                                "trigger_source": "season_pack",
                            }));
                        }
                    }
                }
            }
            return Ok(json!({
                "total": total.max(candidates.len()),
                "count": candidates.len(),
                "matches": candidates,
            }));
        }
        let (rows, total) = monarr_crossseed::list_crossseed_records(&self.db, &parsed).await?;
        Ok(json!({ "total": total, "count": rows.len(), "matches": rows }))
    }

    #[cfg(feature = "crossseed")]
    pub(super) async fn cp_crossseed_webhook(&self, payload: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let inner = if payload.get("_auth_token").is_some() || payload.get("payload").is_some() {
            let (cs_secret, web_secret) = {
                let cfg = self.config.read().await;
                (
                    cfg.crossseed
                        .webhook_secret
                        .as_ref()
                        .map(|s| s.expose_secret().trim().to_string())
                        .filter(|s| !s.is_empty()),
                    cfg.web
                        .auth_token
                        .as_ref()
                        .map(|s| s.expose_secret().trim().to_string())
                        .filter(|s| !s.is_empty()),
                )
            };
            if cs_secret.is_some() || web_secret.is_some() {
                let supplied = payload
                    .get("_auth_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let matched_cs = cs_secret
                    .as_deref()
                    .is_some_and(|exp| constant_time_eq(supplied.as_bytes(), exp.as_bytes()));
                let matched_web = web_secret
                    .as_deref()
                    .is_some_and(|exp| constant_time_eq(supplied.as_bytes(), exp.as_bytes()));
                if !matched_cs && !matched_web {
                    return Err(MonarrError::Policy(
                        "unauthorized: invalid crossseed webhook auth token".into(),
                    ));
                }
            }
            payload.get("payload").cloned().unwrap_or(payload)
        } else {
            payload
        };
        let parsed: monarr_crossseed::CrossSeedWebhookPayload = serde_json::from_value(inner)
            .map_err(|e| MonarrError::Parse(format!("invalid crossseed webhook payload: {e}")))?;
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_webhook").await?;
        }
        let rep = monarr_crossseed::dispatch_webhook(&self.crossseed, parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    pub(super) async fn cp_crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool);
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_plan_season_pack")
                .await?;
        }
        let b64_opt = req
            .get("torrent_base64")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ih_opt = req
            .get("info_hash")
            .or_else(|| req.get("infoHash"))
            .or_else(|| req.get("hash"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_bytes: Vec<u8> = if let Some(b64) = b64_opt {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| MonarrError::Parse(format!("invalid torrent_base64: {e}")))?
        } else if let Some(ih) = ih_opt {
            let norm_ih = ih.to_ascii_lowercase();
            self.transfers.export_torrent(&norm_ih).await?
        } else {
            return Err(MonarrError::Parse(
                "provide 'torrent_base64' or 'info_hash'".into(),
            ));
        };
        let meta = monarr_crossseed::TorrentMetainfo::from_bytes(&raw_bytes)?;
        let plan = self
            .crossseed
            .evaluate_season_pack_migration(&meta, dry_run)
            .await?;
        serde_json::to_value(plan).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    pub(super) async fn cp_guardian_upsert_rule(&self, kind: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_upsert_rule")
            .await?;
        let store = self.guardian.store();
        let res = match kind.trim().to_ascii_lowercase().as_str() {
            "tracker" | "tracker_rule" => {
                let mut row: monarr_guardian::store::TrackerRuleRecord =
                    serde_json::from_value(req).map_err(|e| {
                        MonarrError::Parse(format!("invalid tracker rule payload: {e}"))
                    })?;
                if row.id.trim().is_empty() {
                    row.id = uuid::Uuid::new_v4().to_string();
                }
                row.updated_at = chrono::Utc::now();
                store.upsert_tracker_rule(&row).await?;
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            "share_limit" | "share_limit_rule" => {
                let mut row: monarr_guardian::store::ShareLimitRuleRecord =
                    serde_json::from_value(req).map_err(|e| {
                        MonarrError::Parse(format!("invalid share_limit rule payload: {e}"))
                    })?;
                if row.id.trim().is_empty() {
                    row.id = uuid::Uuid::new_v4().to_string();
                }
                row.updated_at = chrono::Utc::now();
                store.upsert_share_limit_rule(&row).await?;
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            "automation" | "automation_rule" => {
                let mut row: monarr_guardian::store::AutomationRuleRecord =
                    serde_json::from_value(req).map_err(|e| {
                        MonarrError::Parse(format!("invalid automation rule payload: {e}"))
                    })?;
                if row.id.trim().is_empty() {
                    row.id = uuid::Uuid::new_v4().to_string();
                }
                row.updated_at = chrono::Utc::now();
                store.upsert_automation_rule(&row).await?;
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown guardian rule kind '{other}' (expected tracker|share_limit|automation)"
                )));
            }
        };
        let _ = self.guardian.reload_rules_from_db().await?;
        Ok(res)
    }

    #[cfg(feature = "guardian")]
    pub(super) async fn cp_guardian_list_orphans(
        &self,
        state: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let limit = limit.clamp(1, 1000);
        let rows = self
            .guardian
            .list_orphans(state.as_deref(), limit, offset)
            .await?;
        let total = if offset == 0 && rows.len() < limit {
            rows.len()
        } else {
            self.guardian.count_orphans(state.as_deref()).await?
        };
        Ok(json!({
            "total": total,
            "limit": limit,
            "offset": offset,
            "items": rows,
        }))
    }

    #[cfg(feature = "requests")]
    pub(super) async fn cp_seerr_redeem_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_redeem_invite").await?;
        let code = req
            .get("code")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing invite 'code'".into()))?
            .to_string();
        let username = req
            .get("username")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'username'".into()))?
            .to_string();
        let plex = req
            .get("plex")
            .and_then(|v| {
                let plex_user_id = v
                    .get("plex_user_id")
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                let plex_username = v
                    .get("plex_username")
                    .and_then(Value::as_str)
                    .unwrap_or(&username)
                    .trim()
                    .to_string();
                Some(monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                    plex_user_id,
                    plex_username,
                    email: v
                        .get("email")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    thumb_url: v
                        .get("thumb_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    plex_token: v
                        .get("plex_token")
                        .and_then(Value::as_str)
                        .map(|s| SecretString::from(s.to_string())),
                })
            })
            .or_else(|| {
                let pid = req
                    .get("plex_user_id")
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                if pid.is_empty() {
                    return None;
                }
                let pname = req
                    .get("plex_username")
                    .and_then(Value::as_str)
                    .unwrap_or(&username)
                    .trim()
                    .to_string();
                Some(monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                    plex_user_id: pid,
                    plex_username: pname,
                    email: req
                        .get("email")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    thumb_url: req
                        .get("plex_thumb_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    plex_token: req
                        .get("plex_token")
                        .and_then(Value::as_str)
                        .map(|s| SecretString::from(s.to_string())),
                })
            });
        let input = monarr_arr::ops::seerr::auth::RedeemInviteInput {
            code,
            username,
            email: req
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            display_name: req
                .get("display_name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            password: req
                .get("password")
                .and_then(Value::as_str)
                .map(SecretString::from),
            plex,
            user_agent: None,
            ip_hint: None,
        };
        let (user, invite, sess) = self.auth_service.redeem_invite(input).await?;
        Ok(json!({
            "user": user,
            "invite": invite,
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
        }))
    }

    #[cfg(feature = "requests")]
    pub(super) async fn cp_seerr_add_issue_comment(
        &self,
        issue_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_add_issue_comment")
            .await?;
        let author_name = req
            .get("author_name")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        let body = req
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing comment 'body'".into()))?
            .to_string();
        let user_id = req
            .get("user_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let c = self
            .seerr
            .issues()
            .add_comment(monarr_arr::ops::seerr::issues::AddIssueCommentInput {
                issue_id: issue_id.to_string(),
                user_id,
                author_name,
                body,
            })
            .await?;
        serde_json::to_value(c).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        match self.plex.build_client() {
            Ok(_) => {
                let tx = RuntimePlexCollectionTransport {
                    plex: self.plex.clone(),
                };
                let rep = self
                    .kometa
                    .reconcile_rules_with_plex(&tx, rule_ids.as_deref(), None, Some(true), true)
                    .await?;
                let mut val =
                    serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("plex_configured".to_string(), json!(true));
                }
                Ok(val)
            }
            Err(MonarrError::Config(reason)) => {
                let rep = self
                    .kometa
                    .dry_run_local_preview(rule_ids.as_deref())
                    .await?;
                let mut val =
                    serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("plex_configured".to_string(), json!(false));
                    obj.insert(
                        "note".to_string(),
                        json!(format!(
                            "{reason}; showing local catalog rule preview without Plex section diff."
                        )),
                    );
                }
                Ok(val)
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_sync_plex(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool);
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("kometa_sync_plex").await?;
        }
        let rule_ids: Option<Vec<String>> =
            req.get("rule_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            });
        let section_key = req.get("section_key").and_then(Value::as_str);
        let force = req
            .get("force_during_streams")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let rep = self
            .kometa
            .reconcile_rules_with_plex(&tx, rule_ids.as_deref(), section_key, dry_run, force)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_overlay_preview(
        &self,
        item_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        if req.get("__fetch_original").and_then(Value::as_bool) == Some(true) {
            use base64::Engine;
            let pitem =
                self.db.list_plex_items(None).await?.into_iter().find(|p| {
                    p.catalog_item_id.as_deref() == Some(item_id) || p.rating_key == item_id
                });
            let rating_key = pitem
                .as_ref()
                .map(|p| p.rating_key.as_str())
                .unwrap_or(item_id);
            let states = monarr_arr::postops::kometa::db::list_kometa_overlay_states(
                &self.db,
                Some(rating_key),
            )
            .await
            .unwrap_or_default();
            let store = self.kometa.compositor().originals_store();
            let mut candidates: Vec<(String, &'static str)> = Vec::new();
            for st in states {
                if !st.original_rel_path.trim().is_empty() {
                    let ct = if st.original_rel_path.ends_with(".png") {
                        "image/png"
                    } else if st.original_rel_path.ends_with(".webp") {
                        "image/webp"
                    } else {
                        "image/jpeg"
                    };
                    candidates.push((st.original_rel_path, ct));
                }
            }
            for ct in ["image/jpeg", "image/png", "image/webp"] {
                candidates.push((
                    monarr_arr::postops::kometa::overlays::OverlayOriginalsStore::sanitized_rel_path(
                        rating_key, ct,
                    ),
                    ct,
                ));
            }
            for (rel_path, ct) in candidates {
                if let Ok(bytes) = store.read(&rel_path) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    return Ok(json!({
                        "item_id": item_id,
                        "rating_key": rating_key,
                        "rel_path": rel_path,
                        "content_type": ct,
                        "bytes": bytes.len(),
                        "image_base64": b64,
                        "jpeg_base64": b64,
                    }));
                }
            }
            return Err(MonarrError::NotFound(format!(
                "clean original poster not found for '{item_id}'"
            )));
        }
        let cat_item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let pitem = self
            .db
            .list_plex_items(None)
            .await?
            .into_iter()
            .find(|p| p.catalog_item_id.as_deref() == Some(item_id) || p.rating_key == item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("no plex item linked to '{item_id}'")))?;
        let thumb = pitem
            .thumb_path
            .as_deref()
            .ok_or_else(|| MonarrError::NotFound("plex item missing thumb_path".into()))?;
        let style: monarr_arr::postops::kometa::overlays::OverlayStyleConfig =
            serde_json::from_value(req).unwrap_or_default();
        let (src_bytes, _) = self
            .plex
            .fetch_overlay_source_poster(
                thumb,
                style.canvas_width.clamp(400, 1200),
                style.canvas_height.clamp(600, 1800),
            )
            .await?;
        let mi_map = monarr_arr::postops::kometa::db::load_item_mediainfo_map(&self.db).await?;
        let signals =
            monarr_arr::postops::kometa::overlays::OverlaySignals::from_item_and_mediainfo(
                &cat_item,
                mi_map.get(&cat_item.id),
            );
        let badges: Vec<String> = signals
            .active_badges(&style)
            .into_iter()
            .map(|b| b.text)
            .collect();
        let cache_key = format!(
            "preview:{}:{}",
            pitem.rating_key,
            monarr_arr::postops::kometa::overlays::compute_overlay_config_hash(&style)
        );
        let jpeg = self
            .kometa
            .compositor()
            .preview_poster(&cache_key, src_bytes, signals, style)
            .await?;
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        Ok(json!({
            "item_id": item_id,
            "rating_key": pitem.rating_key,
            "badges": badges,
            "content_type": "image/jpeg",
            "jpeg_base64": b64,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_overlay_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let dry_run = req
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| self.kometa.current_cfg().dry_run);
        if !dry_run {
            self.ensure_mutations_allowed("kometa_overlay_apply")
                .await?;
        }
        let eff_plex = self.config.read().await.effective_plex_config();
        let config_plex_ok = eff_plex
            .url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
            && eff_plex
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty());
        let plex_configured = config_plex_ok && self.plex.build_client().is_ok();

        let target_item = req
            .get("item_id")
            .or_else(|| req.get("catalog_item_id"))
            .and_then(Value::as_str);
        let target_rk = req.get("rating_key").and_then(Value::as_str);
        let style: monarr_arr::postops::kometa::overlays::OverlayStyleConfig = req
            .get("style")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let cat_map: std::collections::HashMap<String, CatalogItem> = self
            .db
            .list_catalog_items(None)
            .await?
            .into_iter()
            .map(|i| (i.id.clone(), i))
            .collect();
        let plex_items = self.db.list_plex_items(None).await?;
        let total_plex_items = plex_items.len();
        let mi_map = if plex_configured && total_plex_items > 0 {
            monarr_arr::postops::kometa::db::load_item_mediainfo_map(&self.db).await?
        } else {
            std::collections::HashMap::new()
        };

        let mut eligible_plex_items = 0usize;
        let mut results = Vec::new();
        for pitem in plex_items {
            if let Some(rk) = target_rk {
                if pitem.rating_key != rk {
                    continue;
                }
            }
            if let Some(cid_filter) = target_item {
                if pitem.catalog_item_id.as_deref() != Some(cid_filter)
                    && pitem.rating_key != cid_filter
                {
                    continue;
                }
            }
            let Some(cid) = pitem.catalog_item_id.as_deref() else {
                continue;
            };
            let Some(cat_item) = cat_map.get(cid) else {
                continue;
            };
            if cat_item.kind == MediaKind::ChannelFeed {
                continue;
            }
            eligible_plex_items += 1;
            if !plex_configured {
                continue;
            }
            let res = self
                .kometa
                .compositor()
                .apply_overlay_for_item(
                    &self.db,
                    &tx,
                    &pitem,
                    cat_item,
                    mi_map.get(cid),
                    &style,
                    dry_run,
                )
                .await?;
            results.push(res);
        }
        let applied = results.iter().filter(|r| r.uploaded).count();
        let skipped = results.iter().filter(|r| r.skipped_unchanged).count();
        let reason: Option<String> = if applied > 0 {
            None
        } else if !plex_configured {
            Some("Plex is not configured. Connect a Plex server in Settings → Media Servers before applying poster overlays.".to_string())
        } else if total_plex_items == 0 {
            Some("No Plex library items have been synced yet. Run a Plex library sync first so Monarr can match items to your catalog.".to_string())
        } else if eligible_plex_items == 0 {
            Some("No synced Plex items matched eligible library catalog entries (or the requested item filter).".to_string())
        } else if dry_run {
            let would_apply = results.iter().filter(|r| !r.skipped_unchanged).count();
            Some(format!(
                "Dry-run preview complete: {would_apply} item(s) would receive overlay updates and {skipped} already up-to-date (0 posters uploaded)."
            ))
        } else if skipped > 0 {
            Some(format!(
                "All {skipped} eligible Plex item(s) already have up-to-date overlays; 0 posters needed re-uploading."
            ))
        } else {
            Some("No poster overlays were applied.".to_string())
        };
        Ok(json!({
            "dry_run": dry_run,
            "plex_configured": plex_configured,
            "eligible_plex_items": eligible_plex_items,
            "applied": applied,
            "skipped": skipped,
            "count": results.len(),
            "reason": reason,
            "results": results,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_overlay_reset")
            .await?;
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let mut reverted = 0usize;
        if let Some(id_or_rk) = item_id {
            let plex_items = self.db.list_plex_items(None).await?;
            for p in plex_items {
                if (p.rating_key == id_or_rk || p.catalog_item_id.as_deref() == Some(id_or_rk))
                    && self
                        .kometa
                        .compositor()
                        .revert_overlay_for_item(&self.db, &tx, &p.rating_key, false)
                        .await?
                {
                    reverted += 1;
                }
            }
        } else {
            for st in
                monarr_arr::postops::kometa::db::list_kometa_overlay_states(&self.db, None).await?
            {
                if st.applied_hash.is_some()
                    && self
                        .kometa
                        .compositor()
                        .revert_overlay_for_item(&self.db, &tx, &st.plex_item_rating_key, false)
                        .await?
                {
                    reverted += 1;
                }
            }
        }
        Ok(json!({ "reverted": reverted }))
    }
}

#[cfg(feature = "requests")]
impl MonarrRuntime {
    pub(super) async fn consume_invite_code_via_auth_service(
        &self,
        code: &str,
    ) -> Result<monarr_arr::ops::seerr::auth::UserInviteRecord> {
        let trimmed = code.trim().to_string();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("invite code must not be empty".into()));
        }
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        let code_for_tx = trimmed.clone();
        let changed = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let updated = tx
                    .execute(
                        "UPDATE user_invites
                         SET uses = uses + 1
                         WHERE code = ?1
                           AND uses < max_uses
                           AND (expires_at IS NULL OR expires_at > ?2)",
                        monarr_db::rusqlite::params![code_for_tx, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(updated)
            })
            .await?;

        let existing = self.auth_service.get_invite_by_code(&trimmed).await?;
        if changed == 0 {
            return match existing {
                None => Err(MonarrError::NotFound(format!(
                    "invite code '{trimmed}' not found"
                ))),
                Some(inv) if inv.expires_at.is_some_and(|e| e <= now) => {
                    Err(MonarrError::Policy("invite code has expired".into()))
                }
                Some(_) => Err(MonarrError::Policy("invite code max uses exhausted".into())),
            };
        }
        existing.ok_or_else(|| MonarrError::NotFound(format!("invite code '{trimmed}' not found")))
    }
}

#[cfg(feature = "racer")]
impl MonarrRuntime {
    pub(crate) async fn reconcile_racer_networks(&self) -> Result<usize> {
        let nets = self.racer_store.list_networks().await?;
        let mut specs = Vec::new();
        for row in nets {
            if !row.enabled {
                continue;
            }
            let sec = if let Some(ref key) = row.vault_secret_key {
                self.open_vault_secret_opt(key).await.ok().flatten()
            } else {
                None
            };
            let inv_key = format!("irc.{}.invite_command", row.id);
            let inv = self.open_vault_secret_opt(&inv_key).await.ok().flatten();
            specs.push(monarr_racer::SupervisedNetworkSpec::from_row(
                &row, sec, inv,
            ));
        }
        let count = specs.len();
        self.racer_supervisor.reconcile(specs).await;
        Ok(count)
    }
}

#[cfg(feature = "racer")]
impl MonarrRuntime {
    pub(super) async fn probe_racer_action(&self, action_id: &str, req: &Value) -> Result<Value> {
        let row = self
            .racer_store
            .get_action(action_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("racer action '{action_id}' not found"))
            })?;
        let spec = monarr_racer::RacerActionSpec::from_row(&row)?;
        let started = std::time::Instant::now();
        match spec {
            monarr_racer::RacerActionSpec::Webhook {
                channel_ids,
                webhook_url,
                allow_private_url,
                ..
            } => {
                #[cfg(not(feature = "notifications"))]
                let _ = &channel_ids;
                if let Some(ref raw_url) = webhook_url {
                    let parsed =
                        monarr_kernel::http::validate_http_url(raw_url, allow_private_url)?;
                    let client = if allow_private_url {
                        self.http_pool.no_proxy()
                    } else {
                        self.http_pool.standard()
                    };
                    let probe_post = req
                        .get("probe_method")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.eq_ignore_ascii_case("post"));
                    let resp = if probe_post {
                        client
                            .post(parsed)
                            .json(&json!({ "monarr_probe": true, "action_id": row.id, "dry_run": true }))
                            .timeout(std::time::Duration::from_secs(6))
                            .send()
                            .await
                    } else {
                        client
                            .head(parsed)
                            .timeout(std::time::Duration::from_secs(6))
                            .send()
                            .await
                    }
                    .map_err(|e| MonarrError::Network(format!("webhook probe failed: {e}")))?;
                    let status = resp.status().as_u16();
                    let reachable = resp.status().is_success() || status == 405;
                    return Ok(json!({
                        "ok": reachable,
                        "action_id": row.id,
                        "action_type": row.action_type,
                        "ssrf_checked": true,
                        "allow_private_url": allow_private_url,
                        "url_redacted": monarr_core::redact_url_secrets(raw_url),
                        "status_code": status,
                        "reachable": reachable,
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }));
                }
                #[cfg(feature = "notifications")]
                {
                    let all_channels = self.notifiarr.list_db_channels().await.unwrap_or_default();
                    let matched: Vec<String> = if channel_ids.is_empty() {
                        all_channels
                            .iter()
                            .filter(|c| c.enabled)
                            .map(|c| c.id.clone())
                            .collect()
                    } else {
                        all_channels
                            .iter()
                            .filter(|c| {
                                channel_ids.contains(&c.id) || channel_ids.contains(&c.name)
                            })
                            .map(|c| c.id.clone())
                            .collect()
                    };
                    let mut notif = monarr_arr::ops::notifiarr::OutboundNotification::simple(
                        "racer_probe",
                        format!("Racer Probe: {}", row.name),
                        format!("Dry-run action probe for '{}'", row.id),
                    );
                    if !channel_ids.is_empty() {
                        notif.channel_ids = Some(channel_ids.clone());
                    }
                    let deliveries = self
                        .notifiarr
                        .dispatch_structured(notif, Some(true))
                        .await
                        .unwrap_or_default();
                    Ok(json!({
                        "ok": !matched.is_empty(),
                        "action_id": row.id,
                        "action_type": row.action_type,
                        "matched_channels": matched,
                        "dry_run_deliveries": deliveries.len(),
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }))
                }
                #[cfg(not(feature = "notifications"))]
                Ok(json!({
                    "ok": false,
                    "action_id": row.id,
                    "action_type": row.action_type,
                    "reason": "notifications module disabled",
                }))
            }
            monarr_racer::RacerActionSpec::ExternalArr {
                app_kind,
                base_url,
                vault_api_key,
                allow_private_url,
                ..
            } => {
                let probe_url = format!("{}/api/v3/system/status", base_url.trim_end_matches('/'));
                let parsed = monarr_kernel::http::validate_http_url(&probe_url, allow_private_url)?;
                let api_key = self
                    .open_vault_secret_opt(&vault_api_key)
                    .await
                    .ok()
                    .flatten();
                let client = if allow_private_url {
                    self.http_pool.no_proxy()
                } else {
                    self.http_pool.standard()
                };
                let mut builder = client
                    .get(parsed)
                    .timeout(std::time::Duration::from_secs(6));
                if let Some(ref key) = api_key {
                    builder = builder.header("X-Api-Key", key.expose_secret());
                }
                let resp = builder
                    .send()
                    .await
                    .map_err(|e| MonarrError::Network(format!("external_arr probe failed: {e}")))?;
                let status = resp.status().as_u16();
                Ok(json!({
                    "ok": resp.status().is_success(),
                    "action_id": row.id,
                    "action_type": row.action_type,
                    "app_kind": app_kind,
                    "ssrf_checked": true,
                    "secret_configured": api_key.is_some(),
                    "status_code": status,
                    "reachable": resp.status().is_success(),
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            monarr_racer::RacerActionSpec::CrossSeed {
                mode,
                webhook_url,
                allow_private_url,
                ..
            } => {
                if let Some(ref url) = webhook_url {
                    let parsed = monarr_kernel::http::validate_http_url(url, allow_private_url)?;
                    let client = if allow_private_url {
                        self.http_pool.no_proxy()
                    } else {
                        self.http_pool.standard()
                    };
                    let resp = client
                        .head(parsed)
                        .timeout(std::time::Duration::from_secs(6))
                        .send()
                        .await
                        .map_err(|e| {
                            MonarrError::Network(format!("crossseed webhook probe failed: {e}"))
                        })?;
                    let status = resp.status().as_u16();
                    let reachable = resp.status().is_success() || status == 405;
                    return Ok(json!({
                        "ok": reachable,
                        "action_id": row.id,
                        "action_type": row.action_type,
                        "mode": mode,
                        "ssrf_checked": true,
                        "status_code": status,
                        "reachable": reachable,
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }));
                }
                Ok(json!({
                    "ok": true,
                    "action_id": row.id,
                    "action_type": row.action_type,
                    "mode": mode,
                    "in_process": true,
                    "latency_ms": started.elapsed().as_millis() as u64,
                }))
            }
            monarr_racer::RacerActionSpec::TransferClient { backend_id, .. } => Ok(json!({
                "ok": true,
                "action_id": row.id,
                "action_type": row.action_type,
                "backend_id": backend_id,
                "dry_run": true,
                "latency_ms": started.elapsed().as_millis() as u64,
            })),
            monarr_racer::RacerActionSpec::InternalCatalog { target_catalog, .. } => Ok(json!({
                "ok": true,
                "action_id": row.id,
                "action_type": row.action_type,
                "target_catalog": target_catalog,
                "dry_run": true,
                "latency_ms": started.elapsed().as_millis() as u64,
            })),
        }
    }
}

#[cfg(feature = "requests")]
pub(super) fn map_discover_genre_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .split(',')
            .all(|part| !part.trim().is_empty() && part.trim().chars().all(|c| c.is_ascii_digit()))
    {
        return trimmed.to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "action" => "28",
        "adventure" => "12",
        "animation" => "16",
        "comedy" => "35",
        "crime" => "80",
        "documentary" => "99",
        "drama" => "18",
        "family" => "10751",
        "fantasy" => "14",
        "history" => "36",
        "horror" => "27",
        "music" => "10402",
        "mystery" => "9648",
        "romance" => "10749",
        "science fiction" | "sci-fi" => "878",
        "thriller" => "53",
        "war" => "10752",
        "western" => "37",
        _ => "",
    }
    .to_string()
}

#[cfg(feature = "requests")]
pub(super) type DiscoverEndpointPlan = (String, Vec<(String, String)>, Option<MediaKind>);

#[cfg(feature = "requests")]
pub(super) fn build_discover_tmdb_endpoint(
    params: &Value,
    mode: &str,
    kind: MediaKind,
    mt: &str,
    page: u64,
) -> Result<DiscoverEndpointPlan> {
    let query_str = params
        .get("query")
        .or_else(|| params.get("q"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut q_pairs = vec![("page".to_string(), page.to_string())];
    match mode {
        "genres" => Ok((
            format!("genre/{mt}/list"),
            vec![("language".to_string(), "en-US".to_string())],
            Some(kind),
        )),
        "detail" => {
            let tid = params
                .get("tmdb_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
                .ok_or_else(|| MonarrError::Parse("missing positive 'tmdb_id'".into()))?;
            Ok((
                format!("{mt}/{tid}"),
                vec![
                    ("language".to_string(), "en-US".to_string()),
                    ("append_to_response".to_string(), "external_ids".to_string()),
                ],
                Some(kind),
            ))
        }
        "recommendations" | "similar" => {
            let tid = params
                .get("tmdb_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
                .ok_or_else(|| MonarrError::Parse("missing positive 'tmdb_id'".into()))?;
            Ok((format!("{mt}/{tid}/{mode}"), q_pairs, Some(kind)))
        }
        "trending_all" => Ok(("trending/all/week".to_string(), q_pairs, None)),
        "trending" => Ok((format!("trending/{mt}/week"), q_pairs, Some(kind))),
        "upcoming_movies" => Ok((
            "movie/upcoming".to_string(),
            q_pairs,
            Some(MediaKind::Movie),
        )),
        "upcoming_tv" => Ok(("tv/on_the_air".to_string(), q_pairs, Some(MediaKind::Tv))),
        "search_multi" => {
            let q = query_str.ok_or_else(|| MonarrError::Parse("missing search query".into()))?;
            q_pairs.push(("query".to_string(), q.to_string()));
            q_pairs.push(("include_adult".to_string(), "false".to_string()));
            Ok(("search/multi".to_string(), q_pairs, None))
        }
        _ => {
            if let Some(q) = query_str {
                q_pairs.push(("query".to_string(), q.to_string()));
                q_pairs.push(("include_adult".to_string(), "false".to_string()));
                if let Some(yr) = params.get("year").and_then(Value::as_u64) {
                    let yk = if kind == MediaKind::Tv {
                        "first_air_date_year"
                    } else {
                        "primary_release_year"
                    };
                    q_pairs.push((yk.to_string(), yr.to_string()));
                }
                return Ok((format!("search/{mt}"), q_pairs, Some(kind)));
            }
            if params
                .get("trending")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Ok((format!("trending/{mt}/week"), q_pairs, Some(kind)));
            }
            if let Some(genre) = params
                .get("genre")
                .or_else(|| params.get("with_genres"))
                .and_then(|v| {
                    v.as_str()
                        .map(map_discover_genre_token)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty())
            {
                q_pairs.push(("with_genres".to_string(), genre));
            }
            if let Some(yr) = params.get("year").and_then(Value::as_u64) {
                let yk = if kind == MediaKind::Tv {
                    "first_air_date_year"
                } else {
                    "primary_release_year"
                };
                q_pairs.push((yk.to_string(), yr.to_string()));
            }
            if let Some(sort) = params
                .get("sort")
                .or_else(|| params.get("sort_by"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                q_pairs.push(("sort_by".to_string(), sort.to_string()));
            }
            Ok((format!("discover/{mt}"), q_pairs, Some(kind)))
        }
    }
}

#[cfg(feature = "requests")]
pub(super) fn parse_compat_seasons(raw: Option<&Value>) -> Option<Vec<i32>> {
    let v = raw?;
    if let Some(arr) = v.as_array() {
        let list: Vec<i32> = arr
            .iter()
            .filter_map(Value::as_i64)
            .filter_map(|n| i32::try_from(n).ok())
            .filter(|&n| n > 0)
            .collect();
        return if list.is_empty() { None } else { Some(list) };
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("all") {
            return None;
        }
        let list: Vec<i32> = t
            .split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .filter(|&n| n > 0)
            .collect();
        return if list.is_empty() { None } else { Some(list) };
    }
    None
}

#[cfg(feature = "requests")]
pub(super) struct DiscoverEnrichIndex<'a> {
    pub(super) cat_by_tmdb: std::collections::HashMap<(MediaKind, u64), &'a CatalogItem>,
    pub(super) cat_by_tvdb: std::collections::HashMap<(MediaKind, u64), &'a CatalogItem>,
    pub(super) plex_by_cat: std::collections::HashMap<&'a str, &'a monarr_db::plex::PlexItemRow>,
    pub(super) plex_by_tmdb:
        std::collections::HashMap<(MediaKind, u64), &'a monarr_db::plex::PlexItemRow>,
    pub(super) plex_by_tvdb:
        std::collections::HashMap<(MediaKind, u64), &'a monarr_db::plex::PlexItemRow>,
    pub(super) req_by_tmdb:
        std::collections::HashMap<(MediaKind, u64), Vec<&'a monarr_core::MediaRequestRecord>>,
}

#[cfg(feature = "requests")]
impl<'a> DiscoverEnrichIndex<'a> {
    pub(super) fn build(
        catalog: &'a [CatalogItem],
        plex_items: &'a [monarr_db::plex::PlexItemRow],
        requests: &'a [monarr_core::MediaRequestRecord],
    ) -> Self {
        let mut cat_by_tmdb = std::collections::HashMap::new();
        let mut cat_by_tvdb = std::collections::HashMap::new();
        for c in catalog {
            if let Some(tid) = c
                .metadata_json
                .get("tmdb_id")
                .and_then(Value::as_u64)
                .or_else(|| {
                    c.external_id
                        .as_deref()
                        .and_then(|s| s.strip_prefix("tmdb:"))
                        .and_then(|s| s.parse::<u64>().ok())
                })
            {
                cat_by_tmdb.entry((c.kind, tid)).or_insert(c);
            }
            if let Some(tid) = c
                .metadata_json
                .get("tvdb_id")
                .and_then(Value::as_u64)
                .or_else(|| {
                    c.external_id
                        .as_deref()
                        .and_then(|s| s.strip_prefix("tvdb:"))
                        .and_then(|s| s.parse::<u64>().ok())
                })
            {
                cat_by_tvdb.entry((c.kind, tid)).or_insert(c);
            }
        }

        let mut plex_by_cat = std::collections::HashMap::new();
        let mut plex_by_tmdb = std::collections::HashMap::new();
        let mut plex_by_tvdb = std::collections::HashMap::new();
        for p in plex_items {
            if !matches!(p.item_type.as_str(), "movie" | "show") {
                continue;
            }
            let pkind = if p.item_type == "show" {
                MediaKind::Tv
            } else {
                MediaKind::Movie
            };
            if let Some(cid) = p.catalog_item_id.as_deref() {
                plex_by_cat.entry(cid).or_insert(p);
            }
            for g in &p.guids {
                let lower = g.trim().to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("tmdb://") {
                    if let Some(id) = rest
                        .split(['?', '/'])
                        .next()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                    {
                        plex_by_tmdb.entry((pkind, id)).or_insert(p);
                    }
                } else if let Some(rest) = lower.strip_prefix("tvdb://") {
                    if let Some(id) = rest
                        .split(['?', '/'])
                        .next()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                    {
                        plex_by_tvdb.entry((pkind, id)).or_insert(p);
                    }
                }
            }
        }

        let mut req_by_tmdb: std::collections::HashMap<
            (MediaKind, u64),
            Vec<&'a monarr_core::MediaRequestRecord>,
        > = std::collections::HashMap::new();
        for r in requests {
            if let Some(tid) = r.tmdb_id {
                req_by_tmdb.entry((r.kind, tid)).or_default().push(r);
            }
        }

        Self {
            cat_by_tmdb,
            cat_by_tvdb,
            plex_by_cat,
            plex_by_tmdb,
            plex_by_tvdb,
            req_by_tmdb,
        }
    }

    pub(super) fn enrich_item(&self, item: &mut Value, kind: MediaKind) -> Option<String> {
        let tid = item.get("id").and_then(Value::as_u64);
        let tvdb = item
            .pointer("/external_ids/tvdb_id")
            .and_then(Value::as_u64);

        let cat_match = tid
            .and_then(|id| self.cat_by_tmdb.get(&(kind, id)).copied())
            .or_else(|| tvdb.and_then(|id| self.cat_by_tvdb.get(&(kind, id)).copied()));

        let plex_match = cat_match
            .and_then(|c| self.plex_by_cat.get(c.id.as_str()).copied())
            .or_else(|| tid.and_then(|id| self.plex_by_tmdb.get(&(kind, id)).copied()))
            .or_else(|| tvdb.and_then(|id| self.plex_by_tvdb.get(&(kind, id)).copied()));

        let reqs = tid
            .and_then(|id| self.req_by_tmdb.get(&(kind, id)))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let active_req = reqs
            .iter()
            .copied()
            .find(|r| !matches!(r.status.as_str(), "declined" | "failed"))
            .or_else(|| reqs.first().copied());

        let plex_rk = plex_match
            .map(|p| p.rating_key.clone())
            .or_else(|| active_req.and_then(|r| r.plex_rating_key.clone()));

        let tv_has_some_files = cat_match.is_some_and(|c| {
            kind == MediaKind::Tv
                && c.metadata_json
                    .get("episode_file_count")
                    .and_then(Value::as_u64)
                    .is_some_and(|f| f > 0)
        });

        let (availability, media_status_code) = if let Some(c) = cat_match {
            if c.status == "available" {
                ("available", 5i64)
            } else if c.status == "partial" || tv_has_some_files {
                ("partially_available", 4i64)
            } else if plex_match.is_some() && c.status != "wanted" {
                ("available", 5i64)
            } else {
                ("processing", 3i64)
            }
        } else if plex_match.is_some() {
            ("available", 5i64)
        } else if let Some(r) = active_req {
            match r.media_status.as_str() {
                "available" => ("available", 5),
                "partially_available" => ("partially_available", 4),
                "processing" => ("processing", 3),
                "pending" => ("pending", 2),
                _ => match r.status.as_str() {
                    "available" => ("available", 5),
                    "partially_available" => ("partially_available", 4),
                    "approved" | "processing" => ("processing", 3),
                    "pending" => ("pending", 2),
                    _ => ("not_requested", 1),
                },
            }
        } else {
            ("not_requested", 1)
        };

        let media_requests_json: Vec<Value> = reqs
            .iter()
            .filter(|r| matches!(r.status.as_str(), "pending" | "approved" | "processing"))
            .map(|r| {
                let st_code = if r.status == "pending" { 1 } else { 2 };
                let r_seasons: Vec<Value> = r
                    .season_numbers
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|&sn| json!({ "seasonNumber": sn }))
                    .collect();
                json!({
                    "id": r.id,
                    "status": st_code,
                    "seasons": r_seasons,
                })
            })
            .collect();

        let mut media_info = json!({
            "status": media_status_code,
            "requests": media_requests_json,
        });
        if let Some(ref rk) = plex_rk {
            media_info["ratingKey"] = json!(rk);
        }

        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        if let Some(obj) = item.as_object_mut() {
            obj.entry("media_type".to_string())
                .or_insert_with(|| json!(mt));
            if let Some(id) = tid {
                obj.entry("tmdb_id".to_string())
                    .or_insert_with(|| json!(id));
            }
            obj.insert("in_library".into(), json!(cat_match.is_some()));
            obj.insert("available_on_plex".into(), json!(plex_match.is_some()));
            obj.insert("availability_status".into(), json!(availability));
            if availability != "not_requested" {
                obj.insert("monarr_status".into(), json!(availability));
                obj.insert("availability".into(), json!(availability));
            }
            obj.insert(
                "catalog_item_id".into(),
                json!(cat_match.map(|c| c.id.clone())),
            );
            obj.insert("request_id".into(), json!(active_req.map(|r| r.id.clone())));
            obj.insert(
                "request_status".into(),
                json!(active_req.map(|r| r.status.clone())),
            );
            obj.insert("plex_rating_key".into(), json!(plex_rk));
            obj.insert("mediaInfo".into(), media_info);
        }
        cat_match.map(|c| c.id.clone())
    }
}

#[cfg(feature = "requests")]
pub(super) fn attach_tv_season_media_info(detail: &mut Value, nodes: &[monarr_core::CatalogNode]) {
    let mut by_season: std::collections::BTreeMap<i32, (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    for n in nodes {
        if n.node_kind != monarr_core::CatalogNodeKind::Episode {
            continue;
        }
        let Some(sn) = n.index_number.filter(|&s| s > 0) else {
            continue;
        };
        let entry = by_season.entry(sn).or_insert((0, 0, 0));
        entry.0 += 1;
        match n.status {
            monarr_core::NodeStatus::Available | monarr_core::NodeStatus::Upgradeable => {
                entry.1 += 1;
            }
            monarr_core::NodeStatus::Wanted
            | monarr_core::NodeStatus::Snatched
            | monarr_core::NodeStatus::Downloading
            | monarr_core::NodeStatus::Importing => {
                entry.2 += 1;
            }
            _ => {}
        }
    }
    let seasons_json: Vec<Value> = by_season
        .into_iter()
        .map(|(sn, (total, avail, wanted))| {
            let status_code = if total > 0 && avail >= total {
                5
            } else if avail > 0 {
                4
            } else if wanted > 0 {
                3
            } else {
                1
            };
            json!({
                "seasonNumber": sn,
                "status": status_code,
            })
        })
        .collect();
    if let Some(mi) = detail.get_mut("mediaInfo").and_then(Value::as_object_mut) {
        mi.insert("seasons".to_string(), Value::Array(seasons_json));
    }
}
