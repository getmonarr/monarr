#[allow(unused_imports)]
use super::*;
#[allow(unused_imports)]
use chrono::Utc;

#[cfg(feature = "requests")]
mod discovery;
#[cfg(feature = "requests")]
mod plex_friends;
#[cfg(all(feature = "media-subtitles", feature = "media-library"))]
mod subtitle_provenance;
#[cfg(feature = "media-subtitles")]
mod subtitle_track_sync;

impl MonarrRuntime {
    #[cfg(feature = "media-library")]
    pub(super) async fn cp_library_item_provenance(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let prov = self.media.provenance_for_item(item_id).await?;
        let kind = prov.item.kind;
        let mut val =
            serde_json::to_value(&prov).map_err(|e| MonarrError::Internal(e.to_string()))?;
        #[cfg(feature = "media-feeds")]
        if matches!(kind, MediaKind::Tv | MediaKind::Movie)
            && self.gate(ModuleId::MediaFeeds).is_ok()
        {
            let channels =
                monarr_arr::domains::youtube::official_channels(&prov.item, &prov.external_ids)
                    .unwrap_or_default();
            if channels.is_empty() && kind == MediaKind::Tv {
                if let Some(channel) = self
                    .youtube
                    .cached_youtube_channel_details(&prov.item, &prov.external_ids)
                    .await
                {
                    val["discovered_youtube_channel"] = channel["channel_id"].clone();
                    val["discovered_youtube_channel_details"] = channel;
                }
            }
            val["official_youtube_channels"] = json!(channels);
        }
        checked::annotate_files(&self.db, &mut val, "files", Some(item_id)).await?;
        if let Ok(enrichment) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrichment.get("items").and_then(|items| items.get(item_id)) {
                apply_detail_artwork(&mut val, "item", entry);
            }
        }
        #[cfg(feature = "media-tv")]
        if kind == MediaKind::Tv {
            let mut mapping = self.media.current_episode_files(item_id).await?;
            if let Some(files) = val["files"].as_array_mut() {
                for file in files {
                    if let Some(id) = file["media_file_id"].as_str() {
                        let node_ids = mapping.remove(id).unwrap_or_default();
                        file["node_ids"] = json!(node_ids);
                    }
                }
            }
            #[cfg(feature = "media-feeds")]
            if MediaManager::youtube_series(&prov.item)
                || (self.media.media_cfg().youtube_tv_auto_link
                    && prov.item.monitored
                    && self.gate(ModuleId::MediaFeeds).is_ok())
            {
                val["youtube_automation"] = self.youtube_tv_summary(&prov, &val).await?;
            }
            #[cfg(feature = "bt-external")]
            if self.gate(ModuleId::BtExternal).is_ok() {
                checked::link_episode_torrents(self, &mut val).await;
            }
        }
        if matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            let field = if kind == MediaKind::Tv {
                "tv_tags"
            } else {
                "movie_tags"
            };
            val[field] = self
                .catalog_video_tags(kind, Some(item_id))
                .await
                .unwrap_or(Value::Null);
        }
        #[cfg(feature = "media-subtitles")]
        if matches!(kind, MediaKind::Movie | MediaKind::Tv)
            && self.gate(ModuleId::MediaSubtitles).is_ok()
        {
            if let Some(files) = val["files"].as_array_mut() {
                subtitle_provenance::add_language_flags(&self.db, item_id, files).await?;
            }
        }
        if monarr_db::CatalogCoverage::supports(kind) {
            let coverage = self.db.catalog_coverage(item_id).await?;
            val["coverage"] = json!({
                "complete": coverage.complete(),
                "covered": coverage.covered,
                "missing": coverage.missing,
            });
        }
        #[cfg(feature = "media-music")]
        if kind == MediaKind::Music {
            val["music"] = music_provenance_detail(&self.db, item_id).await?;
        }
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

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_bind_transfer_files(
        &self,
        info_hash: &str,
        req: Value,
    ) -> Result<Value> {
        let item_id = req
            .get("catalog_item_id")
            .or_else(|| req.get("item_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        self.gate_catalog_item(item_id).await?;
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

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "library_item_grab")
            .await?;
        let instance = req
            .get("instance_id")
            .map(|v| {
                v.as_str()
                    .filter(|s| monarr_core::config::is_valid_instance_id(s))
                    .ok_or_else(|| {
                        MonarrError::Parse("instance_id must be a valid instance id".into())
                    })
            })
            .transpose()?;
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
        let requested_nodes: Vec<String> = req
            .get("node_ids")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| MonarrError::Parse("node_ids must be an array of strings".into()))?
            .unwrap_or_default();
        if let Some(scope) = req
            .get("search_node_id")
            .and_then(Value::as_str)
            .filter(|_| item.kind == MediaKind::Tv)
        {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            let selected = nodes
                .iter()
                .find(|n| n.id == scope)
                .ok_or_else(|| MonarrError::NotFound("Search target no longer exists".into()))?;
            let valid = match selected.node_kind {
                monarr_core::CatalogNodeKind::Season | monarr_core::CatalogNodeKind::Special => {
                    requested_nodes.iter().all(|id| {
                        nodes.iter().any(|n| {
                            n.id == *id
                                && n.index_number == selected.index_number
                                && n.node_kind == monarr_core::CatalogNodeKind::Episode
                        })
                    })
                }
                _ => requested_nodes.iter().any(|id| id == scope),
            };
            if !valid || requested_nodes.is_empty() {
                return Err(MonarrError::Policy(
                    "This release does not match the selected episode or season.".into(),
                ));
            }
        }
        let force = req.get("force").and_then(Value::as_bool).unwrap_or(false);
        let (node_ids, eval) = if matches!(item.kind, MediaKind::Tv | MediaKind::Movie) {
            if item.kind == MediaKind::Tv && !requested_nodes.is_empty() {
                let nodes = self.db.list_catalog_nodes(item_id).await?;
                if nodes.iter().any(|n| {
                    n.node_kind == monarr_core::CatalogNodeKind::Event
                        && requested_nodes.iter().any(|id| id == &n.id)
                }) {
                    if force {
                        return Err(MonarrError::Policy(
                            "force bypass is not allowed for sports replay grab".into(),
                        ));
                    }
                    if requested_nodes.len() != 1
                        || requested_nodes.iter().any(|id| id.trim().is_empty())
                    {
                        return Err(MonarrError::Policy(
                            "sports replay grab requires a single eligible event node".into(),
                        ));
                    }
                    if req.get("profile").is_some_and(|v| !v.is_null()) {
                        return Err(MonarrError::Policy(
                            "profile override is not allowed for sports replay grab".into(),
                        ));
                    }
                    let _expected = req
                        .get("policy_revision")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            MonarrError::Parse("policy_revision must be a nonempty string".into())
                        })?;
                }
            }
            self.media
                .review_manual_grab(
                    item_id,
                    &candidate,
                    Some(item.quality_profile.clone()),
                    requested_nodes,
                    force,
                )
                .await?
        } else if monarr_db::CatalogCoverage::supports(item.kind) {
            self.gate(item.kind.catalog_module()?)?;
            if !item.monitored {
                return Err(MonarrError::Policy(
                    "catalog item must be monitored for grab".into(),
                ));
            }
            if force {
                return Err(MonarrError::Policy(
                    "force bypass is not allowed for catalog grab".into(),
                ));
            }
            if let Some(v) = req.get("profile").filter(|v| !v.is_null()) {
                let p = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MonarrError::Parse("profile must be a nonempty string".into())
                    })?;
                item.quality_profile = p.to_string();
            }
            let expected = req
                .get("policy_revision")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse("policy_revision must be a nonempty string".into())
                })?;
            if requested_nodes.is_empty() || requested_nodes.iter().any(|id| id.trim().is_empty()) {
                return Err(MonarrError::Policy(
                    "catalog grab requires nonempty explicit target node ids".into(),
                ));
            }
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            let selector =
                monarr_db::CatalogCoverage::acquisition_selector(&item, &nodes, &requested_nodes)?;
            let canonical_nodes =
                monarr_db::CatalogCoverage::acquisition_targets(&item, &nodes, &selector)?;
            if canonical_nodes != requested_nodes {
                return Err(MonarrError::Policy(
                    "catalog grab node_ids must match canonical order".into(),
                ));
            }
            let (reviewed_nodes, eval) = self
                .media
                .review_manual_grab(
                    item_id,
                    &candidate,
                    Some(item.quality_profile.clone()),
                    requested_nodes.clone(),
                    false,
                )
                .await?;
            if reviewed_nodes.is_empty() || reviewed_nodes != requested_nodes {
                return Err(MonarrError::Policy(
                    "release does not match the requested catalog nodes".into(),
                ));
            }
            if eval.policy_revision.as_deref() != Some(expected) {
                return Err(MonarrError::Policy(
                    "scoring policy changed, review the release again".into(),
                ));
            }
            (reviewed_nodes, eval)
        } else {
            let (decision, eval) = monarr_scoring::evaluate_candidate_canonical(
                &self.db,
                &item,
                &candidate.title,
                candidate.size_bytes,
            )
            .await?;
            if !decision.approved {
                return Err(MonarrError::Policy(
                    "release rejected by scoring policy".into(),
                ));
            }
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            if requested_nodes
                .iter()
                .any(|id| !nodes.iter().any(|n| &n.id == id))
            {
                return Err(MonarrError::Policy("invalid catalog node".into()));
            }
            (requested_nodes, eval)
        };
        // Callers can bind approval to the exact policy shown at search time.
        // Re-evaluation above remains mandatory even for a matching revision.
        if let Some(expected) = req.get("policy_revision") {
            let expected = expected.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                MonarrError::Parse("policy_revision must be a nonempty string".into())
            })?;
            if eval.policy_revision.as_deref() != Some(expected) {
                return Err(MonarrError::Policy(
                    "scoring policy changed, review the release again".into(),
                ));
            }
        }
        let default_category = self
            .config
            .read()
            .await
            .media
            .domain_automation(item.kind)
            .download_category;
        let category = req
            .get("category")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| (!default_category.is_empty()).then_some(default_category));
        let binding = self
            .media
            .grab_candidate_on_instance(item_id, node_ids, &candidate, &eval, category, instance)
            .await?;
        let mut response =
            serde_json::to_value(&binding).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(attempt) = self
            .db
            .torrent_attempts_for_hash(&binding.info_hash)
            .await?
            .into_iter()
            .find(|a| a.job_id == binding.id)
        {
            response["attempt"] = serde_json::json!(attempt.reference()?);
        }
        Ok(response)
    }

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_add_library_node(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "add_library_node")
            .await?;
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if item.kind == MediaKind::Music {
            let node = parse_music_library_node(item_id, &req)?;
            let saved = upsert_music_library_node(&self.db, node).await?;
            return serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        if item.kind == MediaKind::Tv {
            #[cfg(all(feature = "media-tv", feature = "media-feeds"))]
            if req.get("youtube_edition_source").is_some() {
                return self.setup_edition_schedule(&item, req).await;
            }
            #[cfg(all(feature = "media-tv", feature = "media-feeds"))]
            if let Some(id) = req.get("check_existing_episode_id") {
                let id = id
                    .as_str()
                    .filter(|id| {
                        !id.trim().is_empty()
                            && req["youtube_after_completed_playback"] == true
                            && req.as_object().is_some_and(|o| o.len() == 2)
                    })
                    .ok_or_else(|| {
                        MonarrError::Parse(
                            "Expected only an episode ID and completed-playback flag.".into(),
                        )
                    })?;
                return self.queue_completed_lookup(&item, id).await;
            }
            let node = parse_tv_library_node(item_id, &req)?;
            #[cfg(all(feature = "media-tv", feature = "media-feeds"))]
            let completion = if req["youtube_after_completed_playback"] == true {
                Some(self.youtube_completion_request(&item, &node, false)?)
            } else {
                None
            };
            let saved = upsert_tv_library_node(&self.db, node).await?;
            #[cfg(all(feature = "media-tv", feature = "media-feeds"))]
            if MediaManager::youtube_series(&item) {
                self.media.request_youtube_matching().await;
                if let Some(request) = completion {
                    *self
                        .youtube_completed_request
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(request);
                }
            }
            return serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()));
        }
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

    #[cfg(feature = "media-library")]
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

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-illustrated"
    ))]
    pub(super) async fn cp_calendar_events(
        &self,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Value> {
        self.gate_any(&[
            ModuleId::MediaTv,
            ModuleId::MediaMovies,
            ModuleId::MediaMusic,
            ModuleId::MediaBooks,
            ModuleId::MediaIllustrated,
        ])?;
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
                    Some(k) => {
                        !k.is_restricted()
                            && k.catalog_module()
                                .is_ok_and(|id| self.registry.is_enabled_sync(id))
                    }
                    None => false,
                }
            });
            let new_len = items.len();
            if let Some(obj) = cal.as_object_mut() {
                obj.insert("count".to_string(), Value::from(new_len));
            }
        }
        // The dates matter more than the pictures.
        if let Err(e) = self.add_calendar_posters(&mut cal).await {
            tracing::warn!(error = %e, "calendar entries are missing their posters");
        }

        Ok(cal)
    }

    pub(super) async fn cp_quality_profile_upsert(&self, req: Value) -> Result<Value> {
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        self.gate_media_kind(Some(kind))?;
        self.ensure_mutations_allowed_for_kind(kind, "quality_profile_upsert")
            .await?;
        let create_only = match req.get("create_only") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(MonarrError::Parse("create_only must be a boolean".into())),
        };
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
            .unwrap_or_default();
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
        let row =
            monarr_scoring::trash_sync::save_editor_quality_profile(&self.db, row, create_only)
                .await?;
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
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        self.gate_media_kind(Some(kind))?;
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

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_manual_import_execute(&self, body: Value) -> Result<Value> {
        self.gate_media_kind(None)?;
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
        if items.is_empty() {
            self.ensure_mutations_allowed("manual_import_execute")
                .await?;
        }
        let mut checked_items = std::collections::HashSet::new();
        for item in &items {
            if item.catalog_item_id.trim().is_empty() {
                return Err(MonarrError::Parse("missing 'catalog_item_id'".into()));
            }
            if !checked_items.insert(item.catalog_item_id.clone()) {
                continue;
            }
            let cat = self
                .db
                .get_catalog_item(&item.catalog_item_id)
                .await?
                .ok_or_else(|| {
                    MonarrError::NotFound(format!(
                        "catalog item '{}' not found",
                        item.catalog_item_id
                    ))
                })?;
            self.gate_media_kind(Some(cat.kind))?;
            self.ensure_mutations_allowed_for_kind(cat.kind, "manual_import_execute")
                .await?;
        }
        self.media.manual_import_execute(items).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    pub(super) async fn cp_discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        let mk = match MediaKind::parse(kind) {
            Some(kind @ (MediaKind::Tv | MediaKind::Movie)) => kind,
            _ => return Err(MonarrError::Parse("unsupported discovery kind".into())),
        };
        let mt = if mk == MediaKind::Tv { "tv" } else { "movie" };
        self.gate_any(&[ModuleId::Requests, mk.catalog_module()?])?;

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
            if let Some(val) = self.local_catalog_discover_detail(mk, tid).await? {
                return Ok(val);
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
        if let Some(kind) = req
            .get("kind")
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
        {
            kind.ensure_public_catalog()?;
        }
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

    #[cfg(feature = "media-library")]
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
        if let Some(version) = item_id.strip_prefix(super::poster_sheet::SHEET_ID) {
            return self.cp_poster_sheet(version).await;
        }
        self.cp_artwork_bytes(item_id, kind, season, source).await
    }

    /// The caller has already checked access to the item.
    #[cfg(feature = "media-library")]
    pub(super) async fn cp_artwork_bytes(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
    ) -> Result<(Vec<u8>, String)> {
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

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_bulk_delete_catalog_items(
        &self,
        req: Value,
        preview: bool,
    ) -> Result<Value> {
        self.gate_media_kind(None)?;
        let item_ids: Vec<String> = serde_json::from_value(
            req.get("item_ids")
                .or_else(|| req.get("ids"))
                .cloned()
                .unwrap_or_default(),
        )
        .map_err(|_| MonarrError::Parse("expected an array of catalog IDs".into()))?;
        for id in &item_ids {
            self.gate_catalog_item(id).await?;
        }
        if preview {
            let report = self.media.bulk_catalog_delete_preview(&item_ids).await?;
            return serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        self.ensure_mutations_allowed("bulk_delete_catalog_items")
            .await?;
        for id in &item_ids {
            self.ensure_item_mutations_allowed(id, "bulk_delete_catalog_items")
                .await?;
        }
        let opts = serde_json::from_value(req.get("options").unwrap_or(&req).clone())
            .map_err(|e| MonarrError::Parse(format!("invalid delete options: {e}")))?;
        let digest = req.get("review_digest").and_then(Value::as_str);
        let rep = self
            .media
            .bulk_delete_catalog_items(&item_ids, opts, digest)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_add_import_exclusion(&self, req: Value) -> Result<Value> {
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.gate_media_kind(Some(kind))?;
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

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_upsert_delay_profile(&self, req: Value) -> Result<Value> {
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.gate_media_kind(Some(kind))?;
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

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_upsert_release_profile(&self, req: Value) -> Result<Value> {
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind '{kind_str}'")))?;
        self.gate_media_kind(Some(kind))?;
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
        self.gate(kind.catalog_module()?)?;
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
    pub(super) async fn is_restricted_catalog_item(&self, item_id: &str) -> Result<bool> {
        let item_id = item_id.to_string();
        self.db
            .with_conn(move |conn| {
                let restricted: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM catalog_items
                             WHERE id = ?1 AND monarr_restricted_kind(kind)
                         )",
                        monarr_db::rusqlite::params![item_id],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(restricted)
            })
            .await
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        if item_id.starts_with("__wanted__") {
            return self.compute_wanted_subtitle_slots(item_id).await;
        }
        let restricted = self.is_restricted_catalog_item(item_id).await?;
        let (binding, profile, item_opt, files) = if restricted {
            let default_profile =
                monarr_postprocess::providers::resolve_effective_profile_for_item(
                    &self.db,
                    "__monarr_missing__",
                )
                .await?;
            (None, default_profile, None, Vec::new())
        } else {
            let binding =
                monarr_postprocess::providers::get_item_subtitle_profile(&self.db, item_id).await?;
            let profile = monarr_postprocess::providers::resolve_effective_profile_for_item(
                &self.db, item_id,
            )
            .await?;
            let item_opt = self.db.get_catalog_item(item_id).await?;
            let files =
                monarr_postprocess::subtitle_module::list_item_tracks(&self.db, item_id).await?;
            (binding, profile, item_opt, files)
        };
        let is_movie = item_opt
            .as_ref()
            .is_some_and(|it| matches!(it.kind, MediaKind::Movie));
        let now = chrono::Utc::now();
        let mut links = monarr_postprocess::postprocess::captions::links(&self.db, item_id).await?;
        let item = item_id.to_owned();
        let mut captions=self.db.with_conn(move |conn|{
            let mut stmt=conn.prepare(
                "SELECT media_file_id, id, status, last_error, json_extract(result_json,'$.stage'),
                        json_extract(detail_json,'$.action'), json_extract(detail_json,'$.series'),
                        json_extract(detail_json,'$.language'), json_extract(result_json,'$.skipped')
                   FROM postprocess_jobs WHERE catalog_item_id=?1 AND module_id='subtitles' AND dry_run=0
                    AND json_extract(detail_json,'$.action') IN ('youtube_captions','transcribe_audio')
                    AND media_file_id IS NOT NULL ORDER BY created_at DESC, rowid DESC")
                .map_err(|e|MonarrError::Database(e.to_string()))?;
            let jobs=stmt.query_map([item],|row|Ok((row.get::<_,String>(0)?,json!({
                "id":row.get::<_,String>(1)?, "status":row.get::<_,String>(2)?,
                "error":row.get::<_,Option<String>>(3)?, "stage":row.get::<_,Option<String>>(4)?,
                "action":row.get::<_,String>(5)?, "series":row.get::<_,Option<bool>>(6)?.unwrap_or(false),
                "language":row.get::<_,Option<String>>(7)?, "skipped":row.get::<_,Option<String>>(8)?
            })))).map_err(|e|MonarrError::Database(e.to_string()))?;
            let mut map=std::collections::HashMap::new();
            for job in jobs {
                let (fid,info)=job.map_err(|e|MonarrError::Database(e.to_string()))?;
                map.entry(fid).or_insert(info);
            }
            Ok(map)
        }).await?;
        // Match the provider result in the displayed snapshot. A track could
        // have been replaced between reading the files and looking up blocks.
        let has_provider_tracks = files.iter().flat_map(|file| &file.tracks).any(|track| {
            track
                .provider
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                && track
                    .provider_sub_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        });
        let block_rows = if has_provider_tracks {
            let item = item_id.to_owned();
            self.db
                .with_conn(move |conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT b.media_file_id, b.provider, b.provider_sub_id, b.id
                             FROM subtitle_blacklist b
                             JOIN media_files f ON f.id = b.media_file_id AND f.catalog_item_id = b.catalog_item_id
                             JOIN catalog_items c ON c.id = b.catalog_item_id
                             WHERE f.catalog_item_id = ?1 AND f.superseded = 0
                               AND NOT monarr_restricted_kind(c.kind)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([item], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?, row.get::<_, String>(3)?))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                        .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?
        } else {
            Vec::new()
        };
        let blocks: std::collections::HashMap<_, _> = block_rows
            .iter()
            .map(|(file, provider, release, id)| ((file, provider, release), id))
            .collect();
        let mut file_views = Vec::with_capacity(files.len());
        for monarr_postprocess::subtitle_module::FileTrackListing {
            file: mf,
            tracks: db_tracks,
            sidecars,
            probe,
        } in files
        {
            let embedded_known = probe.is_some();
            let audio_verified = probe.as_ref().is_some_and(|p| p.audio_verified);
            let (embedded_tracks, audio_langs) = probe
                .map(|p| (p.tracks, p.audio_languages))
                .unwrap_or_default();
            // A DB entry for a missing file is not a present sidecar. Untracked
            // files can satisfy a slot, but never receive actionable DB IDs.
            let on_disk: std::collections::HashSet<_> =
                sidecars.iter().map(|sc| sc.path.as_path()).collect();
            let recorded: Vec<_> = db_tracks
                .iter()
                .filter(|t| {
                    t.catalog_item_id == mf.catalog_item_id
                        && on_disk.contains(std::path::Path::new(&t.path))
                })
                .cloned()
                .collect();
            let merged = monarr_postprocess::subtitle_module::merge_sidecar_rows(
                &mf.id,
                &mf.catalog_item_id,
                &sidecars,
                &recorded,
                now,
            );
            let missing_slots: Vec<monarr_postprocess::WantedLanguageSlot> =
                if let Some(prof) = profile.as_ref().filter(|_| embedded_known) {
                    monarr_postprocess::evaluate_profile_for_file(
                        prof,
                        &audio_langs,
                        &embedded_tracks,
                        &merged,
                        is_movie,
                        now,
                    )
                    .into_iter()
                    .filter(|s| s.needs_download || s.is_upgrade)
                    .collect()
                } else {
                    Vec::new()
                };
            let language_flags = monarr_postprocess::subtitle_coverage::language_flags(
                &audio_langs,
                &embedded_tracks,
                &merged,
                &missing_slots,
            );
            let download_blocks: std::collections::BTreeMap<_, _> = db_tracks
                .iter()
                .filter(|t| t.media_file_id == mf.id && t.catalog_item_id == mf.catalog_item_id)
                .filter_map(|t| {
                    let key = (&mf.id, t.provider.as_ref()?, t.provider_sub_id.as_ref()?);
                    blocks.get(&key).map(|&id| (&t.id, id))
                })
                .collect();
            file_views.push(json!({
                "caption_job":captions.remove(&mf.id),
                "youtube_ids":links.remove(&mf.id).unwrap_or_default(),
                "media_file_id": mf.id,
                "quality_label": mf.quality_label,
                "language_flags": language_flags,
                "audio_verified": audio_verified,
                "path": mf.path,
                "tracks": db_tracks.clone(),
                "sidecar_tracks": db_tracks,
                "download_blocks": download_blocks,
                "embedded_known": embedded_known,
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
        Ok(json!({
            "item_id": item_id,
            "profile_id": profile_id,
            "disabled": disabled,
            "profile": profile,
            "files": file_views,
            "caption_tools":monarr_postprocess::postprocess::captions::capabilities(),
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
            if !item_id.trim().is_empty() && item_id != fid && item_id != found.catalog_item_id {
                return Err(MonarrError::NotFound(format!(
                    "media file '{fid}' not found"
                )));
            }
            if item_opt
                .as_ref()
                .is_none_or(|it| it.id != found.catalog_item_id)
            {
                item_opt = self.db.get_catalog_item(&found.catalog_item_id).await?;
            }
            if item_opt.is_none() {
                return Err(MonarrError::NotFound(format!(
                    "media file '{fid}' not found"
                )));
            }
            found
        } else {
            let item_ref = item_opt.as_ref().ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
            let mut files = self.db.list_media_files(Some(item_ref.id.clone())).await?;
            if files.len() > 1 {
                return Err(MonarrError::Parse(
                    "Choose the video to search for subtitles.".into(),
                ));
            }
            files
                .pop()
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
            .unwrap_or_default();
        if langs.is_empty() {
            return Err(MonarrError::Policy(
                "select a subtitle profile with at least one language to search".into(),
            ));
        }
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
        let mut searches = 0;
        let mut deferred = None;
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
            let report = monarr_postprocess::providers::search_providers_parallel_with_status(
                &self.db,
                &providers,
                &query,
                profile.as_ref(),
            )
            .await;
            searches += report.searched_count;
            deferred = deferred
                .or(report.deferred_backoff_until)
                .or(report.opensubtitles_wait_until);
            for c in report.candidates {
                let k = (
                    c.candidate.provider.clone(),
                    c.candidate.provider_sub_id.clone(),
                    c.candidate.language.clone(),
                );
                if seen_keys.insert(k) {
                    all_candidates.push(c);
                }
            }
            all_errors.extend(report.diagnostics);
        }
        all_candidates.sort_by_key(|a| std::cmp::Reverse(a.breakdown.score_pct));
        Ok(json!({
            "item_id": item.id,
            "media_file_id": mf.id,
            "languages": langs,
            "season": season,
            "episode": episode,
            "count": all_candidates.len(),
            "candidates": all_candidates,
            "errors": all_errors,
            "searches": searches,
            "waiting_until":deferred,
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
            Some("delete_track") => return self.cp_subtitles_delete_track(&req).await,
            Some("manual_upload") => return self.subtitles_handle_manual_upload(&req).await,
            Some("blacklist_track" | "unblock_track") => {
                return self.subtitles_handle_blacklist_track(&req).await
            }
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
        if action.as_deref() == Some("transcribe_show") {
            let cid = item_id
                .as_deref()
                .ok_or_else(|| MonarrError::Parse("Select a show.".into()))?;
            if self.is_restricted_catalog_item(cid).await? {
                return Err(MonarrError::NotFound("Show not found.".into()));
            }
            let summary =
                monarr_postprocess::postprocess::captions::transcribe_show(&self.db, cid, &req)
                    .await?;
            if summary["queued"].as_u64().unwrap_or(0) != 0 {
                self.postprocess_worker.notify_wakeup();
                self.wanted_subtitles_cache.invalidate();
            }
            return Ok(summary);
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
        if action.as_deref() == Some("caption_languages")
            || monarr_postprocess::postprocess::captions::is_caption_job(&req)
        {
            let cid = spec
                .catalog_item_id
                .as_deref()
                .ok_or_else(|| MonarrError::Parse("Select a title.".into()))?;
            let fid = spec.media_file_id.as_deref().unwrap_or_default();
            if self.is_restricted_catalog_item(cid).await? {
                return Err(MonarrError::NotFound("Media file not found".into()));
            }
            if action.as_deref() == Some("caption_languages") {
                return monarr_postprocess::postprocess::captions::languages(
                    &self.db,
                    &self.admission,
                    cid,
                    fid,
                    &req,
                )
                .await;
            }
            let detail =
                monarr_postprocess::postprocess::captions::prepare(&self.db, cid, fid, &req)
                    .await?;
            let rev = format!("{fid}:{}", detail["file_revision"]);
            let identity = detail.to_string();
            spec.detail_json = detail;
            spec.max_attempts = 1;
            spec = spec.with_dedup_identity(rev, "subtitle_fetch", identity);
        } else {
            spec.detail_json = req;
        }
        let job = self.postprocess_worker.enqueue(&spec).await?;
        self.postprocess_worker.notify_wakeup();
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_sync(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_sync").await?;
        match subtitle_track_sync::parse_subtitles_sync_request(&req)? {
            subtitle_track_sync::SubtitlesSyncTarget::TrackId {
                track_id,
                audio_stream_index,
            } => {
                self.cp_subtitles_sync_by_track_id(
                    &track_id,
                    audio_stream_index,
                    req.get("expected"),
                )
                .await
            }
            subtitle_track_sync::SubtitlesSyncTarget::Paths {
                video_path,
                sidecar_path,
                audio_stream_index,
            } => {
                match self
                    .cp_subtitles_sync_by_paths(
                        video_path.clone(),
                        sidecar_path.clone(),
                        audio_stream_index,
                    )
                    .await
                {
                    Err(MonarrError::NotFound(msg))
                        if msg.contains("verified media file for video_path not found") =>
                    {
                        let eng = self.build_subtitle_sync_engine(audio_stream_index).await;
                        let outcome = eng.sync_sidecar(&video_path, &sidecar_path, None).await;
                        self.wanted_subtitles_cache.invalidate();
                        serde_json::to_value(outcome)
                            .map_err(|e| MonarrError::Internal(e.to_string()))
                    }
                    other => other,
                }
            }
        }
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn cp_subtitles_blacklist(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        #[derive(serde::Serialize)]
        struct Block {
            #[serde(flatten)]
            entry: monarr_postprocess::SubtitleBlacklistRow,
            title: String,
        }

        let item = item_id.map(str::to_owned);
        let rows = self.db.with_conn(move |conn| {
            // Keep the item view in active file order and the global history
            // limited to the last 200 blocks, including superseded files.
            let scope = if item.is_some() {
                "AND f.catalog_item_id = ?1 AND f.superseded = 0
                 ORDER BY f.path, b.created_at DESC, b.id"
            } else {
                "ORDER BY b.created_at DESC, b.id LIMIT 200"
            };
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT b.id, b.media_file_id, b.catalog_item_id, b.provider, b.provider_sub_id,
                            b.language, b.release_name, b.reason, b.created_at, c.title,
                            CASE WHEN c.kind = 'tv' OR TRIM(c.title) = '' THEN f.path ELSE '' END
                     FROM subtitle_blacklist b
                     JOIN media_files f ON f.id = b.media_file_id AND f.catalog_item_id = b.catalog_item_id
                     JOIN catalog_items c ON c.id = b.catalog_item_id
                     WHERE NOT monarr_restricted_kind(c.kind) {scope}"
                ))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(monarr_db::rusqlite::params_from_iter(item.iter()), |r| {
                    let cr: String = r.get(8)?;
                    let title: String = r.get(9)?;
                    let path: String = r.get(10)?;
                    let name = path.rsplit(['/', '\\']).next().unwrap_or_default().trim();
                    let title = match (title.trim(), name) {
                        ("", name) => name.to_owned(),
                        (title, "") => title.to_owned(),
                        (title, name) if title != name => format!("{title} · {name}"),
                        (title, _) => title.to_owned(),
                    };
                    Ok(Block {
                        title,
                        entry: monarr_postprocess::SubtitleBlacklistRow {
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
                        },
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                .map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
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
        if let Some(obj) = spec.detail_json.as_object() {
            for k in obj.keys() {
                if matches!(
                    k.to_ascii_lowercase().as_str(),
                    "ffmpeg_bin" | "ffprobe_bin" | "media_roots"
                ) {
                    return Err(MonarrError::Policy(format!(
                        "detail_json key '{k}' is forbidden; binary paths and media roots come strictly from server config"
                    )));
                }
            }
        }
        let job = self.postprocess_worker.enqueue(&spec).await?;
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    pub(super) async fn cp_sonarr_compat_episode_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_mutations_allowed_for_kind(
            MediaKind::Tv,
            "sonarr_compat_episode_file_update_batch",
        )
        .await?;
        let rows = self
            .media
            .sonarr_compat_episode_file_update_batch(updates)
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-movies")]
    pub(super) async fn cp_radarr_compat_movie_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_mutations_allowed_for_kind(
            MediaKind::Movie,
            "radarr_compat_movie_file_update_batch",
        )
        .await?;
        let rows = self
            .media
            .radarr_compat_movie_file_update_batch(updates)
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-music")]
    pub(super) async fn cp_lidarr_compat_track_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        self.ensure_mutations_allowed_for_kind(
            MediaKind::Music,
            "lidarr_compat_track_file_update_batch",
        )
        .await?;
        let rows = self
            .media
            .lidarr_compat_track_file_update_batch(updates)
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music"
    ))]
    pub(super) async fn cp_arr_compat_custom_filters(
        &self,
        domain: &str,
        principal: &str,
        op: Value,
    ) -> Result<Value> {
        use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
        const MAX_FILTERS_PER_PRINCIPAL: usize = 64;
        const MAX_FILTER_JSON_BYTES: usize = 16 * 1024;

        let dom = domain.trim().to_ascii_lowercase();
        let (module_id, media_kind) = match dom.as_str() {
            "sonarr" => (ModuleId::MediaTv, MediaKind::Tv),
            "radarr" => (ModuleId::MediaMovies, MediaKind::Movie),
            "lidarr" => (ModuleId::MediaMusic, MediaKind::Music),
            _ => {
                return Err(MonarrError::Parse(format!(
                    "unsupported arr custom filter domain '{domain}'"
                )));
            }
        };
        self.gate(module_id)?;

        let principal_clean = principal.trim();
        if principal_clean.is_empty()
            || principal_clean.len() > 128
            || principal_clean.contains("..")
            || !principal_clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'-'))
        {
            return Err(MonarrError::Parse(
                "invalid principal key for arr custom filters".into(),
            ));
        }

        let Some(op_obj) = op.as_object() else {
            return Err(MonarrError::Parse(
                "arr custom filter op must be a JSON object".into(),
            ));
        };
        let action = op_obj
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing custom filter 'action'".into()))?;
        if !matches!(action, "list" | "upsert" | "delete") {
            return Err(MonarrError::Parse(format!(
                "unsupported custom filter action '{action}'"
            )));
        }
        if action != "list" {
            self.ensure_mutations_allowed_for_kind(media_kind, "arr_compat_custom_filters")
                .await?;
        }

        let kv_key = format!("arr.custom_filters.v1.{dom}.{principal_clean}");

        #[derive(serde::Serialize, serde::Deserialize)]
        struct StoredCustomFilters {
            next_id: i64,
            items: Vec<Value>,
        }
        impl Default for StoredCustomFilters {
            fn default() -> Self {
                Self {
                    next_id: 1,
                    items: Vec::new(),
                }
            }
        }

        match action {
            "list" => {
                self.db
                    .with_conn(move |conn| {
                        let db_err =
                            |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                        let raw: Option<String> = conn
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key = ?1",
                                params![&kv_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        let state: StoredCustomFilters = raw
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default();
                        Ok(Value::Array(state.items))
                    })
                    .await
            }
            "upsert" => {
                let target_id = match op_obj.get("id").filter(|v| !v.is_null()) {
                    Some(v) => {
                        let id = v.as_i64().filter(|&n| n > 0).ok_or_else(|| {
                            MonarrError::Parse(
                                "custom filter 'id' must be a positive integer".into(),
                            )
                        })?;
                        Some(id)
                    }
                    None => None,
                };
                let filter_val = op_obj
                    .get("filter")
                    .ok_or_else(|| MonarrError::Parse("missing 'filter' payload".into()))?;
                let mut filter_obj = filter_val
                    .as_object()
                    .ok_or_else(|| {
                        MonarrError::Parse("custom filter payload must be a JSON object".into())
                    })?
                    .clone();
                if let Some(label_v) = filter_obj.get("label").filter(|v| !v.is_null()) {
                    let s = label_v.as_str().ok_or_else(|| {
                        MonarrError::Parse("custom filter 'label' must be a string".into())
                    })?;
                    if s.chars().any(|c| c.is_control())
                        || s.trim().is_empty()
                        || s.trim().chars().count() > 128
                    {
                        return Err(MonarrError::Parse(
                            "custom filter 'label' must be 1..=128 non-control characters".into(),
                        ));
                    }
                }
                if let Some(type_v) = filter_obj.get("type").filter(|v| !v.is_null()) {
                    let s = type_v.as_str().ok_or_else(|| {
                        MonarrError::Parse("custom filter 'type' must be a string".into())
                    })?;
                    if s.chars().any(|c| c.is_control())
                        || s.trim().is_empty()
                        || s.trim().chars().count() > 64
                    {
                        return Err(MonarrError::Parse(
                            "custom filter 'type' must be 1..=64 non-control characters".into(),
                        ));
                    }
                }
                if let Some(filters_v) = filter_obj.get("filters").filter(|v| !v.is_null()) {
                    let arr = filters_v.as_array().ok_or_else(|| {
                        MonarrError::Parse("custom filter 'filters' must be an array".into())
                    })?;
                    if arr.len() > 64 {
                        return Err(MonarrError::Parse(
                            "custom filter 'filters' exceeds 64 entries".into(),
                        ));
                    }
                }
                let serialized_len = serde_json::to_vec(&filter_obj)
                    .map_err(|e| MonarrError::Parse(e.to_string()))?
                    .len();
                if serialized_len > MAX_FILTER_JSON_BYTES {
                    return Err(MonarrError::Parse(
                        "custom filter payload exceeds maximum size".into(),
                    ));
                }

                let now_s = Utc::now().to_rfc3339();
                self.db
                    .with_conn(move |conn| {
                        let db_err =
                            |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                        let tx = conn
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .map_err(db_err)?;
                        let raw: Option<String> = tx
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key = ?1",
                                params![&kv_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        let mut state: StoredCustomFilters = raw
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default();
                        let saved = if let Some(id) = target_id {
                            let Some(slot) = state
                                .items
                                .iter_mut()
                                .find(|item| item.get("id").and_then(Value::as_i64) == Some(id))
                            else {
                                return Err(MonarrError::NotFound(format!(
                                    "custom filter {id} not found"
                                )));
                            };
                            filter_obj.insert("id".to_owned(), json!(id));
                            let updated = Value::Object(filter_obj);
                            *slot = updated.clone();
                            updated
                        } else {
                            if state.items.len() >= MAX_FILTERS_PER_PRINCIPAL {
                                return Err(MonarrError::Policy(format!(
                                    "custom filter limit ({MAX_FILTERS_PER_PRINCIPAL}) exceeded for principal"
                                )));
                            }
                            let assigned = state.next_id.max(1);
                            state.next_id = assigned.saturating_add(1);
                            filter_obj.insert("id".to_owned(), json!(assigned));
                            let created = Value::Object(filter_obj);
                            state.items.push(created.clone());
                            created
                        };
                        let encoded = serde_json::to_string(&state)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "INSERT INTO kv_settings (key, value_json, updated_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET
                               value_json = excluded.value_json,
                               updated_at = excluded.updated_at",
                            params![&kv_key, encoded, now_s],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)?;
                        Ok(saved)
                    })
                    .await
            }
            "delete" => {
                let target_id = op_obj
                    .get("id")
                    .and_then(Value::as_i64)
                    .filter(|&n| n > 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("custom filter delete requires positive 'id'".into())
                    })?;
                let now_s = Utc::now().to_rfc3339();
                self.db
                    .with_conn(move |conn| {
                        let db_err =
                            |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                        let tx = conn
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .map_err(db_err)?;
                        let raw: Option<String> = tx
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key = ?1",
                                params![&kv_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        let mut state: StoredCustomFilters = raw
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default();
                        let before = state.items.len();
                        state.items.retain(|item| {
                            item.get("id").and_then(Value::as_i64) != Some(target_id)
                        });
                        if state.items.len() == before {
                            return Err(MonarrError::NotFound(format!(
                                "custom filter {target_id} not found"
                            )));
                        }
                        let encoded = serde_json::to_string(&state)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "INSERT INTO kv_settings (key, value_json, updated_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET
                               value_json = excluded.value_json,
                               updated_at = excluded.updated_at",
                            params![&kv_key, encoded, now_s],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)?;
                        Ok(json!({ "deleted": true, "id": target_id }))
                    })
                    .await
            }
            _ => unreachable!("validated action"),
        }
    }
}

#[cfg(feature = "requests")]
fn resolve_plex_tv_base_url(raw_override: Option<&Value>) -> Result<(String, bool)> {
    let Some(val) = raw_override.filter(|v| !v.is_null()) else {
        return Ok((monarr_plex::auth::DEFAULT_PLEX_TV_BASE.to_string(), false));
    };
    let raw = val
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MonarrError::Policy("untrusted plex_tv_base_url override is not allowed".into())
        })?;
    if raw.strip_suffix('/').unwrap_or(raw) == monarr_plex::auth::DEFAULT_PLEX_TV_BASE {
        return Ok((monarr_plex::auth::DEFAULT_PLEX_TV_BASE.to_string(), false));
    }
    #[cfg(test)]
    if let Some(loopback) = validate_test_loopback_plex_tv_base_url(raw) {
        return Ok((loopback, true));
    }
    Err(MonarrError::Policy(
        "untrusted plex_tv_base_url override is not allowed".into(),
    ))
}

#[cfg(all(test, feature = "requests"))]
fn validate_test_loopback_plex_tv_base_url(raw: &str) -> Option<String> {
    if raw.contains('@') || raw.contains('?') || raw.contains('#') {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let is_literal_loopback = match parsed.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(_) => false,
    };
    if !is_literal_loopback {
        return None;
    }
    let port = parsed.port().filter(|&p| p > 0)?;
    if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    Some(format!("{}://{host}:{port}", parsed.scheme()))
}

#[cfg(any(feature = "requests", feature = "media-tv", feature = "media-movies"))]
fn parse_tmdb_external_id_strict(raw: &str) -> (bool, Option<u64>) {
    let trimmed = raw.trim();
    let is_tmdb = trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("tmdb:"));
    if !is_tmdb {
        return (false, None);
    }
    let tid = trimmed
        .get(5..)
        .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|rest| rest.parse::<u64>().ok())
        .filter(|&id| id > 0);
    (true, tid)
}

#[cfg(any(feature = "requests", feature = "media-tv", feature = "media-movies"))]
fn catalog_item_matches_tmdb_id(
    cat: &monarr_core::CatalogItem,
    kind: MediaKind,
    tmdb_id: u64,
) -> Result<bool> {
    if cat.kind != kind || cat.kind.is_restricted() || tmdb_id == 0 {
        return Ok(false);
    }
    let (ext_is_tmdb, ext_tid) = cat
        .external_id
        .as_deref()
        .map(parse_tmdb_external_id_strict)
        .unwrap_or((false, None));
    let meta_val = cat.metadata_json.get("tmdb_id").filter(|v| !v.is_null());
    let meta_tid = meta_val.and_then(Value::as_u64).filter(|&id| id > 0);

    let matches_ext = ext_tid == Some(tmdb_id);
    let matches_meta = meta_tid == Some(tmdb_id);
    if !matches_ext && !matches_meta {
        return Ok(false);
    }
    if (ext_is_tmdb && ext_tid != Some(tmdb_id))
        || (meta_val.is_some() && meta_tid != Some(tmdb_id))
    {
        return Err(MonarrError::Policy(format!(
            "conflicting TMDB identity on {} catalog item for tmdb:{tmdb_id}",
            kind.as_str()
        )));
    }
    Ok(true)
}

#[cfg(any(feature = "requests", feature = "media-tv", feature = "media-movies"))]
fn parse_imdb_id_strict(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix("tt")?;
    if (7..=10).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_digit()) {
        Some(raw)
    } else {
        None
    }
}

#[cfg(any(feature = "requests", feature = "media-tv", feature = "media-movies"))]
fn safe_http_url_str(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw != raw.trim()
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let parsed = monarr_kernel::http::validate_http_url_with_policy(
        raw,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )
    .ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.as_str() != raw
    {
        return None;
    }
    Some(parsed.into())
}

#[cfg(any(feature = "requests", feature = "media-tv", feature = "media-movies"))]
fn safe_http_url_value(val: Option<&Value>) -> Value {
    val.and_then(Value::as_str)
        .and_then(safe_http_url_str)
        .map(Value::String)
        .unwrap_or(Value::Null)
}

#[cfg(any(feature = "requests", feature = "media-tv", feature = "media-movies"))]
impl MonarrRuntime {
    pub(super) async fn local_catalog_discover_detail(
        &self,
        kind: MediaKind,
        tmdb_id: u64,
    ) -> Result<Option<Value>> {
        if !matches!(kind, MediaKind::Movie | MediaKind::Tv) || tmdb_id == 0 {
            return Ok(None);
        }
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let items = self.db.list_catalog_items(Some(kind)).await?;
        let mut matched: Option<monarr_core::CatalogItem> = None;
        for cat in items {
            if catalog_item_matches_tmdb_id(&cat, kind, tmdb_id)? {
                if matched.is_some() {
                    return Err(MonarrError::Policy(format!(
                        "multiple catalog items match {} tmdb:{tmdb_id}",
                        kind.as_str()
                    )));
                }
                matched = Some(cat);
            }
        }
        let Some(cat) = matched else {
            return Ok(None);
        };

        let overview = cat
            .metadata_json
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        let poster_url = safe_http_url_value(cat.metadata_json.get("poster_url"));
        let backdrop_url = safe_http_url_value(cat.metadata_json.get("fanart_url"));
        let imdb_id_str = cat
            .metadata_json
            .get("imdb_id")
            .and_then(Value::as_str)
            .and_then(parse_imdb_id_strict)
            .map(ToOwned::to_owned);
        let tvdb_id = cat
            .metadata_json
            .get("tvdb_id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .or_else(|| {
                cat.external_id
                    .as_deref()
                    .and_then(|s| s.trim().strip_prefix("tvdb:"))
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .filter(|&id| id > 0)
            });
        let mut external_ids = serde_json::Map::new();
        if let Some(tvdb) = tvdb_id {
            external_ids.insert("tvdb_id".to_string(), json!(tvdb));
        }
        if let Some(ref imdb) = imdb_id_str {
            external_ids.insert("imdb_id".to_string(), json!(imdb));
        }

        let mut val = json!({
            "id": tmdb_id,
            "tmdb_id": tmdb_id,
            "media_type": mt,
            "kind": mt,
            "title": cat.title,
            "year": cat.year,
            "overview": overview,
            "poster_url": poster_url,
            "backdrop_url": backdrop_url,
            "imdb_id": imdb_id_str.map(|s| json!(s)).unwrap_or(Value::Null),
            "tvdb_id": tvdb_id.map(|n| json!(n)).unwrap_or(Value::Null),
            "external_ids": Value::Object(external_ids),
            "catalog_item_id": cat.id,
            "in_library": true,
            "monarr_status": cat.status,
        });
        if let Some(language) = cat.metadata_json["original_language"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            val["original_language"] = json!(language);
        }
        if kind == MediaKind::Tv {
            if let Ok(nodes) = self.db.list_catalog_nodes(&cat.id).await {
                let mut seasons = std::collections::BTreeSet::new();
                for n in nodes {
                    if matches!(
                        n.node_kind,
                        monarr_core::CatalogNodeKind::Season
                            | monarr_core::CatalogNodeKind::Episode
                    ) {
                        if let Some(sn) = n.index_number.filter(|&s| s >= 0) {
                            seasons.insert(sn);
                        }
                    }
                }
                if !seasons.is_empty() {
                    val["seasons"] = Value::Array(
                        seasons
                            .into_iter()
                            .map(|sn| json!({ "season_number": sn }))
                            .collect(),
                    );
                }
            }
        }
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        normalize_discover_detail_value(&mut val, mt, tmdb_id);
        Ok(Some(val))
    }
}

#[cfg(feature = "requests")]
#[allow(dead_code)]
impl MonarrRuntime {
    pub(super) async fn seerr_authenticate_plex_pin(
        &self,
        password_or_json: &str,
    ) -> Result<Value> {
        let trimmed = password_or_json.trim();
        let (pin_id_opt, code_opt, direct_token_opt, base_url_val_opt, allow_auto_create): (
            Option<u64>,
            Option<String>,
            Option<String>,
            Option<Value>,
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
                v.get("plex_tv_base_url").cloned(),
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

        let (tv_base, allow_private_test_loopback) =
            resolve_plex_tv_base_url(base_url_val_opt.as_ref())?;

        let (client_id, configured_machine_id) = {
            let cfg = self.config.read().await;
            let cid_opt = cfg
                .plex
                .client_identifier
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let mid = cfg.plex.machine_id.clone();
            drop(cfg);
            let cid = match cid_opt {
                Some(c) => c,
                None => {
                    #[cfg(feature = "plex")]
                    {
                        self.plex.client_id().to_string()
                    }
                    #[cfg(not(feature = "plex"))]
                    {
                        self.db
                            .get_or_init_kv_string("plex.client_identifier", || {
                                uuid::Uuid::new_v4().to_string()
                            })
                            .await?
                    }
                }
            };
            (cid, mid)
        };

        let configured_mid = configured_machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(
                    "Plex login requires a linked Plex server (plex.machine_id)".into(),
                )
            })?;

        let (plex_token, discovered_servers) = if let Some(tok) = direct_token_opt {
            let auth = PlexAuthClient::new(Some(&tv_base))?;
            let sec = SecretString::new(tok);
            let servers = auth.discover_servers(&client_id, &sec).await?;
            (sec, servers)
        } else if let Some(pin_id) = pin_id_opt {
            let auth = PlexAuthClient::new(Some(&tv_base))?;
            let check = match code_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(code) => {
                    auth.check_pin_with_code(&client_id, pin_id, Some(code))
                        .await?
                }
                None => auth.check_pin(&client_id, pin_id).await?,
            };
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

        if !discovered_servers
            .iter()
            .any(|s| s.machine_id == configured_mid)
        {
            return Err(MonarrError::Policy(
                "unauthorized: Plex account does not have access to this Plex server".into(),
            ));
        }

        let user_url = format!("{tv_base}/api/v2/user");
        let parsed_user_url =
            monarr_kernel::http::validate_http_url(&user_url, allow_private_test_loopback)?;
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
        let is_owner = discovered_servers
            .iter()
            .any(|s| s.owned && s.machine_id == configured_mid);
        let default_role = if is_owner && self.auth_service.count_admins().await? == 0 {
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
        use plex_friends::Import;
        let intent = Import::parse(req)?;
        let (tv_base, allow_private_test_loopback) =
            resolve_plex_tv_base_url(req.get("plex_tv_base_url"))?;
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
        let friends_url = format!("{tv_base}/api/v2/friends");
        let parsed_url =
            monarr_kernel::http::validate_http_url(&friends_url, allow_private_test_loopback)?;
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
        let (candidates, total) = plex_friends::candidates(&val)?;
        let mut eligible = self.auth_service.eligible_plex_friends(candidates).await?;
        let mut skipped = total - eligible.len();
        if matches!(intent, Import::Review) {
            let friends = eligible
                .iter()
                .map(|user| {
                    json!({
                        "id": user.plex_user_id,
                        "username": user.plex_username,
                    })
                })
                .collect::<Vec<_>>();
            return Ok(json!({"friends": friends, "skipped": skipped}));
        }
        if matches!(intent, Import::Selected(_)) {
            intent.select(&mut eligible)?;
            let count = self
                .auth_service
                .import_selected_plex_friends(eligible)
                .await?;
            return Ok(json!({"imported": count, "skipped": 0, "failed": 0}));
        }

        // Only the original bulk endpoint attempts every eligible friend.
        // Older clients expect the successfully created accounts as well as a count.
        let mut imported = Vec::new();
        let mut failed = 0usize;
        let mut first_error = None;
        for friend in eligible {
            match self.auth_service.import_plex_friend(friend).await {
                Ok(Some(user)) => imported.push(user),
                Ok(None) => skipped += 1,
                Err(err) => {
                    failed += 1;
                    first_error.get_or_insert(err);
                }
            }
        }
        if imported.is_empty() {
            if let Some(err) = first_error {
                return Err(err);
            }
        }
        Ok(json!({
            "imported": imported.len(),
            "skipped": skipped,
            "failed": failed,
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
        let kind = MediaKind::parse(kind_s)
            .ok_or_else(|| MonarrError::Parse("Unknown discovery media type".into()))?;
        if matches!(
            mode.as_str(),
            "company_search" | "studio_search" | "company" | "network"
        ) {
            self.gate(kind.catalog_module()?)?;
        }
        let page = params
            .get("page")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 500);
        let (endpoint, q_pairs, response) = discovery::plan(params, &mode, kind, page)?;
        let Some((api_key, base)) =
            resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault).await
        else {
            if let discovery::ResponseKind::Title(tid) = response {
                if let Some(mut detail) = self.local_catalog_discover_detail(kind, tid).await? {
                    self.enrich_discover_detail(&mut detail, kind).await;
                    return Ok(detail);
                }
            }
            return Err(MonarrError::Config(
                "TMDB API key is not configured for discovery".into(),
            ));
        };

        let raw = fetch_tmdb_json_with_config(
            &self.http_pool,
            &api_key,
            &base,
            &endpoint,
            &q_pairs,
            false,
        )
        .await?;

        response.verify(&raw)?;
        let kind_scope = match response {
            discovery::ResponseKind::Title(_) => {
                let mut detail = raw;
                self.enrich_discover_detail(&mut detail, kind).await;
                return Ok(detail);
            }
            discovery::ResponseKind::Titles(scope) => scope,
            // Non-title metadata and native studio results bypass catalog scans.
            // Studio search adds availability once after merging title matches.
            _ => return Ok(raw),
        };

        let catalog = self
            .db
            .list_catalog_items(kind_scope)
            .await
            .unwrap_or_default();
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();
        let requests = self.seerr.list_requests().await.unwrap_or_default();
        let index = DiscoverEnrichIndex::build(&catalog, &plex_items, &requests);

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

    async fn enrich_discover_detail(&self, detail: &mut Value, kind: MediaKind) {
        let catalog = self
            .db
            .list_catalog_items(Some(kind))
            .await
            .unwrap_or_default();
        let plex_items = self.db.list_plex_items(None).await.unwrap_or_default();
        let requests = self.seerr.list_requests().await.unwrap_or_default();
        let index = DiscoverEnrichIndex::build(&catalog, &plex_items, &requests);
        let cat_id_opt = index.enrich_item(detail, kind);
        if kind == MediaKind::Tv {
            if let Some(cid) = cat_id_opt.as_deref() {
                if let Ok(nodes) = self.db.list_catalog_nodes(cid).await {
                    attach_tv_season_media_info(detail, &nodes);
                }
            }
        }
    }

    pub(super) async fn seerr_compat_request_impl(&self, req: &Value) -> Result<Value> {
        self.seerr_compat_request_as(req, None).await
    }

    /// The caller supplies the authenticated account separately. The shared
    /// integration key has no user and cannot select one through JSON.
    pub(super) async fn seerr_compat_request_as(
        &self,
        req: &Value,
        session_user_id: Option<&str>,
    ) -> Result<Value> {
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

        // Refuse an ineligible account before spending a provider request.
        // The normal account writer rechecks permissions, revision and quota.
        let user = if let Some(id) = session_user_id {
            let user = self
                .auth_service
                .get_user_by_id(id)
                .await?
                .filter(|user| user.id == id && user.enabled)
                .ok_or_else(|| {
                    MonarrError::Policy("Please sign in again to make a request.".into())
                })?;
            if !user.can_request(is_4k) {
                return Err(MonarrError::Policy(if is_4k {
                    "This account cannot request 4K titles.".into()
                } else {
                    "This account cannot request standard quality titles.".into()
                }));
            }
            Some(user)
        } else {
            None
        };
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
            .and_then(|y| y.parse::<u16>().ok())
            .or_else(|| {
                detail
                    .get("year")
                    .and_then(Value::as_u64)
                    .and_then(|y| u16::try_from(y).ok())
            });
        let tvdb_id = detail
            .pointer("/external_ids/tvdb_id")
            .or_else(|| detail.get("tvdb_id"))
            .and_then(Value::as_u64)
            .filter(|&id| id > 0);
        let poster_url = detail
            .get("poster_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"))
            .or_else(|| {
                detail
                    .get("poster_url")
                    .and_then(Value::as_str)
                    .and_then(safe_http_url_str)
            });

        let season_numbers = if kind == MediaKind::Tv {
            let parsed = parse_compat_seasons(req.get("seasons"))?;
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
        let rec = match user {
            Some(user) => {
                self.seerr
                    .submit_user_request_keyed(&user, input, idempotency_key)
                    .await?
            }
            None => {
                self.seerr_compat_submit_keyed(input, idempotency_key)
                    .await?
            }
        };
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    /// Submits a shared-key Seerr compatibility request as the fixed service principal.
    ///
    /// The shared key identifies no person, so the request never borrows a user's identity,
    /// quota or per-user approval rights. Global request policy alone decides whether it
    /// starts pending or approved, and the persisted record is returned unchanged.
    #[cfg(test)]
    pub(super) async fn seerr_compat_submit(
        &self,
        input: monarr_arr::ops::seerr::SubmitRichRequestInput,
    ) -> Result<monarr_core::MediaRequestRecord> {
        self.seerr_compat_submit_keyed(input, None).await
    }

    /// Submits a shared-key Seerr compatibility request with an optional idempotency key
    /// as the fixed service principal.
    pub(super) async fn seerr_compat_submit_keyed(
        &self,
        input: monarr_arr::ops::seerr::SubmitRichRequestInput,
        idempotency_key: Option<&str>,
    ) -> Result<monarr_core::MediaRequestRecord> {
        self.seerr
            .submit_labeled_request_keyed(SEERR_COMPAT_PRINCIPAL, input, idempotency_key)
            .await
    }
}

/// Service principal recorded on requests submitted through the shared Seerr API key.
#[cfg(feature = "requests")]
pub(super) const SEERR_COMPAT_PRINCIPAL: &str = "seerr-compat";

#[cfg(all(test, feature = "requests"))]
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

    #[tokio::test]
    async fn seerr_compat_idempotency_replays_conflicts_and_preserves_principal_and_quota() {
        let tmp = TempDirGuard::new("monarr-seerr-compat-idem");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.requests = true;
        cfg.arr.requests.default_weekly_quota = 1;
        cfg.arr.requests.auto_approve_default = false;
        cfg.arr.requests.auto_approve_movies = false;
        cfg.arr.requests.auto_approve_tv = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        for bad_key in [json!(""), json!("   "), json!(123), json!("k".repeat(256))] {
            let err = rt
                .seerr_compat_request_impl(&json!({
                    "mediaType": "movie",
                    "mediaId": 603,
                    "idempotency_key": bad_key,
                }))
                .await
                .expect_err("invalid idempotency_key must fail upfront");
            assert!(
                matches!(err, MonarrError::Parse(_)),
                "expected Parse for invalid idempotency_key, got {err:?}"
            );
        }

        let movie_a = monarr_arr::ops::seerr::SubmitRichRequestInput {
            kind: MediaKind::Movie,
            title: "The Matrix".to_string(),
            year: Some(1999),
            tmdb_id: Some(603),
            tvdb_id: None,
            external_id: Some("tmdb:603".to_string()),
            season_numbers: None,
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            poster_url: None,
        };
        let movie_b = monarr_arr::ops::seerr::SubmitRichRequestInput {
            title: "Inception".to_string(),
            year: Some(2010),
            tmdb_id: Some(27205),
            external_id: Some("tmdb:27205".to_string()),
            ..movie_a.clone()
        };

        let first = rt
            .seerr_compat_submit_keyed(movie_a.clone(), Some("compat-key-1"))
            .await
            .expect("first keyed compat submit");
        assert_eq!(first.requested_by, SEERR_COMPAT_PRINCIPAL);
        assert!(first.user_id.is_none());
        assert_eq!(first.status, "pending");

        let replayed = rt
            .seerr_compat_submit_keyed(movie_a, Some("compat-key-1"))
            .await
            .expect("repeated same key must replay without consuming quota");
        assert_eq!(replayed.id, first.id);
        assert_eq!(replayed.requested_by, SEERR_COMPAT_PRINCIPAL);
        assert!(replayed.user_id.is_none());
        assert_eq!(
            rt.seerr.list_requests().await.expect("list requests").len(),
            1
        );

        let conflict = rt
            .seerr_compat_submit_keyed(movie_b.clone(), Some("compat-key-1"))
            .await
            .expect_err("changed media with same key must conflict");
        assert!(
            matches!(conflict, MonarrError::Policy(_)),
            "expected Policy conflict, got {conflict:?}"
        );

        let quota_err = rt
            .seerr_compat_submit(movie_b)
            .await
            .expect_err("second distinct request must hit weekly quota of 1");
        assert!(
            matches!(quota_err, MonarrError::Policy(_)),
            "expected Policy quota error, got {quota_err:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn plex_pin_and_friends_import_reject_untrusted_base_url_before_token_lookup() {
        let tmp = TempDirGuard::new("monarr-plex-base-url-hardening");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.requests = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        for bad_base in [
            json!("https://evil.example"),
            json!("http://192.168.1.10:32400"),
            json!("http://localhost:32400"),
            json!("http://127.0.0.1:32400/api"),
            json!("http://127.0.0.1:32400?q=1"),
            json!("http://user:pass@127.0.0.1:32400"),
            json!("http://127.0.0.1"),
            json!("http://127.0.0.1:0"),
            json!(""),
            json!(123),
        ] {
            let pin_err = rt
                .seerr_authenticate_plex_pin(
                    &json!({
                        "pin_id": 42,
                        "code": "WXYZ",
                        "plex_tv_base_url": bad_base,
                    })
                    .to_string(),
                )
                .await
                .expect_err("untrusted plex_tv_base_url must be denied for PIN login");
            assert!(
                matches!(pin_err, MonarrError::Policy(_)),
                "expected Policy for PIN login, got {pin_err:?}"
            );

            // Must reject before token lookup (missing token would otherwise return Config).
            let friends_err = rt
                .seerr_import_plex_friends(&json!({
                "__action":"import_plex_friends",
                    "plex_tv_base_url": bad_base,
                }))
                .await
                .expect_err("untrusted plex_tv_base_url must be denied for friends import");
            assert!(
                matches!(friends_err, MonarrError::Policy(_)),
                "expected Policy before token lookup for friends import, got {friends_err:?}"
            );
        }

        // Configured secret token must never be revealed in rejection errors.
        let secret_tok = "super-secret-plex-admin-tok-999";
        rt.config.write().await.plex.token = Some(SecretString::new(secret_tok));
        let leaked_check = rt
            .seerr_import_plex_friends(&json!({
                "__action":"import_plex_friends",
                "plex_tv_base_url": "https://attacker.invalid",
            }))
            .await
            .expect_err("untrusted override denied with configured token");
        assert!(matches!(leaked_check, MonarrError::Policy(_)));
        assert!(!leaked_check.to_string().contains(secret_tok));

        // Literal loopback authority helper works for friends import in tests.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = json!([{
                    "id": 777,
                    "username": "friend_one",
                    "email": "friend1@example.com"
                }, {
                    "id": 888, "username": "friend_two"
                }])
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let url = format!("http://{addr}");
        let preview = rt
            .seerr_import_plex_friends(&json!({
                "__action": "preview_plex_friends", "plex_tv_base_url": url,
            }))
            .await
            .unwrap();
        assert_eq!(
            preview,
            json!({"friends":[
            {"id":"777", "username":"friend_one"},
            {"id":"888", "username":"friend_two"},
        ],"skipped":0})
        );
        let stale = rt
            .seerr_import_plex_friends(&json!({
                "__action":"import_selected_plex_friends", "plex_tv_base_url": url,
                "friends":[preview["friends"][0], {"id":"888", "username":"changed"}],
            }))
            .await;
        assert!(matches!(stale, Err(MonarrError::Policy(_))));
        let selected = rt
            .seerr_import_plex_friends(&json!({
                "__action":"import_selected_plex_friends", "plex_tv_base_url": url,
                "friends":[preview["friends"][1]],
            }))
            .await
            .unwrap();
        assert_eq!(selected, json!({"imported":1,"skipped":0,"failed":0}));
        // Neither the preview nor the stale selection created the first user.
        let imported = rt
            .seerr_import_plex_friends(&json!({
                "__action":"import_plex_friends", "plex_tv_base_url": url,
            }))
            .await
            .expect("loopback friends import");
        assert_eq!(imported["imported"], 1);
        assert_eq!(imported["skipped"], 1);
        assert_eq!(imported["users"][0]["username"], "friend_one");
        assert!(imported["users"][0]["last_login_at"].is_null());
        srv.abort();

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn plex_pin_owner_bootstrap_requires_configured_machine_match_and_fails_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let user_seq = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let user_seq_srv = Arc::clone(&user_seq);
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let seq = user_seq_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = if req_str.contains("/api/v2/resources") {
                        json!([{
                            "name": "HomePlex",
                            "clientIdentifier": "srv-owned-1",
                            "provides": "server",
                            "owned": true,
                            "connections": []
                        }])
                        .to_string()
                    } else {
                        let uid = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        json!({
                            "id": 9100 + uid,
                            "username": format!("plexuser{uid}"),
                            "email": format!("plexuser{uid}@example.com")
                        })
                        .to_string()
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

        let tmp = TempDirGuard::new("monarr-plex-owner-bootstrap");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.requests = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let payload = json!({
            "auth_token": "plex-direct-tok-1",
            "plex_tv_base_url": format!("http://{addr}"),
        })
        .to_string();

        // Unconfigured machine_id must fail closed and never enroll users.
        let unconfigured_err = rt
            .seerr_authenticate_plex_pin(&payload)
            .await
            .expect_err("unconfigured machine_id must fail closed");
        assert!(
            matches!(unconfigured_err, MonarrError::Policy(ref msg) if msg.contains("machine_id")),
            "expected machine_id policy error, got {unconfigured_err:?}"
        );
        assert_eq!(rt.auth_service.count_admins().await.unwrap(), 0);

        // Configured matching owned machine_id bootstraps first admin when count_admins() == 0.
        rt.config.write().await.plex.machine_id = Some("srv-owned-1".to_string());
        let owner = rt
            .seerr_authenticate_plex_pin(&payload)
            .await
            .expect("configured owner bootstrap");
        assert_eq!(owner["user"]["role"], "admin");

        // count_admins() error must fail closed rather than bypassing enforcement.
        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TABLE user_sessions; DROP TABLE users;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("drop users table to simulate count_admins error");
        let err = rt
            .seerr_authenticate_plex_pin(&payload)
            .await
            .expect_err("count_admins error must fail closed");
        assert!(
            matches!(err, MonarrError::Database(_)),
            "expected Database error on count_admins failure, got {err:?}"
        );

        srv.abort();
        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[test]
    fn seerr_compat_seasons_reject_invalid_entries_without_expanding_the_request() {
        let parse = |value: Value| parse_compat_seasons(Some(&value));
        assert_eq!(parse(json!(" 0, 2 ")).unwrap(), Some(vec![0, 2]));
        assert_eq!(parse(json!([0])).unwrap(), Some(vec![0]));
        for all in [Value::Null, json!([]), json!(""), json!(" ALL ")] {
            assert_eq!(parse(all).unwrap(), None);
        }
        for invalid in [
            json!([0, -1]),
            json!([0.5]),
            json!([2147483648_i64]),
            json!("0,broken"),
            json!("2147483648"),
            json!(0),
        ] {
            assert!(matches!(parse(invalid), Err(MonarrError::Parse(_))));
        }
    }

    #[tokio::test]
    async fn seerr_compat_request_no_tmdb_key_native_catalog_fallback_and_guards() {
        let tmp = TempDirGuard::new("monarr-seerr-compat-no-key");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.requests = true;
        cfg.arr.requests.default_weekly_quota = 5;
        cfg.arr.requests.auto_approve_default = false;
        cfg.arr.requests.auto_approve_movies = false;
        cfg.arr.requests.auto_approve_tv = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        let make_item = |id: &str,
                         kind: MediaKind,
                         title: &str,
                         year: Option<u16>,
                         external_id: Option<&str>,
                         metadata_json: Value| CatalogItem {
            id: id.to_string(),
            kind,
            title: title.to_string(),
            year,
            external_id: external_id.map(ToOwned::to_owned),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("private-root").join(id),
            status: "missing".to_string(),
            metadata_json,
            created_at: now,
            updated_at: now,
        };

        // 1. Missing catalog record fails with Config as today.
        let err_missing = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "movie",
                "mediaId": 603,
            }))
            .await
            .expect_err("missing catalog record must fail when no TMDB key");
        assert!(
            matches!(err_missing, MonarrError::Config(_)),
            "expected Config for missing record, got {err_missing:?}"
        );

        // 2. Same-kind duplicate matches must be rejected.
        rt.db
            .upsert_catalog_item(&make_item(
                "dup-mv-1",
                MediaKind::Movie,
                "Dup One",
                Some(2020),
                Some("tmdb:604"),
                json!({}),
            ))
            .await
            .unwrap();
        rt.db
            .upsert_catalog_item(&make_item(
                "dup-mv-2",
                MediaKind::Movie,
                "Dup Two",
                Some(2020),
                None,
                json!({ "tmdb_id": 604 }),
            ))
            .await
            .unwrap();
        let err_dup = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "movie",
                "mediaId": 604,
            }))
            .await
            .expect_err("duplicate same-kind catalog matches must be rejected");
        assert!(
            matches!(err_dup, MonarrError::Policy(_)),
            "expected Policy for duplicate match, got {err_dup:?}"
        );

        // 3. Conflicting present identity on a single item must be rejected.
        rt.db
            .upsert_catalog_item(&make_item(
                "conflict-mv-1",
                MediaKind::Movie,
                "Conflict Movie",
                Some(2021),
                Some("tmdb:700"),
                json!({ "tmdb_id": 701 }),
            ))
            .await
            .unwrap();
        for tid in [700u64, 701u64] {
            let err_conflict = rt
                .seerr_compat_request_impl(&json!({
                    "mediaType": "movie",
                    "mediaId": tid,
                }))
                .await
                .expect_err("conflicting TMDB identity must be rejected");
            assert!(
                matches!(err_conflict, MonarrError::Policy(_)),
                "expected Policy for conflicting identity {tid}, got {err_conflict:?}"
            );
        }

        // String metadata.tmdb_id is not numeric and must not match (and conflicts with external_id).
        rt.db
            .upsert_catalog_item(&make_item(
                "str-only-mv",
                MediaKind::Movie,
                "String Only",
                Some(2021),
                None,
                json!({ "tmdb_id": "703" }),
            ))
            .await
            .unwrap();
        let err_str_only = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "movie",
                "mediaId": 703,
            }))
            .await
            .expect_err("string metadata.tmdb_id must not match");
        assert!(
            matches!(err_str_only, MonarrError::Config(_)),
            "expected Config for string metadata.tmdb_id, got {err_str_only:?}"
        );

        // 4. Restricted / off-kind items must never be inserted or match.
        let err_restricted_insert = rt
            .db
            .upsert_catalog_item(&make_item(
                "restricted-800",
                MediaKind::Adult,
                "Restricted Item",
                Some(2022),
                Some("tmdb:800"),
                json!({ "tmdb_id": 800 }),
            ))
            .await
            .expect_err("production insertion of restricted catalog item must be refused");
        assert!(
            matches!(err_restricted_insert, MonarrError::Policy(_)),
            "expected Policy for restricted catalog item insertion, got {err_restricted_insert:?}"
        );
        let restricted_root = tmp.0.join("private-root").join("restricted-800");
        let restricted_ts = now.to_rfc3339();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'adult', 'Restricted Item', 2022, 'tmdb:800', 1, 'default', ?2, 'missing', ?3, ?4, ?4)",
                    monarr_db::rusqlite::params![
                        "restricted-800",
                        restricted_root.to_string_lossy().into_owned(),
                        json!({ "tmdb_id": 800 }).to_string(),
                        restricted_ts,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed inert preexisting restricted row");
        rt.db
            .upsert_catalog_item(&make_item(
                "music-801",
                MediaKind::Music,
                "Music Item",
                Some(2022),
                Some("tmdb:801"),
                json!({ "tmdb_id": 801 }),
            ))
            .await
            .unwrap();
        for tid in [800u64, 801u64] {
            let err_off = rt
                .seerr_compat_request_impl(&json!({
                    "mediaType": "movie",
                    "mediaId": tid,
                }))
                .await
                .expect_err("restricted/off-kind must not match");
            assert!(
                matches!(err_off, MonarrError::Config(_)),
                "expected Config for off-kind {tid}, got {err_off:?}"
            );
        }

        // 5. Cross-kind exactness: TV item must not satisfy movie request, but satisfies TV request.
        rt.db
            .upsert_catalog_item(&make_item(
                "tv-only-900",
                MediaKind::Tv,
                "Cross Kind Show",
                Some(2023),
                Some("tmdb:900"),
                json!({}),
            ))
            .await
            .unwrap();
        let err_cross = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "movie",
                "mediaId": 900,
            }))
            .await
            .expect_err("TV catalog item must not satisfy movie request");
        assert!(
            matches!(err_cross, MonarrError::Config(_)),
            "expected Config for cross-kind mismatch, got {err_cross:?}"
        );
        let specials = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "tv",
                "mediaId": 900,
                "seasons": [0],
            }))
            .await
            .expect("request only TV specials");
        assert_eq!(specials["season_numbers"], json!([0]));

        // 6. Successful movie submission via no TMDB key (and no private path leakage).
        rt.db
            .upsert_catalog_item(&make_item(
                "movie-27205",
                MediaKind::Movie,
                "Inception",
                Some(2010),
                None,
                json!({
                    "tmdb_id": 27205,
                    "overview": "Dream heist",
                    "poster_url": "https://image.example/inception.jpg",
                    "fanart_url": "/local/secret/fanart.jpg",
                    "private_token": "should-never-leak"
                }),
            ))
            .await
            .unwrap();
        let detail_mv = rt
            .seerr_discover_impl(&json!({
                "mode": "detail",
                "kind": "movie",
                "tmdb_id": 27205,
            }))
            .await
            .expect("local movie detail without TMDB key");
        let detail_s = detail_mv.to_string();
        assert!(!detail_s.contains("private-root"));
        assert!(!detail_s.contains("/local/secret/fanart.jpg"));
        assert!(!detail_s.contains("should-never-leak"));
        assert!(detail_mv["backdrop_url"].is_null());

        let mv_rec = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "movie",
                "mediaId": 27205,
            }))
            .await
            .expect("compat movie request without TMDB key");
        assert_eq!(mv_rec["kind"], "movie");
        assert_eq!(mv_rec["title"], "Inception");
        assert_eq!(mv_rec["year"], 2010);
        assert_eq!(mv_rec["tmdb_id"], 27205);
        assert_eq!(mv_rec["requested_by"], SEERR_COMPAT_PRINCIPAL);
        assert!(mv_rec["user_id"].is_null());
        assert_eq!(mv_rec["poster_url"], "https://image.example/inception.jpg");

        // 7. Successful TV submission via no TMDB key with TVDB external_id + numeric metadata.tmdb_id + seasons.
        rt.db
            .upsert_catalog_item(&make_item(
                "tv-1396",
                MediaKind::Tv,
                "Breaking Bad",
                Some(2008),
                Some("tvdb:81189"),
                json!({ "tmdb_id": 1396 }),
            ))
            .await
            .unwrap();
        rt.db
            .upsert_catalog_nodes_batch(&[
                monarr_core::CatalogNode {
                    id: "bb-s0e1".to_string(),
                    catalog_item_id: "tv-1396".to_string(),
                    parent_node_id: None,
                    node_kind: monarr_core::CatalogNodeKind::Episode,
                    index_number: Some(0),
                    secondary_index: Some(1),
                    title: "Special".to_string(),
                    monitored: false,
                    air_or_release_at: None,
                    status: monarr_core::NodeStatus::Available,
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                },
                monarr_core::CatalogNode {
                    id: "bb-s1".to_string(),
                    catalog_item_id: "tv-1396".to_string(),
                    parent_node_id: None,
                    node_kind: monarr_core::CatalogNodeKind::Season,
                    index_number: Some(1),
                    secondary_index: None,
                    title: "Season 1".to_string(),
                    monitored: true,
                    air_or_release_at: None,
                    status: monarr_core::NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                },
                monarr_core::CatalogNode {
                    id: "bb-s2e1".to_string(),
                    catalog_item_id: "tv-1396".to_string(),
                    parent_node_id: None,
                    node_kind: monarr_core::CatalogNodeKind::Episode,
                    index_number: Some(2),
                    secondary_index: Some(1),
                    title: "Seven Thirty-Seven".to_string(),
                    monitored: true,
                    air_or_release_at: None,
                    status: monarr_core::NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                },
            ])
            .await
            .unwrap();

        // Show specials and their availability, but leave them out of "all".
        let detail = rt
            .seerr_discover_impl(&json!({"mode": "detail", "kind": "tv", "tmdb_id": 1396}))
            .await
            .unwrap();
        assert_eq!(detail["seasons"][0]["season_number"], 0);
        assert_eq!(
            detail["mediaInfo"]["seasons"][0],
            json!({"seasonNumber": 0, "status": 5})
        );
        let tv_rec = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "tv",
                "mediaId": 1396,
                "seasons": "all",
            }))
            .await
            .expect("compat tv request without TMDB key");
        assert_eq!(tv_rec["kind"], "tv");
        assert_eq!(tv_rec["title"], "Breaking Bad");
        assert_eq!(tv_rec["year"], 2008);
        assert_eq!(tv_rec["tmdb_id"], 1396);
        assert_eq!(tv_rec["tvdb_id"], 81189);
        assert_eq!(tv_rec["season_numbers"], json!([1, 2]));
        assert_eq!(tv_rec["requested_by"], SEERR_COMPAT_PRINCIPAL);
        assert!(tv_rec["user_id"].is_null());

        // 8. Configured key + rejected address must NOT fall back to local catalog.
        rt.db
            .upsert_catalog_item(&make_item(
                "movie-27206",
                MediaKind::Movie,
                "No Fallback Movie",
                Some(2024),
                Some("tmdb:27206"),
                json!({}),
            ))
            .await
            .unwrap();
        {
            let mut cfg_w = rt.config.write().await;
            cfg_w.media.tmdb_api_key = Some(SecretString::new("configured-test-key"));
            cfg_w.media.tmdb_base_url = Some("http://127.0.0.1:9".to_string());
        }
        let err_configured = rt
            .seerr_compat_request_impl(&json!({
                "mediaType": "movie",
                "mediaId": 27206,
            }))
            .await
            .expect_err("configured key with rejected address must not fall back to local catalog");
        assert!(
            matches!(err_configured, MonarrError::Policy(_)),
            "expected Policy for rejected TMDB address, got {err_configured:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn local_catalog_discover_detail_sanitizes_urls_imdb_and_conflict_errors() {
        let tmp = TempDirGuard::new("monarr-local-discover-hardening");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.requests = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let now = chrono::Utc::now();

        let make_item = |id: &str, external_id: Option<&str>, metadata_json: Value| CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Movie,
            title: "Hardening Movie".to_string(),
            year: Some(2024),
            external_id: external_id.map(ToOwned::to_owned),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("private-root").join(id),
            status: "missing".to_string(),
            metadata_json,
            created_at: now,
            updated_at: now,
        };

        // Conflict error must not leak internal catalog item id.
        rt.db
            .upsert_catalog_item(&make_item(
                "secret-internal-cat-id-777",
                Some("tmdb:777"),
                json!({ "tmdb_id": 778 }),
            ))
            .await
            .unwrap();
        let conflict_err = rt
            .local_catalog_discover_detail(MediaKind::Movie, 777)
            .await
            .expect_err("conflicting TMDB identity must fail");
        assert!(matches!(conflict_err, MonarrError::Policy(_)));
        assert!(!conflict_err
            .to_string()
            .contains("secret-internal-cat-id-777"));

        // Unsafe URLs and malformed metadata must not appear in the projected detail.
        let unsafe_cases = [
            (
                "https://user:secretpass@image.example/poster.jpg",
                "secretpass",
            ),
            (
                "https://image.example/poster.jpg?sig=secret-key-123",
                "secret-key-123",
            ),
            (
                "https://image.example/poster.jpg#frag-secret",
                "frag-secret",
            ),
            ("file:///etc/passwd", "/etc/passwd"),
            ("http://127.0.0.1/poster.jpg", "127.0.0.1"),
            ("http://192.168.1.50/fanart.jpg", "192.168.1.50"),
            ("http://10.0.0.5/poster.jpg", "10.0.0.5"),
            (
                "http://169.254.169.254/latest/meta-data/",
                "169.254.169.254",
            ),
            ("http://[::1]/poster.jpg", "[::1]"),
            ("http://localhost/poster.jpg", "localhost"),
            (" https://image.example/padded.jpg ", "padded.jpg"),
            (
                "https://image.example:443/default-port.jpg",
                "default-port.jpg",
            ),
            ("HTTP://image.example/upper-scheme.jpg", "upper-scheme.jpg"),
        ];
        for (idx, (bad_url, needle)) in unsafe_cases.iter().enumerate() {
            let tid = 90_000 + idx as u64;
            rt.db
                .upsert_catalog_item(&make_item(
                    &format!("bad-url-{idx}"),
                    Some(&format!("tmdb:{tid}")),
                    json!({
                        "poster_url": bad_url,
                        "fanart_url": bad_url,
                        "imdb_id": "bad-imdb-secret",
                        "tvdb_id": "not-a-number",
                        "overview": 12345,
                    }),
                ))
                .await
                .unwrap();
            let detail = rt
                .local_catalog_discover_detail(MediaKind::Movie, tid)
                .await
                .expect("detail projection")
                .expect("matched item");
            let serialized = detail.to_string();
            assert!(
                !serialized.contains(needle),
                "unsafe URL needle '{needle}' leaked in response: {serialized}"
            );
            assert!(detail["poster_url"].is_null());
            assert!(detail["backdrop_url"].is_null());
            assert!(detail["imdb_id"].is_null());
            assert!(detail["external_ids"].get("imdb_id").is_none());
            assert!(detail["tvdb_id"].is_null());
            assert!(detail["overview"].is_null());
        }

        // Strict IMDb validation rejects noncanonical/malformed values.
        for (idx, bad_imdb) in [
            "tt123",
            "TT1375666",
            " tt1375666 ",
            "nm1375666",
            "tt1375666?x=1",
        ]
        .iter()
        .enumerate()
        {
            let tid = 91_000 + idx as u64;
            rt.db
                .upsert_catalog_item(&make_item(
                    &format!("bad-imdb-{idx}"),
                    Some(&format!("tmdb:{tid}")),
                    json!({ "imdb_id": bad_imdb }),
                ))
                .await
                .unwrap();
            let detail = rt
                .local_catalog_discover_detail(MediaKind::Movie, tid)
                .await
                .expect("detail projection")
                .expect("matched item");
            assert!(
                detail["imdb_id"].is_null(),
                "malformed imdb_id '{bad_imdb}' must be rejected"
            );
            assert!(detail["external_ids"].get("imdb_id").is_none());
        }

        // Canonical public URL and valid IMDb id are preserved.
        rt.db
            .upsert_catalog_item(&make_item(
                "valid-92000",
                Some("tmdb:92000"),
                json!({
                    "poster_url": "https://image.example/inception.jpg",
                    "imdb_id": "tt1375666",
                    "original_language": "English",
                }),
            ))
            .await
            .unwrap();
        let valid_detail = rt
            .local_catalog_discover_detail(MediaKind::Movie, 92000)
            .await
            .expect("valid detail projection")
            .expect("matched valid item");
        assert_eq!(
            valid_detail["poster_url"],
            "https://image.example/inception.jpg"
        );
        assert_eq!(valid_detail["imdb_id"], "tt1375666");
        assert_eq!(valid_detail["external_ids"]["imdb_id"], "tt1375666");
        assert_eq!(valid_detail["original_language"], "English");

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }
}

