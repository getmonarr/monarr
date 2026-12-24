//! Storage automation only acquires an additional release. Removal is a
//! separate operation, after the new file and seed obligations are verified.
use super::*;
use crate::sonarr_radarr::InteractiveSearchResultItem;
use monarr_core::{edition::movie_release_edition, CatalogNodeKind};
use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
use monarr_scoring::{library_resolution, ArrQualityProfile};
use std::collections::HashMap;
use std::path::Path;

/// Restrict the in-memory search profile without changing the user's source
/// preferences, size bounds or custom formats. Off-target copies rank below
/// the cutoff even if the original profile already considered them complete.
pub(crate) fn require_resolution(profile: &mut ArrQualityProfile, target: StorageResolution) {
    profile.items.retain_mut(|group| {
        if !group.allowed {
            return false;
        }
        if let Some(quality) = group.quality {
            return quality.resolution_px() == target.px();
        }
        group.items.retain(|q| q.resolution_px() == target.px());
        !group.items.is_empty()
    });
    if let Some(first) = profile.items.first() {
        profile.cutoff_id = first.id;
    }
}

pub(super) fn protected(meta: &Value) -> bool {
    [
        "keep_original",
        "keep_existing",
        "keep_versions",
        "allow_dual_version",
    ]
    .iter()
    .any(|key| meta.get(key).is_some_and(|v| v.as_bool() != Some(false)))
}

fn candidate_matches(
    row: &InteractiveSearchResultItem,
    node_id: Option<&str>,
    resolution: StorageResolution,
) -> bool {
    let c = &row.candidate;
    if !row.approved
        || row.temporarily_rejected
        || !row.title_matched
        || row.quality.quality.resolution_px() != resolution.px()
        || library_resolution(None, &Value::Null, &c.title, Path::new("")) != resolution.px()
        || c.size_bytes == 0
        || !c.protocol.eq_ignore_ascii_case("torrent")
        || c.seeders == Some(0)
    {
        return false;
    }
    match node_id {
        Some(id) => {
            let parsed = monarr_scoring::parse_episode_title(&c.title);
            row.target_node_ids == [id]
                && !parsed.full_season
                && !parsed.is_partial_season
                && !parsed.is_multi_season
                && !parsed.is_split_episode
                && parsed.episode_numbers.len() <= 1
        }
        None => row.target_node_ids.is_empty() && movie_release_edition(&c.title).is_none(),
    }
}

pub(crate) const REPLACEMENT_MARKER: &str = "storage_replacement_resolution";

