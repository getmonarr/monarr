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
            feature = "media-music",
            feature = "media-books",
            feature = "media-illustrated",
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
            feature = "media-music",
            feature = "media-books",
            feature = "media-illustrated",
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
        let requested = req
            .get("dry_run")
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| MonarrError::Parse("dry_run must be a boolean".into()))
            })
            .transpose()?;
        let (default_dry_run, codec) = {
            let cfg = self.config.read().await;
            (
                cfg.arr.transcode.dry_run,
                cfg.arr.transcode.target_codec.clone(),
            )
        };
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
                target_codec: codec,
                copy_on_write_required: row
                    .detail_json
                    .get("copy_on_write_required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                dry_run: row.dry_run,
                status: row.status,
            }
        } else {
            return Err(MonarrError::Parse(
                "execute_transcode_job requires either full TranscodeJob or 'job_id'".to_string(),
            ));
        };
        // An omitted override must respect a saved dry-run plan and current policy.
        let dry_run = requested.unwrap_or(default_dry_run || job.dry_run);
        // Only live conversions compete for FFmpeg. Keep one permit through
        // both probes, the encode and publication. The executor does not
        // re-enter admission and retains its atomic catalog and file checks.
        let _permit = if dry_run {
            None
        } else {
            self.ensure_mutations_allowed("execute_transcode_job")
                .await?;
            let permit = tokio::select! {
                biased;
                _ = self.core_cancel.cancelled() => {
                    return Err(MonarrError::Policy("transcode cancelled during shutdown".into()));
                }
                permit = self.admission.acquire_offline_transcode() => permit?,
            };
            // Policy and root access may have changed while playback ran.
            self.gate(ModuleId::Transcode)?;
            self.ensure_mutations_allowed("execute_transcode_job")
                .await?;
            Some(permit)
        };
        let (ffmpeg, ffprobe, roots) = {
            let cfg = self.config.read().await;
            if !dry_run && self.core_cancel.is_cancelled() {
                return Err(MonarrError::Policy(
                    "transcode cancelled during shutdown".into(),
                ));
            }
            if !dry_run && requested.is_none() && cfg.arr.transcode.dry_run {
                return Err(MonarrError::Policy(
                    "transcode dry-run policy changed while queued".into(),
                ));
            }
            let roots = cfg
                .storage
                .media_roots
                .iter()
                .chain(cfg.media.discovery_roots.iter())
                .chain([&cfg.media.tv_root, &cfg.media.movie_root])
                .filter(|p| !p.as_os_str().is_empty())
                .cloned()
                .collect::<Vec<_>>();
            (
                cfg.mediaserver.ffmpeg_bin.clone(),
                cfg.media.ffprobe_bin.clone(),
                roots,
            )
        };
        let outcome = self
            .tdarr
            .execute_transcode_job_with_tools(
                &job,
                ffmpeg.as_ref(),
                ffprobe.as_ref(),
                dry_run,
                Some(&roots),
            )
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
        self.ensure_mutations_allowed("run_integrity_check").await?;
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
        let (cfg_ffprobe, cfg_ffmpeg) = {
            let cfg = self.config.read().await;
            (
                cfg.media.ffprobe_bin.clone(),
                cfg.mediaserver.ffmpeg_bin.clone(),
            )
        };
        let ffprobe = if use_ffprobe {
            Some(std::path::Path::new(&cfg_ffprobe))
        } else {
            None
        };
        let ffmpeg = if use_ffprobe {
            Some(std::path::Path::new(&cfg_ffmpeg))
        } else {
            None
        };
        let rep = self
            .checkrr
            .scan_detailed_with_tools(
                Some(eff_limit),
                Some(eff_budget),
                ffprobe,
                ffmpeg,
                include_sha256,
            )
            .await?;
        let mut out =
            serde_json::to_value(&rep).map_err(|e| MonarrError::Internal(e.to_string()))?;

        let trigger_reacquire = {
            let cfg = self.config.read().await;
            cfg.arr.integrity.trigger_reacquire_on_corrupt
        };
        if use_ffprobe && include_sha256 && trigger_reacquire {
            let counts = self.dispatch_integrity_replacement_searches(&rep).await;
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "replacement_search_candidates".to_string(),
                    json!(counts.candidates),
                );
                obj.insert(
                    "replacement_searches_claimed".to_string(),
                    json!(counts.claimed),
                );
                obj.insert(
                    "replacement_searches_triggered".to_string(),
                    json!(counts.triggered),
                );
                obj.insert(
                    "replacement_searches_skipped".to_string(),
                    json!(counts.skipped),
                );
                obj.insert(
                    "replacement_searches_failed".to_string(),
                    json!(counts.failed),
                );
            }
        }
        Ok(out)
    }

    #[cfg(feature = "integrity")]
    async fn dispatch_integrity_replacement_searches(
        &self,
        rep: &monarr_arr::postops::checkrr::DetailedIntegrityScanReport,
    ) -> IntegrityReplacementSearchCounts {
        #[cfg(not(all(
            feature = "indexers",
            any(feature = "media-tv", feature = "media-movies")
        )))]
        {
            let _ = rep;
            IntegrityReplacementSearchCounts::default()
        }
        #[cfg(all(
            feature = "indexers",
            any(feature = "media-tv", feature = "media-movies")
        ))]
        {
            const MAX_REPLACEMENT_CANDIDATES: usize = 25;
            const MAX_REPLACEMENT_CLAIMS: usize = 5;

            let mut counts = IntegrityReplacementSearchCounts::default();
            if self.gate(ModuleId::Indexers).is_err()
                || self
                    .ensure_mutations_allowed("integrity_replacement_search")
                    .await
                    .is_err()
            {
                return counts;
            }

            let mut seen_file_ids = std::collections::HashSet::new();
            for entry in &rep.entries {
                if counts.candidates >= MAX_REPLACEMENT_CANDIDATES
                    || counts.claimed >= MAX_REPLACEMENT_CLAIMS
                {
                    break;
                }
                let res = &entry.result;
                if res.healthy {
                    continue;
                }
                if !seen_file_ids.insert(res.media_file_id.as_str()) {
                    continue;
                }
                match self
                    .checkrr
                    .is_replacement_search_eligible(&res.media_file_id)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => {
                        counts.failed += 1;
                        warn!(
                            media_file_id = %res.media_file_id,
                            "failed checking integrity replacement search eligibility"
                        );
                        continue;
                    }
                }
                counts.candidates += 1;

                // Resolve media kind and check module/mutation gates before any durable claim.
                let kind = match self.media.replacement_search_kind(&res.media_file_id).await {
                    Ok(Some(k)) => k,
                    Ok(None) => {
                        counts.skipped += 1;
                        continue;
                    }
                    Err(_) => {
                        counts.failed += 1;
                        warn!(
                            media_file_id = %res.media_file_id,
                            "failed resolving media kind for integrity replacement candidate"
                        );
                        continue;
                    }
                };
                if !matches!(kind, MediaKind::Tv | MediaKind::Movie)
                    || kind.catalog_module().and_then(|id| self.gate(id)).is_err()
                    || self
                        .ensure_mutations_allowed_for_kind(kind, "integrity_replacement_search")
                        .await
                        .is_err()
                {
                    counts.skipped += 1;
                    continue;
                }

                let catalog_item_id = match self
                    .checkrr
                    .claim_replacement_search(&res.media_file_id)
                    .await
                {
                    Ok(Some(id)) => id,
                    Ok(None) => {
                        counts.skipped += 1;
                        continue;
                    }
                    Err(_) => {
                        counts.failed += 1;
                        warn!(
                            media_file_id = %res.media_file_id,
                            "failed claiming durable integrity replacement search"
                        );
                        continue;
                    }
                };
                counts.claimed += 1;

                // Single gated search after durable claim; never retry on failure.
                match self
                    .media
                    .search_integrity_replacement(&res.media_file_id, &catalog_item_id)
                    .await
                {
                    Ok(true) => {
                        counts.triggered += 1;
                    }
                    Ok(false) => {
                        counts.skipped += 1;
                    }
                    Err(_) => {
                        counts.failed += 1;
                        warn!(
                            media_file_id = %res.media_file_id,
                            "integrity replacement search failed after durable claim"
                        );
                    }
                }
            }
            counts
        }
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
            if section_id == 0
                || (!cfg.plex.sections.is_empty() && !cfg.plex.sections.contains(&section_id))
            {
                return Err(MonarrError::Policy(
                    "Plex collection section is outside the configured scope".into(),
                ));
            }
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
        self.cp_submit_labeled_request(req, monarr_arr::ops::seerr::LabeledRequestQuota::Weekly)
            .await
    }

    #[cfg(feature = "requests")]
    pub(super) async fn cp_submit_labeled_request(
        &self,
        req: Value,
        quota: monarr_arr::ops::seerr::LabeledRequestQuota,
    ) -> Result<Value> {
        self.ensure_mutations_allowed("submit_request").await?;
        // The key is opaque client data. It only selects a replay and never a principal.
        const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;
        let idempotency_key = match req.get("idempotency_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(key))
                if !key.trim().is_empty() && key.len() <= MAX_IDEMPOTENCY_KEY_BYTES =>
            {
                Some(key.as_str())
            }
            Some(_) => {
                return Err(MonarrError::Parse(format!(
                    "'idempotency_key' must be a non-empty string of at most {MAX_IDEMPOTENCY_KEY_BYTES} bytes"
                )))
            }
        };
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
        let input = serde_json::from_value::<monarr_arr::ops::seerr::SubmitRichRequestInput>(json!({
            "kind": kind, "title": title, "external_id": external_id, "tmdb_id": req.get("tmdb_id"),
            "year": req.get("year"), "tvdb_id": req.get("tvdb_id"), "poster_url": req.get("poster_url"),
            "is_4k": req.get("is_4k").and_then(Value::as_bool).unwrap_or(false),
            "season_numbers": req.get("season_numbers").or_else(|| req.get("seasons")).filter(|s| s.as_str() != Some("all")),
        })).map_err(|e| MonarrError::Parse(format!("invalid media request: {e}")))?;
        let rec = self
            .seerr
            .submit_labeled_request_with_quota(&requested_by, input, idempotency_key, quota)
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
        let catalog_item_id =
            validate_watch_ident(req.get("catalog_item_id"), "catalog_item_id", false, false)?
                .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        let media_file_id =
            validate_watch_ident(req.get("media_file_id"), "media_file_id", false, false)?
                .unwrap_or("unknown");
        let profile_name =
            validate_watch_ident(req.get("profile_name"), "profile_name", true, false)?
                .unwrap_or("default");
        let event_id = validate_watch_ident(req.get("event_id"), "event_id", false, true)?;
        let server_id = validate_watch_ident(req.get("server_id"), "server_id", false, true)?;
        let position_secs = parse_watch_nonneg_secs(req.get("position_secs"), "position_secs")?;
        let duration_secs = parse_watch_nonneg_secs(req.get("duration_secs"), "duration_secs")?;
        let completed = match req.get("completed") {
            None | Some(Value::Null) => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| MonarrError::Parse("'completed' must be a boolean".into()))?,
        };
        let (watched_at, explicit_time) = match req.get("watched_at") {
            None | Some(Value::Null) => (chrono::Utc::now(), false),
            Some(v) => {
                let raw = v.as_str().ok_or_else(|| {
                    MonarrError::Parse("'watched_at' must be an RFC3339 string".into())
                })?;
                if raw.is_empty() || raw.trim() != raw || raw.chars().any(char::is_control) {
                    return Err(MonarrError::Parse(
                        "invalid 'watched_at' RFC3339 timestamp".into(),
                    ));
                }
                let parsed = chrono::DateTime::parse_from_rfc3339(raw).map_err(|_| {
                    MonarrError::Parse("invalid 'watched_at' RFC3339 timestamp".into())
                })?;
                (parsed.with_timezone(&chrono::Utc), true)
            }
        };
        let id = if let Some(eid) = event_id {
            watch_event_dedup_key(server_id.unwrap_or("local"), profile_name, eid)?
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let ev = monarr_core::WatchTelemetryEvent {
            id,
            catalog_item_id: catalog_item_id.to_string(),
            media_file_id: media_file_id.to_string(),
            profile_name: profile_name.to_string(),
            position_secs,
            duration_secs,
            completed,
            watched_at,
        };
        let (persisted, inserted) = self.db.record_local_watch_once(&ev, explicit_time).await?;
        if inserted {
            self.events
                .publish(monarr_core::MonarrEvent::WatchEventRecorded {
                    catalog_item_id: persisted.catalog_item_id.clone(),
                    media_file_id: persisted.media_file_id.clone(),
                    profile_name: persisted.profile_name.clone(),
                    completed: persisted.completed,
                    at: persisted.watched_at,
                });
        }
        serde_json::to_value(persisted).map_err(|e| MonarrError::Internal(e.to_string()))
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
        let plex_sync_completeness = {
            #[cfg(feature = "plex")]
            {
                let plex_configured = {
                    let cfg = self.config.read().await;
                    let eff = cfg.effective_plex_config();
                    eff.enabled
                        && eff.url.as_ref().is_some_and(|u| !u.trim().is_empty())
                        && eff
                            .token
                            .as_ref()
                            .is_some_and(|t| !t.expose_secret().trim().is_empty())
                };
                if self.gate(ModuleId::Plex).is_ok()
                    && plex_configured
                    && self.plex.history_complete()
                {
                    "complete"
                } else {
                    "unknown"
                }
            }
            #[cfg(not(feature = "plex"))]
            {
                "unknown"
            }
        };
        Ok(json!({
            "completeness": "unknown",
            "total_count": Value::Null,
            "count_scope": "observed_events",
            "plex_sync_completeness": plex_sync_completeness,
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
    pub(super) async fn cp_create_invite(&self, mut req: Value) -> Result<Value> {
        use monarr_arr::ops::seerr::auth::{
            CreateInviteInput, ExternalAuthProvider, InviteScope, UserRole,
        };
        self.ensure_mutations_allowed("create_invite").await?;
        let obj = req
            .as_object_mut()
            .ok_or_else(|| MonarrError::Parse("expected invite object".into()))?;
        for (alias, key) in [
            ("role", "assigned_role"),
            ("created_by", "created_by_label"),
        ] {
            if let Some(value) = obj.remove(alias) {
                if obj.get(key).is_some_and(|existing| existing != &value) {
                    return Err(MonarrError::Parse(format!("conflicting invite {key}")));
                }
                obj.insert(key.into(), value);
            }
        }
        obj.entry("created_by_label").or_insert(json!("admin"));
        let mut flat = serde_json::Map::new();
        for key in [
            "server_instance",
            "serverInstance",
            "serverId",
            "provider",
            "library_scopes",
            "libraryScopes",
            "allow_playback",
            "allowPlayback",
        ] {
            if let Some(value) = obj.remove(key) {
                flat.insert(key.into(), value);
            }
        }
        let raw_scope = match (obj.remove("scope"), flat.is_empty()) {
            (Some(_), false) => return Err(MonarrError::Parse("duplicate invite scope".into())),
            (Some(scope), true) => Some(scope),
            (None, false) => Some(Value::Object(flat)),
            (None, true) => None,
        };
        let mut input: CreateInviteInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid create invite payload: {e}")))?;
        if input.expiry_hours.is_none() {
            input.expiry_hours = Some(
                self.config
                    .read()
                    .await
                    .arr
                    .invites
                    .default_expiry_hours
                    .max(1),
            );
        }
        let inv = if let Some(raw) = raw_scope {
            if raw
                .as_object()
                .is_none_or(|map| map.is_empty() || map.values().any(Value::is_null))
            {
                return Err(MonarrError::Parse("invalid or empty invite scope".into()));
            }
            let scope: InviteScope = serde_json::from_value(raw)
                .map_err(|e| MonarrError::Parse(format!("invalid invite scope: {e}")))?;
            if scope.provider == Some(ExternalAuthProvider::Emby) {
                return Err(MonarrError::Policy(
                    "Emby invite verification is unavailable".into(),
                ));
            }
            if matches!(input.assigned_role, UserRole::Admin | UserRole::Manager)
                && !scope.allow_playback
            {
                return Err(MonarrError::Policy(
                    "invite role conflicts with playback restriction".into(),
                ));
            }
            if !scope.library_scopes.is_empty() && scope.allow_playback {
                return Err(MonarrError::Policy(
                    "library-specific playback cannot be granted by a global playback permission"
                        .into(),
                ));
            }
            self.auth_service.create_scoped_invite(input, scope).await?
        } else {
            self.auth_service.create_invite(input).await?
        };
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
        if self
            .db
            .get_catalog_item(catalog_item_id)
            .await?
            .is_some_and(|item| item.kind == MediaKind::Tv)
        {
            #[cfg(feature = "media-tv")]
            {
                let _dispatch = self.media.lock_item_dispatch(catalog_item_id).await;
                self.gate(ModuleId::MediaTv)?;
                self.ensure_tv_mutations_allowed("youtube_grab_wanted")
                    .await?;
                return self
                    .youtube
                    .grab_wanted_with_check(catalog_item_id, node_id, video_url, false, || {
                        self.check_youtube_episode_coverage(catalog_item_id, node_id, false)
                    })
                    .await;
            }
            #[cfg(not(feature = "media-tv"))]
            return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv));
        }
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
                    .or_else(|| check.servers.iter().find_map(|s| s.recommended_url.clone()))
                    .ok_or_else(|| {
                        MonarrError::Policy("no verified Plex server URL available to apply".into())
                    })?;
                let parsed_target = reqwest::Url::parse(&target_url).map_err(|_| {
                    MonarrError::Policy("selected server_url is not a valid URL".into())
                })?;
                if !matches!(parsed_target.scheme(), "http" | "https")
                    || !parsed_target.username().is_empty()
                    || parsed_target.password().is_some()
                    || parsed_target.query().is_some()
                    || parsed_target.fragment().is_some()
                {
                    return Err(MonarrError::Policy(
                        "selected server_url must be http(s) without credentials, query, or fragment"
                            .into(),
                    ));
                }
                monarr_kernel::validate_http_url_with_policy(
                    &target_url,
                    monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
                )
                .map_err(|e| MonarrError::Policy(format!("selected server_url rejected: {e}")))?;
                let norm_target = target_url.trim_end_matches('/');
                let matched_server = check
                    .servers
                    .iter()
                    .find(|s| {
                        s.connections.iter().any(|c| {
                            c.uri
                                .trim_end_matches('/')
                                .eq_ignore_ascii_case(norm_target)
                        }) || s.recommended_url.as_deref().is_some_and(|u| {
                            u.trim_end_matches('/').eq_ignore_ascii_case(norm_target)
                        })
                    })
                    .ok_or_else(|| {
                        MonarrError::Policy(
                            "selected server_url is not a verified connection for this Plex account"
                                .into(),
                        )
                    })?;
                let machine_id = Some(matched_server.machine_id.clone())
                    .filter(|m| !m.trim().is_empty())
                    .ok_or_else(|| {
                        MonarrError::Policy("verified Plex server is missing machine_id".into())
                    })?;
                let target_url = Some(norm_target.to_string());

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
                    cfg.plex.machine_id = Some(machine_id.clone());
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
        type PlexEnrichmentRow = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
            String,
        );
        let rows: Vec<PlexEnrichmentRow> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT p.catalog_item_id, p.rating_key, p.section_key, p.match_confidence,
                                p.thumb_path, p.view_count, p.last_viewed_at, c.kind
                         FROM plex_items p
                         JOIN catalog_items c ON c.id = p.catalog_item_id
                         WHERE p.catalog_item_id IS NOT NULL
                           AND p.item_type IN ('show', 'movie')
                           AND NOT monarr_restricted_kind(c.kind)
                         ORDER BY p.title ASC, p.rating_key ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mapped = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, String>(7)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for row in mapped {
                    out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await?;
        let cache = self.plex.artwork_cache();
        let mut map = serde_json::Map::new();
        for (
            cid,
            rating_key,
            section_key,
            match_confidence,
            thumb_path,
            view_count,
            last_viewed_raw,
            cat_kind,
        ) in rows
        {
            if MediaKind::parse(&cat_kind).is_none_or(MediaKind::is_restricted) {
                continue;
            }
            let signed_artwork_url = thumb_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|_| cache.sign_url(&cid));
            let last_viewed_at = last_viewed_raw
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&chrono::Utc));
            map.insert(
                cid,
                json!({
                    "matched": true,
                    "rating_key": rating_key,
                    "section_key": section_key,
                    "match_confidence": match_confidence,
                    "view_count": view_count,
                    "last_viewed_at": last_viewed_at,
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
        let identity = self.verify_invite_identity(&req).await?;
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
            plex: None,
            user_agent: None,
            ip_hint: None,
        };
        let (user, invite, sess) = if let Some(verified) = identity {
            self.auth_service
                .redeem_scoped_invite(
                    input,
                    Some(&verified.server_instance),
                    Some(verified.provider),
                    Some(&verified.remote_user_id),
                )
                .await?
        } else {
            self.auth_service.redeem_invite(input).await?
        };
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

    #[cfg(feature = "requests")]
    pub(super) async fn cp_seerr_add_own_issue_comment(
        &self,
        issue_id: &str,
        authenticated_user_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_add_own_issue_comment")
            .await?;
        let auth_uid = authenticated_user_id.trim();
        if auth_uid.is_empty() || auth_uid != authenticated_user_id {
            return Err(MonarrError::Policy("invalid authenticated user id".into()));
        }
        let user = self
            .auth_service
            .get_user_by_id(auth_uid)
            .await?
            .filter(|u| u.enabled)
            .ok_or_else(|| {
                MonarrError::Policy("authenticated user unavailable or disabled".into())
            })?;
        let body = req
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing comment 'body'".into()))?
            .to_string();
        let c = self
            .seerr
            .issues()
            .add_own_comment(
                monarr_arr::ops::seerr::issues::AddIssueCommentInput {
                    issue_id: issue_id.to_string(),
                    user_id: Some(user.id.clone()),
                    author_name: user.username.clone(),
                    body,
                },
                &user.id,
            )
            .await?;
        serde_json::to_value(c).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let mut preview = match self.plex.build_client() {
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
                val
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
                val
            }
            Err(e) => return Err(e),
        };
        let mut labels = std::collections::BTreeMap::new();
        let plex = preview["plex_configured"] == true;
        let items = self.db.list_catalog_items(None).await?;
        let titles: std::collections::HashMap<_, _> = items
            .into_iter()
            .filter(|i| !i.kind.is_restricted())
            .map(|i| (i.id, i.title))
            .collect();
        let links: std::collections::HashMap<_, _> = self
            .db
            .list_plex_items(None)
            .await?
            .into_iter()
            .filter_map(|p| Some((p.rating_key, p.catalog_item_id?)))
            .collect();
        for diff in preview["diffs"].as_array().into_iter().flatten() {
            for key in ["to_add", "to_remove", "unchanged", "unmatched_in_plex"] {
                for id in diff[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let cid = if plex && key != "unmatched_in_plex" {
                        links.get(id).map(String::as_str)
                    } else {
                        Some(id)
                    };
                    if let Some(title) = cid.and_then(|c| titles.get(c)) {
                        labels.insert(id.to_owned(), title.clone());
                    }
                }
            }
        }
        preview["title_labels"] = json!(labels);
        if let Some([id]) = rule_ids.as_deref() {
            let rule = monarr_arr::postops::kometa::db::get_kometa_rule(&self.db, id)
                .await?
                .ok_or_else(|| MonarrError::NotFound("Collection rule not found".into()))?;
            let scope = json!([rule, preview["diffs"], preview["missing_candidates"]]);
            preview["review_hash"] = json!(monarr_arr::postops::kometa::overlays::sha256_hex(
                scope.to_string().as_bytes()
            ));
        }
        Ok(preview)
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_sync_plex(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let ids = req
            .get("rule_ids")
            .cloned()
            .map(serde_json::from_value::<Vec<String>>)
            .transpose()
            .map_err(|_| MonarrError::Parse("Invalid collection selection".into()))?;
        if req.get("dry_run").and_then(Value::as_bool) != Some(false) {
            return self.cp_kometa_dry_run(ids).await;
        }
        self.ensure_mutations_allowed("kometa_sync_plex").await?;
        let Some([id]) = ids.as_deref() else {
            return Err(MonarrError::Policy(
                "Review one collection rule before syncing.".into(),
            ));
        };
        if req.get("section_key").is_some()
            || req.get("force_during_streams") == Some(&Value::Bool(true))
        {
            return Err(MonarrError::Policy("Only the reviewed rule's sections can be synced. Playback protections remain active.".into()));
        }
        let rule = monarr_arr::postops::kometa::db::get_kometa_rule(&self.db, id)
            .await?
            .filter(|r| r.enabled && r.rule_kind == "collection")
            .ok_or_else(|| MonarrError::Policy("Enable this collection before syncing.".into()))?;
        monarr_arr::postops::kometa::rules::validate_rule(&rule)?;
        let current = self.cp_kometa_dry_run(ids.clone()).await?;
        if current["plex_configured"] != true
            || current["diffs"].as_array().is_none_or(Vec::is_empty)
            || current["review_hash"].as_str().is_none()
            || req["review_hash"] != current["review_hash"]
            || current["missing_candidates"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            return Err(MonarrError::Policy("No current Plex preview, the membership changed or this rule requests additional titles. Review it again before syncing.".into()));
        }
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let rep = self
            .kometa
            .reconcile_rules_with_plex(&tx, ids.as_deref(), None, Some(false), false)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn ensure_kometa_original_catalog_allowed(&self, cid: &str, item_id: &str) -> Result<()> {
        let allowed = self
            .db
            .get_catalog_item(cid)
            .await?
            .is_some_and(|c| !c.kind.is_restricted() && c.kind != MediaKind::ChannelFeed);
        if !allowed {
            return Err(MonarrError::NotFound(format!(
                "clean original poster not found for '{item_id}'"
            )));
        }
        Ok(())
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    fn build_kometa_original_response(
        item_id: &str,
        rating_key: &str,
        rel_path: Option<&str>,
        bytes: &[u8],
    ) -> Result<Value> {
        use base64::Engine;
        let ct = monarr_storage::artwork::validate_image_magic(bytes).ok_or_else(|| {
            MonarrError::NotFound(format!("clean original poster not found for '{item_id}'"))
        })?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut resp = json!({
            "item_id": item_id,
            "rating_key": rating_key,
            "content_type": ct,
            "bytes": bytes.len(),
            "image_base64": b64,
            "jpeg_base64": b64,
        });
        if let Some(rel) = rel_path {
            resp["rel_path"] = json!(rel);
        }
        Ok(resp)
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_overlay_preview(
        &self,
        item_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        use base64::Engine;
        use monarr_arr::postops::kometa::{db, overlays};
        let original = req.get("__fetch_original").and_then(Value::as_bool) == Some(true);
        if original {
            let matching_plex: Vec<_> = self
                .db
                .list_plex_items(None)
                .await?
                .into_iter()
                .filter(|p| {
                    p.catalog_item_id.as_deref() == Some(item_id) || p.rating_key == item_id
                })
                .collect();
            for p in &matching_plex {
                if let Some(cid) = p.catalog_item_id.as_deref() {
                    self.ensure_kometa_original_catalog_allowed(cid, item_id)
                        .await?;
                }
            }
            if matching_plex.len() > 1 {
                return Err(MonarrError::Policy(
                    "Multiple Plex links. Resolve the duplicate before changing artwork.".into(),
                ));
            }
            let pitem = matching_plex.into_iter().next();
            if pitem.is_none() {
                self.ensure_kometa_original_catalog_allowed(item_id, item_id)
                    .await?;
            }
            let rating_key = pitem
                .as_ref()
                .map(|p| p.rating_key.as_str())
                .unwrap_or(item_id);
            let resolved_item_id = pitem
                .as_ref()
                .and_then(|p| p.catalog_item_id.as_deref())
                .unwrap_or(item_id);
            if let Some(st) = db::get_public_kometa_overlay_state(&self.db, rating_key).await? {
                if let Some(cid) = st.catalog_item_id.as_deref() {
                    self.ensure_kometa_original_catalog_allowed(cid, item_id)
                        .await?;
                }
                if let Some(ref p) = pitem {
                    if st.catalog_item_id != p.catalog_item_id
                        || st.plex_section_key != p.section_key
                    {
                        return Err(MonarrError::Policy("Backup identity changed".into()));
                    }
                }
                let bytes = self.kometa.compositor().verified_original(&st)?;
                return Self::build_kometa_original_response(
                    resolved_item_id,
                    rating_key,
                    None,
                    &bytes,
                );
            }

            let store = self.kometa.compositor().originals_store();
            let mut candidates: Vec<String> = Vec::new();
            for st in db::list_kometa_overlay_states(&self.db, Some(rating_key))
                .await
                .unwrap_or_default()
            {
                if let Some(cid) = st.catalog_item_id.as_deref() {
                    self.ensure_kometa_original_catalog_allowed(cid, item_id)
                        .await?;
                }
                if !st.original_rel_path.trim().is_empty() {
                    candidates.push(st.original_rel_path);
                }
            }
            let mut keys = vec![rating_key];
            if item_id != rating_key {
                keys.push(item_id);
            }
            for key in keys {
                for ct in ["image/jpeg", "image/png", "image/webp"] {
                    candidates.push(overlays::OverlayOriginalsStore::sanitized_rel_path(key, ct));
                }
            }
            for rel_path in candidates {
                if let Ok(bytes) = store.read(&rel_path) {
                    if let Ok(resp) = Self::build_kometa_original_response(
                        resolved_item_id,
                        rating_key,
                        Some(&rel_path),
                        &bytes,
                    ) {
                        return Ok(resp);
                    }
                }
            }
            return Err(MonarrError::NotFound(format!(
                "clean original poster not found for '{item_id}'"
            )));
        }

        let mut linked = self
            .db
            .list_plex_items(None)
            .await?
            .into_iter()
            .filter(|p| p.catalog_item_id.as_deref() == Some(item_id));
        let pitem = linked
            .next()
            .ok_or_else(|| MonarrError::NotFound("No linked poster in Plex".into()))?;
        if linked.next().is_some() {
            return Err(MonarrError::Policy(
                "Multiple Plex links. Resolve the duplicate before changing artwork.".into(),
            ));
        }
        let cid = pitem
            .catalog_item_id
            .as_deref()
            .ok_or_else(|| MonarrError::NotFound("No linked catalog title".into()))?;
        let cat = self
            .db
            .get_catalog_item(cid)
            .await?
            .filter(|c| !c.kind.is_restricted() && c.kind != MediaKind::ChannelFeed)
            .ok_or_else(|| MonarrError::NotFound("No eligible poster".into()))?;
        let backup = db::get_public_kometa_overlay_state(&self.db, &pitem.rating_key).await?;
        let clean = if let Some(st) = &backup {
            if st.catalog_item_id.as_deref() != Some(cid)
                || st.plex_section_key != pitem.section_key
            {
                return Err(MonarrError::Policy("Backup identity changed".into()));
            }
            let bytes = self.kometa.compositor().verified_original(st)?;
            Some(bytes)
        } else {
            None
        };
        let style = overlays::selected_style(req.get("style").unwrap_or(&req))?;
        let thumb = pitem
            .thumb_path
            .as_deref()
            .ok_or_else(|| MonarrError::NotFound("No current Plex poster".into()))?;
        let (current, _) = self
            .plex
            .fetch_overlay_source_poster(
                thumb,
                style.canvas_width.clamp(400, 1200),
                style.canvas_height.clamp(600, 1800),
            )
            .await?;
        let before_ct = monarr_storage::artwork::validate_image_magic(&current)
            .ok_or_else(|| MonarrError::Parse("Unexpected poster image format".into()))?;
        let before = base64::engine::general_purpose::STANDARD.encode(&current);
        let source = clean.unwrap_or(current);
        let media = db::load_item_mediainfo_map(&self.db).await?;
        let details = media.get(cid);
        let signals = overlays::OverlaySignals::from_item_and_mediainfo(&cat, details);
        let badges: Vec<_> = signals
            .active_badges(&style)
            .into_iter()
            .map(|b| b.text)
            .collect();
        if badges.is_empty() {
            return Err(MonarrError::Policy(
                "No matching metadata. Select other badges.".into(),
            ));
        }
        let fingerprint = overlays::compute_applied_overlay_hash(
            &overlays::sha256_hex(&source),
            &signals,
            &style,
            details.and_then(|d| d.mediainfo_fingerprint.as_deref()),
        );
        let jpeg = self
            .kometa
            .compositor()
            .preview_poster(&fingerprint, source, signals, style)
            .await?;
        Ok(
            json!({"item_id":cid,"title":cat.title,"rating_key":pitem.rating_key,"badges":badges,"review_hash":fingerprint,
            "backup_verified":backup.is_some(),"clean_content_type":before_ct,"clean_image_base64":before,
            "content_type":"image/jpeg","jpeg_base64":base64::engine::general_purpose::STANDARD.encode(jpeg)}),
        )
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_overlay_apply(&self, req: Value) -> Result<Value> {
        use monarr_arr::postops::kometa::{db, overlays};
        self.gate(ModuleId::Collections)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool) != Some(false);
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
        let reviewed_arr = req.get("reviewed").and_then(Value::as_array);
        if reviewed_arr.is_none_or(Vec::is_empty) {
            let target_item = req
                .get("item_id")
                .or_else(|| req.get("catalog_item_id"))
                .and_then(Value::as_str);
            let target_rk = req.get("rating_key").and_then(Value::as_str);
            let plex_items = self.db.list_plex_items(None).await?;
            let total_plex_items = plex_items.len();
            let mut eligible_plex_items = 0usize;
            if total_plex_items > 0 {
                let cat_map: std::collections::HashMap<String, CatalogItem> = self
                    .db
                    .list_catalog_items(None)
                    .await?
                    .into_iter()
                    .map(|i| (i.id.clone(), i))
                    .collect();
                for pitem in &plex_items {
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
                    if let Some(cat_item) = cat_map.get(cid) {
                        if !cat_item.kind.is_restricted() && cat_item.kind != MediaKind::ChannelFeed
                        {
                            eligible_plex_items += 1;
                        }
                    }
                }
            }
            if !plex_configured || eligible_plex_items == 0 {
                let reason = if !plex_configured {
                    "Plex is not configured. Connect a Plex server in Settings → Media Servers before applying poster overlays."
                } else if total_plex_items == 0 {
                    "No Plex library items have been synced yet. Run a Plex library sync first so Monarr can match items to your catalog."
                } else {
                    "No synced Plex items matched eligible library catalog entries (or the requested item filter)."
                };
                return Ok(json!({
                    "outcome": if dry_run { "preview" } else { "complete" },
                    "dry_run": dry_run,
                    "plex_configured": plex_configured,
                    "eligible_plex_items": eligible_plex_items,
                    "applied": 0,
                    "skipped": 0,
                    "count": 0,
                    "reason": reason,
                    "results": [],
                    "failures": [],
                }));
            }
        }
        let targets = reviewed_arr
            .filter(|v| !v.is_empty() && v.len() <= 100)
            .ok_or_else(|| MonarrError::Policy("Select and preview 1 to 100 posters.".into()))?;
        if targets.len() > 1 && req.get("bulk").and_then(Value::as_bool) != Some(true) {
            return Err(MonarrError::Policy(
                "Confirm bulk poster processing explicitly.".into(),
            ));
        }
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let media = db::load_item_mediainfo_map(&self.db).await?;
        let mut seen = std::collections::HashSet::new();
        let mut planned = Vec::new();
        // Preflight the full selection before the first write. Never infer a larger scope.
        for target in targets {
            let rk = target["rating_key"]
                .as_str()
                .ok_or_else(|| MonarrError::Parse("Missing poster identity".into()))?;
            let cid = target["item_id"]
                .as_str()
                .ok_or_else(|| MonarrError::Parse("Missing catalog identity".into()))?;
            if !seen.insert(rk)
                || req
                    .get("item_id")
                    .is_some_and(|id| id != cid || targets.len() != 1)
                || req
                    .get("rating_key")
                    .is_some_and(|id| id != rk || targets.len() != 1)
            {
                return Err(MonarrError::Policy(
                    "Duplicate or conflicting poster selection".into(),
                ));
            }
            let hash = target["review_hash"]
                .as_str()
                .ok_or_else(|| MonarrError::Parse("Preview this poster first.".into()))?;
            let style = overlays::selected_style(&target["style"])?;
            let item = self
                .db
                .get_catalog_item(cid)
                .await?
                .filter(|c| !c.kind.is_restricted() && c.kind != MediaKind::ChannelFeed)
                .ok_or_else(|| MonarrError::NotFound("Unknown or ineligible poster.".into()))?;
            let plex = self
                .db
                .get_plex_item_by_rating_key(rk)
                .await?
                .filter(|p| p.catalog_item_id.as_deref() == Some(cid))
                .ok_or_else(|| MonarrError::Policy("Plex link changed. Preview again.".into()))?;
            let check = self
                .kometa
                .compositor()
                .apply_overlay_for_item(&self.db, &tx, &plex, &item, media.get(cid), &style, true)
                .await?;
            if check.applied_hash != hash {
                return Err(MonarrError::Policy(
                    "Poster or badge data changed. Preview again.".into(),
                ));
            }
            planned.push((plex, item, style, hash, check));
        }
        let mut results = Vec::new();
        let mut failures = Vec::new();
        for (plex, item, style, hash, check) in planned {
            if dry_run {
                results.push(check);
                continue;
            }
            match self
                .kometa
                .compositor()
                .apply_reviewed_overlay(
                    &self.db,
                    &tx,
                    &plex,
                    &item,
                    media.get(&item.id),
                    &style,
                    false,
                    Some(hash),
                )
                .await
            {
                Ok(v) => results.push(v),
                Err(e) => failures.push(
                    json!({"item_id":item.id,"rating_key":plex.rating_key,"error":e.to_string()}),
                ),
            }
        }
        let applied = results.iter().filter(|r| r.uploaded).count();
        let skipped = results.iter().filter(|r| r.skipped_unchanged).count();
        let outcome = if dry_run {
            "preview"
        } else if failures.is_empty() {
            "complete"
        } else if applied > 0 {
            "partial"
        } else {
            "failed"
        };
        Ok(
            json!({"outcome":outcome,"dry_run":dry_run,"count":targets.len(),"applied":applied,"skipped":skipped,"results":results,"failures":failures}),
        )
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    pub(super) async fn cp_kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_overlay_reset")
            .await?;
        let rk = item_id
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Policy("Choose one verified backup to restore.".into()))?;
        let st = monarr_arr::postops::kometa::db::get_public_kometa_overlay_state(&self.db, rk)
            .await?
            .filter(|st| st.applied_hash.is_some())
            .ok_or_else(|| MonarrError::NotFound("Applied poster unavailable".into()))?;
        let plex = self
            .db
            .get_plex_item_by_rating_key(rk)
            .await?
            .ok_or_else(|| MonarrError::NotFound("Linked poster missing".into()))?;
        if st.catalog_item_id.is_none()
            || st.catalog_item_id != plex.catalog_item_id
            || st.plex_section_key != plex.section_key
        {
            return Err(MonarrError::Policy(
                "Backup no longer belongs to the selected title".into(),
            ));
        }
        self.kometa.compositor().verified_original(&st)?;
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let reverted = self
            .kometa
            .compositor()
            .revert_overlay_for_item(&self.db, &tx, rk, false)
            .await?;
        if !reverted {
            return Err(MonarrError::Policy("No poster was restored.".into()));
        }
        Ok(json!({"rating_key":rk,"reverted":1}))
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
                           AND (expires_at IS NULL OR expires_at > ?2)
                           AND NOT EXISTS (SELECT 1 FROM kv_settings
                               WHERE key='seerr:invite_scope:' || user_invites.id)",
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
                Some(inv) if inv.scope.is_some() => Err(MonarrError::Policy(
                    "scoped invite requires account redemption".into(),
                )),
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
                    let policy = if allow_private_url {
                        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata
                    } else {
                        monarr_kernel::IpScopePolicy::PublicOnly
                    };
                    let probe_post = req
                        .get("probe_method")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.eq_ignore_ascii_case("post"));
                    let method = if probe_post {
                        reqwest::Method::POST
                    } else {
                        reqwest::Method::HEAD
                    };
                    let action_id = row.id.clone();
                    let resp = monarr_kernel::http::send_with_ssrf_redirects_with_policy(
                        &self.http_pool,
                        method,
                        raw_url,
                        policy,
                        false,
                        5,
                        move |b, same_origin| {
                            let b = b.timeout(std::time::Duration::from_secs(6));
                            if probe_post && same_origin {
                                b.json(&json!({ "monarr_probe": true, "action_id": action_id, "dry_run": true }))
                            } else {
                                b
                            }
                        },
                    )
                    .await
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
                let policy = if allow_private_url {
                    monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata
                } else {
                    monarr_kernel::IpScopePolicy::PublicOnly
                };
                let api_key = self
                    .open_vault_secret_opt(&vault_api_key)
                    .await
                    .ok()
                    .flatten();
                let api_key_for_req = api_key.clone();
                let resp = monarr_kernel::http::send_with_ssrf_redirects_with_policy(
                    &self.http_pool,
                    reqwest::Method::GET,
                    &probe_url,
                    policy,
                    false,
                    5,
                    move |b, same_origin| {
                        let b = b.timeout(std::time::Duration::from_secs(6));
                        if same_origin {
                            if let Some(ref key) = api_key_for_req {
                                return b.header("X-Api-Key", key.expose_secret());
                            }
                        }
                        b
                    },
                )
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
                    let policy = if allow_private_url {
                        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata
                    } else {
                        monarr_kernel::IpScopePolicy::PublicOnly
                    };
                    let resp = monarr_kernel::http::send_with_ssrf_redirects_with_policy(
                        &self.http_pool,
                        reqwest::Method::HEAD,
                        url,
                        policy,
                        false,
                        5,
                        |b, _| b.timeout(std::time::Duration::from_secs(6)),
                    )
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
        "company_search" => {
            let q = query_str.ok_or_else(|| MonarrError::Parse("missing company query".into()))?;
            q_pairs.push(("query".to_string(), q.to_string()));
            Ok(("search/company".to_string(), q_pairs, None))
        }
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
            if let Some(studio) = params.get("studio").and_then(Value::as_str) {
                // TMDB uses a pipe for the union of production company credits.
                if !studio
                    .split('|')
                    .all(|id| id.parse::<u64>().is_ok_and(|n| n > 0))
                {
                    return Err(MonarrError::Parse("invalid studio id".into()));
                }
                q_pairs.push(("with_companies".to_string(), studio.to_string()));
                q_pairs.push(("include_adult".to_string(), "false".to_string()));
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

#[cfg(all(test, feature = "requests"))]
#[test]
fn studio_search_resolves_company_names_before_movie_discovery() {
    let plan = |params: &Value| {
        build_discover_tmdb_endpoint(params, "company_search", MediaKind::Movie, "movie", 2)
    };
    let (path, params, scope) = plan(&json!({"query":"  Warner Bros.  "})).unwrap();
    assert_eq!(path, "search/company");
    assert_eq!(scope, None);
    assert!(params.contains(&("query".into(), "Warner Bros.".into())));
    assert!(params.contains(&("page".into(), "2".into())));
    assert!(plan(&json!({})).is_err());
    assert!(plan(&json!({"query":"   "})).is_err());
}

#[cfg(all(test, feature = "requests"))]
#[test]
fn studio_search_uses_company_union_and_upstream_pages() {
    let (path, params, scope) = build_discover_tmdb_endpoint(
        &json!({"studio":"2|6125|3","year":2013}),
        "studio_search",
        MediaKind::Movie,
        "movie",
        2,
    )
    .unwrap();
    assert_eq!(path, "discover/movie");
    assert_eq!(scope, Some(MediaKind::Movie));
    for (key, value) in [
        ("with_companies", "2|6125|3"),
        ("page", "2"),
        ("primary_release_year", "2013"),
        ("include_adult", "false"),
    ] {
        assert!(params.contains(&(key.into(), value.into())));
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

#[cfg(feature = "integrity")]
#[derive(Debug, Default, Clone, Copy)]
struct IntegrityReplacementSearchCounts {
    candidates: usize,
    claimed: usize,
    triggered: usize,
    skipped: usize,
    failed: usize,
}

#[cfg(all(test, feature = "integrity"))]
mod integrity_replacement_tests {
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
    async fn detailed_integrity_check_omits_replacement_counts_unless_opted_in() {
        let tmp = TempDirGuard::new("monarr-integrity-no-optin");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.integrity = true;
        cfg.arr.integrity.trigger_reacquire_on_corrupt = false;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let val = rt
            .cp_run_integrity_check_detailed(Some(5), Some(1000), true, true)
            .await
            .expect("detailed scan");
        assert!(val.get("report").is_some());
        assert!(val.get("entries").is_some());
        assert!(val.get("replacement_searches_triggered").is_none());

        rt.config
            .write()
            .await
            .arr
            .integrity
            .trigger_reacquire_on_corrupt = true;
        let without_probe = rt
            .cp_run_integrity_check_detailed(Some(5), Some(1000), false, true)
            .await
            .expect("detailed scan without ffprobe");
        assert!(without_probe
            .get("replacement_searches_triggered")
            .is_none());

        let without_sha = rt
            .cp_run_integrity_check_detailed(Some(5), Some(1000), true, false)
            .await
            .expect("detailed scan without sha256");
        assert!(without_sha.get("replacement_searches_triggered").is_none());
    }

    #[tokio::test]
    async fn detailed_integrity_check_respects_mutation_lock_and_disabled_indexers() {
        let tmp = TempDirGuard::new("monarr-integrity-gated");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = true;
        cfg.modules.integrity = true;
        cfg.modules.indexers = false;
        cfg.arr.integrity.trigger_reacquire_on_corrupt = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let val = rt
            .cp_run_integrity_check_detailed(Some(5), Some(1000), true, true)
            .await
            .expect("detailed scan while gated");
        assert!(val.get("report").is_some());
        assert!(val.get("entries").is_some());
        assert_eq!(val["replacement_search_candidates"], json!(0));
        assert_eq!(val["replacement_searches_claimed"], json!(0));
        assert_eq!(val["replacement_searches_triggered"], json!(0));
        assert_eq!(val["replacement_searches_skipped"], json!(0));
        assert_eq!(val["replacement_searches_failed"], json!(0));
    }

    #[cfg(all(
        feature = "indexers",
        any(feature = "media-tv", feature = "media-movies")
    ))]
    #[tokio::test]
    async fn replacement_dispatch_uses_eligibility_even_when_prior_cheap_scan_masked_reacquire() {
        let tmp = TempDirGuard::new("monarr-integrity-prior-cheap-scan");
        let target = tmp.0.join("corrupt.mkv");
        std::fs::write(&target, b"not-a-valid-mkv-container").expect("write corrupt mkv");
        let meta = std::fs::metadata(&target).expect("metadata");
        let (dev, ino, size_bytes) = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino(), meta.len())
            }
            #[cfg(not(unix))]
            {
                (0, 0, meta.len())
            }
        };

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.integrity = true;
        cfg.modules.indexers = true;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = true;
        cfg.media.movie_root = tmp.0.clone();
        cfg.media.tv_root = tmp.0.clone();
        cfg.arr.integrity.trigger_reacquire_on_corrupt = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        #[cfg(feature = "media-movies")]
        let kind = MediaKind::Movie;
        #[cfg(all(not(feature = "media-movies"), feature = "media-tv"))]
        let kind = MediaKind::Tv;

        let now = chrono::Utc::now();
        let item = CatalogItem {
            id: "cat-integrity-1".to_string(),
            kind,
            title: "Corrupt Test".to_string(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.clone(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_item(&item)
            .await
            .expect("upsert catalog item");
        rt.db
            .insert_media_file(&monarr_db::MediaFileEntry {
                id: "mf-integrity-1".to_string(),
                catalog_item_id: item.id.clone(),
                path: target,
                size_bytes,
                dev,
                ino,
                quality_label: "WEB-1080p".to_string(),
                score: 1000,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .expect("insert media file");

        rt.checkrr
            .scan_bounded(Some(10), Some(1000))
            .await
            .expect("cheap scan 1");
        let cheap2 = rt
            .checkrr
            .scan_bounded(Some(10), Some(1000))
            .await
            .expect("cheap scan 2");
        assert!(cheap2.results[0].reacquire_recommended);

        rt.checkrr
            .scan_detailed(Some(10), Some(1000), None, true)
            .await
            .expect("detailed scan 1");
        let detailed2 = rt
            .checkrr
            .scan_detailed(Some(10), Some(1000), None, true)
            .await
            .expect("detailed scan 2");
        assert!(!detailed2.entries[0].result.healthy);
        assert!(!detailed2.entries[0].result.reacquire_recommended);
        assert!(rt
            .checkrr
            .is_replacement_search_eligible("mf-integrity-1")
            .await
            .expect("eligibility check"));

        let counts = rt.dispatch_integrity_replacement_searches(&detailed2).await;
        assert_eq!(counts.candidates, 1);
        assert_eq!(counts.claimed, 1);
        assert_eq!(counts.triggered + counts.skipped + counts.failed, 1);

        let replay = rt.dispatch_integrity_replacement_searches(&detailed2).await;
        assert_eq!(replay.candidates, 0);
        assert_eq!(replay.claimed, 0);
        assert_eq!(replay.triggered, 0);
        assert_eq!(replay.skipped, 0);
        assert_eq!(replay.failed, 0);
    }
}

const MAX_WATCH_IDENT_BYTES: usize = 256;

fn validate_watch_ident<'a>(
    val: Option<&'a Value>,
    field: &str,
    allow_spaces: bool,
    strict_id: bool,
) -> Result<Option<&'a str>> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let s = v
        .as_str()
        .ok_or_else(|| MonarrError::Parse(format!("'{field}' must be a string")))?;
    let invalid_strict = strict_id && s.contains(['?', '&', '=', '@', '#']);
    if s.is_empty()
        || s.len() > MAX_WATCH_IDENT_BYTES
        || s.trim() != s
        || s.chars().any(char::is_control)
        || (!allow_spaces && s.chars().any(char::is_whitespace))
        || s.contains(['/', '\\'])
        || matches!(s, "." | "..")
        || s.contains("..")
        || invalid_strict
    {
        return Err(MonarrError::Parse(format!("invalid '{field}'")));
    }
    Ok(Some(s))
}

fn parse_watch_nonneg_secs(val: Option<&Value>, field: &str) -> Result<f64> {
    let Some(v) = val else {
        return Ok(0.0);
    };
    if v.is_null() {
        return Ok(0.0);
    }
    let n = v
        .as_f64()
        .ok_or_else(|| MonarrError::Parse(format!("'{field}' must be a finite number")))?;
    if !n.is_finite() || n < 0.0 {
        return Err(MonarrError::Parse(format!(
            "'{field}' must be a finite non-negative number"
        )));
    }
    Ok(n)
}

fn watch_event_dedup_key(server: &str, profile: &str, event_id: &str) -> Result<String> {
    let encoded = serde_json::to_vec(&("monarr/admin/telemetry/v1", server, profile, event_id))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &encoded);
    Ok(hex::encode(digest.as_ref()))
}

#[cfg(test)]
mod watch_telemetry_tests {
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

    #[test]
    fn record_watch_event_replays_id_without_duplicate_publish_and_isolates_servers() {
        let tmp = TempDirGuard::new("monarr-watch-replay");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        let cfg_reopen = cfg.clone();

        // Phase 1 runs in its own Tokio runtime scope so `rt.shutdown(...).await`,
        // dropping all runtime/event handles, and dropping the Tokio runtime itself
        // fully release background tasks and the exclusive SQLite lock before reopen.
        let first = {
            let tokio_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build phase 1 tokio runtime");
            tokio_rt.block_on(async {
                let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

                let fixture_path = tmp.0.join("watch-test.mkv");
                std::fs::write(&fixture_path, b"watch-test-fixture")
                    .expect("write fixture media file");
                let fixture_meta =
                    std::fs::metadata(&fixture_path).expect("stat fixture media file");

                let now = chrono::Utc::now();
                let item = monarr_core::CatalogItem {
                    id: "cat-watch-1".to_string(),
                    kind: MediaKind::Movie,
                    title: "Watch Test".to_string(),
                    year: Some(2025),
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".to_string(),
                    root_path: tmp.0.clone(),
                    status: "available".to_string(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                };
                let mut mf =
                    monarr_db::MediaFileEntry::discovered(&item.id, fixture_path, &fixture_meta);
                mf.id = "mf-1".to_string();
                rt.db
                    .register_verified_media(&[item], vec![mf])
                    .await
                    .expect("register verified watch fixture");

                let mut rx = rt.events.subscribe();

                let first = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                        "media_file_id": "mf-1",
                        "profile_name": "alice",
                        "position_secs": 120.0,
                        "duration_secs": 600.0,
                        "completed": false,
                        "event_id": "evt-1",
                        "server_id": "srv-alpha",
                        "watched_at": "2026-01-15T10:00:00Z",
                    }))
                    .await
                    .expect("record first event");

                let expected_alpha_id =
                    watch_event_dedup_key("srv-alpha", "alice", "evt-1").expect("alpha key");
                assert_eq!(first["id"], json!(expected_alpha_id));
                assert_eq!(first["catalog_item_id"], json!("cat-watch-1"));
                assert_eq!(first["media_file_id"], json!("mf-1"));
                assert_eq!(first["profile_name"], json!("alice"));
                assert_eq!(first["position_secs"], json!(120.0));
                assert_eq!(first["duration_secs"], json!(600.0));
                assert_eq!(first["completed"], json!(false));
                assert!(first.get("server_id").is_none());
                assert!(first.get("event_id").is_none());
                assert!(first.get("inserted").is_none());
                assert!(matches!(
                    rx.try_recv(),
                    Ok(monarr_core::MonarrEvent::WatchEventRecorded {
                        ref catalog_item_id,
                        ref profile_name,
                        completed: false,
                        ..
                    }) if catalog_item_id == "cat-watch-1" && profile_name == "alice"
                ));

                let replay = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                        "media_file_id": "mf-1",
                        "profile_name": "alice",
                        "position_secs": 120.0,
                        "duration_secs": 600.0,
                        "completed": false,
                        "event_id": "evt-1",
                        "server_id": "srv-alpha",
                        "watched_at": "2026-01-15T10:00:00Z",
                    }))
                    .await
                    .expect("replay event");
                assert_eq!(replay, first);
                assert!(matches!(
                    rx.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));

                let mismatch_err = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                        "media_file_id": "mf-1",
                        "profile_name": "alice",
                        "position_secs": 599.0,
                        "duration_secs": 600.0,
                        "completed": true,
                        "event_id": "evt-1",
                        "server_id": "srv-alpha",
                        "watched_at": "2026-01-15T11:00:00Z",
                    }))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(mismatch_err, MonarrError::Policy(_)),
                    "unexpected: {mismatch_err:?}"
                );
                assert!(matches!(
                    rx.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));

                let beta = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                        "media_file_id": "mf-1",
                        "profile_name": "alice",
                        "position_secs": 30.0,
                        "duration_secs": 600.0,
                        "completed": false,
                        "event_id": "evt-1",
                        "server_id": "srv-beta",
                        "watched_at": "2026-01-15T10:05:00Z",
                    }))
                    .await
                    .expect("record equal id on distinct server");
                assert_ne!(beta["id"], first["id"]);
                assert!(matches!(
                    rx.try_recv(),
                    Ok(monarr_core::MonarrEvent::WatchEventRecorded { .. })
                ));

                let local = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                        "media_file_id": "mf-1",
                        "profile_name": "alice",
                        "event_id": "evt-1",
                    }))
                    .await
                    .expect("record equal id on local server");
                assert_ne!(local["id"], first["id"]);
                assert_ne!(local["id"], beta["id"]);
                assert!(matches!(
                    rx.try_recv(),
                    Ok(monarr_core::MonarrEvent::WatchEventRecorded { .. })
                ));

                let uuid_1 = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                    }))
                    .await
                    .expect("record without event_id 1");
                let uuid_2 = rt
                    .cp_record_watch_event(json!({
                        "catalog_item_id": "cat-watch-1",
                    }))
                    .await
                    .expect("record without event_id 2");
                assert_ne!(uuid_1["id"], uuid_2["id"]);

                drop(rx);
                rt.shutdown(std::time::Duration::from_secs(5)).await;
                drop(rt);
                first
            })
        };

        let tokio_rt_reopen = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build phase 2 tokio runtime");
        tokio_rt_reopen.block_on(async {
            let rt_restarted = MonarrRuntime::build(cfg_reopen)
                .await
                .expect("rebuild runtime after restart");
            let mut rx_restarted = rt_restarted.events.subscribe();

            let restarted_replay = rt_restarted
                .cp_record_watch_event(json!({
                    "catalog_item_id": "cat-watch-1",
                    "media_file_id": "mf-1",
                    "profile_name": "alice",
                    "position_secs": 120.0,
                    "duration_secs": 600.0,
                    "completed": false,
                    "event_id": "evt-1",
                    "server_id": "srv-alpha",
                    "watched_at": "2026-01-15T10:00:00Z",
                }))
                .await
                .expect("replay event after restart");
            assert_eq!(restarted_replay, first);
            assert!(matches!(
                rx_restarted.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));

            let restarted_mismatch = rt_restarted
                .cp_record_watch_event(json!({
                    "catalog_item_id": "cat-watch-1",
                    "media_file_id": "mf-1",
                    "profile_name": "alice",
                    "position_secs": 599.0,
                    "duration_secs": 600.0,
                    "completed": true,
                    "event_id": "evt-1",
                    "server_id": "srv-alpha",
                    "watched_at": "2026-01-15T11:00:00Z",
                }))
                .await
                .unwrap_err();
            assert!(
                matches!(restarted_mismatch, MonarrError::Policy(_)),
                "unexpected: {restarted_mismatch:?}"
            );
            assert!(matches!(
                rx_restarted.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));

            drop(rx_restarted);
            rt_restarted
                .shutdown(std::time::Duration::from_secs(5))
                .await;
            drop(rt_restarted);
        });
    }

    #[tokio::test]
    async fn record_watch_event_rejects_unlinked_or_missing_media_file() {
        let tmp = TempDirGuard::new("monarr-watch-linked-file");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let path_a = tmp.0.join("watch-a.mkv");
        let path_b = tmp.0.join("watch-b.mkv");
        std::fs::write(&path_a, b"fixture-a").expect("write fixture a");
        std::fs::write(&path_b, b"fixture-b").expect("write fixture b");
        let meta_a = std::fs::metadata(&path_a).expect("stat fixture a");
        let meta_b = std::fs::metadata(&path_b).expect("stat fixture b");

        let now = chrono::Utc::now();
        let make_item = |id: &str| monarr_core::CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Movie,
            title: format!("Title {id}"),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.clone(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let item_a = make_item("cat-watch-a");
        let item_b = make_item("cat-watch-b");
        let mut mf_a = monarr_db::MediaFileEntry::discovered(&item_a.id, path_a, &meta_a);
        mf_a.id = "mf-a".to_string();
        let mut mf_b = monarr_db::MediaFileEntry::discovered(&item_b.id, path_b, &meta_b);
        mf_b.id = "mf-b".to_string();

        rt.db
            .register_verified_media(&[item_a, item_b], vec![mf_a, mf_b])
            .await
            .expect("register verified watch fixtures");

        let missing_err = rt
            .cp_record_watch_event(json!({
                "catalog_item_id": "cat-watch-a",
                "media_file_id": "mf-missing",
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(missing_err, MonarrError::NotFound(_)),
            "unexpected: {missing_err:?}"
        );

        let cross_err = rt
            .cp_record_watch_event(json!({
                "catalog_item_id": "cat-watch-a",
                "media_file_id": "mf-b",
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(cross_err, MonarrError::NotFound(_)),
            "unexpected: {cross_err:?}"
        );

        let ok = rt
            .cp_record_watch_event(json!({
                "catalog_item_id": "cat-watch-a",
                "media_file_id": "mf-a",
            }))
            .await
            .expect("record event with linked media file");
        assert_eq!(ok["catalog_item_id"], json!("cat-watch-a"));
        assert_eq!(ok["media_file_id"], json!("mf-a"));
    }

    #[tokio::test]
    async fn record_watch_event_rejects_malformed_inputs() {
        let tmp = TempDirGuard::new("monarr-watch-invalid");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        for bad in [
            json!({}),
            json!({ "catalog_item_id": "" }),
            json!({ "catalog_item_id": "cat\n1" }),
            json!({ "catalog_item_id": "cat-1", "media_file_id": "../secret" }),
            json!({ "catalog_item_id": "cat-1", "profile_name": " alice" }),
            json!({ "catalog_item_id": "cat-1", "event_id": "" }),
            json!({ "catalog_item_id": "cat-1", "event_id": "evt?token=secret" }),
            json!({ "catalog_item_id": "cat-1", "server_id": "srv/1" }),
            json!({ "catalog_item_id": "cat-1", "watched_at": "2026-01-15" }),
            json!({ "catalog_item_id": "cat-1", "position_secs": -1.0 }),
            json!({ "catalog_item_id": "cat-1", "duration_secs": "600" }),
            json!({ "catalog_item_id": "cat-1", "completed": "yes" }),
        ] {
            let err = rt.cp_record_watch_event(bad).await.unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)), "unexpected: {err:?}");
        }
    }

    #[tokio::test]
    async fn telemetry_summary_reports_observed_scope_and_gated_plex_completeness() {
        let tmp = TempDirGuard::new("monarr-watch-summary-completeness");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.set_enabled(ModuleId::Plex, false);
        cfg.plex.url = Some("http://127.0.0.1:32400".to_string());
        cfg.plex.token = Some(SecretString::new("plex-test-token".to_string()));
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let fixture_path = tmp.0.join("summary-test.mkv");
        std::fs::write(&fixture_path, b"summary-test-fixture").expect("write fixture media file");
        let fixture_meta = std::fs::metadata(&fixture_path).expect("stat fixture media file");
        let now = chrono::Utc::now();
        let item = monarr_core::CatalogItem {
            id: "cat-summary-1".to_string(),
            kind: MediaKind::Movie,
            title: "Summary Test".to_string(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.clone(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut mf = monarr_db::MediaFileEntry::discovered(&item.id, fixture_path, &fixture_meta);
        mf.id = "mf-summary-1".to_string();
        rt.db
            .register_verified_media(&[item], vec![mf])
            .await
            .expect("register verified watch fixture");

        rt.cp_record_watch_event(json!({
            "catalog_item_id": "cat-summary-1",
            "media_file_id": "mf-summary-1",
            "profile_name": "alice",
            "position_secs": 600.0,
            "duration_secs": 600.0,
            "completed": true,
            "event_id": "evt-summary-1",
            "server_id": "srv-alpha",
            "watched_at": "2026-01-15T10:00:00Z",
        }))
        .await
        .expect("record completed watch event");

        let summary = rt.cp_telemetry_summary().await.expect("telemetry summary");
        assert_eq!(summary["completeness"], json!("unknown"));
        assert!(summary["total_count"].is_null());
        assert_eq!(summary["count_scope"], json!("observed_events"));
        assert_eq!(summary["plex_sync_completeness"], json!("unknown"));
        assert_eq!(summary["total_events"], json!(1));
        assert_eq!(summary["completed_plays"], json!(1));
        assert_eq!(summary["unique_items_watched"], json!(1));
        assert_eq!(summary["top_users"].as_array().map(Vec::len), Some(1));
        assert_eq!(summary["top_items"].as_array().map(Vec::len), Some(1));
        assert_eq!(summary["recent_events"].as_array().map(Vec::len), Some(1));
        assert!(!summary.to_string().contains("plex-test-token"));
        assert!(!summary.to_string().contains("127.0.0.1:32400"));

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }
}

#[cfg(all(test, feature = "plex"))]
mod plex_library_enrichment_tests {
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

    async fn seed_ordinary_plex_fixtures(rt: &MonarrRuntime, root: &std::path::Path) {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-15T10:00:00Z")
            .expect("fixed timestamp")
            .with_timezone(&chrono::Utc);
        let movie = monarr_core::CatalogItem {
            id: "cat-movie-1".to_string(),
            kind: MediaKind::Movie,
            title: "Ordinary Movie".to_string(),
            year: Some(2024),
            external_id: Some("tmdb:1001".to_string()),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: root.to_path_buf(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let tv = monarr_core::CatalogItem {
            id: "cat-tv-1".to_string(),
            kind: MediaKind::Tv,
            title: "Ordinary Show".to_string(),
            year: Some(2023),
            external_id: Some("tvdb:2002".to_string()),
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
            .expect("upsert movie");
        rt.db.upsert_catalog_item(&tv).await.expect("upsert tv");

        let plex_rows = vec![
            monarr_db::plex::PlexItemRow {
                rating_key: "rk-movie-1".to_string(),
                section_key: "1".to_string(),
                item_type: "movie".to_string(),
                parent_rating_key: None,
                title: "Ordinary Movie".to_string(),
                year: Some(2024),
                catalog_item_id: Some("cat-movie-1".to_string()),
                catalog_node_id: None,
                match_confidence: Some("exact".to_string()),
                file_path: None,
                guids: vec!["tmdb://1001".to_string()],
                thumb_path: Some("/library/metadata/1/thumb".to_string()),
                art_path: None,
                view_count: 3,
                last_viewed_at: Some(now),
                added_at: Some(now),
                updated_at: now,
            },
            monarr_db::plex::PlexItemRow {
                rating_key: "rk-tv-1".to_string(),
                section_key: "2".to_string(),
                item_type: "show".to_string(),
                parent_rating_key: None,
                title: "Ordinary Show".to_string(),
                year: Some(2023),
                catalog_item_id: Some("cat-tv-1".to_string()),
                catalog_node_id: None,
                match_confidence: Some("title".to_string()),
                file_path: None,
                guids: vec!["tvdb://2002".to_string()],
                thumb_path: None,
                art_path: None,
                view_count: 0,
                last_viewed_at: None,
                added_at: Some(now),
                updated_at: now,
            },
        ];
        rt.db
            .upsert_plex_items_batch(&plex_rows)
            .await
            .expect("upsert ordinary plex items");
    }

    fn percent_decode_path_segment(raw: &str) -> String {
        let bytes = raw.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8(out).expect("valid utf8 in artwork path segment")
    }

    fn assert_valid_signed_artwork_url(
        cache: &monarr_plex::ArtworkCache,
        cid: &str,
        raw_url: &str,
    ) {
        assert!(
            raw_url.starts_with("/api/v1/artwork/"),
            "unexpected signed artwork path prefix for '{cid}'"
        );
        let parsed = url::Url::parse(&format!("http://localhost{raw_url}"))
            .unwrap_or_else(|_| panic!("invalid signed artwork URL for '{cid}'"));
        let encoded_id = parsed
            .path()
            .strip_prefix("/api/v1/artwork/")
            .expect("artwork path prefix");
        assert!(
            !encoded_id.is_empty() && !encoded_id.contains('/'),
            "unexpected signed artwork path segments for '{cid}'"
        );
        assert_eq!(
            percent_decode_path_segment(encoded_id),
            cid,
            "signed artwork URL catalog identity mismatch"
        );
        let mut exp: Option<i64> = None;
        let mut sig: Option<String> = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "exp" => exp = v.parse::<i64>().ok(),
                "sig" => sig = Some(v.into_owned()),
                _ => {}
            }
        }
        let exp = exp.unwrap_or_else(|| panic!("signed artwork URL missing valid exp for '{cid}'"));
        let sig = sig.unwrap_or_else(|| panic!("signed artwork URL missing sig for '{cid}'"));
        assert!(
            cache.verify_sig(cid, exp, &sig),
            "signed artwork URL signature failed verification for '{cid}'"
        );
    }

    #[tokio::test]
    async fn plex_library_enrichment_excludes_restricted_and_unknown_linked_kinds() {
        let tmp_ordinary = TempDirGuard::new("monarr-plex-enrich-ordinary");
        let mut cfg_ordinary = MonarrConfig::default();
        cfg_ordinary.general.data_dir = tmp_ordinary.0.clone();
        cfg_ordinary.general.db_path = Some(tmp_ordinary.0.join("monarr.db"));
        cfg_ordinary.general.lock_runtime_mutations = false;
        cfg_ordinary.modules.set_enabled(ModuleId::Plex, true);
        cfg_ordinary.plex.enabled = true;
        let rt_ordinary = MonarrRuntime::build(cfg_ordinary)
            .await
            .expect("build ordinary runtime");
        seed_ordinary_plex_fixtures(&rt_ordinary, &tmp_ordinary.0).await;

        let tmp_mixed = TempDirGuard::new("monarr-plex-enrich-mixed");
        let mut cfg_mixed = MonarrConfig::default();
        cfg_mixed.general.data_dir = tmp_mixed.0.clone();
        cfg_mixed.general.db_path = Some(tmp_mixed.0.join("monarr.db"));
        cfg_mixed.general.lock_runtime_mutations = false;
        cfg_mixed.modules.set_enabled(ModuleId::Plex, true);
        cfg_mixed.plex.enabled = true;
        let rt_mixed = MonarrRuntime::build(cfg_mixed)
            .await
            .expect("build mixed runtime");
        seed_ordinary_plex_fixtures(&rt_mixed, &tmp_mixed.0).await;

        let root_str = tmp_mixed.0.to_string_lossy().into_owned();
        let now_str = "2026-01-15T10:00:00Z".to_string();
        rt_mixed
            .db
            .with_conn(move |conn| {
                for (id, kind, title) in [
                    ("cat-adult-1", "adult", "Legacy Adult"),
                    ("cat-xxx-1", "XXX", "Legacy XXX"),
                    ("cat-unknown-1", "legacy_unknown", "Legacy Unknown"),
                ] {
                    conn.execute(
                        "INSERT INTO catalog_items
                         (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, 2024, NULL, 1, 'default', ?4, 'available', '{}', ?5, ?5)",
                        monarr_db::rusqlite::params![id, kind, title, root_str, now_str],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await
            .expect("seed legacy restricted and unknown catalog rows");

        let now = chrono::DateTime::parse_from_rfc3339("2026-01-15T10:00:00Z")
            .expect("fixed timestamp")
            .with_timezone(&chrono::Utc);
        rt_mixed
            .db
            .upsert_plex_items_batch(&[
                monarr_db::plex::PlexItemRow {
                    rating_key: "rk-adult-1".to_string(),
                    section_key: "9".to_string(),
                    item_type: "movie".to_string(),
                    parent_rating_key: None,
                    title: "Legacy Adult".to_string(),
                    year: Some(2024),
                    catalog_item_id: Some("cat-adult-1".to_string()),
                    catalog_node_id: None,
                    match_confidence: Some("exact".to_string()),
                    file_path: None,
                    guids: vec![],
                    thumb_path: Some("/library/metadata/901/thumb".to_string()),
                    art_path: None,
                    view_count: 7,
                    last_viewed_at: Some(now),
                    added_at: Some(now),
                    updated_at: now,
                },
                monarr_db::plex::PlexItemRow {
                    rating_key: "rk-xxx-1".to_string(),
                    section_key: "9".to_string(),
                    item_type: "show".to_string(),
                    parent_rating_key: None,
                    title: "Legacy XXX".to_string(),
                    year: Some(2024),
                    catalog_item_id: Some("cat-xxx-1".to_string()),
                    catalog_node_id: None,
                    match_confidence: Some("exact".to_string()),
                    file_path: None,
                    guids: vec![],
                    thumb_path: Some("/library/metadata/902/thumb".to_string()),
                    art_path: None,
                    view_count: 2,
                    last_viewed_at: Some(now),
                    added_at: Some(now),
                    updated_at: now,
                },
                monarr_db::plex::PlexItemRow {
                    rating_key: "rk-unknown-1".to_string(),
                    section_key: "9".to_string(),
                    item_type: "movie".to_string(),
                    parent_rating_key: None,
                    title: "Legacy Unknown".to_string(),
                    year: Some(2024),
                    catalog_item_id: Some("cat-unknown-1".to_string()),
                    catalog_node_id: None,
                    match_confidence: Some("exact".to_string()),
                    file_path: None,
                    guids: vec![],
                    thumb_path: Some("/library/metadata/903/thumb".to_string()),
                    art_path: None,
                    view_count: 1,
                    last_viewed_at: Some(now),
                    added_at: Some(now),
                    updated_at: now,
                },
                monarr_db::plex::PlexItemRow {
                    rating_key: "rk-dangling-1".to_string(),
                    section_key: "9".to_string(),
                    item_type: "movie".to_string(),
                    parent_rating_key: None,
                    title: "Dangling Item".to_string(),
                    year: Some(2024),
                    catalog_item_id: Some("cat-missing-1".to_string()),
                    catalog_node_id: None,
                    match_confidence: Some("exact".to_string()),
                    file_path: None,
                    guids: vec![],
                    thumb_path: Some("/library/metadata/904/thumb".to_string()),
                    art_path: None,
                    view_count: 4,
                    last_viewed_at: Some(now),
                    added_at: Some(now),
                    updated_at: now,
                },
            ])
            .await
            .expect("upsert restricted and dangling plex items");

        let ordinary_res = rt_ordinary
            .cp_plex_library_enrichment()
            .await
            .expect("ordinary enrichment");
        let mixed_res = rt_mixed
            .cp_plex_library_enrichment()
            .await
            .expect("mixed enrichment");

        let ordinary_items = ordinary_res["items"].as_object().expect("ordinary items");
        let mixed_items = mixed_res["items"].as_object().expect("mixed items");
        assert_eq!(ordinary_items.len(), 2);
        assert_eq!(mixed_items.len(), ordinary_items.len());
        assert_eq!(mixed_res["artwork_mode"], ordinary_res["artwork_mode"]);
        let ordinary_cache = rt_ordinary.plex.artwork_cache();
        let mixed_cache = rt_mixed.plex.artwork_cache();
        for (cid, val) in ordinary_items {
            let mixed_val = mixed_items
                .get(cid)
                .unwrap_or_else(|| panic!("missing catalog item '{cid}' in mixed enrichment"));
            let mut ordinary_stable = val.clone();
            let mut mixed_stable = mixed_val.clone();
            let ordinary_art = ordinary_stable
                .as_object_mut()
                .and_then(|o| o.remove("signed_artwork_url"));
            let mixed_art = mixed_stable
                .as_object_mut()
                .and_then(|o| o.remove("signed_artwork_url"));
            assert_eq!(mixed_stable, ordinary_stable);
            match (ordinary_art, mixed_art) {
                (Some(Value::String(ord_url)), Some(Value::String(mix_url))) => {
                    assert_valid_signed_artwork_url(ordinary_cache, cid, &ord_url);
                    assert_valid_signed_artwork_url(mixed_cache, cid, &mix_url);
                }
                (Some(Value::Null), Some(Value::Null)) => {}
                (ord, mix) => panic!(
                    "mismatched signed_artwork_url presence for '{cid}': ordinary={}, mixed={}",
                    ord.is_some(),
                    mix.is_some()
                ),
            }
        }
        assert!(mixed_items.contains_key("cat-movie-1"));
        assert!(mixed_items["cat-movie-1"]["signed_artwork_url"].is_string());
        assert!(mixed_items.contains_key("cat-tv-1"));
        assert!(mixed_items["cat-tv-1"]["signed_artwork_url"].is_null());
        assert!(!mixed_items.contains_key("cat-adult-1"));
        assert!(!mixed_items.contains_key("cat-xxx-1"));
        assert!(!mixed_items.contains_key("cat-unknown-1"));
        assert!(!mixed_items.contains_key("cat-missing-1"));

        rt_mixed
            .db
            .with_conn(|conn| {
                conn.execute_batch("DROP TABLE plex_items;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("drop plex_items");
        let db_err = rt_mixed
            .cp_plex_library_enrichment()
            .await
            .expect_err("db error must fail closed");
        assert!(matches!(db_err, MonarrError::Database(_)));

        rt_ordinary
            .shutdown(std::time::Duration::from_secs(5))
            .await;
        rt_mixed.shutdown(std::time::Duration::from_secs(5)).await;
    }
}

#[cfg(all(test, feature = "requests"))]
mod invite_restart_receipt_tests {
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

    #[test]
    fn p16c_invite_receipt_persists_across_restart_and_prevents_replay() {
        let tmp = TempDirGuard::new("monarr-p16c-invite-restart");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        let cfg_reopen = cfg.clone();

        let code = {
            let tokio_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build phase 1 tokio runtime");
            tokio_rt.block_on(async {
                let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
                let created = rt
                    .cp_create_invite(json!({
                        "created_by_label": "ops-admin",
                        "max_uses": 1,
                        "expiry_hours": 24,
                        "note": "p16c restart receipt test"
                    }))
                    .await
                    .expect("create single-use invite");
                let code = created["code"].as_str().expect("invite code").to_string();
                let redeemed = rt
                    .cp_redeem_invite_with_user(&code, Some("alice"), Some("alice@example.invalid"))
                    .await
                    .expect("redeem invite once");
                assert_eq!(redeemed["remaining_uses"], json!(0));
                assert_eq!(redeemed["invite"]["uses"], json!(1));
                rt.shutdown(std::time::Duration::from_secs(5)).await;
                drop(rt);
                code
            })
        };

        let tokio_rt_reopen = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build phase 2 tokio runtime");
        tokio_rt_reopen.block_on(async {
            let rt2 = MonarrRuntime::build(cfg_reopen)
                .await
                .expect("rebuild runtime after restart");
            let persisted = rt2
                .auth_service
                .get_invite_by_code(&code)
                .await
                .expect("read invite after restart")
                .expect("invite receipt persisted");
            assert_eq!(persisted.uses, 1);
            assert_eq!(persisted.max_uses, 1);

            let replay_err = rt2
                .cp_redeem_invite_with_user(&code, Some("bob"), Some("bob@example.invalid"))
                .await
                .expect_err("exhausted invite must fail closed across restart");
            assert!(
                matches!(replay_err, MonarrError::Policy(_)),
                "expected Policy error on exhausted invite replay, got {replay_err:?}"
            );
            rt2.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt2);
        });
    }
}