#[cfg(feature = "media-library")]
fn parse_opt_nonempty_str(req: &Value, field: &str) -> Result<Option<String>> {
    match req.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Ok(Some(s.to_string())))
            .unwrap_or_else(|| {
                Err(MonarrError::Parse(format!(
                    "'{field}' must be a non-empty string"
                )))
            }),
    }
}

#[cfg(feature = "media-library")]
fn parse_opt_i32(req: &Value, field: &str) -> Result<Option<i32>> {
    match req.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| MonarrError::Parse(format!("'{field}' must be an integer")))?;
            i32::try_from(n)
                .map(Some)
                .map_err(|_| MonarrError::Parse(format!("'{field}' is out of range")))
        }
    }
}

#[cfg(feature = "media-library")]
fn parse_opt_bool(req: &Value, field: &str, default: bool) -> Result<bool> {
    match req.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| MonarrError::Parse(format!("'{field}' must be a boolean"))),
    }
}

#[cfg(feature = "media-library")]
fn parse_music_node_status(req: &Value) -> Result<monarr_core::NodeStatus> {
    match req.get("status") {
        None | Some(Value::Null) => Ok(monarr_core::NodeStatus::Wanted),
        Some(v) => {
            let raw = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("'status' must be a non-empty string".into()))?;
            match raw.to_ascii_lowercase().as_str() {
                "wanted" => Ok(monarr_core::NodeStatus::Wanted),
                "snatched" => Ok(monarr_core::NodeStatus::Snatched),
                "downloading" => Ok(monarr_core::NodeStatus::Downloading),
                "importing" => Ok(monarr_core::NodeStatus::Importing),
                "available" => Ok(monarr_core::NodeStatus::Available),
                "upgradeable" => Ok(monarr_core::NodeStatus::Upgradeable),
                "missing" => Ok(monarr_core::NodeStatus::Missing),
                "unmonitored" => Ok(monarr_core::NodeStatus::Unmonitored),
                "corrupt" => Ok(monarr_core::NodeStatus::Corrupt),
                _ => Err(MonarrError::Parse(format!(
                    "invalid node 'status': '{raw}'"
                ))),
            }
        }
    }
}

