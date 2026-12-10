use crate::{build_safety_verdict, MediaManager};
use chrono::{DateTime, Duration, Utc};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{MovieStatusType, RadarrDomain, RadarrMovieMeta};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{RenamePreviewItem, SeriesType, SonarrDomain, SonarrSeriesMeta};
use monarr_core::config::ArrSourceConfig;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme, MediaKind,
    MonarrError, MonarrEvent, NodeStatus, ReleaseCandidate, Result, SearchQuery, TransferBackend,
};
use monarr_db::{
    BlocklistEntryRow, CustomFormatRow, DelayProfileRow, ImportExclusionRow, MediaFileDetailsRow,
    MediaFileEntry, MovieCollectionRow, QualityDefinitionRow, QualityProfileRow, ReleaseProfileRow,
};
use monarr_scoring::{
    build_sonarr_episode_path_with_mediainfo, calculate_matching_custom_formats,
    custom_format_names_for_renaming, list_canonical_custom_formats, normalize_search_title,
    parse_episode_title, parse_movie_title, resolve_quality_profile_identifier, ArrQuality,
    ArrQualityProfile, CustomFormat, CustomFormatInput, DelayProfile, DownloadRejection,
    IndexerFlags, MediaInfoTokens, QualityDefinition, QualityModel, RadarrNamingConfig,
    ReleaseProfile, ReleaseType, Revision, SonarrNamingConfig, SonarrRenameContext,
    UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use uuid::Uuid;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InteractiveSearchRequest {
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub user_invoked: Option<bool>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub include_youtube: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeSearchCandidate {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    pub duration_secs: Option<u64>,
    pub thumbnail_url: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveSearchResultItem {
    pub candidate: ReleaseCandidate,
    pub approved: bool,
    pub temporarily_rejected: bool,
    pub title_matched: bool,
    pub target_node_ids: Vec<String>,
    pub quality: QualityModel,
    pub quality_label: String,
    pub custom_format_score: i32,
    pub matched_custom_formats: Vec<(String, i32)>,
    pub rejections: Vec<DownloadRejection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveSearchReport {
    pub item: CatalogItem,
    pub queries: Vec<SearchQuery>,
    pub total_results: usize,
    pub approved_count: usize,
    pub results: Vec<InteractiveSearchResultItem>,
    pub errors: BTreeMap<String, String>,
    pub duration_ms: u64,
    #[serde(default)]
    pub queried_indexers: Vec<String>,
    #[serde(default)]
    pub active_indexer_count: usize,
    #[serde(default)]
    pub youtube_candidates: Vec<YouTubeSearchCandidate>,
}

impl MediaManager {
    pub fn resolve_arr_quality_profile_from_rows(
        kind: MediaKind,
        profile_name: &str,
        profiles: &[QualityProfileRow],
        def_rows: &[QualityDefinitionRow],
    ) -> ArrQualityProfile {
        let target = profile_name.trim().to_ascii_lowercase();
        let mut qp = if let Some(row) = profiles
            .iter()
            .find(|p| p.name.to_ascii_lowercase() == target || p.id.to_ascii_lowercase() == target)
        {
            ArrQualityProfile::from_canonical_or_legacy_json(
                &row.profile_json,
                &row.id,
                &row.name,
                kind,
            )
            .unwrap_or_else(|_| ArrQualityProfile::preset(profile_name, kind))
        } else {
            ArrQualityProfile::preset(profile_name, kind)
        };
        if !def_rows.is_empty() {
            let defs: Vec<QualityDefinition> = def_rows
                .iter()
                .cloned()
                .map(|r| quality_def_row_to_scoring(r, kind))
                .collect();
            qp.apply_quality_definitions(&defs);
        }
        qp
    }

    pub async fn resolve_arr_quality_profile(
        &self,
        kind: MediaKind,
        profile_name: &str,
    ) -> ArrQualityProfile {
        let mut qp = match resolve_quality_profile_identifier(&self.db, kind, profile_name).await {
            Ok(Some(row)) => row.profile,
            _ => ArrQualityProfile::preset(profile_name, kind),
        };
        let def_rows = self
            .db
            .list_quality_definitions(kind)
            .await
            .unwrap_or_default();
        if !def_rows.is_empty() {
            let defs: Vec<QualityDefinition> = def_rows
                .into_iter()
                .map(|r| quality_def_row_to_scoring(r, kind))
                .collect();
            qp.apply_quality_definitions(&defs);
        }
        qp
    }

    pub async fn load_custom_formats_for(&self, kind: MediaKind) -> Vec<CustomFormat> {
        if let Ok(rows) = list_canonical_custom_formats(&self.db, Some(kind)).await {
            return rows.into_iter().map(|r| r.to_custom_format()).collect();
        }
        self.db
            .list_custom_formats(Some(kind))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| {
                let raw = json!({
                    "id": row.id,
                    "name": row.name,
                    "include_when_renaming": row.include_when_renaming,
                    "specifications": row.specs_json,
                });
                CustomFormat::from_canonical_or_arr_json(&raw, kind)
                    .ok()
                    .map(|c| c.format)
            })
            .collect()
    }

    pub async fn load_delay_profiles_for(&self, kind: MediaKind) -> Vec<DelayProfile> {
        self.db
            .list_delay_profiles(Some(kind))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value::<DelayProfile>(row.profile_json).ok())
            .collect()
    }

    pub async fn load_release_profiles_for(&self, kind: MediaKind) -> Vec<ReleaseProfile> {
        self.db
            .list_release_profiles(Some(kind))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value::<ReleaseProfile>(row.profile_json).ok())
            .collect()
    }

    pub async fn load_sonarr_naming(&self) -> SonarrNamingConfig {
        if let Ok(Some(v)) = self.db.get_naming_config(MediaKind::Tv).await {
            if let Ok(cfg) = serde_json::from_value::<SonarrNamingConfig>(v) {
                return cfg;
            }
        }
        SonarrNamingConfig::default()
    }

    pub async fn load_radarr_naming(&self) -> RadarrNamingConfig {
        if let Ok(Some(v)) = self.db.get_naming_config(MediaKind::Movie).await {
            if let Ok(cfg) = serde_json::from_value::<RadarrNamingConfig>(v) {
                return cfg;
            }
        }
        RadarrNamingConfig::default()
    }

    /// Deep Sonarr v4 / Radarr v5 interactive search using full Decision Engine & DownloadDecisionComparer.
    pub async fn interactive_search(
        &self,
        item_id: &str,
        req: InteractiveSearchRequest,
    ) -> Result<InteractiveSearchReport> {
        let started = Instant::now();
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        let ids = self.db.list_external_ids(item_id).await?;
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let item_tags = self.db.list_item_tags(item_id).await.unwrap_or_default();
        let profile_name = req.profile.as_deref().unwrap_or(&item.quality_profile);
        let profile = self
            .resolve_arr_quality_profile(item.kind, profile_name)
            .await;
        let custom_formats = self.load_custom_formats_for(item.kind).await;
        let delay_profiles = self.load_delay_profiles_for(item.kind).await;
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
        let release_profiles = self.load_release_profiles_for(item.kind).await;
        let user_invoked = req.user_invoked.unwrap_or(true);

        let blocklist_rows = self
            .db
            .list_blocklist_entries(None)
            .await
            .unwrap_or_default();
        let bindings = self
            .db
            .list_transfer_bindings_for_item(item_id)
            .await
            .unwrap_or_default();
        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.clone());
            }
        }

        let files = self
            .db
            .list_media_files(Some(item_id.to_string()))
            .await
            .unwrap_or_default();
        let file_details = self
            .db
            .list_media_file_details_for_item(item_id)
            .await
            .unwrap_or_default();
        let active_indexer_count = self
            .indexers
            .list_status()
            .await
            .into_iter()
            .filter(|i| i.enabled)
            .count();
        let custom_query = req
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        match item.kind {
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                let target_node = if let Some(ref nid) = req.node_id {
                    nodes.iter().find(|n| &n.id == nid)
                } else if let Some(s) = req.season {
                    nodes.iter().find(|n| {
                        matches!(
                            n.node_kind,
                            CatalogNodeKind::Season | CatalogNodeKind::Special
                        ) && n.index_number == Some(s)
                    })
                } else {
                    None
                };

                let tvdb_opt = ids
                    .iter()
                    .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                    .and_then(|e| e.value.parse::<u64>().ok());
                let scene_mappings = self
                    .db
                    .list_scene_mappings(tvdb_opt)
                    .await
                    .unwrap_or_default();

                let mut queries = SonarrDomain::build_sonarr_search_queries(
                    &item,
                    target_node,
                    &ids,
                    &scene_mappings,
                );
                if let Some(ref cq) = custom_query {
                    queries.insert(
                        0,
                        SearchQuery {
                            text: Some(cq.clone()),
                            kind: Some(MediaKind::Tv),
                            ..Default::default()
                        },
                    );
                }
                let mut all_candidates = Vec::new();
                let mut seen_keys = HashSet::new();
                let mut errors = BTreeMap::new();
                let mut queried_indexers = Vec::new();
                let mut seen_indexers = HashSet::new();
                for q in &queries {
                    if !all_candidates.is_empty() && q.tvdb_id.is_none() && q.text.is_some() {
                        break;
                    }
                    let report = self.indexers.search(q).await;
                    errors.extend(report.errors);
                    for idx_id in report.queried_indexers {
                        if seen_indexers.insert(idx_id.clone()) {
                            queried_indexers.push(idx_id);
                        }
                    }
                    for c in report.results {
                        let key = c
                            .info_hash
                            .as_ref()
                            .filter(|h| !h.is_empty())
                            .map(|h| h.to_ascii_lowercase())
                            .unwrap_or_else(|| format!("{}|{}", c.indexer_id, c.title));
                        if seen_keys.insert(key) {
                            all_candidates.push(c);
                        }
                    }
                }

                let mut existing_by_node = HashMap::new();
                for f in &files {
                    let det = file_details.iter().find(|d| d.media_file_id == f.id);
                    let parsed = parse_episode_title(&f.path.to_string_lossy());
                    let qm = det
                        .and_then(|d| {
                            serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                        })
                        .unwrap_or(parsed.quality);
                    let snap = monarr_scoring::ExistingMediaSnapshot {
                        quality: qm,
                        custom_format_score: f.score,
                        release_group: det
                            .and_then(|d| d.release_group.clone())
                            .or(parsed.release_group),
                    };
                    if let Some(d) = det {
                        for nid in &d.node_ids {
                            existing_by_node.insert(nid.clone(), snap.clone());
                        }
                    } else if let Some(tn) = target_node {
                        existing_by_node.insert(tn.id.clone(), snap);
                    }
                }

                let mut queue_by_node = HashMap::new();
                for tb in &bindings {
                    if matches!(
                        tb.state,
                        monarr_core::TransferBindingState::Snatched
                            | monarr_core::TransferBindingState::Downloading
                            | monarr_core::TransferBindingState::PendingUnpack
                            | monarr_core::TransferBindingState::ReadyToImport
                    ) && !tb.blocklisted
                    {
                        let p = parse_episode_title(&tb.release_title);
                        let snap = monarr_scoring::ExistingMediaSnapshot {
                            quality: p.quality,
                            custom_format_score: tb.grab_cf_score,
                            release_group: p.release_group,
                        };
                        for nid in &tb.node_ids {
                            queue_by_node.insert(nid.clone(), snap.clone());
                        }
                    }
                }

                let decisions = SonarrDomain::evaluate_sonarr_candidates(
                    &item,
                    &nodes,
                    target_node,
                    &all_candidates,
                    &profile,
                    &custom_formats,
                    &delay_profile,
                    &release_profiles,
                    &scene_mappings,
                    &item_tags,
                    &bl_hashes,
                    &bl_titles,
                    &existing_by_node,
                    &queue_by_node,
                    user_invoked,
                );
                let approved_count = decisions.iter().filter(|d| d.decision.approved).count();
                let results: Vec<InteractiveSearchResultItem> = decisions
                    .into_iter()
                    .map(|d| {
                        let qlabel = d.decision.quality.quality.title().to_string();
                        InteractiveSearchResultItem {
                            candidate: d.candidate,
                            approved: d.decision.approved,
                            temporarily_rejected: d.decision.temporarily_rejected,
                            title_matched: d.title_matched,
                            target_node_ids: d.target_node_ids,
                            quality: d.decision.quality,
                            quality_label: qlabel,
                            custom_format_score: d.decision.custom_format_score,
                            matched_custom_formats: d.decision.matched_custom_formats,
                            rejections: d.decision.rejections,
                        }
                    })
                    .collect();

                Ok(InteractiveSearchReport {
                    item,
                    queries,
                    total_results: results.len(),
                    approved_count,
                    results,
                    errors,
                    duration_ms: started.elapsed().as_millis() as u64,
                    queried_indexers,
                    active_indexer_count,
                    youtube_candidates: Vec::new(),
                })
            }
            #[cfg(feature = "movies")]
            MediaKind::Movie => {
                let meta = RadarrMovieMeta::from_catalog_item(&item);
                let mut queries = RadarrDomain::build_radarr_search_queries(&item, &ids, &meta);
                if let Some(ref cq) = custom_query {
                    queries.insert(
                        0,
                        SearchQuery {
                            text: Some(cq.clone()),
                            kind: Some(MediaKind::Movie),
                            ..Default::default()
                        },
                    );
                }
                let mut all_candidates = Vec::new();
                let mut errors = BTreeMap::new();
                let mut queried_indexers = Vec::new();
                let mut seen_indexers = HashSet::new();
                for q in &queries {
                    let report = self.indexers.search(q).await;
                    errors.extend(report.errors);
                    for idx_id in report.queried_indexers {
                        if seen_indexers.insert(idx_id.clone()) {
                            queried_indexers.push(idx_id);
                        }
                    }
                    all_candidates.extend(report.results);
                }

                let existing_disk = files.first().map(|f| {
                    let det = file_details.iter().find(|d| d.media_file_id == f.id);
                    let parsed = parse_movie_title(&f.path.to_string_lossy());
                    let qm = det
                        .and_then(|d| {
                            serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                        })
                        .unwrap_or(parsed.quality);
                    monarr_scoring::ExistingMediaSnapshot {
                        quality: qm,
                        custom_format_score: f.score,
                        release_group: det
                            .and_then(|d| d.release_group.clone())
                            .or(parsed.release_group),
                    }
                });

                let existing_queue: Vec<_> = bindings
                    .iter()
                    .filter(|tb| {
                        matches!(
                            tb.state,
                            monarr_core::TransferBindingState::Snatched
                                | monarr_core::TransferBindingState::Downloading
                                | monarr_core::TransferBindingState::PendingUnpack
                                | monarr_core::TransferBindingState::ReadyToImport
                        ) && !tb.blocklisted
                    })
                    .map(|tb| {
                        let p = parse_movie_title(&tb.release_title);
                        monarr_scoring::ExistingMediaSnapshot {
                            quality: p.quality,
                            custom_format_score: tb.grab_cf_score,
                            release_group: p.release_group,
                        }
                    })
                    .collect();

                let policy = RadarrDomain::movie_decision_policy(&meta);
                let decisions = RadarrDomain::evaluate_radarr_candidates(
                    &item,
                    &all_candidates,
                    &profile,
                    &custom_formats,
                    &delay_profile,
                    &release_profiles,
                    &item_tags,
                    &bl_hashes,
                    &bl_titles,
                    existing_disk,
                    existing_queue,
                    policy.availability_delay_days,
                    policy.allow_hardcoded_subs,
                    &policy.whitelisted_hardcoded_subs,
                    user_invoked,
                );
                let approved_count = decisions.iter().filter(|d| d.decision.approved).count();
                let results: Vec<InteractiveSearchResultItem> = decisions
                    .into_iter()
                    .map(|d| {
                        let qlabel = d.decision.quality.quality.title().to_string();
                        InteractiveSearchResultItem {
                            candidate: d.candidate,
                            approved: d.decision.approved,
                            temporarily_rejected: d.decision.temporarily_rejected,
                            title_matched: d.title_matched,
                            target_node_ids: Vec::new(),
                            quality: d.decision.quality,
                            quality_label: qlabel,
                            custom_format_score: d.decision.custom_format_score,
                            matched_custom_formats: d.decision.matched_custom_formats,
                            rejections: d.decision.rejections,
                        }
                    })
                    .collect();

                Ok(InteractiveSearchReport {
                    item,
                    queries,
                    total_results: results.len(),
                    approved_count,
                    results,
                    errors,
                    duration_ms: started.elapsed().as_millis() as u64,
                    queried_indexers,
                    active_indexer_count,
                    youtube_candidates: Vec::new(),
                })
            }
            _ => {
                // Non-Sonarr/Radarr domain fallback via ranked search.
                let ranked = self
                    .search_and_rank_with_profile(item_id, req.profile.as_deref())
                    .await?;
                let results: Vec<InteractiveSearchResultItem> = ranked
                    .into_iter()
                    .map(|r| InteractiveSearchResultItem {
                        candidate: r.candidate,
                        approved: r.evaluation.accepted,
                        temporarily_rejected: false,
                        title_matched: true,
                        target_node_ids: Vec::new(),
                        quality: r.evaluation.parsed.quality.unwrap_or_default(),
                        quality_label: r.evaluation.parsed.quality_label,
                        custom_format_score: r.evaluation.custom_format_score,
                        matched_custom_formats: r
                            .evaluation
                            .hits
                            .into_iter()
                            .map(|h| (h.name, h.score))
                            .collect(),
                        rejections: r
                            .evaluation
                            .reject_reasons
                            .into_iter()
                            .map(|m| {
                                DownloadRejection::permanent(
                                    monarr_scoring::DownloadRejectionReason::CustomFormatMinimumScore,
                                    m,
                                )
                            })
                            .collect(),
                    })
                    .collect();
                let approved_count = results.iter().filter(|r| r.approved).count();
                Ok(InteractiveSearchReport {
                    item,
                    queries: Vec::new(),
                    total_results: results.len(),
                    approved_count,
                    results,
                    errors: BTreeMap::new(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    queried_indexers: Vec::new(),
                    active_indexer_count,
                    youtube_candidates: Vec::new(),
                })
            }
        }
    }

    #[cfg(feature = "tv")]
    pub async fn series_detail(&self, item_id: &str) -> Result<Value> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("series '{item_id}' not found")))?;
        if item.kind != MediaKind::Tv {
            return Err(MonarrError::Config(format!(
                "catalog item '{item_id}' is {}, not tv",
                item.kind.as_str()
            )));
        }
        let meta = SonarrSeriesMeta::from_catalog_item(&item);
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let external_ids = self.db.list_external_ids(item_id).await?;
        let tags = self.db.list_item_tags(item_id).await.unwrap_or_default();
        let stats = SonarrDomain::compute_series_stats(&nodes, &files);

        let mut season_rows = Vec::new();
        for s_node in nodes.iter().filter(|n| {
            matches!(
                n.node_kind,
                CatalogNodeKind::Season | CatalogNodeKind::Special
            )
        }) {
            let s_num = s_node.index_number.unwrap_or(0);
            let eps: Vec<Value> = nodes
                .iter()
                .filter(|n| {
                    n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(s_num)
                })
                .map(|ep| {
                    let f_det = details.iter().find(|d| d.node_ids.contains(&ep.id));
                    let f_row = f_det.and_then(|d| files.iter().find(|f| f.id == d.media_file_id));
                    json!({
                        "node": ep,
                        "file": f_row,
                        "details": f_det,
                    })
                })
                .collect();
            let s_stats = stats.seasons.iter().find(|s| s.season_number == s_num);
            season_rows.push(json!({
                "season_number": s_num,
                "node": s_node,
                "stats": s_stats,
                "episodes": eps,
            }));
        }

        // Fallback if seasons exist only implicitly via episode nodes
        if season_rows.is_empty() && !nodes.is_empty() {
            let mut by_s: BTreeMap<i32, Vec<&CatalogNode>> = BTreeMap::new();
            for n in &nodes {
                by_s.entry(n.index_number.unwrap_or(1)).or_default().push(n);
            }
            for (s_num, eps) in by_s {
                let s_stats = stats.seasons.iter().find(|s| s.season_number == s_num);
                let ep_vals: Vec<Value> = eps
                    .into_iter()
                    .map(|ep| {
                        let f_det = details.iter().find(|d| d.node_ids.contains(&ep.id));
                        let f_row =
                            f_det.and_then(|d| files.iter().find(|f| f.id == d.media_file_id));
                        json!({ "node": ep, "file": f_row, "details": f_det })
                    })
                    .collect();
                season_rows.push(json!({
                    "season_number": s_num,
                    "node": serde_json::Value::Null,
                    "stats": s_stats,
                    "episodes": ep_vals,
                }));
            }
        }

        Ok(json!({
            "item": item,
            "series_meta": meta,
            "stats": stats,
            "external_ids": external_ids,
            "tags": tags,
            "seasons": season_rows,
            "file_count": files.len(),
        }))
    }

    #[cfg(feature = "tv")]
    pub async fn apply_series_monitoring(&self, item_id: &str, monitor_str: &str) -> Result<Value> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("series '{item_id}' not found")))?;
        let meta = SonarrSeriesMeta::from_catalog_item(&item);
        let monitor = monarr_arr::domains::sonarr::MonitorType::parse(monitor_str);
        let mut nodes = self.db.list_catalog_nodes(item_id).await?;
        let now = Utc::now();
        SonarrDomain::apply_monitor_type(&mut nodes, monitor, meta.series_status, now);
        self.db.upsert_catalog_nodes_batch(&nodes).await?;
        let updated = nodes.len();
        let monitored_episodes = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.monitored)
            .count();
        Ok(json!({
            "item_id": item_id,
            "monitor": monitor,
            "nodes_updated": updated,
            "monitored_episodes": monitored_episodes,
        }))
    }

    pub async fn set_node_monitored(
        &self,
        item_id: &str,
        node_id: &str,
        monitored: bool,
    ) -> Result<CatalogNode> {
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let mut target = nodes
            .into_iter()
            .find(|n| n.id == node_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog node '{node_id}' not found")))?;
        target.monitored = monitored;
        if !monitored && target.status == NodeStatus::Wanted {
            target.status = NodeStatus::Unmonitored;
        } else if monitored && target.status == NodeStatus::Unmonitored {
            target.status = NodeStatus::Wanted;
        }
        target.updated_at = Utc::now();
        self.db.upsert_catalog_node(&target).await?;
        Ok(target)
    }

    #[cfg(feature = "movies")]
    pub async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("movie '{item_id}' not found")))?;
        if item.kind != MediaKind::Movie {
            return Err(MonarrError::Config(format!(
                "catalog item '{item_id}' is {}, not movie",
                item.kind.as_str()
            )));
        }
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let now = Utc::now();
        let available_now = RadarrDomain::is_movie_available_with_policy(&meta, now);
        let effective_release = RadarrDomain::effective_release_date(&meta);
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let external_ids = self.db.list_external_ids(item_id).await?;
        let tags = self.db.list_item_tags(item_id).await.unwrap_or_default();

        Ok(json!({
            "item": item,
            "movie_meta": meta,
            "available_now": available_now,
            "effective_release_date": effective_release,
            "external_ids": external_ids,
            "tags": tags,
            "files": files,
            "file_details": details,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn movie_update(
        &self,
        item_id: &str,
        monitored: Option<bool>,
        quality_profile_id: Option<i64>,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_update")?;
        let mut item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("movie '{item_id}' not found")))?;
        if item.kind != MediaKind::Movie {
            return Err(MonarrError::NotFound(format!(
                "movie '{item_id}' not found"
            )));
        }
        let mut changed = false;
        if let Some(mon) = monitored {
            if item.monitored != mon {
                item.monitored = mon;
                if !mon && item.status == "wanted" {
                    item.status = "unmonitored".to_string();
                } else if mon && item.status == "unmonitored" {
                    item.status = "wanted".to_string();
                }
                changed = true;
            }
        }
        if let Some(qp_id) = quality_profile_id {
            if qp_id <= 0 {
                return Err(MonarrError::Parse(format!(
                    "invalid quality_profile_id: {qp_id}"
                )));
            }
            let target_pid = qp_id as u64;
            let resolved_name = if let Ok(Some(row)) = resolve_quality_profile_identifier(
                &self.db,
                MediaKind::Movie,
                &target_pid.to_string(),
            )
            .await
            {
                row.name
            } else {
                let profiles = self
                    .db
                    .list_quality_profiles(Some(MediaKind::Movie))
                    .await?;
                profiles
                    .iter()
                    .enumerate()
                    .find(|(idx, p)| {
                        crate::domain_automation::compat_quality_profile_id(&p.id, "radarr:", *idx)
                            == target_pid
                            || p.id == target_pid.to_string()
                            || p.profile_json.get("id").and_then(Value::as_u64) == Some(target_pid)
                    })
                    .map(|(_, p)| p.name.clone())
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!("movie quality profile {qp_id} not found"))
                    })?
            };
            if item.quality_profile != resolved_name {
                item.quality_profile = resolved_name;
                changed = true;
            }
        }
        if changed {
            item.updated_at = Utc::now();
            self.db.upsert_catalog_item(&item).await?;
        }
        self.movie_detail(item_id).await
    }

    fn sort_wanted_records(records: &mut [Value]) {
        records.sort_by(|a, b| {
            let da = a
                .get("air_date")
                .or_else(|| a.get("release_date"))
                .and_then(Value::as_str);
            let db = b
                .get("air_date")
                .or_else(|| b.get("release_date"))
                .and_then(Value::as_str);
            // Reverse chronological: dated entries (newest first) before undated.
            db.cmp(&da)
                .then_with(|| {
                    let ta = a
                        .get("series_title")
                        .or_else(|| a.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tb = b
                        .get("series_title")
                        .or_else(|| b.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    ta.cmp(tb)
                })
                .then_with(|| {
                    let sa = a.get("season").and_then(Value::as_i64).unwrap_or(0);
                    let sb = b.get("season").and_then(Value::as_i64).unwrap_or(0);
                    sb.cmp(&sa)
                })
                .then_with(|| {
                    let ea = a.get("episode").and_then(Value::as_i64).unwrap_or(0);
                    let eb = b.get("episode").and_then(Value::as_i64).unwrap_or(0);
                    eb.cmp(&ea)
                })
        });
    }

    fn sort_unreleased_records(records: &mut [Value]) {
        records.sort_by(|a, b| {
            let da = a
                .get("air_date")
                .or_else(|| a.get("release_date"))
                .and_then(Value::as_str);
            let db = b
                .get("air_date")
                .or_else(|| b.get("release_date"))
                .and_then(Value::as_str);
            // Soonest release date first; undated TBA items go at the end.
            match (da, db) {
                (Some(sa), Some(sb)) => sa.cmp(sb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| {
                let ta = a
                    .get("series_title")
                    .or_else(|| a.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tb = b
                    .get("series_title")
                    .or_else(|| b.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                ta.cmp(tb)
            })
            .then_with(|| {
                let sa = a.get("season").and_then(Value::as_i64).unwrap_or(0);
                let sb = b.get("season").and_then(Value::as_i64).unwrap_or(0);
                sa.cmp(&sb)
            })
            .then_with(|| {
                let ea = a.get("episode").and_then(Value::as_i64).unwrap_or(0);
                let eb = b.get("episode").and_then(Value::as_i64).unwrap_or(0);
                ea.cmp(&eb)
            })
        });
    }
    pub async fn list_wanted_missing(&self, kind: Option<MediaKind>) -> Result<Value> {
        let now = Utc::now();
        let mut records = Vec::new();
        if kind.is_none() || kind == Some(MediaKind::Tv) {
            let nodes = self.db.list_wanted_missing_tv_nodes().await?;
            for n in nodes {
                // Match upstream Sonarr Wanted -> Missing: exclude unscheduled TBA episodes.
                let Some(air_dt) = n.air_or_release_at else {
                    continue;
                };
                if air_dt > now {
                    continue;
                }
                records.push(json!({
                    "kind": "tv",
                    "catalog_item_id": n.catalog_item_id,
                    "series_title": n.series_title,
                    "node_id": n.node_id,
                    "season": n.season,
                    "episode": n.episode,
                    "title": n.title,
                    "air_date": n.air_or_release_at,
                    "availability_state": "missing_released",
                    "quality_profile": n.quality_profile,
                }));
            }
        }
        if kind.is_none() || kind == Some(MediaKind::Movie) {
            let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
            for m in movies {
                if !m.monitored || m.status == "available" {
                    continue;
                }
                #[cfg(feature = "movies")]
                let (gate_ok, release_date) = {
                    let meta = RadarrMovieMeta::from_catalog_item(&m);
                    (
                        RadarrDomain::is_movie_available_with_policy(&meta, now),
                        RadarrDomain::effective_release_date(&meta),
                    )
                };
                #[cfg(not(feature = "movies"))]
                let (gate_ok, release_date): (bool, Option<DateTime<Utc>>) = (true, None);
                if gate_ok {
                    records.push(json!({
                        "kind": "movie",
                        "catalog_item_id": m.id,
                        "title": m.title,
                        "year": m.year,
                        "release_date": release_date,
                        "availability_state": "missing_released",
                        "quality_profile": m.quality_profile,
                        "status": m.status,
                    }));
                }
            }
        }
        Self::sort_wanted_records(&mut records);
        Ok(json!({ "count": records.len(), "items": records }))
    }

    pub async fn list_wanted_unreleased(
        &self,
        kind: Option<MediaKind>,
        stage: Option<&str>,
    ) -> Result<Value> {
        let now = Utc::now();
        let stage_filter = stage
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let mut records = Vec::new();
        let mut in_cinemas_count = 0usize;
        let mut upcoming_count = 0usize;
        let mut tba_count = 0usize;

        if kind.is_none() || kind == Some(MediaKind::Tv) {
            let nodes = self.db.list_wanted_unreleased_tv_nodes().await?;
            for n in nodes {
                let (avail_state, avail_label) = match n.air_or_release_at {
                    None => {
                        tba_count += 1;
                        ("tba", "TBA · Unscheduled")
                    }
                    Some(air_dt) if air_dt > now => {
                        upcoming_count += 1;
                        ("upcoming", "Upcoming Episode")
                    }
                    Some(_) => continue,
                };
                if stage_filter.as_deref().is_some_and(|f| f != avail_state) {
                    continue;
                }
                records.push(json!({
                    "kind": "tv",
                    "catalog_item_id": n.catalog_item_id,
                    "series_title": n.series_title,
                    "node_id": n.node_id,
                    "season": n.season,
                    "episode": n.episode,
                    "title": n.title,
                    "air_date": n.air_or_release_at,
                    "availability_state": avail_state,
                    "availability_label": avail_label,
                    "quality_profile": n.quality_profile,
                }));
            }
        }

        if kind.is_none() || kind == Some(MediaKind::Movie) {
            let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
            #[cfg(not(feature = "movies"))]
            let _ = (&movies, &mut in_cinemas_count);
            #[cfg(feature = "movies")]
            for m in movies {
                if !m.monitored || m.status == "available" {
                    continue;
                }
                if m.metadata_json.get("source_app").and_then(Value::as_str) == Some("filesystem") {
                    continue;
                }
                let meta = RadarrMovieMeta::from_catalog_item(&m);
                if RadarrDomain::is_movie_available_with_policy(&meta, now) {
                    continue;
                }
                let eff_release = RadarrDomain::effective_release_date(&meta);
                let has_digital_or_physical =
                    meta.digital_release.is_some() || meta.physical_release.is_some();
                let is_in_cinemas = meta.status == MovieStatusType::InCinemas
                    || meta.in_cinemas.is_some_and(|ic| ic <= now);
                let (avail_state, avail_label) = if is_in_cinemas {
                    in_cinemas_count += 1;
                    (
                        "in_cinemas",
                        if has_digital_or_physical {
                            "In Cinemas · Awaiting Digital"
                        } else {
                            "In Cinemas · No Digital Date"
                        },
                    )
                } else if eff_release.is_some() || meta.in_cinemas.is_some() {
                    upcoming_count += 1;
                    ("upcoming", "Announced · Unreleased")
                } else {
                    tba_count += 1;
                    ("tba", "TBA · Unscheduled")
                };

                if stage_filter.as_deref().is_some_and(|f| f != avail_state) {
                    continue;
                }
                let display_date = eff_release.or(meta.in_cinemas);
                records.push(json!({
                    "kind": "movie",
                    "catalog_item_id": m.id,
                    "title": m.title,
                    "year": m.year,
                    "release_date": display_date,
                    "in_cinemas": meta.in_cinemas,
                    "digital_release": meta.digital_release,
                    "physical_release": meta.physical_release,
                    "minimum_availability": format!("{:?}", meta.minimum_availability).to_lowercase(),
                    "availability_state": avail_state,
                    "availability_label": avail_label,
                    "quality_profile": m.quality_profile,
                }));
            }
        }

        Self::sort_unreleased_records(&mut records);
        Ok(json!({
            "count": records.len(),
            "stage_counts": {
                "in_cinemas": in_cinemas_count,
                "upcoming": upcoming_count,
                "tba": tba_count,
                "total": in_cinemas_count + upcoming_count + tba_count,
            },
            "items": records,
        }))
    }

    pub async fn list_wanted_cutoff(&self, kind: Option<MediaKind>) -> Result<Value> {
        let mut records = Vec::new();
        if kind.is_none() || kind == Some(MediaKind::Tv) {
            let nodes = self.db.list_wanted_cutoff_tv_nodes().await?;
            for n in nodes {
                records.push(json!({
                    "kind": "tv",
                    "catalog_item_id": n.catalog_item_id,
                    "series_title": n.series_title,
                    "node_id": n.node_id,
                    "season": n.season,
                    "episode": n.episode,
                    "title": n.title,
                    "air_date": n.air_or_release_at,
                    "current_quality": n.current_quality,
                    "current_score": n.current_score,
                    "quality_profile": n.quality_profile,
                }));
            }
        }
        if kind.is_none() || kind == Some(MediaKind::Movie) {
            let rows = self.db.list_wanted_cutoff_movies().await?;
            for row in rows {
                let m = row.item;
                let f = row.media_file;
                let profile = row
                    .profile_json
                    .and_then(|pj| {
                        ArrQualityProfile::from_canonical_or_legacy_json(
                            &pj,
                            &m.quality_profile,
                            &m.quality_profile,
                            MediaKind::Movie,
                        )
                        .ok()
                    })
                    .unwrap_or_else(|| {
                        ArrQualityProfile::preset(&m.quality_profile, MediaKind::Movie)
                    });
                let parsed = parse_movie_title(&f.path.to_string_lossy());
                let qm = row
                    .details
                    .as_ref()
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or(parsed.quality);
                if UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None) {
                    #[cfg(feature = "movies")]
                    let release_date = RadarrDomain::effective_release_date(
                        &RadarrMovieMeta::from_catalog_item(&m),
                    );
                    #[cfg(not(feature = "movies"))]
                    let release_date: Option<DateTime<Utc>> = None;
                    records.push(json!({
                        "kind": "movie",
                        "catalog_item_id": m.id,
                        "title": m.title,
                        "year": m.year,
                        "release_date": release_date,
                        "current_quality": f.quality_label,
                        "current_score": f.score,
                        "quality_profile": m.quality_profile,
                    }));
                }
            }
        }
        Self::sort_wanted_records(&mut records);
        Ok(json!({ "count": records.len(), "items": records }))
    }

    pub async fn list_activity_queue(&self) -> Result<Value> {
        let live = self.transfers.list_transfers().await.unwrap_or_default();
        let bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();
        let items = self.db.list_catalog_items(None).await.unwrap_or_default();
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();

        let mut binding_map: HashMap<String, _> = HashMap::new();
        for b in bindings {
            binding_map.insert(b.info_hash.to_ascii_lowercase(), b);
        }

        let mut queue = Vec::new();
        for t in live {
            let ih = t.info_hash.to_ascii_lowercase();
            let b = binding_map.get(&ih);
            let cat_item = b.and_then(|bnd| item_map.get(&bnd.catalog_item_id));
            let is_bound_or_downloading =
                b.is_some() || !matches!(t.state, monarr_core::TransferState::Seeding);
            if !is_bound_or_downloading {
                continue;
            }
            let parsed_ep = parse_episode_title(&t.name);
            let parsed_mv = parse_movie_title(&t.name);
            let q = if !parsed_ep.season_numbers.is_empty() {
                parsed_ep.quality
            } else {
                parsed_mv.quality
            };
            queue.push(json!({
                "info_hash": ih,
                "name": t.name,
                "backend": t.backend,
                "state": t.state,
                "progress": t.progress,
                "size_bytes": t.total_bytes,
                "tracker_domain": t.tracker_domain,
                "is_private": t.is_private,
                "quality": q,
                "quality_label": q.quality.title(),
                "binding": b,
                "catalog_item": cat_item.map(|i| json!({
                    "id": i.id,
                    "kind": i.kind,
                    "title": i.title,
                    "year": i.year,
                })),
            }));
        }
        Ok(json!({ "count": queue.len(), "items": queue }))
    }

    pub async fn get_calendar_events(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        include_unmonitored: bool,
    ) -> Result<Value> {
        let now = Utc::now();
        let win_start = start.unwrap_or_else(|| now - Duration::days(14));
        let win_end = end.unwrap_or_else(|| now + Duration::days(45));

        let items = self.db.list_catalog_items(None).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.iter().map(|i| (i.id.clone(), i.clone())).collect();
        let nodes = self
            .db
            .list_catalog_nodes_in_date_range(win_start, win_end)
            .await?;

        let mut events: Vec<(DateTime<Utc>, Value)> = Vec::new();
        for n in nodes {
            if !include_unmonitored && !n.monitored {
                continue;
            }
            let Some(air_dt) = n.air_or_release_at else {
                continue;
            };
            if let Some(item) = item_map.get(&n.catalog_item_id) {
                if !include_unmonitored && !item.monitored {
                    continue;
                }
                events.push((
                    air_dt,
                    json!({
                        "kind": item.kind,
                        "event_type": "episode_air",
                        "catalog_item_id": item.id,
                        "node_id": n.id,
                        "series_title": item.title,
                        "title": n.title,
                        "season": n.index_number,
                        "episode": n.secondary_index,
                        "monitored": n.monitored,
                        "has_file": n.status == NodeStatus::Available,
                        "cutoff_met": n.cutoff_met,
                        "status": n.status.as_str(),
                        "release_date": air_dt.format("%Y-%m-%d").to_string(),
                        "air_date_utc": air_dt,
                        "quality_profile": item.quality_profile,
                        "network": item.metadata_json.get("network").and_then(|v| v.as_str()),
                        "runtime": item.metadata_json.get("runtime").and_then(|v| v.as_u64()),
                        "series_status": item.metadata_json.get("series_status").and_then(|v| v.as_str()),
                        "source": "library",
                    }),
                ));
            }
        }

        #[cfg(feature = "movies")]
        for m in items.into_iter().filter(|i| i.kind == MediaKind::Movie) {
            if !include_unmonitored && !m.monitored {
                continue;
            }
            let meta = RadarrMovieMeta::from_catalog_item(&m);
            for (label, dt_opt) in [
                ("in_cinemas", meta.in_cinemas),
                ("digital_release", meta.digital_release),
                ("physical_release", meta.physical_release),
            ] {
                if let Some(dt) = dt_opt {
                    if dt >= win_start && dt <= win_end {
                        events.push((
                            dt,
                            json!({
                                "kind": "movie",
                                "event_type": label,
                                "catalog_item_id": m.id,
                                "title": m.title,
                                "year": m.year,
                                "monitored": m.monitored,
                                "has_file": m.status == "available",
                                "status": m.status,
                                "release_date": dt.format("%Y-%m-%d").to_string(),
                                "air_date_utc": dt,
                                "quality_profile": m.quality_profile,
                                "studio": meta.studio.as_deref(),
                                "runtime": if meta.runtime > 0 { Some(meta.runtime) } else { None },
                                "minimum_availability": meta.minimum_availability,
                                "certification": meta.certification.as_deref(),
                                "source": "library",
                            }),
                        ));
                    }
                }
            }
        }

        events.sort_by_key(|(dt, _)| *dt);
        let out: Vec<Value> = events.into_iter().map(|(_, v)| v).collect();
        Ok(json!({
            "window_start": win_start,
            "window_end": win_end,
            "count": out.len(),
            "items": out,
        }))
    }

    /// Preview Sonarr / Radarr Organizer renames enforcing Tier-0B Inode & HnR safety.
    pub async fn preview_rename(&self, item_id: &str) -> Result<Value> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let tv_naming = self.load_sonarr_naming().await;
        let mv_naming = self.load_radarr_naming().await;
        let custom_formats = self.load_custom_formats_for(item.kind).await;

        #[cfg(feature = "tv")]
        let (tv_use_scene, scene_mappings) = if item.kind == MediaKind::Tv {
            let meta = SonarrSeriesMeta::from_catalog_item(&item);
            let tvdb_id = match meta.tvdb_id {
                Some(id) => Some(id),
                None => self
                    .db
                    .list_external_ids(item_id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                    .and_then(|e| e.value.parse::<u64>().ok()),
            };
            let sms = self
                .db
                .list_scene_mappings(tvdb_id)
                .await
                .unwrap_or_default();
            (meta.use_scene_numbering, sms)
        } else {
            (false, Vec::new())
        };

        let file_paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let nlinks: Vec<u64> = tokio::task::spawn_blocking(move || {
            file_paths
                .into_iter()
                .map(|p| {
                    StorageEngine::inspect_file(&p)
                        .map(|id| id.nlink)
                        .unwrap_or(1)
                })
                .collect()
        })
        .await
        .unwrap_or_else(|_| vec![1; files.len()]);

        let mut previews = Vec::new();
        for (f, nlink) in files.into_iter().zip(nlinks.into_iter()) {
            let hnr_locked = f.source_info_hash.as_ref().is_some_and(|h| {
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
            });
            let safety = build_safety_verdict(nlink, hnr_locked);
            let det = details.iter().find(|d| d.media_file_id == f.id);
            let release_hint = det
                .and_then(|d| d.scene_name.as_deref())
                .unwrap_or_else(|| f.path.to_str().unwrap_or(""));

            let rename_cf_names: Vec<String> = if custom_formats.is_empty() {
                det.and_then(|d| d.custom_formats_json.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                let parsed_q = det
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or_else(|| {
                        if item.kind == MediaKind::Movie {
                            parse_movie_title(release_hint).quality
                        } else {
                            parse_episode_title(release_hint).quality
                        }
                    });
                let parsed_ep = parse_episode_title(release_hint);
                let parsed_mv = parse_movie_title(release_hint);
                let cf_input = CustomFormatInput {
                    release_title: release_hint.to_string(),
                    release_group: det.and_then(|d| d.release_group.clone()).or_else(|| {
                        if item.kind == MediaKind::Movie {
                            parsed_mv.release_group.clone()
                        } else {
                            parsed_ep.release_group.clone()
                        }
                    }),
                    quality: parsed_q,
                    edition: det
                        .and_then(|d| d.edition.clone())
                        .or(parsed_mv.edition.clone()),
                    languages: if item.kind == MediaKind::Movie {
                        parsed_mv.languages
                    } else {
                        parsed_ep.languages
                    },
                    original_language: None,
                    indexer_flags: IndexerFlags::default(),
                    size_bytes: f.size_bytes,
                    release_type: if item.kind == MediaKind::Movie {
                        ReleaseType::Unknown
                    } else {
                        parsed_ep.release_type
                    },
                    year: parsed_mv.year,
                };
                let matched_cfs = calculate_matching_custom_formats(&custom_formats, &cf_input);
                custom_format_names_for_renaming(matched_cfs.iter().copied())
            };

            let mediainfo = match self.get_media_file_mediainfo(&f.id).await {
                Ok(Some((summary, _, _))) => Some(summary),
                _ if f.path.exists() => self
                    .probe_and_cache_mediainfo(&f.id, &item.id, item.kind, &f.path, None)
                    .await
                    .ok(),
                _ => None,
            };
            #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
            let mi_tokens = mediainfo.as_ref().map(MediaInfoTokens::from_summary);

            let proposed = match item.kind {
                #[cfg(feature = "tv")]
                MediaKind::Tv => {
                    let target_eps: Vec<CatalogNode> = det
                        .map(|d| {
                            nodes
                                .iter()
                                .filter(|n| d.node_ids.contains(&n.id))
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_else(|| {
                            let parsed = parse_episode_title(release_hint);
                            let ids = SonarrDomain::resolve_file_to_episodes(
                                &parsed,
                                &nodes,
                                &scene_mappings,
                                tv_use_scene,
                            );
                            nodes
                                .iter()
                                .filter(|n| ids.contains(&n.id))
                                .cloned()
                                .collect()
                        });
                    plan_sonarr_import_path_with_mediainfo(
                        &item,
                        &target_eps,
                        &f.path,
                        &tv_naming,
                        release_hint,
                        &rename_cf_names,
                        mi_tokens.as_ref(),
                    )
                }
                #[cfg(feature = "movies")]
                MediaKind::Movie => RadarrDomain::plan_radarr_import_path_with_mediainfo(
                    &item,
                    &f.path,
                    &mv_naming,
                    release_hint,
                    &rename_cf_names,
                    mediainfo.as_ref(),
                ),
                _ => {
                    let _ = (&tv_naming, &mv_naming, &nodes, &rename_cf_names, &mediainfo);
                    f.path.clone()
                }
            };

            let block_reason = if !safety.safe_to_delete_file {
                Some(safety.reasons.join("; "))
            } else {
                None
            };
            #[cfg(feature = "tv")]
            let row = RenamePreviewItem {
                media_file_id: f.id,
                current_path: f.path,
                proposed_path: proposed,
                safe_to_rename: safety.safe_to_delete_file,
                block_reason,
            };
            #[cfg(not(feature = "tv"))]
            let row = json!({
                "media_file_id": f.id,
                "current_path": f.path,
                "proposed_path": proposed,
                "safe_to_rename": safety.safe_to_delete_file,
                "block_reason": block_reason,
            });
            previews.push(row);
        }
        Ok(json!({
            "catalog_item_id": item_id,
            "count": previews.len(),
            "items": previews,
        }))
    }

    /// Apply Organizer renames (defaults `dry_run = true`; NEVER touches `nlink > 1` or HnR-locked inodes).
    pub async fn apply_rename(&self, item_id: &str, dry_run: bool) -> Result<Value> {
        let preview = self.preview_rename(item_id).await?;
        let items = preview
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut renamed = Vec::new();
        let mut skipped = Vec::new();
        for entry in items {
            let mf_id = entry
                .get("media_file_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cur = PathBuf::from(
                entry
                    .get("current_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let prop = PathBuf::from(
                entry
                    .get("proposed_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let safe = entry
                .get("safe_to_rename")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if cur == prop || prop.as_os_str().is_empty() {
                skipped.push(json!({ "media_file_id": mf_id, "reason": "already normalized" }));
                continue;
            }
            if !safe {
                skipped.push(json!({
                    "media_file_id": mf_id,
                    "reason": entry.get("block_reason").cloned().unwrap_or_else(|| json!("unsafe inode")),
                }));
                continue;
            }
            if dry_run {
                renamed.push(json!({
                    "media_file_id": mf_id,
                    "from": cur,
                    "to": prop,
                    "dry_run": true,
                }));
                continue;
            }
            if let Some(parent) = prop.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::rename(&cur, &prop).await?;
            let _ = self.db.update_media_file_path(&mf_id, &prop).await?;
            let cur_clone = cur.clone();
            let prop_clone = prop.clone();
            let sidecars_moved = tokio::task::spawn_blocking(move || {
                rename_sidecars_for_media_file_sync(&cur_clone, &prop_clone)
            })
            .await
            .unwrap_or_default();
            self.events.publish(MonarrEvent::FileRenamed {
                catalog_item_id: item_id.to_string(),
                media_file_id: mf_id.clone(),
                old_path: cur.to_string_lossy().to_string(),
                new_path: prop.to_string_lossy().to_string(),
                at: Utc::now(),
            });
            renamed.push(json!({
                "media_file_id": mf_id,
                "from": cur,
                "to": prop,
                "sidecars_renamed": sidecars_moved.len(),
                "dry_run": false,
            }));
        }
        Ok(json!({
            "catalog_item_id": item_id,
            "dry_run": dry_run,
            "renamed": renamed,
            "skipped": skipped,
        }))
    }

    // ---- Deep Sync Helpers (Read-Only *arr ingestion) ----

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn ingest_v3_arr_rules(
        &self,
        src: &ArrSourceConfig,
        kind: MediaKind,
        tag_map: &HashMap<u64, String>,
        quality_profiles: &Value,
        quality_definitions: &Value,
        custom_formats: &Value,
        delay_profiles: &Value,
        release_profiles: &Value,
        naming_cfg: &Value,
        blocklist: &Value,
    ) -> Result<()> {
        let now = Utc::now();
        let tags_batch: Vec<(String, String)> = tag_map
            .iter()
            .map(|(id_num, label)| (format!("{}:{id_num}", src.id), label.clone()))
            .collect();
        self.db.upsert_tags_batch(&tags_batch).await?;

        if let Some(arr) = quality_definitions.as_array() {
            let qd_batch: Vec<QualityDefinitionRow> = arr
                .iter()
                .filter_map(|qd_val| parse_quality_definition_v3(qd_val, kind, now))
                .collect();
            self.db.upsert_quality_definitions_batch(&qd_batch).await?;
        }

        let mut cf_name_map: HashMap<u64, String> = HashMap::new();
        let is_movie = kind == MediaKind::Movie;
        if let Some(arr) = custom_formats.as_array() {
            let mut cf_batch = Vec::with_capacity(arr.len());
            for cf_val in arr {
                if let (Some(id), Some(name)) = (
                    cf_val.get("id").and_then(Value::as_u64),
                    cf_val.get("name").and_then(Value::as_str),
                ) {
                    cf_name_map.insert(id, name.to_string());
                }
                if let Ok(ccf) = CustomFormat::from_canonical_or_arr_json(cf_val, kind) {
                    let cf = ccf.format;
                    let id = format!("{}:{}", src.id, cf.id);
                    cf_batch.push(CustomFormatRow {
                        id,
                        name: cf.name,
                        kind,
                        include_when_renaming: cf.include_when_renaming,
                        specs_json: serde_json::to_value(&cf.specifications).unwrap_or_default(),
                        updated_at: now,
                    });
                }
            }
            self.db.upsert_custom_formats_batch(&cf_batch).await?;
        }

        if let Some(arr) = quality_profiles.as_array() {
            let qp_batch: Vec<QualityProfileRow> = arr
                .iter()
                .filter_map(|qp_val| {
                    ArrQualityProfile::from_arr_v3_json(qp_val, kind, &cf_name_map, &src.id)
                        .or_else(|| {
                            let raw_id = qp_val
                                .get("id")
                                .and_then(Value::as_u64)
                                .map(|n| format!("{}:{n}", src.id))
                                .unwrap_or_default();
                            let raw_name = qp_val
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Default");
                            ArrQualityProfile::from_canonical_or_legacy_json(
                                qp_val, &raw_id, raw_name, kind,
                            )
                            .ok()
                        })
                        .map(|qp| QualityProfileRow {
                            id: qp.id.clone(),
                            name: qp.name.clone(),
                            kind,
                            source_app: Some(src.id.clone()),
                            profile_json: serde_json::to_value(&qp).unwrap_or_default(),
                            updated_at: now,
                        })
                })
                .collect();
            self.db.upsert_quality_profiles_batch(&qp_batch).await?;
        }

        if let Some(arr) = delay_profiles.as_array() {
            let dp_batch: Vec<DelayProfileRow> = arr
                .iter()
                .filter_map(|dp_val| {
                    DelayProfile::from_arr_v3_json(dp_val, kind, tag_map, &src.id).map(|dp| {
                        DelayProfileRow {
                            id: dp.id.clone(),
                            name: dp.name.clone(),
                            kind,
                            order_index: dp.order,
                            profile_json: serde_json::to_value(&dp).unwrap_or_default(),
                            updated_at: now,
                        }
                    })
                })
                .collect();
            self.db.upsert_delay_profiles_batch(&dp_batch).await?;
        }

        if let Some(arr) = release_profiles.as_array() {
            let rp_batch: Vec<ReleaseProfileRow> = arr
                .iter()
                .filter_map(|rp_val| {
                    ReleaseProfile::from_arr_v3_json(rp_val, kind, tag_map, &src.id).map(|rp| {
                        ReleaseProfileRow {
                            id: rp.id.clone(),
                            name: rp.name.clone(),
                            kind,
                            enabled: rp.enabled,
                            profile_json: serde_json::to_value(&rp).unwrap_or_default(),
                            updated_at: now,
                        }
                    })
                })
                .collect();
            self.db.upsert_release_profiles_batch(&rp_batch).await?;
        }

        if naming_cfg.is_object() {
            if is_movie {
                if let Some(nc) = RadarrNamingConfig::from_arr_v3_json(naming_cfg) {
                    self.db
                        .upsert_naming_config(kind, &serde_json::to_value(&nc).unwrap_or_default())
                        .await?;
                }
            } else if let Some(nc) = SonarrNamingConfig::from_arr_v3_json(naming_cfg) {
                self.db
                    .upsert_naming_config(kind, &serde_json::to_value(&nc).unwrap_or_default())
                    .await?;
            }
        }

        if let Some(records) = blocklist
            .get("records")
            .and_then(Value::as_array)
            .or_else(|| blocklist.as_array())
        {
            let mut bl_batch = Vec::with_capacity(records.len());
            for rec in records {
                let Some(title) = rec.get("sourceTitle").and_then(Value::as_str) else {
                    continue;
                };
                let bl_id = rec
                    .get("id")
                    .and_then(Value::as_u64)
                    .map(|n| format!("{}:bl:{n}", src.id))
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                bl_batch.push(BlocklistEntryRow {
                    id: bl_id,
                    catalog_item_id: None,
                    node_ids: Vec::new(),
                    source_title: title.to_string(),
                    info_hash: None,
                    protocol: rec
                        .get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("torrent")
                        .to_ascii_lowercase(),
                    indexer: rec
                        .get("indexer")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    quality_json: rec.get("quality").cloned().unwrap_or_default(),
                    languages_json: rec.get("languages").cloned().unwrap_or_default(),
                    message: rec
                        .get("message")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    created_at: rec
                        .get("date")
                        .and_then(Value::as_str)
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or(now),
                });
            }
            self.db.insert_blocklist_entries_batch(&bl_batch).await?;
        }
        Ok(())
    }

    pub(crate) async fn sync_sonarr_series_deep(
        &self,
        base: &str,
        api_key: &str,
        tag_map: &HashMap<u64, String>,
        series_rows: &[Value],
        synced_items: &[CatalogItem],
    ) -> Result<()> {
        let now = Utc::now();
        let mut all_ext_refs = Vec::new();
        let mut all_item_tags = Vec::new();

        for (row, item) in series_rows.iter().zip(synced_items.iter()) {
            if let Some(tvdb) = row.get("tvdbId").and_then(Value::as_u64) {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tvdb,
                    value: tvdb.to_string(),
                });
            }
            if let Some(imdb) = row
                .get("imdbId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: imdb.to_string(),
                });
            }
            if let Some(tmdb) = row.get("tmdbId").and_then(Value::as_u64).filter(|&v| v > 0) {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tmdb,
                    value: tmdb.to_string(),
                });
            }
            if let Some(maze) = row
                .get("tvMazeId")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
            {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::TvMaze,
                    value: maze.to_string(),
                });
            }
            if let Some(tag_ids) = row.get("tags").and_then(Value::as_array) {
                let labels: Vec<String> = tag_ids
                    .iter()
                    .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                    .collect();
                if !labels.is_empty() {
                    all_item_tags.push((item.id.clone(), labels));
                }
            }
        }
        self.db.upsert_external_ids_batch(&all_ext_refs).await?;
        self.db.set_items_tags_batch(&all_item_tags).await?;

        let tv_profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Tv))
            .await
            .unwrap_or_default();
        let tv_qdefs = self
            .db
            .list_quality_definitions(MediaKind::Tv)
            .await
            .unwrap_or_default();

        for (row, item) in series_rows.iter().zip(synced_items.iter()) {
            let arr_series_id = match row.get("id").and_then(Value::as_u64) {
                Some(id) if id > 0 => id,
                _ => continue,
            };

            let ep_url = format!("{base}/api/v3/episode?seriesId={arr_series_id}");
            let ef_url = format!("{base}/api/v3/episodefile?seriesId={arr_series_id}");
            let (episodes_val, epfiles_val) = tokio::join!(
                self.arr_get_optional_array(&ep_url, api_key),
                self.arr_get_optional_array(&ef_url, api_key),
            );

            // Collect season + episode nodes for a single SQLite batch transaction per series
            let mut node_batch: Vec<CatalogNode> = Vec::new();
            if let Some(seasons) = row.get("seasons").and_then(Value::as_array) {
                for s in seasons {
                    let Some(s_num) = s.get("seasonNumber").and_then(Value::as_i64) else {
                        continue;
                    };
                    let mon = s.get("monitored").and_then(Value::as_bool).unwrap_or(true);
                    node_batch.push(CatalogNode {
                        id: format!("{}:s{s_num:02}", item.id),
                        catalog_item_id: item.id.clone(),
                        parent_node_id: None,
                        node_kind: if s_num == 0 {
                            CatalogNodeKind::Special
                        } else {
                            CatalogNodeKind::Season
                        },
                        index_number: Some(s_num as i32),
                        secondary_index: None,
                        title: if s_num == 0 {
                            "Specials".to_string()
                        } else {
                            format!("Season {s_num:02}")
                        },
                        monitored: mon,
                        air_or_release_at: None,
                        status: if mon {
                            NodeStatus::Wanted
                        } else {
                            NodeStatus::Unmonitored
                        },
                        cutoff_met: false,
                        domain_meta: json!({}),
                        created_at: now,
                        updated_at: now,
                    });
                }
            }

            // Index episode files first so episodes can link to them
            let arr_profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Tv,
                &item.quality_profile,
                &tv_profiles,
                &tv_qdefs,
            );
            let mut ep_file_map: HashMap<u64, String> = HashMap::new();
            let mut file_quality_map: HashMap<String, (QualityModel, i32)> = HashMap::new();
            let mut pending_details: HashMap<String, MediaFileDetailsRow> = HashMap::new();
            if let Some(files_arr) = epfiles_val.as_array() {
                let mut mf_entries = Vec::with_capacity(files_arr.len());
                let mut mf_meta = Vec::with_capacity(files_arr.len());
                for ef in files_arr {
                    let Some(ef_id) = ef.get("id").and_then(Value::as_u64) else {
                        continue;
                    };
                    let fpath = ef
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            let rel = ef.get("relativePath").and_then(Value::as_str).unwrap_or("");
                            item.root_path.join(rel)
                        });
                    let qname = ef
                        .pointer("/quality/quality/name")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown")
                        .to_string();
                    let qid = ef
                        .pointer("/quality/quality/id")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    let qrev = Revision {
                        version: ef
                            .pointer("/quality/revision/version")
                            .and_then(Value::as_u64)
                            .unwrap_or(1) as u32,
                        real: ef
                            .pointer("/quality/revision/real")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u32,
                        is_repack: ef
                            .pointer("/quality/revision/isRepack")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    };
                    let qm = QualityModel {
                        quality: ArrQuality::from_sonarr_id(qid),
                        revision: qrev,
                    };
                    let mf_id = format!("sonarr:ef:{ef_id}");
                    let cf_score = ef
                        .get("customFormatScore")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32;
                    let sz = ef.get("size").and_then(Value::as_u64).unwrap_or(0);
                    mf_entries.push(MediaFileEntry {
                        id: mf_id.clone(),
                        catalog_item_id: item.id.clone(),
                        path: fpath,
                        size_bytes: sz,
                        dev: 0,
                        ino: 0,
                        quality_label: qname,
                        score: cf_score,
                        source_info_hash: None,
                        imported_at: now,
                    });
                    let det = MediaFileDetailsRow {
                        media_file_id: mf_id.clone(),
                        node_ids: Vec::new(),
                        quality_json: serde_json::to_value(&qm).unwrap_or_default(),
                        custom_formats_json: ef
                            .get("customFormats")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                        release_group: ef
                            .get("releaseGroup")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        scene_name: ef
                            .get("sceneName")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        edition: None,
                        languages_json: ef.get("languages").cloned().unwrap_or_else(|| json!([])),
                        original_file_path: ef
                            .get("originalFilePath")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        updated_at: now,
                    };
                    mf_meta.push((ef_id, mf_id, qm, cf_score, det));
                }
                if let Ok(persisted_map) = self.db.insert_media_files_batch(&mf_entries).await {
                    for (ef_id, req_mf_id, qm, cf_score, mut det) in mf_meta {
                        if let Some(persisted_mf_id) = persisted_map.get(&req_mf_id) {
                            ep_file_map.insert(ef_id, persisted_mf_id.clone());
                            file_quality_map.insert(persisted_mf_id.clone(), (qm, cf_score));
                            det.media_file_id = persisted_mf_id.clone();
                            pending_details.insert(persisted_mf_id.clone(), det);
                        }
                    }
                }
            }

            let mut file_to_nodes: HashMap<String, Vec<String>> = HashMap::new();
            if let Some(eps_arr) = episodes_val.as_array() {
                for ep in eps_arr {
                    let s_num = ep.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let e_num = ep.get("episodeNumber").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let mon = ep.get("monitored").and_then(Value::as_bool).unwrap_or(true);
                    let has_file = ep.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
                    let ep_file_num = ep
                        .get("episodeFileId")
                        .and_then(Value::as_u64)
                        .filter(|&v| v > 0);
                    let mf_id_opt = ep_file_num.and_then(|id| ep_file_map.get(&id).cloned());
                    let node_id = format!("{}:s{s_num:02}e{e_num:02}", item.id);
                    if let Some(ref mf_id) = mf_id_opt {
                        file_to_nodes
                            .entry(mf_id.clone())
                            .or_default()
                            .push(node_id.clone());
                    }
                    let air_utc = ep
                        .get("airDateUtc")
                        .and_then(Value::as_str)
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.with_timezone(&Utc));
                    let ep_meta = json!({
                        "sonarr_episode_id": ep.get("id").and_then(Value::as_u64),
                        "tvdb_id": ep.get("tvdbId").and_then(Value::as_u64),
                        "absolute_episode_number": ep.get("absoluteEpisodeNumber").and_then(Value::as_i64),
                        "scene_season_number": ep.get("sceneSeasonNumber").and_then(Value::as_i64),
                        "scene_episode_number": ep.get("sceneEpisodeNumber").and_then(Value::as_i64),
                        "scene_absolute_episode_number": ep.get("sceneAbsoluteEpisodeNumber").and_then(Value::as_i64),
                        "finale_type": ep.get("finaleType").and_then(Value::as_str),
                        "overview": ep.get("overview").and_then(Value::as_str),
                        "runtime": ep.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                        "episode_file_id": mf_id_opt,
                    });
                    let cutoff_met = mf_id_opt
                        .as_ref()
                        .and_then(|id| file_quality_map.get(id))
                        .map(|(qm, _cf_score)| {
                            !UpgradableSpecification::quality_cutoff_not_met(&arr_profile, qm, None)
                        })
                        .unwrap_or(false);
                    node_batch.push(CatalogNode {
                        id: node_id,
                        catalog_item_id: item.id.clone(),
                        parent_node_id: Some(format!("{}:s{s_num:02}", item.id)),
                        node_kind: CatalogNodeKind::Episode,
                        index_number: Some(s_num),
                        secondary_index: Some(e_num),
                        title: ep
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Episode")
                            .to_string(),
                        monitored: mon,
                        air_or_release_at: air_utc,
                        status: if has_file {
                            NodeStatus::Available
                        } else if mon {
                            NodeStatus::Wanted
                        } else {
                            NodeStatus::Unmonitored
                        },
                        cutoff_met,
                        domain_meta: ep_meta,
                        created_at: now,
                        updated_at: now,
                    });
                }
            }
            self.db.upsert_catalog_nodes_batch(&node_batch).await?;

            for (mf_id, nids) in file_to_nodes {
                if let Some(det) = pending_details.get_mut(&mf_id) {
                    det.node_ids = nids;
                }
            }
            if !pending_details.is_empty() {
                let details_batch: Vec<MediaFileDetailsRow> =
                    pending_details.into_values().collect();
                let _ = self
                    .db
                    .upsert_media_file_details_batch(&details_batch)
                    .await;
            }
        }
        Ok(())
    }

    pub(crate) async fn sync_radarr_movies_deep(
        &self,
        src: &ArrSourceConfig,
        base: &str,
        api_key: &str,
        tag_map: &HashMap<u64, String>,
        movie_rows: &[Value],
        synced_items: &[CatalogItem],
    ) -> Result<()> {
        let now = Utc::now();
        let mut ext_refs = Vec::new();
        let mut items_tags = Vec::new();
        let mut mf_entries = Vec::new();
        let mut pending_details = Vec::new();

        for (row, item) in movie_rows.iter().zip(synced_items.iter()) {
            if let Some(tmdb) = row.get("tmdbId").and_then(Value::as_u64) {
                ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tmdb,
                    value: tmdb.to_string(),
                });
            }
            if let Some(imdb) = row
                .get("imdbId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: imdb.to_string(),
                });
            }
            if let Some(tag_ids) = row.get("tags").and_then(Value::as_array) {
                let labels: Vec<String> = tag_ids
                    .iter()
                    .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                    .collect();
                if !labels.is_empty() {
                    items_tags.push((item.id.clone(), labels));
                }
            }
            if let Some(mf) = row.get("movieFile").filter(|v| v.is_object()) {
                let mf_num = mf.get("id").and_then(Value::as_u64).unwrap_or(0);
                let mf_id = format!("radarr:mf:{mf_num}:{}", item.id);
                let fpath = mf
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        let rel = mf.get("relativePath").and_then(Value::as_str).unwrap_or("");
                        item.root_path.join(rel)
                    });
                let qid = mf
                    .pointer("/quality/quality/id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let qname = mf
                    .pointer("/quality/quality/name")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown")
                    .to_string();
                let qrev = Revision {
                    version: mf
                        .pointer("/quality/revision/version")
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as u32,
                    real: mf
                        .pointer("/quality/revision/real")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    is_repack: mf
                        .pointer("/quality/revision/isRepack")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let qm = QualityModel {
                    quality: ArrQuality::from_radarr_id(qid),
                    revision: qrev,
                };
                mf_entries.push(MediaFileEntry {
                    id: mf_id.clone(),
                    catalog_item_id: item.id.clone(),
                    path: fpath,
                    size_bytes: mf.get("size").and_then(Value::as_u64).unwrap_or(0),
                    dev: 0,
                    ino: 0,
                    quality_label: qname,
                    score: mf
                        .get("customFormatScore")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32,
                    source_info_hash: None,
                    imported_at: now,
                });
                pending_details.push((
                    mf_id.clone(),
                    MediaFileDetailsRow {
                        media_file_id: mf_id,
                        node_ids: Vec::new(),
                        quality_json: serde_json::to_value(&qm).unwrap_or_default(),
                        custom_formats_json: mf
                            .get("customFormats")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                        release_group: mf
                            .get("releaseGroup")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        scene_name: mf
                            .get("sceneName")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        edition: mf
                            .get("edition")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned),
                        languages_json: mf.get("languages").cloned().unwrap_or_else(|| json!([])),
                        original_file_path: mf
                            .get("originalFilePath")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        updated_at: now,
                    },
                ));
            }
        }

        self.db.upsert_external_ids_batch(&ext_refs).await?;
        self.db.set_items_tags_batch(&items_tags).await?;
        if !mf_entries.is_empty() {
            if let Ok(persisted_map) = self.db.insert_media_files_batch(&mf_entries).await {
                let details_batch: Vec<MediaFileDetailsRow> = pending_details
                    .into_iter()
                    .filter_map(|(req_id, mut det)| {
                        persisted_map.get(&req_id).map(|pid| {
                            det.media_file_id = pid.clone();
                            det
                        })
                    })
                    .collect();
                let _ = self
                    .db
                    .upsert_media_file_details_batch(&details_batch)
                    .await;
            }
        }

        let collections = self
            .arr_get_optional_array(&format!("{base}/api/v3/collection"), api_key)
            .await;
        if let Some(cols) = collections.as_array() {
            let mut col_batch = Vec::with_capacity(cols.len());
            for c in cols {
                let Some(tmdb_id) = c.get("tmdbId").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(title) = c.get("title").and_then(Value::as_str) else {
                    continue;
                };
                col_batch.push(MovieCollectionRow {
                    id: format!("{}:col:{tmdb_id}", src.id),
                    tmdb_id,
                    title: title.to_string(),
                    monitored: c.get("monitored").and_then(Value::as_bool).unwrap_or(false),
                    quality_profile: "default".into(),
                    root_path: c
                        .get("rootFolderPath")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    overview: c
                        .get("overview")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    updated_at: now,
                });
            }
            let _ = self.db.upsert_movie_collections_batch(&col_batch).await;
        }

        let exclusions = self
            .arr_get_optional_array(&format!("{base}/api/v3/exclusions"), api_key)
            .await;
        if let Some(exs) = exclusions.as_array() {
            let mut ex_batch = Vec::with_capacity(exs.len());
            for ex in exs {
                let Some(tmdb) = ex.get("tmdbId").and_then(Value::as_u64) else {
                    continue;
                };
                let title = ex
                    .get("movieTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("Excluded Movie")
                    .to_string();
                ex_batch.push(ImportExclusionRow {
                    id: format!("{}:ex:{tmdb}", src.id),
                    kind: MediaKind::Movie,
                    external_id: tmdb.to_string(),
                    title,
                    year: ex
                        .get("movieYear")
                        .and_then(Value::as_u64)
                        .and_then(|y| u16::try_from(y).ok()),
                    created_at: now,
                });
            }
            let _ = self.db.upsert_import_exclusions_batch(&ex_batch).await;
        }
        Ok(())
    }

    /// Map a single file path inside a completed download to target node IDs & import cleanly
    /// while preserving hardlinked/HnR-locked existing files on upgrade (Tier-0B invariant).
    pub(crate) async fn import_file_with_nodes_and_safety(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
        explicit_node_ids: &[String],
    ) -> Result<crate::MediaImportResult> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        #[cfg(feature = "movies")]
        if item.kind == MediaKind::Movie {
            return Box::pin(self.import_movie_file_canonical(
                item_id,
                source_path,
                release_title,
                source_info_hash,
                None,
            ))
            .await;
        }

        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let mut nodes = self.db.list_catalog_nodes(item_id).await?;
        let profile = self
            .resolve_arr_quality_profile(item.kind, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(item.kind).await;
        let mediainfo = if item.kind == MediaKind::Tv {
            self.probe_mediainfo_with_manager_admission(source_path)
                .await
                .ok()
        } else {
            None
        };
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let mi_tokens = mediainfo.as_ref().map(MediaInfoTokens::from_summary);

        let (
            resolved_nodes,
            qm,
            cf_names,
            cf_score,
            release_group,
            edition,
            langs_json,
            planned_dest,
            season_ep_opt,
        ) = match item.kind {
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                let meta = SonarrSeriesMeta::from_catalog_item(&item);
                let tvdb_id = match meta.tvdb_id {
                    Some(id) => Some(id),
                    None => self
                        .db
                        .list_external_ids(item_id)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                        .and_then(|e| e.value.parse::<u64>().ok()),
                };
                let scene_mappings = self
                    .db
                    .list_scene_mappings(tvdb_id)
                    .await
                    .unwrap_or_default();
                let parsed = parse_episode_title(release_title);
                let matched_ids = if explicit_node_ids.is_empty() {
                    SonarrDomain::resolve_file_to_episodes(
                        &parsed,
                        &nodes,
                        &scene_mappings,
                        meta.use_scene_numbering,
                    )
                } else {
                    // For a season pack with multiple files, narrow to the file's own episode(s) if possible
                    let by_file = SonarrDomain::resolve_file_to_episodes(
                        &parsed,
                        &nodes,
                        &scene_mappings,
                        meta.use_scene_numbering,
                    );
                    if by_file.is_empty() {
                        explicit_node_ids.to_vec()
                    } else {
                        by_file
                    }
                };
                let target_eps: Vec<CatalogNode> = nodes
                    .iter()
                    .filter(|n| matched_ids.contains(&n.id))
                    .cloned()
                    .collect();
                let season_opt = target_eps
                    .first()
                    .and_then(|n| n.index_number)
                    .or_else(|| parsed.season_numbers.first().copied());
                let episode_opt = target_eps
                    .first()
                    .and_then(|n| n.secondary_index)
                    .or_else(|| parsed.episode_numbers.first().copied());
                let naming = self.load_sonarr_naming().await;
                let cf_input = CustomFormatInput {
                    release_title: release_title.to_string(),
                    release_group: parsed.release_group.clone(),
                    quality: parsed.quality.clone(),
                    edition: None,
                    languages: parsed.languages.clone(),
                    original_language: None,
                    indexer_flags: IndexerFlags::default(),
                    size_bytes: std::fs::metadata(source_path).map(|m| m.len()).unwrap_or(0),
                    release_type: parsed.release_type,
                    year: None,
                };
                let matched_cfs = calculate_matching_custom_formats(&custom_formats, &cf_input);
                let cf_score = profile.calculate_custom_format_score(&matched_cfs);
                let rename_cf_names = custom_format_names_for_renaming(matched_cfs.iter().copied());
                let dest = plan_sonarr_import_path_with_mediainfo(
                    &item,
                    &target_eps,
                    source_path,
                    &naming,
                    release_title,
                    &rename_cf_names,
                    mi_tokens.as_ref(),
                );
                (
                    matched_ids,
                    parsed.quality,
                    matched_cfs
                        .iter()
                        .map(|c| c.name.clone())
                        .collect::<Vec<_>>(),
                    cf_score,
                    parsed.release_group,
                    None,
                    serde_json::to_value(&parsed.languages).unwrap_or_default(),
                    Some(dest),
                    Some((season_opt, episode_opt)),
                )
            }
            _ => (
                explicit_node_ids.to_vec(),
                QualityModel::default(),
                Vec::new(),
                0,
                None,
                None,
                json!([]),
                None,
                None,
            ),
        };

        // Execute atomic hardlink/copy import via core method using the computed destination path.
        let mut res = self
            .import_file_core(
                item_id,
                source_path,
                release_title,
                source_info_hash.clone(),
                planned_dest,
                None,
                season_ep_opt,
                mediainfo,
                item.kind != MediaKind::Tv,
            )
            .await?;

        // Upgrade-cleanup check on existing files (respecting nlink > 1 and HnR lock!)
        let existing_files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let existing_details = self.db.list_media_file_details_for_item(item_id).await?;
        let bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
        for old_f in existing_files {
            if old_f.id == res.media_file_id || old_f.path == res.dest_path {
                continue;
            }
            let same_target = match item.kind {
                MediaKind::Movie => true,
                MediaKind::Tv if !resolved_nodes.is_empty() => existing_details
                    .iter()
                    .find(|d| d.media_file_id == old_f.id)
                    .is_some_and(|d| d.node_ids.iter().any(|nid| resolved_nodes.contains(nid))),
                _ => false,
            };
            if !same_target {
                continue;
            }
            let nlink = match StorageEngine::inspect_file(&old_f.path) {
                Ok(id) => id.nlink,
                Err(_) if old_f.path.exists() => u64::MAX,
                Err(_) => 1,
            };
            let hnr_locked = old_f.source_info_hash.as_ref().is_some_and(|h| {
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
            });
            if nlink <= 1 && !hnr_locked {
                let unlinked = match tokio::fs::remove_file(&old_f.path).await {
                    Ok(()) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                    Err(e) => {
                        tracing::warn!(
                            media_file_id = %old_f.id,
                            path = %old_f.path.display(),
                            error = %e,
                            "failed removing upgraded old media file; marking superseded instead"
                        );
                        false
                    }
                };
                if unlinked {
                    let old_path_clone = old_f.path.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        cleanup_sidecars_for_media_file_sync(&old_path_clone)
                    })
                    .await;
                    if let Err(e) = self.db.delete_media_file(&old_f.id).await {
                        tracing::warn!(
                            media_file_id = %old_f.id,
                            error = %e,
                            "failed deleting media_file DB row after unlinking upgraded file"
                        );
                    }
                } else if let Err(e) = self.db.mark_media_file_superseded(&old_f.id).await {
                    tracing::warn!(
                        media_file_id = %old_f.id,
                        error = %e,
                        "failed marking unremoved upgraded file as superseded"
                    );
                }
            } else if let Err(e) = self.db.mark_media_file_superseded(&old_f.id).await {
                tracing::warn!(
                    media_file_id = %old_f.id,
                    error = %e,
                    "failed marking protected/hardlinked upgraded file as superseded"
                );
            }
        }

        // Persist rich MediaFileDetailsRow
        self.db
            .upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: res.media_file_id.clone(),
                node_ids: resolved_nodes.clone(),
                quality_json: serde_json::to_value(&qm).unwrap_or_default(),
                custom_formats_json: serde_json::to_value(&cf_names).unwrap_or_default(),
                release_group,
                scene_name: Some(release_title.to_string()),
                edition,
                languages_json: langs_json,
                original_file_path: Some(source_path.to_string_lossy().to_string()),
                updated_at: Utc::now(),
            })
            .await?;

        // Update linked episode nodes status + accurate quality cutoff_met, then recompute TV item status!
        let now = Utc::now();
        if !resolved_nodes.is_empty() {
            let cutoff_met = !UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None);
            for n in &mut nodes {
                if resolved_nodes.contains(&n.id) {
                    n.status = NodeStatus::Available;
                    n.cutoff_met = cutoff_met;
                    n.updated_at = now;
                    let _ = self.db.upsert_catalog_node(n).await;
                }
            }
        }
        #[cfg(feature = "tv")]
        if item.kind == MediaKind::Tv {
            item.status = if nodes.is_empty() {
                "available".to_string()
            } else {
                SonarrDomain::compute_tv_item_status(&nodes, item.monitored, now).to_string()
            };
            item.updated_at = now;
            self.db.upsert_catalog_item(&item).await?;
        }
        if cf_score != 0 {
            res.score = res.score.max(cf_score);
        }
        Ok(res)
    }
}