/// Preserve the exact target across restarts. Older queued jobs always asked
/// for 720p and cannot be reinterpreted when a new policy is saved.
pub(crate) fn replacement_resolution(explanation: &Value) -> Result<Option<StorageResolution>> {
    if let Some(raw) = explanation.get(REPLACEMENT_MARKER) {
        return serde_json::from_value(raw.clone())
            .map(Some)
            .map_err(|_| MonarrError::Policy("Invalid storage replacement target".into()));
    }
    Ok((explanation["storage_720p_replacement"] == true).then(StorageResolution::default))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StorageReplacement {
    pub resolution: StorageResolution,
    original: (u64, u64, u64),
}

/// The release description is not the downloaded video. A misleading title,
/// extra video, pack or different cut must never enter ordinary upgrade logic.
pub(crate) fn matches_downloaded_video(
    kind: MediaKind,
    title: &str,
    files: &[std::path::PathBuf],
    resolution: StorageResolution,
) -> bool {
    let [file] = files else { return false };
    let Some(stem) = file.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if library_resolution(None, &Value::Null, "", file) != resolution.px() {
        return false;
    }
    match kind {
        MediaKind::Tv => {
            let selected = monarr_scoring::parse_episode_title(title);
            let actual = monarr_scoring::parse_episode_title(stem);
            !actual.clean_series_title.is_empty()
                && actual.clean_series_title == selected.clean_series_title
                && actual.quality.quality == selected.quality.quality
                && actual.season_numbers == selected.season_numbers
                && actual.episode_numbers == selected.episode_numbers
                && actual.absolute_episode_numbers == selected.absolute_episode_numbers
                && actual.air_date == selected.air_date
                && !actual.full_season
                && !actual.is_partial_season
                && !actual.is_split_episode
        }
        MediaKind::Movie => {
            let selected = monarr_scoring::parse_movie_title(title);
            let actual = monarr_scoring::parse_movie_title(stem);
            !actual.clean_title.is_empty()
                && actual.clean_title == selected.clean_title
                && actual.year == selected.year
                && actual.quality.quality == selected.quality.quality
                && actual.edition == selected.edition
        }
        _ => false,
    }
}

pub(super) struct Version {
    pub(super) file: MediaFileEntry,
    pub(super) detail: Option<MediaFileDetailsRow>,
    pub(super) px: u32,
}

impl MediaManager {
    // Include ambiguous mappings, which can veto a replacement but never
    // authorize one. Avoid quadratic scans over long series.
    pub(super) async fn storage_versions(
        &self,
        item: &CatalogItem,
        targets: &[String],
    ) -> Result<Vec<Version>> {
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut details: HashMap<_, _> = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await?
            .into_iter()
            .map(|d| (d.media_file_id.clone(), d))
            .collect();
        let info = crate::tv_automation::load_mediainfo_map_for_item_db(&self.db, &item.id).await?;
        Ok(files
            .into_iter()
            .filter_map(|file| {
                let detail = details.remove(&file.id);
                if item.kind == MediaKind::Tv
                    && !targets.is_empty()
                    && detail.as_ref().is_some_and(|d| {
                        !d.node_ids.is_empty() && !d.node_ids.iter().any(|id| targets.contains(id))
                    })
                {
                    return None;
                }
                let mi = info.get(&file.id).map(
                    |mi| json!({"video_width":mi.video_width, "video_height":mi.video_height}),
                );
                let px = library_resolution(
                    mi.as_ref(),
                    detail
                        .as_ref()
                        .map(|d| &d.quality_json)
                        .unwrap_or(&Value::Null),
                    &file.quality_label,
                    &file.path,
                );
                Some(Version { file, detail, px })
            })
            .collect())
    }

    pub(crate) async fn search_quality_profile(
        &self,
        kind: MediaKind,
        name: &str,
    ) -> Result<ArrQualityProfile> {
        let mut profile = self.resolve_arr_quality_profile(kind, name).await;
        if matches!(kind, MediaKind::Movie | MediaKind::Tv) {
            if let Some(target) = self.storage_resolution().await? {
                require_resolution(&mut profile, target);
            }
        }
        Ok(profile)
    }

    /// Require exactly one known off-target original. Ambiguous TV mappings,
    /// multiple editions, incomplete imports and protected titles are held.
    async fn replacement_source(
        &self,
        item: &CatalogItem,
        node_id: Option<&str>,
        resolution: StorageResolution,
    ) -> Result<Option<StorageReplacement>> {
        if !item_is_active_monitored(item)
            || protected(&item.metadata_json)
            || !self.failed_search_root_available(item).await
            || self.is_stream_deferred()
        {
            return Ok(None);
        }
        let reserved = self.read_video_reservations(&item.id).await?;
        match (item.kind, node_id) {
            (MediaKind::Tv, Some(id)) if cfg!(feature = "tv") => {
                if reserved.tv_nodes().is_none_or(|ids| ids.contains(id)) {
                    return Ok(None);
                }
                let nodes = self.db.list_catalog_nodes(&item.id).await?;
                let Some(ep) = nodes.iter().find(|n| n.id == id) else {
                    return Ok(None);
                };
                let Some(season) = ep.index_number.filter(|s| *s > 0) else {
                    return Ok(None);
                };
                if !ep.monitored
                    || ep.node_kind != CatalogNodeKind::Episode
                    || !matches!(ep.status, NodeStatus::Available | NodeStatus::Upgradeable)
                    || protected(&ep.domain_meta)
                    || ep.secondary_index.is_none_or(|n| n <= 0)
                    || nodes.iter().any(|n| {
                        n.id != id
                            && n.node_kind == CatalogNodeKind::Episode
                            && n.index_number == ep.index_number
                            && n.secondary_index == ep.secondary_index
                    })
                    || ep.parent_node_id.as_ref().is_some_and(|parent| {
                        !nodes.iter().any(|n| {
                            &n.id == parent
                                && n.node_kind == CatalogNodeKind::Season
                                && n.monitored
                                && n.status != NodeStatus::Unmonitored
                                && !protected(&n.domain_meta)
                        })
                    })
                    || item
                        .metadata_json
                        .get("requested_seasons")
                        .is_some_and(|list| {
                            !list.as_array().is_some_and(|a| {
                                a.iter().any(|v| v.as_i64() == Some(i64::from(season)))
                            })
                        })
                {
                    return Ok(None);
                }
            }
            (MediaKind::Movie, None) if cfg!(feature = "movies") => {
                if reserved.blocks_movie("standard", &[], Some(resolution.px() == 2160))
                    || monarr_core::movie_owner::current()?.is_some_and(|o| o.item_id == item.id)
                {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
        let targets = node_id.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let versions = self.storage_versions(item, &targets).await?;
        let [Version { file, detail, px }] = versions.as_slice() else {
            return Ok(None);
        };
        let ids = detail
            .as_ref()
            .map(|d| d.node_ids.as_slice())
            .unwrap_or_default();
        if !resolution.is_mismatch(*px)
            || ids != targets
            || !file.path.starts_with(&item.root_path)
            || crate::is_restricted_catalog_path(&file.path)
            || crate::has_parent_dir_component(&file.path)
            || !crate::sonarr_radarr::verified_file(file)
            || detail.as_ref().is_some_and(|d| d.edition.is_some())
        {
            return Ok(None);
        }
        if item.kind == MediaKind::Movie
            && (detail
                .as_ref()
                .and_then(|d| d.scene_name.as_deref())
                .and_then(movie_release_edition)
                .is_some()
                || file
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(movie_release_edition)
                    .is_some())
        {
            return Ok(None);
        }
        Ok(Some(StorageReplacement {
            resolution,
            original: (file.dev, file.ino, file.size_bytes),
        }))
    }

    /// Repeat after admission and after obtaining the payload. A stale search
    /// cannot authorize a different target or replace a different original.
    pub(crate) async fn check_storage_automation(
        &self,
        item: &CatalogItem,
        node_ids: &[String],
        candidate_px: u32,
        replacement: Option<StorageReplacement>,
    ) -> Result<()> {
        let active = self.storage_resolution().await?;
        if let Some(plan) = replacement {
            if active != Some(plan.resolution)
                || candidate_px != plan.resolution.px()
                || self
                    .replacement_source(item, node_ids.first().map(String::as_str), plan.resolution)
                    .await?
                    != Some(plan)
            {
                return Err(MonarrError::Policy(
                    "Resolution replacement is no longer eligible".into(),
                ));
            }
            return Ok(());
        }
        let Some(target) = active else { return Ok(()) };
        if candidate_px != target.px() {
            return Err(MonarrError::Policy(format!(
                "Storage automation requires a {}p release",
                target.px()
            )));
        }
        // Only the storage worker checks seeding obligations before searching
        // for a replacement. Ordinary automation may fill missing titles.
        if !self.storage_versions(item, node_ids).await?.is_empty() {
            return Err(MonarrError::Policy(
                "Existing copy is managed by storage automation".into(),
            ));
        }
        Ok(())
    }

    /// One bounded backlog lookup. Never forces a rejected release, changes
    /// profile settings, transcodes a file, or removes the original.
    pub async fn search_resolution_replacement(
        &self,
        item_id: &str,
        node_id: Option<&str>,
        resolution: StorageResolution,
    ) -> Result<bool> {
        if self.storage_resolution().await? != Some(resolution) {
            return Ok(false);
        }
        let Some(item) = self.db.get_catalog_item(item_id).await? else {
            return Ok(false);
        };
        let mut guard = self.automation_guard(item.kind);
        let Ok(cfg) = self.ensure_live_wanted_domain_allowed(item.kind) else {
            return Ok(false);
        };
        let canary = normalized_canary_ids(&cfg.canary_item_ids);
        if (!canary.is_empty() && !canary.contains(&item.id))
            || cfg.download_category.trim().is_empty()
            || !matches!(
                self.import_mode(),
                monarr_core::ImportMode::Hardlink | monarr_core::ImportMode::HardlinkOrCopy
            )
        {
            return Ok(false);
        }
        let Some(plan) = self.replacement_source(&item, node_id, resolution).await? else {
            return Ok(false);
        };
        let profile = self
            .search_quality_profile(item.kind, &item.quality_profile)
            .await?;
        if !profile.upgrade_allowed
            || profile.last_allowed_quality().resolution_px() != resolution.px()
        {
            return Ok(false);
        }
        let target = WantedTarget {
            catalog_item_id: item.id.clone(),
            node_id: node_id.map(str::to_owned),
        };
        let Some(claim) = self
            .begin_wanted_target_cooldown(item.kind, true, &target)
            .await?
        else {
            return Ok(false);
        };
        let req = InteractiveSearchRequest {
            node_id: target.node_id.clone(),
            ..Default::default()
        };
        let report = match self.backlog_search(&item.id, req.clone()).await {
            Ok(report) => report,
            Err(err) => {
                self.release_wanted_target_cooldown(&claim).await;
                return Err(err);
            }
        };
        if crate::sonarr_radarr::catalog_review::search_report_deferred_all(
            &report.queried_indexers,
            &report.errors,
            report.results.is_empty(),
        ) {
            self.release_wanted_target_cooldown(&claim).await;
            return Ok(false);
        }
        let Some(best) = report
            .results
            .into_iter()
            .find(|r| candidate_matches(r, node_id, resolution))
        else {
            return Ok(false);
        };
        guard.storage_replacement = Some(plan);
        let _lock = self.lock_item_dispatch(&item.id).await;
        // Repeat the decision with backlog semantics (including delay
        // profiles), without a second provider query or a manual override.
        let review = self
            .interactive_search_inner(
                &item.id,
                req,
                Some(&best.candidate),
                IndexerSearchIntent::BacklogHunt,
            )
            .await?;
        let Some(row) = review
            .results
            .iter()
            .find(|r| candidate_matches(r, node_id, resolution))
        else {
            self.release_wanted_target_cooldown(&claim).await;
            return Ok(false);
        };
        let eval = row
            .explanation()
            .ok_or_else(|| MonarrError::Internal("missing storage release evaluation".into()))?;
        self.grab_automated_candidate(
            guard,
            &item.id,
            row.target_node_ids.clone(),
            &best.candidate,
            eval,
            Some(cfg.download_category),
        )
        .await?;
        Ok(true)
    }
}
