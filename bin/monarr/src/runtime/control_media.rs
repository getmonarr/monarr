#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_library_item_provenance(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let prov = self.media.provenance_for_item(item_id).await?;
        let mut val =
            serde_json::to_value(prov).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(item_obj) = val.get_mut("item").and_then(Value::as_object_mut) {
            let bucket_id = self
                .db
                .get_catalog_item_bucket(item_id)
                .await
                .ok()
                .flatten();
            item_obj.insert(
                "bucket_id".to_string(),
                bucket_id.map(Value::String).unwrap_or(Value::Null),
            );
        }
        #[cfg(feature = "plex")]
        if let Some(obj) = val.as_object_mut() {
            let plex_item = self
                .db
                .get_plex_item_for_catalog(item_id)
                .await
                .ok()
                .flatten();
            let snap = self.plex.status_snapshot().await;
            let machine_id = match snap.health {
                monarr_plex::PlexHealth::Connected { machine_id, .. } => Some(machine_id),
                _ => self.config.read().await.effective_plex_config().machine_id,
            };
            let plex_obj = if let Some(pi) = plex_item {
                let web_url = machine_id.as_deref().map(|mid| {
                    format!(
                        "https://app.plex.tv/desktop/#!/server/{mid}/details?key=%2Flibrary%2Fmetadata%2F{}",
                        pi.rating_key
                    )
                });
                json!({
                    "matched": true,
                    "rating_key": pi.rating_key,
                    "section_key": pi.section_key,
                    "match_confidence": pi.match_confidence,
                    "view_count": pi.view_count,
                    "last_viewed_at": pi.last_viewed_at,
                    "file_path": pi.file_path,
                    "web_url": web_url,
                })
            } else {
                json!({ "matched": false })
            };
            obj.insert("plex".to_string(), plex_obj);
        }
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_bind_transfer_files(
        &self,
        info_hash: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        self.ensure_item_mutations_allowed(item_id, "bind_transfer_files")
            .await?;
        let node_ids: Vec<String> = req
            .get("node_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let mut slots: Vec<(usize, Option<String>)> = req
            .get("slots")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let idx = entry.get("file_index").and_then(|v| v.as_u64())? as usize;
                        let nid = entry
                            .get("catalog_node_id")
                            .or_else(|| entry.get("node_id"))
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned);
                        Some((idx, nid))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if slots.is_empty() {
            if let Some(idx) = req.get("file_index").and_then(|v| v.as_u64()) {
                let nid = req
                    .get("catalog_node_id")
                    .or_else(|| req.get("node_id"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                slots.push((idx as usize, nid));
            }
        }
        self.media
            .bind_transfer_files(info_hash, item_id, slots, node_ids)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "library_item_grab")
            .await?;
        let candidate: monarr_core::ReleaseCandidate =
            serde_json::from_value(req.get("candidate").cloned().unwrap_or_else(|| req.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid candidate payload: {e}")))?;
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if let Some(p) = req
            .get("profile")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            item.quality_profile = p.to_string();
        }
        let (_decision, eval) = monarr_scoring::evaluate_candidate_canonical(
            &self.db,
            &item,
            &candidate.title,
            candidate.size_bytes,
        )
        .await?;
        let node_ids: Vec<String> = req
            .get("node_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let category = req
            .get("category")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let binding = self
            .media
            .grab_candidate_for_item(item_id, node_ids, &candidate, &eval, category)
            .await?;
        serde_json::to_value(binding).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_add_library_node(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "add_library_node")
            .await?;
        let now = chrono::Utc::now();
        let kind_s = req
            .get("node_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("episode");
        let status_s = req
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("wanted");
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing node 'title'".into()))?
            .to_string();
        let air_or_release_at = req
            .get("air_or_release_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&chrono::Utc));
        let node = monarr_core::CatalogNode {
            id: req
                .get("id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            catalog_item_id: item_id.to_string(),
            parent_node_id: req
                .get("parent_node_id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned),
            node_kind: monarr_core::CatalogNodeKind::parse(kind_s),
            index_number: req
                .get("index_number")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            secondary_index: req
                .get("secondary_index")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            title,
            monitored: req
                .get("monitored")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            air_or_release_at,
            status: monarr_core::NodeStatus::parse(status_s),
            cutoff_met: req
                .get("cutoff_met")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            domain_meta: req.get("domain_meta").cloned().unwrap_or_else(|| json!({})),
            created_at: now,
            updated_at: now,
        };
        let saved = self.media.add_node(node).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_wanted_missing(
        &self,
        kind: Option<monarr_core::MediaKind>,
    ) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_missing(kind).await?;
        deduplicate_wanted_payload(&mut val);
        let catalog_items = self.db.list_catalog_items(None).await.unwrap_or_default();
        let by_id: std::collections::HashMap<&str, &CatalogItem> =
            catalog_items.iter().map(|c| (c.id.as_str(), c)).collect();
        let mut seen_feed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(arr) = val.get_mut("items").and_then(Value::as_array_mut) {
            for row in arr.iter_mut() {
                let Some(obj) = row.as_object_mut() else {
                    continue;
                };
                let cid = obj
                    .get("catalog_item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(cat) = by_id.get(cid).copied() {
                    if cat.kind == MediaKind::ChannelFeed {
                        seen_feed_ids.insert(cat.id.clone());
                    }
                    let is_yt = is_youtube_catalog_item(cat);
                    obj.entry("is_youtube".to_string())
                        .or_insert_with(|| json!(is_yt));
                    if let Some(net) = cat
                        .metadata_json
                        .get("network")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        obj.entry("network".to_string())
                            .or_insert_with(|| json!(net));
                    }
                    obj.entry("root_path".to_string())
                        .or_insert_with(|| json!(cat.root_path.to_string_lossy()));
                }
            }
            if (kind.is_none() || kind == Some(MediaKind::ChannelFeed))
                && self.registry.is_enabled_sync(ModuleId::MediaFeeds)
            {
                for cat in &catalog_items {
                    if cat.kind == MediaKind::ChannelFeed
                        && cat.monitored
                        && cat.status != "available"
                        && !seen_feed_ids.contains(&cat.id)
                    {
                        arr.push(json!({
                            "kind": "channel_feed",
                            "catalog_item_id": cat.id,
                            "title": cat.title,
                            "year": cat.year,
                            "availability_state": "missing_released",
                            "quality_profile": cat.quality_profile,
                            "status": cat.status,
                            "is_youtube": true,
                            "network": cat.metadata_json.get("network").cloned().unwrap_or_else(|| json!("YouTube")),
                            "root_path": cat.root_path.to_string_lossy(),
                        }));
                    }
                }
            }
            let total = arr.len();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("count".to_string(), json!(total));
            }
        }
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_calendar_events(
        &self,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let parse_dt = |s: &str, end_of_day: bool| -> Result<chrono::DateTime<chrono::Utc>> {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                return Ok(dt.with_timezone(&chrono::Utc));
            }
            if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                let opt = if end_of_day {
                    d.and_hms_opt(23, 59, 59)
                } else {
                    d.and_hms_opt(0, 0, 0)
                };
                if let Some(ndt) = opt {
                    return Ok(chrono::DateTime::from_naive_utc_and_offset(
                        ndt,
                        chrono::Utc,
                    ));
                }
            }
            Err(MonarrError::Parse(format!(
                "invalid calendar timestamp: {s}"
            )))
        };
        let start_dt = start.map(|s| parse_dt(s, false)).transpose()?;
        let end_dt = end.map(|s| parse_dt(s, true)).transpose()?;
        let mut cal = self
            .media
            .get_calendar_events(start_dt, end_dt, include_unmonitored)
            .await?;

        #[cfg(feature = "horizon")]
        {
            let (merge_cal, dop_enabled) = {
                let cfg = self.config.read().await;
                (
                    cfg.horizon.merge_into_calendar,
                    self.registry.is_enabled_sync(ModuleId::Horizon),
                )
            };
            let overlay_mode = horizon_overlay.map(|s| s.trim().to_ascii_lowercase());
            let should_merge = match overlay_mode.as_deref() {
                Some("off") => false,
                Some("premieres") | Some("all") => dop_enabled,
                _ => merge_cal && dop_enabled,
            };

            if dop_enabled {
                if let Ok(st) = self.horizon.status().await {
                    if let Some(obj) = cal.as_object_mut() {
                        obj.insert(
                            "horizon_stats".to_string(),
                            json!({
                                "titles_total": st.stats.titles_total,
                                "open_conflicts": st.stats.open_conflicts,
                                "upcoming_events": st.stats.upcoming_events,
                            }),
                        );
                    }
                }
            }

            if should_merge {
                let (in_library_only, premieres_only) = match overlay_mode.as_deref() {
                    Some("premieres") => (false, true),
                    Some("all") => (false, false),
                    _ => (!include_unmonitored, false),
                };
                let s_dt =
                    start_dt.unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::days(1));
                let e_dt =
                    end_dt.unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::days(14));
                if let Ok(extra) = self
                    .horizon
                    .calendar_entries_for_window(s_dt, e_dt, in_library_only, premieres_only)
                    .await
                {
                    if let Some(items) = cal.get_mut("items").and_then(Value::as_array_mut) {
                        let mut by_cat_date: std::collections::HashMap<(String, String), usize> =
                            std::collections::HashMap::new();
                        let mut by_title_date: std::collections::HashMap<
                            (String, String, String),
                            usize,
                        > = std::collections::HashMap::new();
                        for (idx, it) in items.iter().enumerate() {
                            let rd = it
                                .get("release_date")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if let Some(cid) = it.get("catalog_item_id").and_then(Value::as_str) {
                                by_cat_date
                                    .entry((cid.to_string(), rd.clone()))
                                    .or_insert(idx);
                            }
                            let kind = it
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let raw_t = it
                                .get("series_title")
                                .and_then(Value::as_str)
                                .or_else(|| it.get("title").and_then(Value::as_str))
                                .unwrap_or("");
                            let norm = monarr_db::horizon::normalize_title_key(raw_t);
                            if !norm.is_empty() {
                                by_title_date.entry((kind, norm, rd)).or_insert(idx);
                            }
                        }

                        for ev in extra {
                            let rd = ev
                                .get("release_date")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let matched_idx = ev
                                .get("catalog_item_id")
                                .and_then(Value::as_str)
                                .and_then(|cid| {
                                    by_cat_date.get(&(cid.to_string(), rd.clone())).copied()
                                })
                                .or_else(|| {
                                    let kind = ev
                                        .get("kind")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    let raw_t = ev
                                        .get("series_title")
                                        .and_then(Value::as_str)
                                        .or_else(|| ev.get("title").and_then(Value::as_str))
                                        .unwrap_or("");
                                    let norm = monarr_db::horizon::normalize_title_key(raw_t);
                                    by_title_date.get(&(kind, norm, rd)).copied()
                                });

                            if let Some(idx) = matched_idx {
                                if let Some(lib_obj) = items[idx].as_object_mut() {
                                    for k in [
                                        "heat_score",
                                        "heat_signals",
                                        "rating",
                                        "show_type",
                                        "language",
                                        "premiere_kind",
                                        "flags",
                                        "overview",
                                        "backdrop_url",
                                        "poster_url",
                                        "imdb_id",
                                        "title_id",
                                        "is_streaming",
                                    ] {
                                        if let Some(val) = ev.get(k) {
                                            if !val.is_null() {
                                                lib_obj.insert(k.to_string(), val.clone());
                                            }
                                        }
                                    }
                                }
                            } else {
                                items.push(ev);
                            }
                        }

                        items.sort_by(|a, b| {
                            let da = a.get("release_date").and_then(Value::as_str).unwrap_or("");
                            let db_s = b.get("release_date").and_then(Value::as_str).unwrap_or("");
                            da.cmp(db_s)
                        });
                        let new_len = items.len();
                        if let Some(obj) = cal.as_object_mut() {
                            obj.insert("count".to_string(), Value::from(new_len));
                        }
                    }
                }
            }
        }

        if let Some(items) = cal.get_mut("items").and_then(Value::as_array_mut) {
            items.retain(|it| {
                match it
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MediaKind::parse)
                {
                    Some(k) => self.registry.is_enabled_sync(Self::media_kind_module(k)),
                    None => true,
                }
            });
            let new_len = items.len();
            if let Some(obj) = cal.as_object_mut() {
                obj.insert("count".to_string(), Value::from(new_len));
            }
        }

        Ok(cal)
    }

    pub(super) async fn cp_quality_profile_upsert(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        self.ensure_mutations_allowed_for_kind(kind, "quality_profile_upsert")
            .await?;
        let raw_profile = req
            .get("profile_json")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| req.clone());
        let name = req
            .get("name")
            .or_else(|| raw_profile.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing quality profile name".into()))?
            .to_string();
        let id = req
            .get("id")
            .or_else(|| raw_profile.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("monarr:{}:{}", kind.as_str(), name.to_lowercase()));
        let profile = monarr_scoring::ArrQualityProfile::from_canonical_or_legacy_json(
            &raw_profile,
            &id,
            &name,
            kind,
        )
        .map_err(MonarrError::Parse)?;
        let trash_id = req
            .get("trash_id")
            .or_else(|| raw_profile.get("trash_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let score_set = req
            .get("score_set")
            .or_else(|| raw_profile.get("score_set"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let managed_by = req
            .get("managed_by")
            .or_else(|| raw_profile.get("managed_by"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                if trash_id.is_some() {
                    "trash".to_string()
                } else {
                    "user".to_string()
                }
            });
        let source_app = req
            .get("source_app")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| profile.source_app.clone());
        let row = monarr_scoring::CanonicalQualityProfileRow {
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind,
            source_app,
            profile,
            trash_id,
            score_set,
            managed_by,
            updated_at: chrono::Utc::now(),
        };
        monarr_scoring::upsert_canonical_quality_profile(&self.db, &row).await?;
        let profile_json =
            serde_json::to_value(&row.profile).map_err(|e| MonarrError::Internal(e.to_string()))?;
        Ok(json!({
            "id": row.id,
            "name": row.name,
            "kind": row.kind,
            "source_app": row.source_app,
            "profile_json": profile_json,
            "profile": row.profile,
            "trash_id": row.trash_id,
            "score_set": row.score_set,
            "managed_by": row.managed_by,
            "updated_at": row.updated_at,
        }))
    }

    pub(super) async fn cp_custom_format_upsert(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        self.ensure_mutations_allowed_for_kind(kind, "custom_format_upsert")
            .await?;
        let mut normalized_req = req.clone();
        if let Some(obj) = normalized_req.as_object_mut() {
            if !obj.contains_key("specifications") && !obj.contains_key("specs") {
                if let Some(specs_json) = obj.get("specs_json").cloned() {
                    obj.insert("specifications".to_string(), specs_json);
                }
            }
            let raw_name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let has_id = obj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                || obj.get("id").is_some_and(Value::is_u64);
            if !has_id {
                if let Some(ref nm) = raw_name {
                    obj.insert(
                        "id".to_string(),
                        json!(format!("monarr:cf:{}:{}", kind.as_str(), nm.to_lowercase())),
                    );
                }
            }
        }
        let ccf = monarr_scoring::CustomFormat::from_canonical_or_arr_json(&normalized_req, kind)
            .map_err(MonarrError::Parse)?;
        let row = monarr_scoring::CanonicalCustomFormatRow {
            id: ccf.format.id.clone(),
            name: ccf.format.name.clone(),
            kind,
            include_when_renaming: ccf.format.include_when_renaming,
            specifications: ccf.format.specifications.clone(),
            trash_id: ccf.trash_id.clone(),
            default_score: ccf.format.default_score,
            managed_by: ccf.managed_by.clone(),
            trash_scores: ccf.trash_scores.clone(),
            updated_at: chrono::Utc::now(),
        };
        monarr_scoring::upsert_canonical_custom_format(&self.db, &row).await?;
        let specs_json = serde_json::to_value(&row.specifications)
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        Ok(json!({
            "id": row.id,
            "name": row.name,
            "kind": row.kind,
            "include_when_renaming": row.include_when_renaming,
            "specs_json": specs_json,
            "specifications": row.specifications,
            "trash_id": row.trash_id,
            "default_score": row.default_score,
            "managed_by": row.managed_by,
            "trash_scores": row.trash_scores,
            "updated_at": row.updated_at,
        }))
    }

    #[cfg(feature = "media-movies")]
    pub(super) async fn cp_movie_exclusion_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_exclusion_add")
            .await?;
        let tmdb_id = body
            .get("tmdb_id")
            .or_else(|| body.get("tmdbId"))
            .and_then(Value::as_u64)
            .ok_or_else(|| MonarrError::Parse("missing 'tmdb_id'".into()))?;
        let title = body
            .get("title")
            .or_else(|| body.get("movieTitle"))
            .and_then(Value::as_str)
            .unwrap_or("Excluded Movie")
            .to_string();
        let year = body
            .get("year")
            .or_else(|| body.get("movieYear"))
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let row = self.media.add_movie_exclusion(tmdb_id, title, year).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_manual_import_execute(&self, body: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let items_val = if body.is_array() {
            body
        } else {
            body.get("items")
                .or_else(|| body.get("files"))
                .cloned()
                .unwrap_or_else(|| json!([]))
        };
        let items: Vec<monarr_media::ManualImportExecuteItem> =
            serde_json::from_value(items_val)
                .map_err(|e| MonarrError::Parse(format!("invalid manual import payload: {e}")))?;
        let mut checked_items = std::collections::HashSet::new();
        for item in &items {
            if !checked_items.insert(item.catalog_item_id.clone()) {
                continue;
            }
            if let Ok(Some(cat)) = self.db.get_catalog_item(&item.catalog_item_id).await {
                self.ensure_mutations_allowed_for_kind(cat.kind, "manual_import_execute")
                    .await?;
            } else {
                self.ensure_mutations_allowed("manual_import_execute")
                    .await?;
            }
        }
        self.media.manual_import_execute(items).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        let mk = match kind.trim().to_ascii_lowercase().as_str() {
            "tv" | "series" | "show" | "shows" => MediaKind::Tv,
            _ => MediaKind::Movie,
        };
        let mt = if mk == MediaKind::Tv { "tv" } else { "movie" };
        self.gate_any(&[ModuleId::Requests, Self::media_kind_module(mk)])?;

        let trimmed = id.trim();
        let mut tmdb_id = trimmed
            .strip_prefix("tmdb:")
            .unwrap_or(trimmed)
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0);
        if tmdb_id.is_none() {
            let imdb_cand = trimmed.strip_prefix("imdb:").unwrap_or(trimmed);
            if imdb_cand.starts_with("tt") {
                if let Some(tmdb) = self.media.tmdb_client() {
                    if let Ok(found) = tmdb.find_by_external_id(imdb_cand, "imdb_id").await {
                        tmdb_id = if mk == MediaKind::Tv {
                            found.tv_id
                        } else {
                            found.movie_id
                        };
                    }
                }
            }
        }

        if let Some(tid) = tmdb_id {
            if let Some((api_key, base)) =
                resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault).await
            {
                let res = fetch_tmdb_json_with_config(
                    &self.http_pool,
                    &api_key,
                    &base,
                    &format!("{mt}/{tid}"),
                    &[
                        ("language".to_string(), "en-US".to_string()),
                        (
                            "append_to_response".to_string(),
                            "external_ids,release_dates,content_ratings".to_string(),
                        ),
                    ],
                    false,
                )
                .await;
                match res {
                    Ok(mut val) => {
                        normalize_discover_detail_value(&mut val, mt, tid);
                        #[cfg(feature = "requests")]
                        if self.registry.is_enabled_sync(ModuleId::Requests) {
                            let catalog = self
                                .db
                                .list_catalog_items(Some(mk))
                                .await
                                .unwrap_or_default();
                            let plex_items =
                                self.db.list_plex_items(None).await.unwrap_or_default();
                            let requests = self.seerr.list_requests().await.unwrap_or_default();
                            let idx = DiscoverEnrichIndex::build(&catalog, &plex_items, &requests);
                            let cid_opt = idx.enrich_item(&mut val, mk);
                            if mk == MediaKind::Tv {
                                if let Some(cid) = cid_opt.as_deref() {
                                    if let Ok(nodes) = self.db.list_catalog_nodes(cid).await {
                                        attach_tv_season_media_info(&mut val, &nodes);
                                    }
                                }
                            }
                        }
                        return Ok(val);
                    }
                    Err(e) => return Err(e),
                }
            }
            if let Ok(items) = self.db.list_catalog_items(Some(mk)).await {
                if let Some(cat) = items.into_iter().find(|c| {
                    c.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid)
                        || c.external_id.as_deref() == Some(&format!("tmdb:{tid}"))
                }) {
                    let mut val = json!({
                        "id": tid,
                        "tmdb_id": tid,
                        "media_type": mt,
                        "kind": mt,
                        "title": cat.title,
                        "year": cat.year,
                        "overview": cat.metadata_json.get("overview").cloned().unwrap_or(Value::Null),
                        "poster_url": cat.metadata_json.get("poster_url").cloned().unwrap_or(Value::Null),
                        "backdrop_url": cat.metadata_json.get("fanart_url").cloned().unwrap_or(Value::Null),
                        "imdb_id": cat.metadata_json.get("imdb_id").cloned().unwrap_or(Value::Null),
                        "tvdb_id": cat.metadata_json.get("tvdb_id").cloned().unwrap_or(Value::Null),
                        "catalog_item_id": cat.id,
                        "in_library": true,
                        "monarr_status": cat.status,
                    });
                    normalize_discover_detail_value(&mut val, mt, tid);
                    return Ok(val);
                }
            }
            return Err(MonarrError::Config(
                "TMDB API key is not configured for detailed discovery lookup".into(),
            ));
        }

        let mut lookup = self.media.metadata_lookup(mk, trimmed, None).await?;
        if let Some(mut first) = lookup
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .and_then(|arr| (!arr.is_empty()).then(|| arr.remove(0)))
        {
            let cand_tid = first.get("tmdb_id").and_then(Value::as_u64).unwrap_or(0);
            normalize_discover_detail_value(&mut first, mt, cand_tid);
            return Ok(first);
        }
        Ok(lookup)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_metadata_refresh(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let sidecar_write = {
            let guard = self.config.read().await;
            guard.media.artwork_sidecar_write
        };
        if sidecar_write {
            self.ensure_mutations_allowed("metadata_refresh").await?;
        }
        if let Some(item_id) = req
            .get("item_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let force = req.get("force").and_then(Value::as_bool).unwrap_or(true);
            let rep = tokio::time::timeout(
                std::time::Duration::from_secs(6),
                self.media.refresh_item_metadata(item_id, force),
            )
            .await
            .map_err(|_| {
                MonarrError::Network(format!("metadata refresh timed out for '{item_id}'"))
            })??;
            self.artwork_enrichment_cache.invalidate();
            return serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let kind = req.get("kind").and_then(Value::as_str).and_then(|s| {
            match s.trim().to_ascii_lowercase().as_str() {
                "tv" | "series" => Some(MediaKind::Tv),
                "movie" | "movies" => Some(MediaKind::Movie),
                _ => None,
            }
        });
        let missing_only = req
            .get("missing_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let force = req.get("force").and_then(Value::as_bool).unwrap_or(false);
        let limit = req
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 250) as usize;
        let rep = self
            .media
            .refresh_library_metadata_with_budget(
                kind,
                missing_only,
                force,
                limit,
                false,
                Some(std::time::Duration::from_secs(4)),
            )
            .await?;
        self.artwork_enrichment_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_artwork_signed(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.gate_catalog_item(item_id).await?;
        if !self
            .artwork_store
            .verify_sig_full(item_id, kind, season, source, exp, sig)
        {
            return Err(MonarrError::Policy(
                "invalid or expired artwork signature".into(),
            ));
        }
        let artwork_mode = self
            .config
            .read()
            .await
            .effective_plex_config()
            .artwork_mode;
        let prefer_plex = artwork_mode.eq_ignore_ascii_case("prefer_plex");
        let allow_plex = !artwork_mode.eq_ignore_ascii_case("off") || source == Some("plex");
        let kind_owned = kind.to_string();
        let item_owned = item_id.to_string();
        self.media
            .fetch_unified_artwork_bytes(item_id, kind, season, source, prefer_plex, move || {
                let kind_s = kind_owned.clone();
                let item_s = item_owned.clone();
                async move {
                    if !allow_plex {
                        return Err(MonarrError::NotFound("Plex artwork disabled".into()));
                    }
                    #[cfg(feature = "plex")]
                    {
                        self.gate(ModuleId::Plex)?;
                        self.plex
                            .get_signed_artwork_bytes_for(&item_s, &kind_s)
                            .await
                    }
                    #[cfg(not(feature = "plex"))]
                    {
                        let _ = (kind_s, item_s);
                        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
                    }
                }
            })
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("bulk_delete_catalog_items")
            .await?;
        let item_ids: Vec<String> = req
            .get("item_ids")
            .or_else(|| req.get("ids"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let opts: monarr_media::tv_automation::CatalogDeleteOptions = req
            .get("options")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_else(|| serde_json::from_value(req.clone()).unwrap_or_default());
        let rep = self
            .media
            .bulk_delete_catalog_items(&item_ids, opts)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_add_import_exclusion(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.ensure_mutations_allowed_for_kind(kind, "add_import_exclusion")
            .await?;
        let external_id = req
            .get("external_id")
            .and_then(Value::as_str)
            .or_else(|| req.get("tmdb_id").and_then(Value::as_str))
            .or_else(|| req.get("tvdb_id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .or_else(|| {
                req.get("tmdb_id")
                    .and_then(Value::as_u64)
                    .map(|n| format!("tmdb:{n}"))
            })
            .or_else(|| {
                req.get("tvdb_id")
                    .and_then(Value::as_u64)
                    .map(|n| format!("tvdb:{n}"))
            })
            .ok_or_else(|| MonarrError::Parse("missing 'external_id'".into()))?;
        let title = req
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let year = req
            .get("year")
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let row = self
            .media
            .add_import_exclusion(kind, &external_id, &title, year)
            .await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_upsert_delay_profile(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.ensure_mutations_allowed_for_kind(kind, "upsert_delay_profile")
            .await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Delay Profile")
            .to_string();
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let order_index = req
            .get("order_index")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0);
        let row = monarr_db::DelayProfileRow {
            id,
            name,
            kind,
            order_index,
            profile_json: req
                .get("profile_json")
                .cloned()
                .unwrap_or_else(|| req.clone()),
            updated_at: chrono::Utc::now(),
        };
        let saved = self.media.upsert_delay_profile_record(&row).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_upsert_release_profile(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.ensure_mutations_allowed_for_kind(kind, "upsert_release_profile")
            .await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Release Profile")
            .to_string();
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let enabled = req.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let row = monarr_db::ReleaseProfileRow {
            id,
            name,
            kind,
            enabled,
            profile_json: req
                .get("profile_json")
                .cloned()
                .unwrap_or_else(|| req.clone()),
            updated_at: chrono::Utc::now(),
        };
        let saved = self.media.upsert_release_profile_record(&row).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_preview_naming(&self, kind: MediaKind, patch: Value) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        let mut base = self
            .db
            .get_naming_config(kind)
            .await?
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        if let (Some(base_obj), Some(patch_obj)) = (base.as_object_mut(), patch.as_object()) {
            for (k, v) in patch_obj {
                base_obj.insert(k.clone(), v.clone());
            }
        }
        let mi_tokens = monarr_scoring::MediaInfoTokens {
            video_codec: "x264".to_string(),
            video_bit_depth: "8".to_string(),
            video_dynamic_range: "HDR10".to_string(),
            video_dynamic_range_type: "HDR10".to_string(),
            audio_codec: "DTS-HD MA".to_string(),
            audio_channels: "5.1".to_string(),
            audio_languages: "EN".to_string(),
            subtitle_languages: "EN".to_string(),
            ..Default::default()
        };
        match kind {
            MediaKind::Tv => {
                let cfg = monarr_scoring::SonarrNamingConfig::from_arr_v3_json(&base)
                    .or_else(|| serde_json::from_value(base.clone()).ok())
                    .unwrap_or_default();
                let tv_root = std::path::Path::new("/media/tv");
                let std_ctx = monarr_scoring::SonarrRenameContext {
                    series_title: "Breaking Bad".to_string(),
                    series_year: Some(2008),
                    imdb_id: Some("tt0903747".to_string()),
                    tvdb_id: Some(81189),
                    tmdb_id: Some(1396),
                    season_number: 5,
                    episode_numbers: vec![14],
                    absolute_numbers: vec![60],
                    episode_title: "Ozymandias".to_string(),
                    air_date: Some("2013-09-15".to_string()),
                    is_daily: false,
                    is_anime: false,
                    flatten_season_folder: false,
                    quality: monarr_scoring::parse_quality(
                        "Breaking.Bad.S05E14.1080p.BluRay.x264-DEMAND",
                        false,
                    ),
                    release_group: Some("DEMAND".to_string()),
                    custom_formats: vec!["HDR10".to_string()],
                    original_filename:
                        "Breaking.Bad.S05E14.Ozymandias.1080p.BluRay.x264-DEMAND.mkv".to_string(),
                };
                let multi_ctx = monarr_scoring::SonarrRenameContext {
                    episode_numbers: vec![1, 2],
                    episode_title: "Pilot".to_string(),
                    ..std_ctx.clone()
                };
                let daily_ctx = monarr_scoring::SonarrRenameContext {
                    series_title: "The Daily Show".to_string(),
                    series_year: Some(1996),
                    season_number: 2026,
                    episode_numbers: vec![45],
                    episode_title: "Guest Episode".to_string(),
                    air_date: Some("2026-04-15".to_string()),
                    is_daily: true,
                    ..std_ctx.clone()
                };
                let anime_ctx = monarr_scoring::SonarrRenameContext {
                    series_title: "Attack on Titan".to_string(),
                    series_year: Some(2013),
                    season_number: 2,
                    episode_numbers: vec![1],
                    absolute_numbers: vec![26],
                    episode_title: "Beast Titan".to_string(),
                    is_anime: true,
                    ..std_ctx.clone()
                };
                Ok(json!({
                    "kind": "tv",
                    "standard_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &std_ctx, Some(&mi_tokens), "mkv"),
                    "multi_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &multi_ctx, Some(&mi_tokens), "mkv"),
                    "daily_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &daily_ctx, Some(&mi_tokens), "mkv"),
                    "anime_episode": monarr_scoring::build_sonarr_episode_path_with_mediainfo(tv_root, &cfg, &anime_ctx, Some(&mi_tokens), "mkv"),
                }))
            }
            MediaKind::Movie => {
                let cfg = monarr_scoring::RadarrNamingConfig::from_arr_v3_json(&base)
                    .or_else(|| serde_json::from_value(base.clone()).ok())
                    .unwrap_or_default();
                let mv_root = std::path::Path::new("/media/movies");
                let mv_ctx = monarr_scoring::RadarrRenameContext {
                    movie_title: "Inception".to_string(),
                    original_title: Some("Inception".to_string()),
                    release_year: Some(2010),
                    imdb_id: Some("tt1375666".to_string()),
                    tmdb_id: Some(27205),
                    edition: Some("IMAX".to_string()),
                    certification: Some("PG-13".to_string()),
                    collection_title: None,
                    quality: monarr_scoring::parse_quality(
                        "Inception.2010.2160p.UHD.BluRay.Remux.HEVC.TrueHD.7.1-FraMeSToR",
                        true,
                    ),
                    release_group: Some("FraMeSToR".to_string()),
                    custom_formats: vec!["DV HDR10".to_string()],
                    original_filename: "Inception.2010.2160p.Remux.mkv".to_string(),
                };
                Ok(json!({
                    "kind": "movie",
                    "movie_path": monarr_scoring::build_radarr_movie_path_with_mediainfo(mv_root, &cfg, &mv_ctx, Some(&mi_tokens), "mkv"),
                }))
            }
            _ => Err(MonarrError::Parse(format!(
                "naming preview unsupported for kind '{}'",
                kind.as_str()
            ))),
        }
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_set_item_profile(
        &self,
        item_id: &str,
        profile_id: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_item_mutations_allowed(item_id, "subtitles_set_item_profile")
            .await?;
        let trimmed = profile_id.trim();
        let (resolved_pid, disabled): (Option<String>, bool) = if trimmed.starts_with('{') {
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid profile option JSON: {e}")))?;
            let pid = parsed
                .get("profile_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "none" && *s != "null")
                .map(ToOwned::to_owned);
            let dis = parsed
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (pid, dis)
        } else if trimmed.eq_ignore_ascii_case("__disable__")
            || trimmed.eq_ignore_ascii_case("disabled")
        {
            (None, true)
        } else if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("null")
        {
            (None, false)
        } else {
            (Some(trimmed.to_string()), false)
        };
        if let Some(ref pid) = resolved_pid {
            if monarr_postprocess::providers::get_subtitle_language_profile(&self.db, pid)
                .await?
                .is_none()
            {
                return Err(MonarrError::NotFound(format!(
                    "subtitle profile '{pid}' not found"
                )));
            }
        }
        let rec = monarr_postprocess::providers::set_item_subtitle_profile(
            &self.db,
            item_id,
            resolved_pid.as_deref(),
            disabled,
        )
        .await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        if item_id.starts_with("__wanted__") {
            return self.compute_wanted_subtitle_slots(item_id).await;
        }
        let binding =
            monarr_postprocess::providers::get_item_subtitle_profile(&self.db, item_id).await?;
        let profile =
            monarr_postprocess::providers::resolve_effective_profile_for_item(&self.db, item_id)
                .await?;
        let item_opt = self.db.get_catalog_item(item_id).await?;
        let is_movie = item_opt
            .as_ref()
            .is_some_and(|it| matches!(it.kind, MediaKind::Movie));
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let now = chrono::Utc::now();
        let mut file_views = Vec::with_capacity(files.len());
        for mf in files {
            let db_tracks =
                monarr_postprocess::providers::list_subtitle_tracks_for_file(&self.db, &mf.id)
                    .await
                    .unwrap_or_default();
            let sidecars = monarr_postprocess::discover_all_sidecars(&mf.path);
            let embedded_tracks =
                monarr_postprocess::probe_embedded_tracks_cached(&self.db, &mf.id, &mf.path)
                    .await
                    .map(|r| r.tracks)
                    .unwrap_or_default();
            let audio_langs: Vec<String> = self
                .db
                .get_media_file_details(&mf.id)
                .await
                .ok()
                .flatten()
                .and_then(|d| {
                    d.languages_json.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect::<Vec<_>>()
                    })
                })
                .unwrap_or_default();
            let missing_slots: Vec<monarr_postprocess::WantedLanguageSlot> =
                if let Some(ref prof) = profile {
                    monarr_postprocess::evaluate_profile_for_file(
                        prof,
                        &audio_langs,
                        &embedded_tracks,
                        &db_tracks,
                        is_movie,
                        now,
                    )
                    .into_iter()
                    .filter(|s| s.needs_download || s.is_upgrade)
                    .collect()
                } else {
                    Vec::new()
                };
            file_views.push(json!({
                "media_file_id": mf.id,
                "path": mf.path,
                "tracks": db_tracks.clone(),
                "sidecar_tracks": db_tracks,
                "embedded_tracks": embedded_tracks,
                "sidecars": sidecars,
                "missing_slots": missing_slots,
            }));
        }
        let profile_id = binding
            .as_ref()
            .and_then(|b| b.profile_id.clone())
            .or_else(|| profile.as_ref().map(|p| p.id.clone()));
        let disabled = binding.as_ref().is_some_and(|b| b.disabled);
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({
            "item_id": item_id,
            "profile_id": profile_id,
            "disabled": disabled,
            "profile": profile,
            "files": file_views,
        }))
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_search_item(
        &self,
        item_id: &str,
        file_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let mut item_opt = if item_id.trim().is_empty() || file_id.is_some_and(|fid| fid == item_id)
        {
            None
        } else {
            self.db.get_catalog_item(item_id).await?
        };
        let mf = if let Some(fid) = file_id.map(str::trim).filter(|s| !s.is_empty()) {
            let found =
                self.db.get_media_file(fid).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("media file '{fid}' not found"))
                })?;
            if item_opt.is_none() {
                item_opt = self.db.get_catalog_item(&found.catalog_item_id).await?;
            }
            found
        } else {
            let item_ref = item_opt.as_ref().ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
            self.db
                .list_media_files(Some(item_ref.id.clone()))
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| MonarrError::NotFound("no matching media file for item".into()))?
        };
        let item = item_opt.ok_or_else(|| {
            MonarrError::NotFound(format!("catalog item '{}' not found", mf.catalog_item_id))
        })?;
        let profile =
            monarr_postprocess::providers::resolve_effective_profile_for_item(&self.db, &item.id)
                .await?;
        let langs: Vec<String> = profile
            .as_ref()
            .map(|p| {
                let mut seen = std::collections::HashSet::new();
                p.items
                    .iter()
                    .map(|i| i.lang.clone())
                    .filter(|l| seen.insert(l.to_ascii_lowercase()))
                    .collect::<Vec<_>>()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(|| vec!["en".to_string()]);
        let ext_ids = self
            .db
            .list_external_ids(&item.id)
            .await
            .unwrap_or_default();
        let imdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == monarr_core::ExternalIdScheme::Imdb)
            .map(|e| e.value.clone())
            .or_else(|| {
                item.metadata_json
                    .get("imdb_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
        let tmdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == monarr_core::ExternalIdScheme::Tmdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
        let tvdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == monarr_core::ExternalIdScheme::Tvdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or_else(|| item.metadata_json.get("tvdb_id").and_then(Value::as_u64));
        let (season, episode) = self.resolve_season_episode_for_file(&item, &mf).await;

        let os_key = self
            .open_vault_secret_opt("media.opensubtitles_api_key")
            .await
            .ok()
            .flatten()
            .map(|s| s.expose_secret().to_string())
            .or_else(|| futures_config_os_key(&self.config));
        let os_user =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_username").await;
        let os_pass =
            read_vault_secret_opt(&self.db, &self.vault, "media.opensubtitles_password").await;
        let subdl_key = read_vault_secret_opt(&self.db, &self.vault, "media.subdl_api_key").await;
        let providers: Vec<Arc<dyn monarr_postprocess::SubtitleProvider>> = vec![
            Arc::new(
                monarr_postprocess::OpenSubtitlesV1Provider::new(
                    self.db.clone(),
                    self.http_pool.clone(),
                )
                .with_credentials(os_key, os_user, os_pass),
            ),
            Arc::new(
                monarr_postprocess::SubdlProvider::new(self.http_pool.clone())
                    .with_api_key(subdl_key),
            ),
            Arc::new(monarr_postprocess::PodnapisiProvider::new(
                self.http_pool.clone(),
            )),
            Arc::new(monarr_postprocess::providers::GestdownProvider::new(
                self.http_pool.clone(),
            )),
        ];
        let hash_res = monarr_postprocess::compute_opensubtitles_moviehash(&mf.path).ok();
        let mut all_candidates = Vec::new();
        let mut all_errors = Vec::new();
        let mut seen_keys = std::collections::HashSet::new();
        for lang in &langs {
            let slot_item = profile
                .as_ref()
                .and_then(|p| p.items.iter().find(|it| it.lang.eq_ignore_ascii_case(lang)));
            let query = monarr_postprocess::SubtitleSearchQuery {
                media_file_id: mf.id.clone(),
                catalog_item_id: item.id.clone(),
                media_kind: item.kind,
                title: item.title.clone(),
                year: item.year,
                season,
                episode,
                imdb_id: imdb_id.clone(),
                tmdb_id,
                tvdb_id,
                language: lang.clone(),
                forced: slot_item.is_some_and(|s| s.forced)
                    || profile.as_ref().is_some_and(|p| p.only_forced),
                hi_policy: slot_item
                    .map(|s| s.hi)
                    .unwrap_or(monarr_postprocess::HearingImpairedPolicy::Include),
                moviehash: hash_res.as_ref().map(|(h, _)| h.clone()),
                moviebytesize: hash_res.as_ref().map(|(_, sz)| *sz),
                video_path: Some(mf.path.clone()),
                release_name: mf
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(ToOwned::to_owned),
                release_group: None,
                edition: None,
                quality_label: None,
            };
            let (cands, errs) = monarr_postprocess::search_providers_parallel(
                &self.db,
                &providers,
                &query,
                profile.as_ref(),
            )
            .await;
            for c in cands {
                let k = (
                    c.candidate.provider.clone(),
                    c.candidate.provider_sub_id.clone(),
                    c.candidate.language.clone(),
                );
                if seen_keys.insert(k) {
                    all_candidates.push(c);
                }
            }
            all_errors.extend(errs);
        }
        all_candidates.sort_by(|a, b| b.breakdown.score_pct.cmp(&a.breakdown.score_pct));
        Ok(json!({
            "item_id": item.id,
            "media_file_id": mf.id,
            "languages": langs,
            "season": season,
            "episode": episode,
            "count": all_candidates.len(),
            "candidates": all_candidates,
            "errors": all_errors,
        }))
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_download(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let action = req
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .or_else(|| {
                (req.get("source").and_then(Value::as_str) == Some("manual_upload"))
                    .then(|| "manual_upload".to_string())
            });
        match action.as_deref() {
            Some("delete_track") => return self.subtitles_handle_delete_track(&req).await,
            Some("manual_upload") => return self.subtitles_handle_manual_upload(&req).await,
            Some("blacklist_track") => return self.subtitles_handle_blacklist_track(&req).await,
            Some("upsert_provider") => return self.subtitles_handle_upsert_provider(&req).await,
            Some("test_provider") => return self.subtitles_handle_test_provider(&req).await,
            _ => {}
        }

        let item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(ref cid) = item_id {
            self.ensure_item_mutations_allowed(cid, "subtitles_download")
                .await?;
        } else {
            self.ensure_mutations_allowed("subtitles_download").await?;
        }
        let mf_id = req
            .get("media_file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'media_file_id'".into()))?
            .to_string();
        let job_id = format!("sub-dl-{}-{}", mf_id, uuid::Uuid::new_v4().simple());
        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            job_id,
            "subtitles",
            monarr_core::PostProcessJobKind::SubtitleFetch,
            req.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
        );
        spec.catalog_item_id = item_id;
        spec.media_file_id = Some(mf_id);
        spec.detail_json = req;
        let job = self.postprocess_worker.enqueue(&spec).await?;
        self.postprocess_worker.notify_wakeup();
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_sync(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_sync").await?;
        let video_path = req
            .get("video_path")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from)
            .ok_or_else(|| MonarrError::Parse("missing 'video_path'".into()))?;
        let sidecar_path = req
            .get("sidecar_path")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from)
            .ok_or_else(|| MonarrError::Parse("missing 'sidecar_path'".into()))?;
        let (sub_cfg, ffmpeg_bin) = {
            let cfg = self.config.read().await;
            (cfg.arr.subtitles.clone(), cfg.arr.feeds.ffmpeg_bin.clone())
        };
        let eng = monarr_postprocess::SubtitleSyncEngine::new(
            self.admission.clone(),
            self.memory_budget.clone(),
            &sub_cfg,
            &ffmpeg_bin,
        );
        let outcome = eng.sync_sidecar(&video_path, &sidecar_path, None).await;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(outcome).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_blacklist(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let rows = if let Some(cid) = item_id {
            let files = self.db.list_media_files(Some(cid.to_string())).await?;
            let mut all = Vec::new();
            for mf in files {
                let mut part = monarr_postprocess::providers::list_subtitle_blacklist_for_file(
                    &self.db, &mf.id,
                )
                .await
                .unwrap_or_default();
                all.append(&mut part);
            }
            all
        } else {
            self.db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, media_file_id, catalog_item_id, provider, provider_sub_id,
                                    language, release_name, reason, created_at
                             FROM subtitle_blacklist ORDER BY created_at DESC LIMIT 200",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    let iter = stmt
                        .query_map([], |r| {
                            let cr: String = r.get(8)?;
                            Ok(monarr_postprocess::SubtitleBlacklistRow {
                                id: r.get(0)?,
                                media_file_id: r.get(1)?,
                                catalog_item_id: r.get(2)?,
                                provider: r.get(3)?,
                                provider_sub_id: r.get(4)?,
                                language: r.get(5)?,
                                release_name: r.get(6)?,
                                reason: r.get(7)?,
                                created_at: chrono::DateTime::parse_from_rfc3339(&cr)
                                    .map(|d| d.with_timezone(&chrono::Utc))
                                    .unwrap_or_else(|_| chrono::Utc::now()),
                            })
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in iter {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                })
                .await?
        };
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    pub(super) async fn cp_postprocess_enqueue_job(&self, req: Value) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        if !dry_run {
            self.ensure_mutations_allowed("postprocess_enqueue_job")
                .await?;
        }
        let module_id = req
            .get("module_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'module_id'".into()))?
            .to_string();
        let job_kind_str = req
            .get("job_kind")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'job_kind'".into()))?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            id,
            module_id,
            monarr_postprocess::worker::parse_job_kind(job_kind_str),
            dry_run,
        );
        spec.catalog_item_id = req
            .get("catalog_item_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        spec.media_file_id = req
            .get("media_file_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        spec.detail_json = req.get("detail_json").cloned().unwrap_or_else(|| json!({}));
        let job = self.postprocess_worker.enqueue(&spec).await?;
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}

#[cfg(feature = "requests")]
impl MonarrRuntime {
    pub(super) async fn seerr_authenticate_plex_pin(
        &self,
        password_or_json: &str,
    ) -> Result<Value> {
        let trimmed = password_or_json.trim();
        let (pin_id_opt, code_opt, direct_token_opt, base_url_opt, allow_auto_create): (
            Option<u64>,
            Option<String>,
            Option<String>,
            Option<String>,
            bool,
        ) = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid plex pin payload: {e}")))?;
            (
                v.get("pin_id").and_then(Value::as_u64),
                v.get("code").and_then(Value::as_str).map(ToOwned::to_owned),
                v.get("auth_token")
                    .or_else(|| v.get("plex_token"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                v.get("plex_tv_base_url")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                v.get("allow_auto_create")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )
        } else if let Some((pid_s, code_s)) = trimmed.split_once(':') {
            (
                pid_s.trim().parse::<u64>().ok(),
                Some(code_s.trim().to_string()),
                None,
                None,
                true,
            )
        } else {
            (trimmed.parse::<u64>().ok(), None, None, None, true)
        };

        let (client_id, configured_machine_id) = {
            let cfg = self.config.read().await;
            (
                cfg.plex
                    .client_identifier
                    .clone()
                    .unwrap_or_else(|| "monarr-seerr".to_string()),
                cfg.plex.machine_id.clone(),
            )
        };
        let tv_base = base_url_opt
            .as_deref()
            .unwrap_or(monarr_plex::auth::DEFAULT_PLEX_TV_BASE)
            .trim_end_matches('/')
            .to_string();

        let (plex_token, discovered_servers) = if let Some(tok) = direct_token_opt {
            let auth = PlexAuthClient::new(base_url_opt.as_deref())?;
            let sec = SecretString::new(tok);
            let servers = auth.discover_servers(&client_id, &sec).await?;
            (sec, servers)
        } else if let Some(pin_id) = pin_id_opt {
            let auth = PlexAuthClient::new(base_url_opt.as_deref())?;
            let check = auth
                .check_pin_with_code(&client_id, pin_id, code_opt.as_deref())
                .await?;
            if !check.authenticated {
                return Err(MonarrError::Policy(
                    "unauthorized: plex PIN not yet authorized".into(),
                ));
            }
            let sec = check.auth_token.ok_or_else(|| {
                MonarrError::Policy("unauthorized: plex PIN missing auth token".into())
            })?;
            (sec, check.servers)
        } else {
            return Err(MonarrError::Parse(
                "plex login requires 'pin_id' or 'auth_token'".into(),
            ));
        };

        if let Some(ref mid) = configured_machine_id {
            if !mid.trim().is_empty() && !discovered_servers.iter().any(|s| s.machine_id == *mid) {
                return Err(MonarrError::Policy(
                    "unauthorized: Plex account does not have access to this Plex server".into(),
                ));
            }
        }

        let user_url = format!("{tv_base}/api/v2/user");
        let parsed_user_url =
            monarr_kernel::http::validate_http_url(&user_url, base_url_opt.is_some())?;
        let resp = self
            .http_pool
            .no_proxy()
            .get(parsed_user_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", plex_token.expose_secret())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex.tv /api/v2/user failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Policy(format!(
                "unauthorized: plex.tv user lookup rejected (HTTP {})",
                resp.status().as_u16()
            )));
        }
        let ujson: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("plex.tv user JSON error: {e}")))?;
        let plex_user_id = ujson
            .get("id")
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(ToOwned::to_owned))
            })
            .or_else(|| {
                ujson
                    .get("uuid")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .ok_or_else(|| MonarrError::Parse("plex.tv user response missing id".into()))?;
        let plex_username = ujson
            .get("username")
            .or_else(|| ujson.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("plex.tv user response missing username".into()))?
            .to_string();
        let email = ujson
            .get("email")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let thumb_url = ujson
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let is_owner = discovered_servers.iter().any(|s| {
            s.owned
                && configured_machine_id
                    .as_deref()
                    .is_none_or(|mid| mid.trim().is_empty() || s.machine_id == mid)
        });
        let default_role = if is_owner && self.auth_service.count_admins().await.unwrap_or(0) == 0 {
            monarr_arr::ops::seerr::auth::UserRole::Admin
        } else {
            monarr_arr::ops::seerr::auth::UserRole::Requester
        };
        let (user, sess) = self
            .auth_service
            .authenticate_plex(
                monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                    plex_user_id,
                    plex_username,
                    email,
                    thumb_url,
                    plex_token: Some(plex_token),
                },
                allow_auto_create,
                default_role,
                None,
                None,
            )
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "user": user,
        }))
    }

    pub(super) async fn seerr_import_plex_friends(&self, req: &Value) -> Result<Value> {
        let token_opt = req
            .get("plex_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| SecretString::new(s.to_string()));
        let token = match token_opt {
            Some(t) => t,
            None => {
                let cfg_tok = self.config.read().await.plex.token.clone();
                match cfg_tok.filter(|t| !t.expose_secret().trim().is_empty()) {
                    Some(t) => t,
                    None => self
                        .open_vault_secret_opt("plex.token")
                        .await?
                        .ok_or_else(|| {
                            MonarrError::Config("Plex admin token not configured".into())
                        })?,
                }
            }
        };
        let client_id = self
            .config
            .read()
            .await
            .plex
            .client_identifier
            .clone()
            .unwrap_or_else(|| "monarr-seerr".to_string());
        let base_override = req.get("plex_tv_base_url").and_then(Value::as_str);
        let tv_base = base_override
            .unwrap_or(monarr_plex::auth::DEFAULT_PLEX_TV_BASE)
            .trim_end_matches('/');
        let friends_url = format!("{tv_base}/api/v2/friends");
        let parsed_url =
            monarr_kernel::http::validate_http_url(&friends_url, base_override.is_some())?;
        let resp = self
            .http_pool
            .no_proxy()
            .get(parsed_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", token.expose_secret())
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex.tv /api/v2/friends failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv friends HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("plex.tv friends JSON error: {e}")))?;
        let friends_arr = val
            .as_array()
            .cloned()
            .or_else(|| val.get("friends").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let existing_users = self.auth_service.list_users().await?;
        let mut imported = Vec::new();
        let mut skipped = 0usize;
        for f in friends_arr {
            let Some(pid) = f
                .get("id")
                .and_then(|v| {
                    v.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(ToOwned::to_owned))
                })
                .or_else(|| f.get("uuid").and_then(Value::as_str).map(ToOwned::to_owned))
            else {
                skipped += 1;
                continue;
            };
            let Some(uname) = f
                .get("username")
                .or_else(|| f.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                skipped += 1;
                continue;
            };
            if existing_users.iter().any(|u| {
                u.plex_user_id.as_deref() == Some(pid.as_str())
                    || u.username.eq_ignore_ascii_case(uname)
            }) {
                skipped += 1;
                continue;
            }
            let email = f
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let thumb_url = f
                .get("thumb")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            match self
                .auth_service
                .authenticate_plex(
                    monarr_arr::ops::seerr::auth::PlexUserLinkInput {
                        plex_user_id: pid,
                        plex_username: uname.to_string(),
                        email,
                        thumb_url,
                        plex_token: None,
                    },
                    true,
                    monarr_arr::ops::seerr::auth::UserRole::Requester,
                    None,
                    None,
                )
                .await
            {
                Ok((user, _sess)) => imported.push(user),
                Err(_) => skipped += 1,
            }
        }
        Ok(json!({
            "imported": imported.len(),
            "skipped": skipped,
            "users": imported,
        }))
    }

    pub(super) async fn seerr_discover_impl(&self, req: &Value) -> Result<Value> {
        let params = req.get("__discover").unwrap_or(req);
        let mode = params
            .get("mode")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let kind_s = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("movie");
        let kind = MediaKind::parse(kind_s).unwrap_or(MediaKind::Movie);
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let page = params
            .get("page")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 500);
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| {
                MonarrError::Config("TMDB API key is not configured for discovery".into())
            })?;

        let (endpoint, q_pairs, kind_scope) =
            build_discover_tmdb_endpoint(params, &mode, kind, mt, page)?;

        let raw = fetch_tmdb_json_with_config(
            &self.http_pool,
            &api_key,
            &base,
            &endpoint,
            &q_pairs,
            false,
        )
        .await?;

        if mode == "genres" {
            return Ok(raw);
        }

        let catalog = self
            .db
            .list_catalog_items(kind_scope)
            .await
            .unwrap_or_default();
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();
        let requests = self.seerr.list_requests().await.unwrap_or_default();
        let index = DiscoverEnrichIndex::build(&catalog, &plex_items, &requests);

        if mode == "detail" {
            let mut detail = raw;
            let cat_id_opt = index.enrich_item(&mut detail, kind);
            if kind == MediaKind::Tv {
                if let Some(cid) = cat_id_opt.as_deref() {
                    if let Ok(nodes) = self.db.list_catalog_nodes(cid).await {
                        attach_tv_season_media_info(&mut detail, &nodes);
                    }
                }
            }
            return Ok(detail);
        }

        let mut results = Vec::new();
        for mut item in raw
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if item.get("media_type").and_then(Value::as_str) == Some("person") {
                continue;
            }
            let item_kind = match item.get("media_type").and_then(Value::as_str) {
                Some("tv") => MediaKind::Tv,
                Some("movie") => MediaKind::Movie,
                _ => kind,
            };
            index.enrich_item(&mut item, item_kind);
            results.push(item);
        }
        Ok(json!({
            "kind": kind.as_str(),
            "page": raw.get("page").and_then(Value::as_u64).unwrap_or(page),
            "total_pages": raw.get("total_pages").and_then(Value::as_u64).unwrap_or(1),
            "total_results": raw.get("total_results").and_then(Value::as_u64).unwrap_or(results.len() as u64),
            "results": results,
        }))
    }

    pub(super) async fn seerr_compat_request_impl(&self, req: &Value) -> Result<Value> {
        let media_type = req
            .get("mediaType")
            .or_else(|| req.get("media_type"))
            .or_else(|| req.get("kind"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let kind = match media_type.as_str() {
            "movie" => MediaKind::Movie,
            "tv" => MediaKind::Tv,
            _ => {
                return Err(MonarrError::Parse(format!(
                    "invalid mediaType '{media_type}'; expected 'movie' or 'tv'"
                )))
            }
        };
        let tmdb_id = req
            .get("mediaId")
            .or_else(|| req.get("tmdb_id"))
            .or_else(|| req.get("tmdbId"))
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("missing positive 'mediaId'".into()))?;
        let is_4k = req
            .get("is4k")
            .or_else(|| req.get("is_4k"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let detail = self
            .seerr_discover_impl(&json!({
                "mode": "detail",
                "kind": kind.as_str(),
                "tmdb_id": tmdb_id,
            }))
            .await?;

        let title = detail
            .get("title")
            .or_else(|| detail.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("TMDB #{tmdb_id}"));
        let year = detail
            .get("release_date")
            .or_else(|| detail.get("first_air_date"))
            .and_then(Value::as_str)
            .and_then(|s| s.get(..4))
            .and_then(|y| y.parse::<u16>().ok());
        let tvdb_id = detail
            .pointer("/external_ids/tvdb_id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0);
        let poster_url = detail
            .get("poster_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"));

        let season_numbers = if kind == MediaKind::Tv {
            let parsed = parse_compat_seasons(req.get("seasons"));
            if let Some(list) = parsed {
                Some(list)
            } else {
                let all_tmdb: Vec<i32> = detail
                    .get("seasons")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.get("season_number").and_then(Value::as_i64))
                            .filter_map(|n| i32::try_from(n).ok())
                            .filter(|&n| n > 0)
                            .collect()
                    })
                    .unwrap_or_default();
                if all_tmdb.is_empty() {
                    None
                } else {
                    Some(all_tmdb)
                }
            }
        } else {
            None
        };

        let users = self.auth_service.list_users().await.unwrap_or_default();
        let actor = users
            .iter()
            .find(|u| u.enabled && u.is_admin())
            .or_else(|| users.iter().find(|u| u.enabled));

        let mut rec = if let Some(user) = actor {
            let input = monarr_arr::ops::seerr::SubmitRichRequestInput {
                kind,
                title: title.clone(),
                year,
                tmdb_id: Some(tmdb_id),
                tvdb_id,
                external_id: Some(format!("tmdb:{tmdb_id}")),
                season_numbers,
                quality_profile: None,
                root_path: None,
                is_4k,
                note: None,
                poster_url,
            };
            self.seerr.submit_user_request(user, input).await?
        } else {
            self.seerr
                .submit_request(SubmitRequestInput {
                    kind,
                    title: title.clone(),
                    external_id: Some(format!("tmdb:{tmdb_id}")),
                    requested_by: "seerr-compat".to_string(),
                })
                .await?
        };

        if rec.status == "pending" {
            let approver = actor.map(|u| u.username.clone());
            rec = self
                .seerr
                .approve_request_with_options(
                    &rec.id,
                    monarr_arr::ops::seerr::ApproveRequestOptions {
                        approved_by: approver,
                        ..Default::default()
                    },
                )
                .await?;
        }
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}