#[cfg(feature = "tv")]
pub(crate) fn plan_sonarr_import_path_with_mediainfo(
    item: &CatalogItem,
    target_episodes: &[CatalogNode],
    source_path: &Path,
    naming: &SonarrNamingConfig,
    release_title: &str,
    custom_formats: &[String],
    mediainfo: Option<&MediaInfoTokens>,
) -> PathBuf {
    let meta = SonarrSeriesMeta::from_catalog_item(item);
    let parsed = parse_episode_title(release_title);
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mkv");
    let season_number = target_episodes
        .first()
        .and_then(|n| n.index_number)
        .or_else(|| parsed.season_numbers.first().copied())
        .unwrap_or(1);
    let episode_numbers = if target_episodes.is_empty() {
        if parsed.episode_numbers.is_empty() {
            vec![1]
        } else {
            parsed.episode_numbers.clone()
        }
    } else {
        target_episodes
            .iter()
            .filter_map(|n| n.secondary_index)
            .collect()
    };
    let episode_title = target_episodes
        .first()
        .map(|n| n.title.clone())
        .unwrap_or_else(|| format!("Episode {}", episode_numbers.first().copied().unwrap_or(1)));
    let air_date = target_episodes
        .first()
        .and_then(|n| n.air_or_release_at)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .or(parsed.air_date.clone());

    let base_root = item
        .metadata_json
        .get("root_folder_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let norm_title = normalize_search_title(&item.title);
            let tail_matches = item
                .root_path
                .file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| {
                    !norm_title.is_empty() && normalize_search_title(f).starts_with(&norm_title)
                });
            if tail_matches {
                item.root_path
                    .parent()
                    .unwrap_or(&item.root_path)
                    .to_path_buf()
            } else {
                item.root_path.clone()
            }
        });
    build_sonarr_episode_path_with_mediainfo(
        &base_root,
        naming,
        &SonarrRenameContext {
            series_title: item.title.clone(),
            series_year: item.year,
            imdb_id: meta.imdb_id,
            tvdb_id: meta.tvdb_id,
            tmdb_id: meta.tmdb_id,
            season_number,
            episode_numbers,
            absolute_numbers: parsed.absolute_episode_numbers,
            episode_title,
            air_date,
            is_daily: meta.series_type == SeriesType::Daily,
            is_anime: meta.series_type == SeriesType::Anime,
            flatten_season_folder: !meta.season_folder,
            quality: parsed.quality,
            release_group: parsed.release_group,
            custom_formats: custom_formats.to_vec(),
            original_filename: source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string(),
        },
        mediainfo,
        ext,
    )
}