#[cfg(feature = "media-library")]
fn parse_music_library_node(item_id: &str, req: &Value) -> Result<monarr_core::CatalogNode> {
    if !req.is_object() {
        return Err(MonarrError::Parse(
            "library node payload must be a JSON object".into(),
        ));
    }
    let kind_s = parse_opt_nonempty_str(req, "node_kind")?
        .ok_or_else(|| MonarrError::Parse("missing music 'node_kind'".into()))?;
    let node_kind = monarr_core::CatalogNodeKind::parse_strict(&kind_s)
        .ok_or_else(|| MonarrError::Parse(format!("unknown music 'node_kind': '{kind_s}'")))?;
    if !matches!(
        node_kind,
        monarr_core::CatalogNodeKind::Album
            | monarr_core::CatalogNodeKind::Edition
            | monarr_core::CatalogNodeKind::Track
    ) {
        return Err(MonarrError::Policy(format!(
            "unsupported music node_kind '{}'; expected album, edition, or track",
            node_kind.as_str()
        )));
    }

    let title = match req.get("title") {
        None | Some(Value::Null) => return Err(MonarrError::Parse("missing node 'title'".into())),
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| MonarrError::Parse("node 'title' must be a non-empty string".into()))?,
    };

    let id = parse_opt_nonempty_str(req, "id")?.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let parent_node_id = parse_opt_nonempty_str(req, "parent_node_id")?;
    if parent_node_id.as_deref() == Some(id.as_str()) {
        return Err(MonarrError::Policy(
            "catalog node cannot reference itself as parent_node_id".into(),
        ));
    }

    let raw_index = parse_opt_i32(req, "index_number")?;
    let raw_secondary = parse_opt_i32(req, "secondary_index")?;
    let (index_number, secondary_index) = match node_kind {
        monarr_core::CatalogNodeKind::Track => {
            if parent_node_id.is_none() {
                return Err(MonarrError::Policy(
                    "music track requires a parent edition 'parent_node_id'".into(),
                ));
            }
            let track_num = raw_index.ok_or_else(|| {
                MonarrError::Parse("music track requires positive 'index_number'".into())
            })?;
            if track_num <= 0 {
                return Err(MonarrError::Parse(
                    "music track 'index_number' must be > 0".into(),
                ));
            }
            let disc_num = raw_secondary.unwrap_or(1);
            if disc_num <= 0 {
                return Err(MonarrError::Parse(
                    "music track 'secondary_index' must be > 0".into(),
                ));
            }
            (Some(track_num), Some(disc_num))
        }
        monarr_core::CatalogNodeKind::Album => {
            if parent_node_id.is_some() {
                return Err(MonarrError::Policy(
                    "music album must not have a parent_node_id".into(),
                ));
            }
            (raw_index, raw_secondary)
        }
        monarr_core::CatalogNodeKind::Edition => (raw_index, raw_secondary),
        _ => unreachable!(),
    };

    let air_or_release_at = match req.get("air_or_release_at") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse("'air_or_release_at' must be an RFC3339 string".into())
                })?;
            let dt = chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|e| MonarrError::Parse(format!("invalid 'air_or_release_at': {e}")))?;
            Some(dt.with_timezone(&chrono::Utc))
        }
    };

    let domain_meta = match req.get("domain_meta") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return Err(MonarrError::Parse(
                "'domain_meta' must be a JSON object".into(),
            ));
        }
    };

    if node_kind == monarr_core::CatalogNodeKind::Track {
        if let Some(meta_ed) = domain_meta.get("edition_id").filter(|v| !v.is_null()) {
            let ed_s = meta_ed
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse(
                        "music track 'domain_meta.edition_id' must be a non-empty string".into(),
                    )
                })?;
            if Some(ed_s) != parent_node_id.as_deref() {
                return Err(MonarrError::Policy(
                    "music track 'domain_meta.edition_id' must match 'parent_node_id'".into(),
                ));
            }
        }
        if let Some(meta_rec) = domain_meta.get("recording_id").filter(|v| !v.is_null()) {
            let valid_rec = meta_rec
                .as_str()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if !valid_rec {
                return Err(MonarrError::Parse(
                    "music track 'domain_meta.recording_id' must be a non-empty string".into(),
                ));
            }
        }
    }

    let now = chrono::Utc::now();
    Ok(monarr_core::CatalogNode {
        id,
        catalog_item_id: item_id.to_string(),
        parent_node_id,
        node_kind,
        index_number,
        secondary_index,
        title,
        monitored: parse_opt_bool(req, "monitored", true)?,
        air_or_release_at,
        status: parse_music_node_status(req)?,
        cutoff_met: parse_opt_bool(req, "cutoff_met", false)?,
        domain_meta,
        created_at: now,
        updated_at: now,
    })
}

#[cfg(feature = "media-library")]
async fn upsert_music_library_node(
    db: &Database,
    node: monarr_core::CatalogNode,
) -> Result<monarr_core::CatalogNode> {
    use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};

    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;

        let item_kind: Option<String> = tx
            .query_row(
                "SELECT kind FROM catalog_items WHERE id = ?1",
                params![node.catalog_item_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match item_kind.as_deref().and_then(MediaKind::parse) {
            Some(MediaKind::Music) => {}
            Some(_) => {
                return Err(MonarrError::Policy(format!(
                    "catalog item '{}' is not music",
                    node.catalog_item_id
                )));
            }
            None => {
                return Err(MonarrError::NotFound(format!(
                    "catalog item '{}' not found",
                    node.catalog_item_id
                )));
            }
        }

        let existing_self: Option<(String, String)> = tx
            .query_row(
                "SELECT catalog_item_id, node_kind FROM catalog_nodes WHERE id = ?1",
                params![node.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((owner_item_id, existing_kind_s)) = existing_self {
            if owner_item_id != node.catalog_item_id {
                return Err(MonarrError::Policy(format!(
                    "catalog node '{}' already belongs to another catalog item",
                    node.id
                )));
            }
            if existing_kind_s != node.node_kind.as_str() {
                return Err(MonarrError::Policy(format!(
                    "cannot change existing node '{}' kind from '{}' to '{}'",
                    node.id,
                    existing_kind_s,
                    node.node_kind.as_str()
                )));
            }
        }

        if let Some(ref parent_id) = node.parent_node_id {
            let parent_row: Option<(String, String)> = tx
                .query_row(
                    "SELECT catalog_item_id, node_kind FROM catalog_nodes WHERE id = ?1",
                    params![parent_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((parent_item_id, parent_kind_s)) = parent_row else {
                return Err(MonarrError::NotFound(format!(
                    "parent catalog node '{parent_id}' not found"
                )));
            };
            if parent_item_id != node.catalog_item_id {
                return Err(MonarrError::Policy(format!(
                    "parent catalog node '{parent_id}' belongs to another catalog item"
                )));
            }
            let expected_parent_kind = match node.node_kind {
                monarr_core::CatalogNodeKind::Track => monarr_core::CatalogNodeKind::Edition,
                monarr_core::CatalogNodeKind::Edition => monarr_core::CatalogNodeKind::Album,
                _ => {
                    return Err(MonarrError::Policy(format!(
                        "music node kind '{}' cannot have a parent_node_id",
                        node.node_kind.as_str()
                    )));
                }
            };
            if parent_kind_s != expected_parent_kind.as_str() {
                return Err(MonarrError::Policy(format!(
                    "music {} parent '{}' must be '{}', got '{}'",
                    node.node_kind.as_str(),
                    parent_id,
                    expected_parent_kind.as_str(),
                    parent_kind_s
                )));
            }
        }

        if node.node_kind == monarr_core::CatalogNodeKind::Track {
            let edition_id = node.parent_node_id.as_deref().unwrap_or_default();
            let pos = i64::from(node.index_number.unwrap_or(0));
            let disc = i64::from(node.secondary_index.unwrap_or(1));
            let conflict_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM catalog_nodes
                     WHERE catalog_item_id = ?1
                       AND node_kind = 'track'
                       AND parent_node_id = ?2
                       AND index_number = ?3
                       AND COALESCE(secondary_index, 1) = ?4
                       AND id != ?5
                     LIMIT 1",
                    params![node.catalog_item_id, edition_id, pos, disc, node.id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(other_id) = conflict_id {
                return Err(MonarrError::Policy(format!(
                    "duplicate music track position {pos} on disc {disc} in edition '{edition_id}' (conflicts with '{other_id}')"
                )));
            }
        }

        let meta_s = serde_json::to_string(&node.domain_meta)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let written = tx
            .execute(
                "INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind, index_number,
                    secondary_index, title, monitored, air_or_release_at, status,
                    cutoff_met, domain_meta_json, created_at, updated_at
                 ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
                 WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                 ON CONFLICT(id) DO UPDATE SET
                    parent_node_id = excluded.parent_node_id,
                    node_kind = excluded.node_kind,
                    index_number = excluded.index_number,
                    secondary_index = excluded.secondary_index,
                    title = excluded.title,
                    monitored = excluded.monitored,
                    air_or_release_at = excluded.air_or_release_at,
                    status = excluded.status,
                    cutoff_met = excluded.cutoff_met,
                    domain_meta_json = excluded.domain_meta_json,
                    updated_at = excluded.updated_at
                 WHERE catalog_nodes.catalog_item_id = excluded.catalog_item_id
                   AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id
                                   AND monarr_restricted_kind(kind))",
                params![
                    node.id,
                    node.catalog_item_id,
                    node.parent_node_id,
                    node.node_kind.as_str(),
                    node.index_number.map(i64::from),
                    node.secondary_index.map(i64::from),
                    node.title,
                    i64::from(node.monitored),
                    node.air_or_release_at.map(|d| d.to_rfc3339()),
                    node.status.as_str(),
                    i64::from(node.cutoff_met),
                    meta_s,
                    node.created_at.to_rfc3339(),
                    node.updated_at.to_rfc3339(),
                ],
            )
            .map_err(db_err)?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        tx.commit().map_err(db_err)?;
        Ok(node)
    })
    .await
}

#[cfg(feature = "media-library")]
fn parse_opt_nonempty_str_aliases(req: &Value, fields: &[&str]) -> Result<Option<String>> {
    for &field in fields {
        if let Some(v) = req.get(field) {
            if v.is_null() {
                continue;
            }
            return v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Ok(Some(s.to_string())))
                .unwrap_or_else(|| {
                    Err(MonarrError::Parse(format!(
                        "'{field}' must be a non-empty string"
                    )))
                });
        }
    }
    Ok(None)
}

#[cfg(feature = "media-library")]
fn parse_opt_i32_aliases(req: &Value, fields: &[&str]) -> Result<Option<i32>> {
    for &field in fields {
        if let Some(v) = req.get(field) {
            if v.is_null() {
                continue;
            }
            let n = v
                .as_i64()
                .ok_or_else(|| MonarrError::Parse(format!("'{field}' must be an integer")))?;
            return i32::try_from(n)
                .map(Some)
                .map_err(|_| MonarrError::Parse(format!("'{field}' is out of range")));
        }
    }
    Ok(None)
}

#[cfg(feature = "media-library")]
fn parse_tv_library_node(item_id: &str, req: &Value) -> Result<monarr_core::CatalogNode> {
    if !req.is_object() {
        return Err(MonarrError::Parse(
            "library node payload must be a JSON object".into(),
        ));
    }
    let kind_s = parse_opt_nonempty_str_aliases(req, &["node_kind", "kind"])?
        .unwrap_or_else(|| "episode".to_string());
    let node_kind = monarr_core::CatalogNodeKind::parse_strict(&kind_s)
        .ok_or_else(|| MonarrError::Parse(format!("unknown tv 'node_kind': '{kind_s}'")))?;
    if !matches!(
        node_kind,
        monarr_core::CatalogNodeKind::Season
            | monarr_core::CatalogNodeKind::Episode
            | monarr_core::CatalogNodeKind::Special
    ) {
        return Err(MonarrError::Policy(format!(
            "unsupported tv node_kind '{}'; expected season, episode, or special",
            node_kind.as_str()
        )));
    }

    let title = match req.get("title") {
        None | Some(Value::Null) => return Err(MonarrError::Parse("missing node 'title'".into())),
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| MonarrError::Parse("node 'title' must be a non-empty string".into()))?,
    };

    let id = parse_opt_nonempty_str(req, "id")?.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let parent_node_id = parse_opt_nonempty_str_aliases(
        req,
        &[
            "parent_node_id",
            "parent_id",
            "parentId",
            "season_id",
            "seasonId",
        ],
    )?;
    if parent_node_id.as_deref() == Some(id.as_str()) {
        return Err(MonarrError::Policy(
            "catalog node cannot reference itself as parent_node_id".into(),
        ));
    }

    let raw_index = parse_opt_i32_aliases(
        req,
        &["index_number", "season_number", "season", "seasonNumber"],
    )?;
    let raw_secondary = parse_opt_i32_aliases(
        req,
        &[
            "secondary_index",
            "episode_number",
            "episode",
            "episodeNumber",
        ],
    )?;
    let (index_number, secondary_index) = match node_kind {
        monarr_core::CatalogNodeKind::Season => {
            if parent_node_id.is_some() {
                return Err(MonarrError::Policy(
                    "tv season must not have a parent_node_id".into(),
                ));
            }
            let season_num = raw_index.ok_or_else(|| {
                MonarrError::Parse("tv season requires non-negative 'index_number'".into())
            })?;
            if season_num < 0 {
                return Err(MonarrError::Parse(
                    "tv season 'index_number' must be >= 0".into(),
                ));
            }
            if raw_secondary.is_some() {
                return Err(MonarrError::Parse(
                    "tv season must not set 'secondary_index'".into(),
                ));
            }
            (Some(season_num), None)
        }
        monarr_core::CatalogNodeKind::Episode => {
            let season_num = raw_index.ok_or_else(|| {
                MonarrError::Parse("tv episode requires non-negative 'index_number'".into())
            })?;
            if season_num < 0 {
                return Err(MonarrError::Parse(
                    "tv episode 'index_number' must be >= 0".into(),
                ));
            }
            let ep_num = raw_secondary.ok_or_else(|| {
                MonarrError::Parse("tv episode requires positive 'secondary_index'".into())
            })?;
            if ep_num <= 0 {
                return Err(MonarrError::Parse(
                    "tv episode 'secondary_index' must be > 0".into(),
                ));
            }
            (Some(season_num), Some(ep_num))
        }
        monarr_core::CatalogNodeKind::Special => {
            let season_num = raw_index.unwrap_or(0);
            if season_num < 0 {
                return Err(MonarrError::Parse(
                    "tv special 'index_number' must be >= 0".into(),
                ));
            }
            if let Some(ep_num) = raw_secondary {
                if ep_num <= 0 {
                    return Err(MonarrError::Parse(
                        "tv special 'secondary_index' must be > 0".into(),
                    ));
                }
            } else if parent_node_id.is_some() {
                return Err(MonarrError::Policy(
                    "tv specials season must not have a parent_node_id".into(),
                ));
            }
            (Some(season_num), raw_secondary)
        }
        _ => unreachable!(),
    };

    let air_or_release_at = match req
        .get("air_or_release_at")
        .or_else(|| req.get("air_date"))
        .or_else(|| req.get("airDate"))
        .or_else(|| req.get("airDateUtc"))
    {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse("'air_or_release_at' must be an RFC3339 string".into())
                })?;
            let dt = chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|e| MonarrError::Parse(format!("invalid 'air_or_release_at': {e}")))?;
            Some(dt.with_timezone(&chrono::Utc))
        }
    };

    let domain_meta = match req.get("domain_meta") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return Err(MonarrError::Parse(
                "'domain_meta' must be a JSON object".into(),
            ));
        }
    };

    let now = chrono::Utc::now();
    Ok(monarr_core::CatalogNode {
        id,
        catalog_item_id: item_id.to_string(),
        parent_node_id,
        node_kind,
        index_number,
        secondary_index,
        title,
        monitored: parse_opt_bool(req, "monitored", true)?,
        air_or_release_at,
        status: parse_music_node_status(req)?,
        cutoff_met: parse_opt_bool(req, "cutoff_met", false)?,
        domain_meta,
        created_at: now,
        updated_at: now,
    })
}