fn is_subtitle_sidecar_ext_for_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "sup" | "smi"
            )
        })
}

fn rename_sidecars_for_media_file_sync(
    old_video: &Path,
    new_video: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    let (Some(old_stem), Some(new_stem), Some(old_parent), Some(new_parent)) = (
        old_video.file_stem().and_then(|s| s.to_str()),
        new_video.file_stem().and_then(|s| s.to_str()),
        old_video.parent().filter(|p| !p.as_os_str().is_empty()),
        new_video.parent().filter(|p| !p.as_os_str().is_empty()),
    ) else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(old_parent) else {
        return Vec::new();
    };
    let stem_dot = format!("{old_stem}.");
    let mut moved = Vec::new();
    for entry in rd.flatten() {
        let old_sc = entry.path();
        if !old_sc.is_file() || !is_subtitle_sidecar_ext_for_path(&old_sc) {
            continue;
        }
        let Some(fname) = old_sc.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with(&stem_dot) {
            continue;
        }
        let Some(suffix) = fname.strip_prefix(old_stem) else {
            continue;
        };
        let new_sc = new_parent.join(format!("{new_stem}{suffix}"));
        if old_sc != old_video && new_sc != new_video && old_sc != new_sc {
            let renamed_ok = if std::fs::rename(&old_sc, &new_sc).is_ok() {
                true
            } else if std::fs::copy(&old_sc, &new_sc).is_ok() {
                let _ = std::fs::remove_file(&old_sc);
                true
            } else {
                false
            };
            if renamed_ok {
                moved.push((old_sc, new_sc));
            }
        }
    }
    moved
}

fn cleanup_sidecars_for_media_file_sync(video_path: &Path) -> Vec<PathBuf> {
    let (Some(stem), Some(parent)) = (
        video_path.file_stem().and_then(|s| s.to_str()),
        video_path.parent().filter(|p| !p.as_os_str().is_empty()),
    ) else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let stem_dot = format!("{stem}.");
    let mut removed = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() || !is_subtitle_sidecar_ext_for_path(&p) {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if fname.starts_with(&stem_dot) && std::fs::remove_file(&p).is_ok() {
            removed.push(p);
        }
    }
    removed
}

pub(crate) fn parse_quality_definition_v3(
    v: &Value,
    kind: MediaKind,
    now: DateTime<Utc>,
) -> Option<QualityDefinitionRow> {
    let quality_id = v
        .pointer("/quality/id")
        .and_then(Value::as_u64)
        .or_else(|| v.get("id").and_then(Value::as_u64))?;
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/quality/name").and_then(Value::as_str))
        .unwrap_or("Unknown")
        .trim()
        .to_string();
    let min_size = v.get("minSize").and_then(Value::as_f64).unwrap_or(0.0);
    let max_size = v.get("maxSize").and_then(Value::as_f64).unwrap_or(0.0);
    let preferred_size = v
        .get("preferredSize")
        .and_then(Value::as_f64)
        .unwrap_or(95.0);
    Some(QualityDefinitionRow {
        kind,
        quality_id: u32::try_from(quality_id).ok()?,
        title,
        min_size,
        max_size,
        preferred_size,
        updated_at: now,
    })
}

pub(crate) fn quality_def_row_to_scoring(
    r: QualityDefinitionRow,
    kind: MediaKind,
) -> QualityDefinition {
    let q = match kind {
        MediaKind::Movie => ArrQuality::from_radarr_id(r.quality_id),
        _ => ArrQuality::from_sonarr_id(r.quality_id),
    };
    let quality = if q == ArrQuality::Unknown && !r.title.eq_ignore_ascii_case("unknown") {
        ArrQuality::from_name(&r.title)
    } else {
        q
    };
    QualityDefinition {
        quality,
        title: if r.title.is_empty() {
            quality.title().to_string()
        } else {
            r.title
        },
        weight: r.quality_id,
        min_size: Some(r.min_size),
        max_size: if r.max_size <= 0.0 {
            None
        } else {
            Some(r.max_size)
        },
        preferred_size: if r.preferred_size <= 0.0 {
            None
        } else {
            Some(r.preferred_size)
        },
        group_name: None,
    }
}