#[cfg(feature = "media-library")]
async fn upsert_tv_library_node(
    db: &Database,
    node: monarr_core::CatalogNode,
) -> Result<monarr_core::CatalogNode> {
    use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};

    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;

        let item_kind: Option<String> = tx
            .query_row(
                "SELECT kind FROM catalog_items WHERE id = ?1",
                params![node.catalog_item_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match item_kind.as_deref().and_then(MediaKind::parse) {
            Some(MediaKind::Tv) => {}
            Some(_) => {
                return Err(MonarrError::Policy(format!(
                    "catalog item '{}' is not tv",
                    node.catalog_item_id
                )));
            }
            None => {
                return Err(MonarrError::NotFound(format!(
                    "catalog item '{}' not found",
                    node.catalog_item_id
                )));
            }
        }

        let existing_self: Option<(String, String)> = tx
            .query_row(
                "SELECT catalog_item_id, node_kind FROM catalog_nodes WHERE id = ?1",
                params![node.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((owner_item_id, existing_kind_s)) = existing_self {
            if owner_item_id != node.catalog_item_id {
                return Err(MonarrError::Policy(format!(
                    "catalog node '{}' already belongs to another catalog item",
                    node.id
                )));
            }
            if existing_kind_s != node.node_kind.as_str() {
                return Err(MonarrError::Policy(format!(
                    "cannot change existing node '{}' kind from '{}' to '{}'",
                    node.id,
                    existing_kind_s,
                    node.node_kind.as_str()
                )));
            }
        }

        if let Some(ref parent_id) = node.parent_node_id {
            let parent_row: Option<(String, String, Option<i64>, Option<i64>)> = tx
                .query_row(
                    "SELECT catalog_item_id, node_kind, index_number, secondary_index
                     FROM catalog_nodes WHERE id = ?1",
                    params![parent_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((parent_item_id, parent_kind_s, parent_season, parent_ep)) = parent_row else {
                return Err(MonarrError::NotFound(format!(
                    "parent catalog node '{parent_id}' not found"
                )));
            };
            if parent_item_id != node.catalog_item_id {
                return Err(MonarrError::Policy(format!(
                    "parent catalog node '{parent_id}' belongs to another catalog item"
                )));
            }
            if !matches!(parent_kind_s.as_str(), "season" | "special") || parent_ep.is_some() {
                return Err(MonarrError::Policy(format!(
                    "tv {} parent '{}' must be a season node, got '{}'",
                    node.node_kind.as_str(),
                    parent_id,
                    parent_kind_s
                )));
            }
            if let (Some(ps), Some(ns)) = (parent_season, node.index_number) {
                if ps != i64::from(ns) {
                    return Err(MonarrError::Policy(format!(
                        "tv {} season {} does not match parent season {} ('{}')",
                        node.node_kind.as_str(),
                        ns,
                        ps,
                        parent_id
                    )));
                }
            }
        }

        let season_num = i64::from(node.index_number.unwrap_or(0));
        if let Some(ep_num) = node.secondary_index {
            let conflict_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM catalog_nodes
                     WHERE catalog_item_id = ?1
                       AND node_kind IN ('episode', 'special')
                       AND index_number = ?2
                       AND secondary_index = ?3
                       AND id != ?4
                     LIMIT 1",
                    params![
                        node.catalog_item_id,
                        season_num,
                        i64::from(ep_num),
                        node.id
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(other_id) = conflict_id {
                return Err(MonarrError::Policy(format!(
                    "duplicate tv episode S{:02}E{:02} on catalog item '{}' (conflicts with '{}')",
                    season_num, ep_num, node.catalog_item_id, other_id
                )));
            }
        } else {
            let conflict_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM catalog_nodes
                     WHERE catalog_item_id = ?1
                       AND node_kind IN ('season', 'special')
                       AND secondary_index IS NULL
                       AND index_number = ?2
                       AND id != ?3
                     LIMIT 1",
                    params![node.catalog_item_id, season_num, node.id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(other_id) = conflict_id {
                return Err(MonarrError::Policy(format!(
                    "duplicate tv season {} on catalog item '{}' (conflicts with '{}')",
                    season_num, node.catalog_item_id, other_id
                )));
            }
        }

        let meta_s = serde_json::to_string(&node.domain_meta)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let written = tx
            .execute(
                "INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind, index_number,
                    secondary_index, title, monitored, air_or_release_at, status,
                    cutoff_met, domain_meta_json, created_at, updated_at
                 ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
                 WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                 ON CONFLICT(id) DO UPDATE SET
                    parent_node_id = excluded.parent_node_id,
                    node_kind = excluded.node_kind,
                    index_number = excluded.index_number,
                    secondary_index = excluded.secondary_index,
                    title = excluded.title,
                    monitored = excluded.monitored,
                    air_or_release_at = excluded.air_or_release_at,
                    status = excluded.status,
                    cutoff_met = excluded.cutoff_met,
                    domain_meta_json = excluded.domain_meta_json,
                    updated_at = excluded.updated_at
                 WHERE catalog_nodes.catalog_item_id = excluded.catalog_item_id
                   AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id
                                   AND monarr_restricted_kind(kind))",
                params![
                    node.id,
                    node.catalog_item_id,
                    node.parent_node_id,
                    node.node_kind.as_str(),
                    node.index_number.map(i64::from),
                    node.secondary_index.map(i64::from),
                    node.title,
                    i64::from(node.monitored),
                    node.air_or_release_at.map(|d| d.to_rfc3339()),
                    node.status.as_str(),
                    i64::from(node.cutoff_met),
                    meta_s,
                    node.created_at.to_rfc3339(),
                    node.updated_at.to_rfc3339(),
                ],
            )
            .map_err(db_err)?;
        if written != 1 {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        tx.commit().map_err(db_err)?;
        Ok(node)
    })
    .await
}

#[cfg(feature = "media-music")]
pub(super) async fn music_provenance_detail(db: &Database, item_id: &str) -> Result<Value> {
    let inspection = monarr_arr::domains::music::MusicCatalogModule::new(db.clone())
        .inspect_artist(item_id)
        .await?;
    Ok(json!({
        "item_id": inspection.item_id,
        "artist_title": inspection.artist_title,
        "monitored": inspection.monitored,
        "complete": inspection.complete,
        "covered_count": inspection.covered_node_ids.len(),
        "missing_count": inspection.missing_node_ids.len(),
        "covered_node_ids": inspection.covered_node_ids,
        "missing_node_ids": inspection.missing_node_ids,
        "obligations": inspection.obligations,
    }))
}

#[cfg(all(test, feature = "media-music"))]
mod catalog_grab_tests {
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
    async fn cp_library_item_grab_enforces_catalog_coverage_authority() {
        let tmp = TempDirGuard::new("monarr-catalog-grab-auth");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        let mut item = CatalogItem {
            id: "music-item-1".to_string(),
            kind: MediaKind::Music,
            title: "Example Album".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: false,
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

        let candidate = json!({
            "id": "a".repeat(32),
            "indexer_id": "idx-1",
            "indexer_name": "Indexer",
            "title": "Example Album - Track One (FLAC)",
            "download_url": "https://indexer.invalid/dl/1",
            "info_hash": null,
            "size_bytes": 40_000_000,
            "seeders": null,
            "leechers": null,
            "is_freeleech": false,
            "download_volume_factor": 1.0,
            "upload_volume_factor": 1.0,
            "published_at": null,
            "categories": [3000],
            "imdb_id": null,
            "tmdb_id": null,
            "tvdb_id": null,
            "protocol": "usenet",
            "extra": {}
        });
        let rev = "0123456789abcdef".repeat(4);

        // Domain disabled must fail closed.
        let err_disabled = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1"],
                    "policy_revision": rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err_disabled,
            MonarrError::ModuleDisabled(ModuleId::MediaMusic)
        ));

        rt.apply_module_toggle(ModuleId::MediaMusic, true)
            .await
            .unwrap();

        // Unmonitored item must be rejected.
        let err_unmonitored = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1"],
                    "policy_revision": rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_unmonitored, MonarrError::Policy(_)));

        item.monitored = true;
        rt.db.upsert_catalog_item(&item).await.unwrap();

        // Missing policy_revision must be rejected.
        let err_no_rev = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1"],
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_no_rev, MonarrError::Parse(_)));

        // Empty or multi-target node_ids must be rejected.
        let err_empty_nodes = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": [],
                    "policy_revision": rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_empty_nodes, MonarrError::Policy(_)));

        let err_multi_nodes = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1", "track-2"],
                    "policy_revision": rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_multi_nodes, MonarrError::Policy(_)));

        let err_unknown_node = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-missing"],
                    "policy_revision": rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_unknown_node, MonarrError::NotFound(_)));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn cp_library_item_grab_rejects_invalid_pack_force_and_stale_profile_before_network() {
        let tmp = TempDirGuard::new("monarr-catalog-grab-pack");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.apply_module_toggle(ModuleId::MediaMusic, true)
            .await
            .unwrap();

        let now = chrono::Utc::now();
        let item = CatalogItem {
            id: "music-pack-1".to_string(),
            kind: MediaKind::Music,
            title: "Example Album".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("music"),
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&item).await.unwrap();

        let edition = monarr_core::CatalogNode {
            id: "ed-1".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "Deluxe Edition".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let make_track = |id: &str, idx: i32, title: &str| monarr_core::CatalogNode {
            id: id.to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: Some("ed-1".to_string()),
            node_kind: monarr_core::CatalogNodeKind::Track,
            index_number: Some(idx),
            secondary_index: Some(1),
            title: title.to_string(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_nodes_batch(&[
                edition,
                make_track("track-1", 1, "Track One"),
                make_track("track-2", 2, "Track Two"),
                make_track("track-3", 3, "Track Three"),
            ])
            .await
            .unwrap();

        let candidate = json!({
            "id": "b".repeat(32),
            "indexer_id": "idx-1",
            "indexer_name": "Indexer",
            "title": "Example Album Deluxe Edition 2024 FLAC",
            "download_url": "http://127.0.0.1:9/dl/1",
            "info_hash": null,
            "size_bytes": 120_000_000,
            "seeders": null,
            "leechers": null,
            "is_freeleech": false,
            "download_volume_factor": 1.0,
            "upload_volume_factor": 1.0,
            "published_at": null,
            "categories": [3000],
            "imdb_id": null,
            "tmdb_id": null,
            "tvdb_id": null,
            "protocol": "usenet",
            "extra": {}
        });
        let stale_rev = "0123456789abcdef".repeat(4);

        // Partial subset of an edition must be rejected before network.
        let err_partial = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1", "track-2"],
                    "policy_revision": stale_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_partial, MonarrError::Policy(_)));

        // Non-canonical leaf order must be rejected before network.
        let err_order = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-2", "track-1", "track-3"],
                    "policy_revision": stale_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_order, MonarrError::Policy(_)));

        // Parent container node_id in grab node_ids must be rejected before network.
        let err_parent = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["ed-1"],
                    "policy_revision": stale_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_parent, MonarrError::Policy(_)));

        // Force bypass must be rejected before network.
        let err_force = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1", "track-2", "track-3"],
                    "policy_revision": stale_rev,
                    "force": true,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_force, MonarrError::Policy(_)));

        // Empty or non-string profile must be rejected as Parse before network.
        let err_empty_profile = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1", "track-2", "track-3"],
                    "policy_revision": stale_rev,
                    "profile": "   ",
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_empty_profile, MonarrError::Parse(_)));

        // Unknown profile must be rejected before network.
        let err_unknown_profile = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1", "track-2", "track-3"],
                    "policy_revision": stale_rev,
                    "profile": "nonexistent-profile",
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_unknown_profile, MonarrError::Policy(_)));

        // Canonical complete pack with stale policy_revision must fail closed before network.
        let err_stale_rev = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["track-1", "track-2", "track-3"],
                    "policy_revision": stale_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_stale_rev, MonarrError::Policy(_)));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn cp_add_library_node_music_rejects_unmonitored_orphan_and_invalid_inputs() {
        let tmp = TempDirGuard::new("monarr-music-node-invalid");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.apply_module_toggle(ModuleId::MediaMusic, true)
            .await
            .unwrap();

        let now = chrono::Utc::now();
        let artist = CatalogItem {
            id: "artist-1".to_string(),
            kind: MediaKind::Music,
            title: "Example Artist".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("music"),
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let other_artist = CatalogItem {
            id: "artist-2".to_string(),
            title: "Other Artist".to_string(),
            ..artist.clone()
        };
        rt.db.upsert_catalog_item(&artist).await.unwrap();
        rt.db.upsert_catalog_item(&other_artist).await.unwrap();

        let other_edition = rt
            .cp_add_library_node(
                &other_artist.id,
                json!({
                    "id": "ed-other",
                    "node_kind": "edition",
                    "title": "Other Edition",
                }),
            )
            .await
            .expect("edition on other artist");
        assert_eq!(other_edition["id"], "ed-other");

        let album = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "id": "alb-1",
                    "node_kind": "album",
                    "title": "Example Album",
                }),
            )
            .await
            .expect("album on artist-1");
        assert_eq!(album["id"], "alb-1");

        // Unmonitored orphan track must be rejected.
        let err_orphan = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "track",
                    "title": "Orphan Track",
                    "index_number": 1,
                    "secondary_index": 1,
                    "monitored": false,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_orphan, MonarrError::Policy(_)));

        // Blank title must be rejected.
        let err_blank_title = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "edition",
                    "title": "   ",
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_blank_title, MonarrError::Parse(_)));

        // Missing, non-positive, or malformed numeric fields must be rejected.
        let ed = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "id": "ed-1",
                    "node_kind": "edition",
                    "parent_node_id": "alb-1",
                    "title": "Deluxe Edition",
                }),
            )
            .await
            .expect("valid edition under album");
        assert_eq!(ed["parent_node_id"], "alb-1");

        for bad_track in [
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "No Num" }),
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "Zero", "index_number": 0 }),
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "Neg", "index_number": -1 }),
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "Str", "index_number": "1" }),
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "Float", "index_number": 1.5 }),
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "Disc0", "index_number": 1, "secondary_index": 0 }),
            json!({ "node_kind": "track", "parent_node_id": "ed-1", "title": "DiscStr", "index_number": 1, "secondary_index": "1" }),
        ] {
            let err = rt
                .cp_add_library_node(&artist.id, bad_track)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)), "got {err:?}");
        }

        // Wrong foreign parent and non-edition parent must be rejected.
        let err_foreign_parent = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "track",
                    "parent_node_id": "ed-other",
                    "title": "Cross Item Track",
                    "index_number": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_foreign_parent, MonarrError::Policy(_)));

        let err_album_parent = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "track",
                    "parent_node_id": "alb-1",
                    "title": "Direct Album Track",
                    "index_number": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_album_parent, MonarrError::Policy(_)));

        // Stale existing id collision across items must be rejected without mutating owner.
        let err_id_collision = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "id": "ed-other",
                    "node_kind": "edition",
                    "title": "Hijacked Edition",
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_id_collision, MonarrError::Policy(_)));
        let other_nodes = rt.db.list_catalog_nodes(&other_artist.id).await.unwrap();
        assert_eq!(other_nodes.len(), 1);
        assert_eq!(other_nodes[0].title, "Other Edition");

        // Unsupported node_kind for music must be rejected.
        let err_wrong_kind = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "episode",
                    "title": "Episode 1",
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_wrong_kind, MonarrError::Policy(_)));

        // Only album + edition were persisted on artist-1 (no invalid tracks).
        let artist_nodes = rt.db.list_catalog_nodes(&artist.id).await.unwrap();
        assert_eq!(artist_nodes.len(), 2);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn cp_add_library_node_music_edition_track_duplicate_position_and_provenance() {
        let tmp = TempDirGuard::new("monarr-music-node-prov");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.apply_module_toggle(ModuleId::MediaMusic, true)
            .await
            .unwrap();

        let now = chrono::Utc::now();
        let artist = CatalogItem {
            id: "artist-prov-1".to_string(),
            kind: MediaKind::Music,
            title: "Provenance Artist".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("music"),
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&artist).await.unwrap();

        let edition = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "edition",
                    "title": "Standard Edition",
                }),
            )
            .await
            .expect("create edition");
        let edition_id = edition["id"].as_str().expect("edition id").to_string();

        let track1 = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "track",
                    "parent_node_id": edition_id,
                    "title": "Track One",
                    "index_number": 1,
                }),
            )
            .await
            .expect("create track 1 with default disc 1");
        assert_eq!(track1["secondary_index"], 1);

        // Duplicate (edition, disc=1, track=1) must be rejected.
        let err_dup = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "track",
                    "parent_node_id": edition_id,
                    "title": "Duplicate Track One",
                    "index_number": 1,
                    "secondary_index": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_dup, MonarrError::Policy(_)));

        // Same track number on disc 2 is allowed.
        let track_disc2 = rt
            .cp_add_library_node(
                &artist.id,
                json!({
                    "node_kind": "track",
                    "parent_node_id": edition_id,
                    "title": "Disc 2 Track One",
                    "index_number": 1,
                    "secondary_index": 2,
                }),
            )
            .await
            .expect("create disc 2 track 1");
        assert_eq!(track_disc2["secondary_index"], 2);

        let prov = rt
            .cp_library_item_provenance(&artist.id)
            .await
            .expect("provenance must succeed");
        assert_eq!(prov["music"]["missing_count"], 2);
        assert_eq!(prov["coverage"]["missing"].as_array().unwrap().len(), 2);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn subtitles_item_tracks_restricted_and_wanted_match_missing() {
        let tmp = TempDirGuard::new("monarr-sub-tracks-restricted");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.media_subtitles = true;
        cfg.modules.media_movies = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let restricted_id = "restricted-sub-item";
        let missing_id = "missing-sub-item";
        let public_id = "public-sub-item";
        let restricted_file = tmp.0.join("adult.mkv");
        let public_file = tmp.0.join("movie.mkv");
        std::fs::write(&restricted_file, b"fake").unwrap();
        std::fs::write(&public_file, b"fake").unwrap();

        rt.db
            .with_conn({
                let rf = restricted_file.to_string_lossy().into_owned();
                let pf = public_file.to_string_lossy().into_owned();
                move |conn| {
                    conn.execute(
                        "INSERT INTO catalog_items
                         (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, 'adult', 'Restricted Sub', 2024, 1, 'any', '/tmp/adult', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                        monarr_db::rusqlite::params![restricted_id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO catalog_items
                         (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, 'movie', 'Public Sub', 2024, 1, 'any', '/tmp/movie', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                        monarr_db::rusqlite::params![public_id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at, superseded)
                         VALUES ('mf-restricted', ?1, ?2, 4, '2026-01-01T00:00:00Z', 0)",
                        monarr_db::rusqlite::params![restricted_id, rf],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at, superseded)
                         VALUES ('mf-public', ?1, ?2, 4, '2026-01-01T00:00:00Z', 0)",
                        monarr_db::rusqlite::params![public_id, pf],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                }
            })
            .await
            .expect("seed subtitle items");

        let mut res_r = rt
            .cp_subtitles_item_tracks(restricted_id)
            .await
            .expect("restricted item tracks");
        let mut res_m = rt
            .cp_subtitles_item_tracks(missing_id)
            .await
            .expect("missing item tracks");
        res_r["item_id"] = json!("<ID>");
        res_m["item_id"] = json!("<ID>");
        assert_eq!(res_r, res_m);

        let wanted_all = rt
            .cp_subtitles_item_tracks("__wanted__")
            .await
            .expect("wanted all");
        let items = wanted_all["items"].as_array().expect("items array");
        assert!(
            !items
                .iter()
                .any(|it| it["catalog_item_id"] == restricted_id),
            "restricted item leaked into __wanted__: {items:?}"
        );

        for kind_key in ["__wanted__:adult", "__wanted__:xxx"] {
            let wanted_restricted = rt
                .cp_subtitles_item_tracks(kind_key)
                .await
                .expect("wanted restricted kind");
            assert_eq!(wanted_restricted["total"], 0);
            assert_eq!(wanted_restricted["count"], 0);
            assert!(wanted_restricted["items"]
                .as_array()
                .is_some_and(Vec::is_empty));
        }

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn subtitles_wanted_cache_protects_stale_revoked_and_pagination() {
        let tmp = TempDirGuard::new("monarr-sub-wanted-cache-scope");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.media_subtitles = true;
        cfg.modules.media_movies = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let revoked_id = "revoked-sub-item";
        let public_id = "public-sub-item-2";
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'movie', 'Soon Revoked', 2024, 1, 'any', '/tmp/revoked', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![revoked_id],
                )
                .expect("insert revoked catalog item");
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'movie', 'Public Movie', 2024, 1, 'any', '/tmp/pub2', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![public_id],
                )
                .expect("insert public catalog item");
                Ok(())
            })
            .await
            .expect("seed catalog items");

        let expected_gen = rt.wanted_subtitles_cache.current_gen();
        rt.wanted_subtitles_cache.store_if_gen(
            expected_gen,
            None,
            Arc::new(vec![
                super::WantedSubtitleRecord {
                    catalog_item_id: revoked_id.to_string(),
                    title: "Soon Revoked".to_string(),
                    kind: MediaKind::Movie,
                    media_file_id: "mf-revoked".to_string(),
                    path: std::path::PathBuf::from("/tmp/revoked/movie.mkv"),
                    file_name: "movie.mkv".to_string(),
                    episode_code: None,
                    season: None,
                    episode: None,
                    profile_id: "default".to_string(),
                    quality_label: String::new(),
                    language_flags: Vec::new(),
                    missing_slots: Vec::new(),
                    unsynced_track_ids: vec!["tr-1".to_string()],
                },
                super::WantedSubtitleRecord {
                    catalog_item_id: "direct-adult".to_string(),
                    title: "Direct Adult".to_string(),
                    kind: MediaKind::Adult,
                    media_file_id: "mf-direct-adult".to_string(),
                    path: std::path::PathBuf::from("/tmp/adult/movie.mkv"),
                    file_name: "movie.mkv".to_string(),
                    episode_code: None,
                    season: None,
                    episode: None,
                    profile_id: "default".to_string(),
                    quality_label: String::new(),
                    language_flags: Vec::new(),
                    missing_slots: Vec::new(),
                    unsynced_track_ids: vec!["tr-2".to_string()],
                },
                super::WantedSubtitleRecord {
                    catalog_item_id: public_id.to_string(),
                    title: "Public Movie".to_string(),
                    kind: MediaKind::Movie,
                    media_file_id: "mf-pub2".to_string(),
                    path: std::path::PathBuf::from("/tmp/pub2/movie.mkv"),
                    file_name: "movie.mkv".to_string(),
                    episode_code: None,
                    season: None,
                    episode: None,
                    profile_id: "default".to_string(),
                    quality_label: String::new(),
                    language_flags: Vec::new(),
                    missing_slots: Vec::new(),
                    unsynced_track_ids: vec!["tr-3".to_string()],
                },
            ]),
        );

        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = ?1",
                    monarr_db::rusqlite::params![revoked_id],
                )
                .expect("update catalog item kind to adult");
                Ok(())
            })
            .await
            .expect("revoke catalog item scope");

        let page = rt
            .cp_subtitles_item_tracks("__wanted__?offset=0&limit=10")
            .await
            .expect("wanted paginated");
        assert_eq!(page["paginated"], true);
        assert_eq!(page["offset"], 0);
        assert_eq!(page["limit"], 10);
        assert_eq!(page["total"], 1);
        assert_eq!(page["count"], 1);
        let items = page["items"].as_array().expect("items array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["catalog_item_id"], public_id);

        let restricted_page = rt
            .cp_subtitles_item_tracks("__wanted__:adult?offset=0&limit=10")
            .await
            .expect("wanted restricted paginated");
        assert_eq!(restricted_page["paginated"], true);
        assert_eq!(restricted_page["total"], 0);
        assert_eq!(restricted_page["count"], 0);
        assert!(restricted_page["items"]
            .as_array()
            .is_some_and(Vec::is_empty));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn subtitles_search_and_blacklist_restricted_match_missing() {
        let tmp = TempDirGuard::new("monarr-sub-search-bl-restricted");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.media_subtitles = true;
        cfg.modules.media_movies = true;
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let restricted_id = "restricted-bl-item";
        let missing_id = "missing-bl-item";
        let public_id = "public-bl-item";
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'xxx', 'Restricted BL', 2024, 1, 'any', '/tmp/xxx', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![restricted_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, 'movie', 'Public BL', 2024, 1, 'any', '/tmp/pub', 'available', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![public_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at, superseded)
                     VALUES ('mf-bl-restricted', ?1, '/tmp/xxx/file.mkv', 4, '2026-01-01T00:00:00Z', 0)",
                    monarr_db::rusqlite::params![restricted_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at, superseded)
                     VALUES ('mf-bl-public', ?1, '/tmp/pub/file.mkv', 4, '2026-01-01T00:00:00Z', 0)",
                    monarr_db::rusqlite::params![public_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO subtitle_blacklist
                     (id, media_file_id, catalog_item_id, provider, provider_sub_id, language, release_name, reason, created_at)
                     VALUES ('bl-r', 'mf-bl-restricted', ?1, 'opensubtitles', 'sub-r', 'en', 'rel-r', 'bad', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![restricted_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO subtitle_blacklist
                     (id, media_file_id, catalog_item_id, provider, provider_sub_id, language, release_name, reason, created_at)
                     VALUES ('bl-p', 'mf-bl-public', ?1, 'opensubtitles', 'sub-p', 'en', 'rel-p', 'bad', '2026-01-01T00:00:00Z')",
                    monarr_db::rusqlite::params![public_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed blacklist items");

        // Search by item_id
        let sr_r = rt
            .cp_subtitles_search_item(restricted_id, None)
            .await
            .unwrap_err();
        let sr_m = rt
            .cp_subtitles_search_item(missing_id, None)
            .await
            .unwrap_err();
        assert!(matches!(sr_r, MonarrError::NotFound(_)), "got {sr_r:?}");
        assert_eq!(
            format!("{sr_r}").replace(restricted_id, "<ID>"),
            format!("{sr_m}").replace(missing_id, "<ID>")
        );

        // Search by file_id (both empty item_id and cross-item public_id)
        let sf_r = rt
            .cp_subtitles_search_item("", Some("mf-bl-restricted"))
            .await
            .unwrap_err();
        let sf_cross = rt
            .cp_subtitles_search_item(public_id, Some("mf-bl-restricted"))
            .await
            .unwrap_err();
        let sf_m = rt
            .cp_subtitles_search_item("", Some("mf-bl-missing"))
            .await
            .unwrap_err();
        assert_eq!(
            format!("{sf_r}").replace("mf-bl-restricted", "<FID>"),
            format!("{sf_m}").replace("mf-bl-missing", "<FID>")
        );
        assert_eq!(
            format!("{sf_cross}").replace("mf-bl-restricted", "<FID>"),
            format!("{sf_m}").replace("mf-bl-missing", "<FID>")
        );

        // Per-item blacklist
        let bl_r = rt
            .cp_subtitles_blacklist(Some(restricted_id))
            .await
            .expect("restricted blacklist");
        let bl_m = rt
            .cp_subtitles_blacklist(Some(missing_id))
            .await
            .expect("missing blacklist");
        assert_eq!(bl_r, bl_m);

        // Global blacklist must exclude restricted row while preserving public row
        let bl_global = rt
            .cp_subtitles_blacklist(None)
            .await
            .expect("global blacklist");
        let items = bl_global["items"].as_array().expect("items array");
        assert!(
            !items.iter().any(|e| e["id"] == "bl-r"),
            "restricted blacklist entry leaked into global blacklist: {items:?}"
        );
        assert!(
            items.iter().any(|e| e["id"] == "bl-p"),
            "public blacklist entry missing from global blacklist: {items:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(all(test, feature = "media-tv"))]
mod tv_node_tests {
    use super::*;
    use monarr_kernel::ControlPlane;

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
    async fn manual_neutral_tv_series_and_episodes_validate_indexes_specials_and_ownership() {
        let tmp = TempDirGuard::new("monarr-tv-node-onboarding");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = false;
        cfg.web.enable_sonarr_compat = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let tv_root = tmp.0.join("tv");
        std::fs::create_dir_all(&tv_root).expect("create tv root");
        cfg.storage.media_roots = vec![tv_root.clone()];
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let series = rt
            .add_library_item(json!({
                "kind": "tv",
                "title": "Night Ferry",
                "year": 2024,
                "monitored": true,
                "root_path": tv_root,
                "quality_profile": "hd-bluray-web",
            }))
            .await
            .expect("create neutral tv series without provider or sonarr");
        assert_eq!(series.kind, MediaKind::Tv);
        assert!(series.external_id.is_none());

        let other_series = rt
            .add_library_item(json!({
                "kind": "series",
                "title": "Harbor Lights",
                "year": 2025,
                "monitored": true,
                "root_path": tv_root,
            }))
            .await
            .expect("create second tv series via 'series' alias");

        // Parentless episodes matching first_library_tv.py payload semantics must succeed.
        let ep1 = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "id": "episode-1",
                    "title": "Episode 1",
                    "node_kind": "episode",
                    "index_number": 1,
                    "secondary_index": 1,
                    "monitored": true,
                    "air_or_release_at": "2024-01-01T00:00:00Z",
                }),
            )
            .await
            .expect("create parentless episode 1");
        assert_eq!(ep1["id"], "episode-1");
        assert_eq!(ep1["index_number"], 1);
        assert_eq!(ep1["secondary_index"], 1);

        // API aliases (season_number / episode_number / air_date) must succeed.
        let ep2 = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "id": "episode-2",
                    "title": "Episode 2",
                    "season_number": 1,
                    "episode_number": 2,
                    "air_date": "2024-01-08T00:00:00Z",
                }),
            )
            .await
            .expect("create episode 2 via aliases");
        assert_eq!(ep2["index_number"], 1);
        assert_eq!(ep2["secondary_index"], 2);

        // Allowed special episodes (season 0 episode and node_kind='special') must succeed.
        let special_ep = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "title": "Pilot Special",
                    "node_kind": "episode",
                    "index_number": 0,
                    "secondary_index": 1,
                }),
            )
            .await
            .expect("create season 0 special episode");
        assert_eq!(special_ep["index_number"], 0);
        assert_eq!(special_ep["secondary_index"], 1);

        let special_kind_ep = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "title": "Holiday Special",
                    "node_kind": "special",
                    "index_number": 0,
                    "secondary_index": 2,
                }),
            )
            .await
            .expect("create special node_kind episode");
        assert_eq!(special_kind_ep["node_kind"], "special");
        assert_eq!(special_kind_ep["index_number"], 0);
        assert_eq!(special_kind_ep["secondary_index"], 2);

        // Duplicate (season, episode) with a new or omitted ID must not overwrite or duplicate.
        let err_dup = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "id": "episode-1-dup",
                    "title": "Duplicate Episode 1",
                    "node_kind": "episode",
                    "index_number": 1,
                    "secondary_index": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_dup, MonarrError::Policy(_)), "got {err_dup:?}");

        let err_dup_special = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "title": "Duplicate Special",
                    "node_kind": "special",
                    "index_number": 0,
                    "secondary_index": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_dup_special, MonarrError::Policy(_)),
            "got {err_dup_special:?}"
        );

        // Missing/invalid season or episode numbers, blank title, or invalid air date must fail.
        for bad_payload in [
            json!({ "node_kind": "episode", "title": "   ", "index_number": 1, "secondary_index": 3 }),
            json!({ "node_kind": "episode", "title": "No Season", "secondary_index": 3 }),
            json!({ "node_kind": "episode", "title": "No Ep", "index_number": 1 }),
            json!({ "node_kind": "episode", "title": "Neg Season", "index_number": -1, "secondary_index": 1 }),
            json!({ "node_kind": "episode", "title": "Zero Ep", "index_number": 1, "secondary_index": 0 }),
            json!({ "node_kind": "episode", "title": "Str Season", "index_number": "1", "secondary_index": 3 }),
            json!({ "node_kind": "episode", "title": "Bad Date", "index_number": 1, "secondary_index": 3, "air_or_release_at": "not-a-date" }),
            json!({ "node_kind": "season", "title": "Season No Num" }),
        ] {
            let err = rt
                .cp_add_library_node(&series.id, bad_payload)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)), "got {err:?}");
        }

        // Cross-item ID theft and cross-item parent_node_id must be rejected without mutating owner.
        let other_season = rt
            .cp_add_library_node(
                &other_series.id,
                json!({
                    "id": "other-season-1",
                    "title": "Season 1",
                    "node_kind": "season",
                    "index_number": 1,
                }),
            )
            .await
            .expect("create season on other series");
        assert_eq!(other_season["id"], "other-season-1");

        let err_steal = rt
            .cp_add_library_node(
                &other_series.id,
                json!({
                    "id": "episode-1",
                    "title": "Stolen Episode",
                    "node_kind": "episode",
                    "index_number": 1,
                    "secondary_index": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_steal, MonarrError::Policy(_)),
            "got {err_steal:?}"
        );

        let err_foreign_parent = rt
            .cp_add_library_node(
                &series.id,
                json!({
                    "title": "Cross Parent Episode",
                    "node_kind": "episode",
                    "parent_node_id": "other-season-1",
                    "index_number": 1,
                    "secondary_index": 3,
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_foreign_parent, MonarrError::Policy(_)),
            "got {err_foreign_parent:?}"
        );

        let nodes = rt.db.list_catalog_nodes(&series.id).await.unwrap();
        assert_eq!(nodes.len(), 4);
        assert_eq!(
            nodes
                .iter()
                .find(|n| n.id == "episode-1")
                .map(|n| n.title.as_str()),
            Some("Episode 1")
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn cp_library_item_grab_tv_event_rejects_force_mixed_and_policy_revision_before_io() {
        let tmp = TempDirGuard::new("monarr-tv-event-grab-gate");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let tv_root = tmp.0.join("tv");
        std::fs::create_dir_all(&tv_root).expect("create tv root");
        cfg.storage.media_roots = vec![tv_root.clone()];
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let series = rt
            .add_library_item(json!({
                "kind": "tv",
                "title": "Premier League",
                "year": 2026,
                "monitored": true,
                "root_path": tv_root,
                "quality_profile": "default",
            }))
            .await
            .expect("create tv series");

        let now = chrono::Utc::now();
        let event_node = monarr_core::CatalogNode {
            id: "event-1".to_string(),
            catalog_item_id: series.id.clone(),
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
                "sports_event_id": "sportradar:evt-1",
                "sports_revision": 1,
            }),
            created_at: now,
            updated_at: now,
        };
        let episode_node = monarr_core::CatalogNode {
            id: "episode-1".to_string(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".to_string(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: monarr_core::NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_nodes_batch(&[event_node, episode_node])
            .await
            .expect("seed event and episode nodes");

        let event_id = monarr_core::sports::ProviderId::new("sportradar", "evt-1").unwrap();
        let mut cal = monarr_core::sports::SportsCalendar::new();
        let incoming = monarr_core::sports::IncomingSportsEvent {
            canonical_id: event_id,
            catalog_item_id: series.id.clone(),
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
            .expect("seed sports calendar");

        let candidate = json!({
            "id": "c".repeat(32),
            "indexer_id": "idx-1",
            "indexer_name": "Indexer",
            "title": "Premier League City vs United 2026 1080p WEB-DL H264",
            "download_url": "http://127.0.0.1:9/dl/event-1",
            "info_hash": null,
            "size_bytes": 2_000_000_000u64,
            "seeders": 10,
            "leechers": 1,
            "is_freeleech": false,
            "download_volume_factor": 1.0,
            "upload_volume_factor": 1.0,
            "published_at": null,
            "categories": [5060],
            "imdb_id": null,
            "tmdb_id": null,
            "tvdb_id": null,
            "protocol": "torrent",
            "extra": {}
        });

        let err_mixed = rt
            .cp_library_item_grab(
                &series.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["event-1", "episode-1"],
                    "policy_revision": "0123456789abcdef".repeat(4),
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_mixed, MonarrError::Policy(_)),
            "got {err_mixed:?}"
        );

        let err_force = rt
            .cp_library_item_grab(
                &series.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["event-1"],
                    "policy_revision": "0123456789abcdef".repeat(4),
                    "force": true,
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_force, MonarrError::Policy(_)),
            "got {err_force:?}"
        );

        let err_profile = rt
            .cp_library_item_grab(
                &series.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["event-1"],
                    "policy_revision": "0123456789abcdef".repeat(4),
                    "profile": "uhd-bluray",
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_profile, MonarrError::Policy(_)),
            "got {err_profile:?}"
        );

        for bad_rev in [None, Some(json!("")), Some(json!("   "))] {
            let mut payload = json!({
                "candidate": candidate,
                "node_ids": ["event-1"],
            });
            if let Some(rev) = bad_rev {
                payload["policy_revision"] = rev;
            }
            let err_rev = rt
                .cp_library_item_grab(&series.id, payload)
                .await
                .unwrap_err();
            assert!(
                matches!(err_rev, MonarrError::Parse(_)),
                "expected Parse for missing/empty policy_revision, got {err_rev:?}"
            );
        }

        let err_mismatch = rt
            .cp_library_item_grab(
                &series.id,
                json!({
                    "candidate": candidate,
                    "node_ids": ["event-1"],
                    "policy_revision": "stale-revision",
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_mismatch, MonarrError::Policy(_)),
            "expected Policy for mismatched policy_revision, got {err_mismatch:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn arr_compat_custom_filters_persists_across_reopen_isolates_principals_and_enforces_limits(
    ) {
        let tmp = TempDirGuard::new("monarr-arr-custom-filters");
        let make_cfg = || {
            let mut cfg = MonarrConfig::default();
            cfg.general.data_dir = tmp.0.clone();
            cfg.general.db_path = Some(tmp.0.join("monarr.db"));
            cfg.general.lock_runtime_mutations = false;
            cfg.modules.media_tv = true;
            cfg.modules.media_movies = false;
            cfg.web.enable_sonarr_compat = false;
            cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
            cfg
        };

        let rt = MonarrRuntime::build(make_cfg())
            .await
            .expect("build runtime");

        // Reject unsupported domain & invalid principal fail-closed.
        assert!(matches!(
            rt.cp_arr_compat_custom_filters("bazarr", "user:1", json!({ "action": "list" }))
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            rt.cp_arr_compat_custom_filters("sonarr", "../escape", json!({ "action": "list" }))
                .await,
            Err(MonarrError::Parse(_))
        ));
        // Disabled module (radarr) fails closed.
        let disabled_err = rt
            .cp_arr_compat_custom_filters("radarr", "user:1", json!({ "action": "list" }))
            .await
            .unwrap_err();
        assert!(
            disabled_err.module_unavailable_info().is_some(),
            "expected disabled module error, got {disabled_err:?}"
        );

        let c1 = rt
            .cp_arr_compat_custom_filters(
                "sonarr",
                "user:alpha",
                json!({
                    "action": "upsert",
                    "id": null,
                    "filter": { "type": "series", "label": "Monitored HD", "filters": [] }
                }),
            )
            .await
            .expect("create filter 1");
        assert_eq!(c1["id"], 1);
        assert_eq!(c1["label"], "Monitored HD");

        // Update existing filter preserves ID.
        let u1 = rt
            .cp_arr_compat_custom_filters(
                "sonarr",
                "user:alpha",
                json!({
                    "action": "upsert",
                    "id": 1,
                    "filter": { "type": "series", "label": "Monitored 4K", "filters": [{"key": "monitored", "value": true}] }
                }),
            )
            .await
            .expect("update filter 1");
        assert_eq!(u1["id"], 1);
        assert_eq!(u1["label"], "Monitored 4K");

        // Principal isolation: user:beta sees empty list.
        let beta_list = rt
            .cp_arr_compat_custom_filters("sonarr", "user:beta", json!({ "action": "list" }))
            .await
            .expect("list beta");
        assert_eq!(beta_list.as_array().unwrap().len(), 0);

        // Delete and recreate bumps next_id monotonically (never reuses 1).
        let del1 = rt
            .cp_arr_compat_custom_filters(
                "sonarr",
                "user:alpha",
                json!({ "action": "delete", "id": 1 }),
            )
            .await
            .expect("delete filter 1");
        assert_eq!(del1["deleted"], true);

        let c2 = rt
            .cp_arr_compat_custom_filters(
                "sonarr",
                "user:alpha",
                json!({
                    "action": "upsert",
                    "filter": { "type": "series", "label": "Fresh Filter", "filters": [] }
                }),
            )
            .await
            .expect("create filter 2");
        assert_eq!(c2["id"], 2);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt);

        // Reopen runtime on same SQLite database and verify durable readback + 64-filter cap.
        let rt2 = MonarrRuntime::build(make_cfg())
            .await
            .expect("reopen runtime");
        let after_reopen = rt2
            .cp_arr_compat_custom_filters("sonarr", "user:alpha", json!({ "action": "list" }))
            .await
            .expect("list after reopen");
        assert_eq!(after_reopen.as_array().unwrap().len(), 1);
        assert_eq!(after_reopen[0]["id"], 2);
        assert_eq!(after_reopen[0]["label"], "Fresh Filter");

        for i in 1..64 {
            rt2.cp_arr_compat_custom_filters(
                "sonarr",
                "user:alpha",
                json!({
                    "action": "upsert",
                    "filter": { "type": "series", "label": format!("Filter {i}"), "filters": [] }
                }),
            )
            .await
            .expect("fill up to 64 filters");
        }
        assert!(matches!(
            rt2.cp_arr_compat_custom_filters(
                "sonarr",
                "user:alpha",
                json!({
                    "action": "upsert",
                    "filter": { "type": "series", "label": "Overflow 65", "filters": [] }
                }),
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        rt2.shutdown(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(all(test, feature = "media-music", feature = "web"))]
mod calendar_tests {
    use super::*;
    use monarr_core::{
        CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, NodeStatus, SecretString,
    };
    use monarr_web::{WebAppState, WebServerModule};

    struct CalTempDirGuard(std::path::PathBuf);
    impl CalTempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for CalTempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn music_only_installation_emits_album_calendar_event_and_ics_with_other_modules_and_compat_disabled(
    ) {
        let tmp = CalTempDirGuard::new("monarr-music-only-calendar");
        let music_root = tmp.0.join("music");
        std::fs::create_dir_all(&music_root).expect("create music root");

        let free_port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind free loopback port")
            .local_addr()
            .unwrap()
            .port();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = true;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.media_subtitles = false;
        cfg.modules.media_feeds = false;
        cfg.modules.book_catalog = false;
        cfg.modules.illustrated_catalog = false;
        cfg.modules.horizon = false;
        cfg.modules.web = true;
        cfg.storage.media_roots = vec![music_root.clone()];
        cfg.web.bind_addr = format!("127.0.0.1:{free_port}");
        cfg.web.auth_token = Some(SecretString::new("cal-music-tok"));
        cfg.web.enable_sonarr_compat = false;
        cfg.web.enable_radarr_compat = false;
        cfg.web.enable_lidarr_compat = false;
        cfg.web.enable_seerr_compat = false;
        cfg.web.enable_torznab_proxy = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let web_cfg = cfg.web.clone();

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let now = chrono::Utc::now();
        let release_at = now + chrono::Duration::days(2);

        // 1) Music artist + monitored Album (+ Track node, which must not emit a calendar event).
        let artist = CatalogItem {
            id: "music:boc".to_string(),
            kind: MediaKind::Music,
            title: "Boards of Canada".to_string(),
            year: Some(2002),
            external_id: Some("mb:boc".to_string()),
            monitored: true,
            quality_profile: "lossless-flac".to_string(),
            root_path: music_root.clone(),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&artist).await.unwrap();
        let album = CatalogNode {
            id: "music:boc:geogaddi".to_string(),
            catalog_item_id: artist.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Album,
            index_number: Some(2),
            secondary_index: None,
            title: "Geogaddi".to_string(),
            monitored: true,
            air_or_release_at: Some(release_at),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let track = CatalogNode {
            id: "music:boc:geogaddi:t1".to_string(),
            catalog_item_id: artist.id.clone(),
            parent_node_id: Some(album.id.clone()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Music Is Math".to_string(),
            monitored: true,
            air_or_release_at: Some(release_at),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db
            .upsert_catalog_nodes_batch(&[album, track])
            .await
            .unwrap();

        // 2) Disabled TV show + Episode in the same window.
        let tv_show = CatalogItem {
            id: "tv:disabled-show".to_string(),
            kind: MediaKind::Tv,
            title: "Disabled TV Show".to_string(),
            year: Some(2025),
            external_id: Some("tvdb:999".to_string()),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("tv"),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&tv_show).await.unwrap();
        let tv_ep = CatalogNode {
            id: "tv:disabled-show:s01e01".to_string(),
            catalog_item_id: tv_show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Disabled Episode".to_string(),
            monitored: true,
            air_or_release_at: Some(release_at),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_nodes_batch(&[tv_ep]).await.unwrap();

        // 3) Legacy restricted Adult item + node in the same window (must never leak).
        let restricted_root = tmp.0.join("restricted").to_string_lossy().into_owned();
        let now_rfc = now.to_rfc3339();
        let rel_rfc = release_at.to_rfc3339();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored,
                        quality_profile, root_path, status, metadata_json,
                        created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    monarr_db::rusqlite::params![
                        "adult:hidden-cal",
                        "adult",
                        "Hidden Restricted Creator",
                        Option::<i64>::None,
                        Option::<String>::None,
                        1_i64,
                        "default",
                        restricted_root,
                        "wanted",
                        "{}",
                        now_rfc,
                        now_rfc,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO catalog_nodes (
                        id, catalog_item_id, parent_node_id, node_kind,
                        index_number, secondary_index, title, monitored,
                        air_or_release_at, status, cutoff_met, domain_meta_json,
                        created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    monarr_db::rusqlite::params![
                        "adult:hidden-cal:n1",
                        "adult:hidden-cal",
                        Option::<String>::None,
                        "episode",
                        1_i64,
                        1_i64,
                        "Hidden Restricted Release",
                        1_i64,
                        rel_rfc,
                        "missing",
                        0_i64,
                        "{}",
                        now_rfc,
                        now_rfc,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed legacy restricted calendar rows");

        let cal = rt
            .calendar_events(None, None, false, None)
            .await
            .expect("music-only calendar_events must succeed");
        assert_eq!(cal["count"], 1, "expected only the music album: {cal}");
        let items = cal["items"].as_array().expect("items array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "music");
        assert_eq!(items[0]["event_type"], "album_release");
        assert_eq!(items[0]["artist_name"], "Boards of Canada");
        assert_eq!(items[0]["title"], "Geogaddi");

        // Serve real monarr_web router over loopback with all compat flags disabled.
        let web_mod = WebServerModule::with_live_config(
            WebAppState {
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

        let unauth = client
            .get(format!("{base}/api/v1/calendar.ics"))
            .send()
            .await
            .expect("send unauth calendar.ics");
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let authed = client
            .get(format!("{base}/api/v1/calendar.ics"))
            .bearer_auth("cal-music-tok")
            .send()
            .await
            .expect("send authed calendar.ics");
        assert_eq!(authed.status(), reqwest::StatusCode::OK);
        assert_eq!(
            authed
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/calendar; charset=utf-8")
        );
        let body = authed.text().await.expect("read calendar.ics body");
        assert!(body.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(body.contains("SUMMARY:Boards of Canada - Geogaddi\r\n"));
        assert!(!body.contains("Music Is Math"));
        assert!(!body.contains("Disabled TV Show"));
        assert!(!body.contains("Disabled Episode"));
        assert!(!body.contains("Hidden Restricted"));
        assert!(body.ends_with("END:VCALENDAR\r\n"));

        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}
