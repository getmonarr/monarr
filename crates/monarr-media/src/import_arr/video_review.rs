use super::ArrSourceKind;
use crate::{arr_row_to_catalog_item, is_restricted_catalog_path, MediaManager};
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{ArrAppKind, ArrSourceConfig, ExternalClientsConfig, MediaConfig};
use monarr_core::{
    CatalogItem, EventBus, ImportMode, IpScopePolicy, MediaKind, MonarrError, Result, SecretString,
};
use monarr_db::Database;
use monarr_indexers::IndexerHub;
use monarr_storage::StorageEngine;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Isolated, offline-only review harness for detached Sonarr/Radarr v3 object snapshots.
///
/// Owns a private in-memory SQLite database and an unstarted `MediaManager` with no
/// indexers, no transfer clients, no enabled credentials, and no background workers.
pub struct VideoSnapshotReview {
    db: Database,
    media: MediaManager,
    tv_root: Option<PathBuf>,
    movie_root: Option<PathBuf>,
}

impl VideoSnapshotReview {
    /// Open a fresh isolated in-memory review instance for the supplied library roots.
    pub fn open(tv_root: Option<&Path>, movie_root: Option<&Path>) -> Result<Self> {
        let tv_root = tv_root
            .map(|p| validate_approved_root(p, "tv_root"))
            .transpose()?;
        let movie_root = movie_root
            .map(|p| validate_approved_root(p, "movie_root"))
            .transpose()?;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = MediaConfig {
            tv_root: tv_root.clone().unwrap_or_default(),
            movie_root: movie_root.clone().unwrap_or_default(),
            ..Default::default()
        };
        let media = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        Ok(Self {
            db,
            media,
            tv_root,
            movie_root,
        })
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn media(&self) -> &MediaManager {
        &self.media
    }

    /// Validate and replay a detached Sonarr/Radarr v3 object snapshot into the private DB.
    /// Returns the number of parent titles reviewed.
    pub async fn ingest(&self, kind: ArrSourceKind, snapshot: &Path) -> Result<usize> {
        let (media_kind, app_kind, approved_root) = match kind {
            ArrSourceKind::Sonarr => (
                MediaKind::Tv,
                ArrAppKind::Sonarr,
                self.tv_root.as_deref().ok_or_else(|| {
                    MonarrError::Policy("tv_root must be configured for sonarr review".into())
                })?,
            ),
            ArrSourceKind::Radarr => (
                MediaKind::Movie,
                ArrAppKind::Radarr,
                self.movie_root.as_deref().ok_or_else(|| {
                    MonarrError::Policy("movie_root must be configured for radarr review".into())
                })?,
            ),
            ArrSourceKind::Prowlarr => {
                return Err(MonarrError::Policy(
                    "prowlarr is not supported for offline video review".into(),
                ));
            }
        };

        let root_val = super::read_bounded_snapshot_object(snapshot).await?;
        reject_unsecured_urls_and_credentials(&root_val)?;

        let obj = root_val
            .as_object()
            .ok_or_else(|| MonarrError::Parse("arr snapshot must be a valid JSON object".into()))?;

        match kind {
            ArrSourceKind::Sonarr => {
                if obj.contains_key("movie") {
                    return Err(MonarrError::Policy(
                        "sonarr snapshot cannot contain movie array".into(),
                    ));
                }
                if !obj.get("series").is_some_and(Value::is_array) {
                    return Err(MonarrError::Parse(
                        "sonarr snapshot requires top-level series array".into(),
                    ));
                }
            }
            ArrSourceKind::Radarr => {
                if obj.contains_key("series") {
                    return Err(MonarrError::Policy(
                        "radarr snapshot cannot contain series array".into(),
                    ));
                }
                if !obj.get("movie").is_some_and(Value::is_array) {
                    return Err(MonarrError::Parse(
                        "radarr snapshot requires top-level movie array".into(),
                    ));
                }
            }
            ArrSourceKind::Prowlarr => unreachable!(),
        }

        let quality_profiles = optional_object_array(obj, "qualityprofile")?;
        let quality_definitions = optional_object_array(obj, "qualitydefinition")?;
        let custom_formats = optional_object_array(obj, "customformat")?;
        let delay_profiles = optional_object_array(obj, "delayprofile")?;
        let release_profiles = optional_object_array(obj, "releaseprofile")?;
        let tags = optional_object_array(obj, "tag")?;
        let naming_cfg = optional_object(obj, "naming")?;
        let blocklist = optional_blocklist_object(obj)?;

        let tag_map = parse_tag_map(&tags)?;
        let profile_names = parse_profile_names(&quality_profiles)?;
        check_unique_positive_ids(&quality_definitions, "qualitydefinition")?;
        check_unique_positive_ids(&custom_formats, "customformat")?;
        check_unique_positive_ids(&delay_profiles, "delayprofile")?;
        check_unique_positive_ids(&release_profiles, "releaseprofile")?;

        let src = synthetic_arr_source(kind);
        let now = Utc::now();
        let existing_items: HashMap<String, CatalogItem> = self
            .db
            .list_catalog_items(Some(media_kind))
            .await?
            .into_iter()
            .map(|i| (i.id.clone(), i))
            .collect();
        let existing_files = self.db.list_media_files(None).await?;
        let mut existing_inodes: HashMap<(u64, u64), String> = HashMap::new();
        for f in &existing_files {
            if f.ino != 0 {
                existing_inodes.insert((f.dev, f.ino), f.catalog_item_id.clone());
            }
        }

        let parent_key = if kind == ArrSourceKind::Sonarr {
            "series"
        } else {
            "movie"
        };
        let parent_rows = require_object_array(obj, parent_key)?;

        let mut seen_arr_ids: HashSet<u64> = HashSet::new();
        let mut seen_item_ids: HashSet<String> = HashSet::new();
        let mut seen_imdb_ids: HashSet<String> = HashSet::new();
        let mut seen_item_paths: Vec<PathBuf> = Vec::new();
        let mut norm_parent_rows: Vec<Value> = Vec::with_capacity(parent_rows.len());
        let mut synced_items: Vec<CatalogItem> = Vec::with_capacity(parent_rows.len());
        let mut parent_id_to_index: HashMap<u64, usize> = HashMap::new();

        for row in &parent_rows {
            if super::is_restricted_or_path_alias_row(row) {
                return Err(MonarrError::Policy(
                    "restricted catalog row rejected in video review".into(),
                ));
            }
            let arr_id = row
                .get("id")
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
                .ok_or_else(|| {
                    MonarrError::Parse(format!("{parent_key} row requires positive integer id"))
                })?;
            if !seen_arr_ids.insert(arr_id) {
                return Err(MonarrError::Policy(format!(
                    "duplicate {parent_key} id {arr_id}"
                )));
            }

            let raw_path = row
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse(format!("{parent_key} row {arr_id} requires non-empty path"))
                })?;
            let canon_item_path =
                validate_contained_dir(approved_root, Path::new(raw_path), false)?;
            if seen_item_paths.iter().any(|p| {
                p == &canon_item_path
                    || p.starts_with(&canon_item_path)
                    || canon_item_path.starts_with(p)
            }) {
                return Err(MonarrError::Policy(format!(
                    "duplicate or overlapping {parent_key} path"
                )));
            }
            seen_item_paths.push(canon_item_path.clone());

            if let Some(rf) = row
                .get("rootFolderPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                validate_contained_dir(approved_root, Path::new(rf), true)?;
            }

            if let Some(imdb) = row
                .get("imdbId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !seen_imdb_ids.insert(imdb.to_ascii_lowercase()) {
                    return Err(MonarrError::Policy(format!(
                        "duplicate imdbId '{imdb}' in {parent_key}"
                    )));
                }
            }

            let mut norm_row = row.clone();
            if let Some(map) = norm_row.as_object_mut() {
                map.insert(
                    "path".to_string(),
                    Value::String(canon_item_path.to_string_lossy().to_string()),
                );
            }

            let mut item = arr_row_to_catalog_item(&src, app_kind, &norm_row, &profile_names, now)
                .ok_or_else(|| MonarrError::Parse(format!("invalid {parent_key} row {arr_id}")))?;

            if !seen_item_ids.insert(item.id.clone()) {
                return Err(MonarrError::Policy(format!(
                    "conflicting catalog item id '{}'",
                    item.id
                )));
            }

            for existing in existing_items.values() {
                if existing.id != item.id && super::catalog_item_conflicts(existing, &item) {
                    return Err(MonarrError::Policy(format!(
                        "conflicting catalog item '{}' against existing review state",
                        item.id
                    )));
                }
            }
            if let Some(existing) = existing_items.get(&item.id) {
                item.monitored = existing.monitored;
                item.quality_profile = existing.quality_profile.clone();
                item.created_at = existing.created_at;
            }

            parent_id_to_index.insert(arr_id, synced_items.len());
            norm_parent_rows.push(norm_row);
            synced_items.push(item);
        }

        let mut seen_file_paths: HashSet<PathBuf> = HashSet::new();
        let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();

        match kind {
            ArrSourceKind::Sonarr => {
                let episodes_arr = optional_object_array(obj, "episode")?;
                let epfiles_arr = optional_object_array(obj, "episodefile")?;

                let mut epfile_series: HashMap<u64, u64> = HashMap::new();
                let mut episode_files_by_series: HashMap<u64, Vec<Value>> = HashMap::new();

                for ef in &epfiles_arr {
                    if super::is_restricted_or_path_alias_row(ef) {
                        return Err(MonarrError::Policy(
                            "restricted episodefile row rejected".into(),
                        ));
                    }
                    let ef_id = ef
                        .get("id")
                        .and_then(Value::as_u64)
                        .filter(|&id| id > 0)
                        .ok_or_else(|| {
                            MonarrError::Parse("episodefile requires positive integer id".into())
                        })?;
                    let series_id = ef
                        .get("seriesId")
                        .and_then(Value::as_u64)
                        .filter(|&id| id > 0)
                        .ok_or_else(|| {
                            MonarrError::Parse("episodefile requires positive seriesId".into())
                        })?;
                    let Some(&parent_idx) = parent_id_to_index.get(&series_id) else {
                        return Err(MonarrError::Policy(format!(
                            "episodefile {ef_id} references unknown seriesId {series_id}"
                        )));
                    };
                    if epfile_series.insert(ef_id, series_id).is_some() {
                        return Err(MonarrError::Policy(format!(
                            "duplicate episodefile id {ef_id}"
                        )));
                    }

                    let declared_size = parse_positive_size(ef.get("size"), "episodefile")?;
                    let parent_item = &synced_items[parent_idx];
                    let raw_file_path = resolve_row_file_path(ef, &parent_item.root_path)?;
                    let (canon_file, dev, ino) = validate_contained_regular_file(
                        approved_root,
                        &parent_item.root_path,
                        &raw_file_path,
                        declared_size,
                    )?;

                    if !seen_file_paths.insert(canon_file.clone())
                        || !seen_inodes.insert((dev, ino))
                    {
                        return Err(MonarrError::Policy(
                            "duplicate media file mapping in snapshot".into(),
                        ));
                    }
                    if let Some(owner) = existing_inodes.get(&(dev, ino)) {
                        if owner != &parent_item.id {
                            return Err(MonarrError::Policy(
                                "media file inode belongs to a different catalog item".into(),
                            ));
                        }
                    }

                    let mut norm_ef = ef.clone();
                    if let Some(map) = norm_ef.as_object_mut() {
                        map.insert(
                            "path".to_string(),
                            Value::String(canon_file.to_string_lossy().to_string()),
                        );
                    }
                    episode_files_by_series
                        .entry(series_id)
                        .or_default()
                        .push(norm_ef);
                }

                let mut seen_ep_ids: HashSet<u64> = HashSet::new();
                let mut seen_ep_coords: HashSet<(u64, i64, i64)> = HashSet::new();
                let mut episodes_by_series: HashMap<u64, Vec<Value>> = HashMap::new();

                for ep in &episodes_arr {
                    if super::is_restricted_or_path_alias_row(ep) {
                        return Err(MonarrError::Policy(
                            "restricted episode row rejected".into(),
                        ));
                    }
                    let series_id = ep
                        .get("seriesId")
                        .and_then(Value::as_u64)
                        .filter(|&id| id > 0)
                        .ok_or_else(|| {
                            MonarrError::Parse("episode requires positive seriesId".into())
                        })?;
                    if !parent_id_to_index.contains_key(&series_id) {
                        return Err(MonarrError::Policy(format!(
                            "episode references unknown seriesId {series_id}"
                        )));
                    }
                    if let Some(ep_id) = ep.get("id").and_then(Value::as_u64) {
                        if ep_id == 0 || !seen_ep_ids.insert(ep_id) {
                            return Err(MonarrError::Policy(format!(
                                "invalid or duplicate episode id {ep_id}"
                            )));
                        }
                    }
                    let s_num = ep
                        .get("seasonNumber")
                        .and_then(Value::as_i64)
                        .filter(|&n| n >= 0)
                        .ok_or_else(|| {
                            MonarrError::Parse("episode requires non-negative seasonNumber".into())
                        })?;
                    let e_num = ep
                        .get("episodeNumber")
                        .and_then(Value::as_i64)
                        .filter(|&n| n >= 0)
                        .ok_or_else(|| {
                            MonarrError::Parse("episode requires non-negative episodeNumber".into())
                        })?;
                    if !seen_ep_coords.insert((series_id, s_num, e_num)) {
                        return Err(MonarrError::Policy(format!(
                            "duplicate episode mapping S{s_num:02}E{e_num:02} for series {series_id}"
                        )));
                    }

                    let has_file = ep.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
                    let ef_id_opt = ep.get("episodeFileId").and_then(Value::as_u64);
                    if has_file {
                        let ef_id = ef_id_opt.filter(|&id| id > 0).ok_or_else(|| {
                            MonarrError::Policy(
                                "episode hasFile=true without valid episodeFileId".into(),
                            )
                        })?;
                        let Some(&ef_series_id) = epfile_series.get(&ef_id) else {
                            return Err(MonarrError::Policy(format!(
                                "episode references missing episodeFileId {ef_id}"
                            )));
                        };
                        if ef_series_id != series_id {
                            return Err(MonarrError::Policy(format!(
                                "cross-series leak: episode in series {series_id} references episodeFileId {ef_id} from series {ef_series_id}"
                            )));
                        }
                    } else if ef_id_opt.is_some_and(|id| id > 0) {
                        return Err(MonarrError::Policy(
                            "episode hasFile=false with non-zero episodeFileId".into(),
                        ));
                    }

                    episodes_by_series
                        .entry(series_id)
                        .or_default()
                        .push(ep.clone());
                }

                let mut preserved_nodes: HashMap<String, (bool, DateTime<Utc>)> = HashMap::new();
                for id in existing_items.keys() {
                    for node in self.db.list_catalog_nodes(id).await? {
                        preserved_nodes.insert(node.id, (node.monitored, node.created_at));
                    }
                }

                self.media
                    .ingest_v3_arr_rules(
                        &src,
                        media_kind,
                        &tag_map,
                        &Value::Array(quality_profiles),
                        &Value::Array(quality_definitions),
                        &Value::Array(custom_formats),
                        &Value::Array(delay_profiles),
                        &Value::Array(release_profiles),
                        &naming_cfg,
                        &blocklist,
                    )
                    .await?;
                self.db.upsert_catalog_items_batch(&synced_items).await?;
                self.media
                    .sync_sonarr_series_deep(
                        &tag_map,
                        &norm_parent_rows,
                        &synced_items,
                        &episodes_by_series,
                        &episode_files_by_series,
                    )
                    .await?;

                if !preserved_nodes.is_empty() {
                    let mut restored = Vec::new();
                    for item in &synced_items {
                        if !existing_items.contains_key(&item.id) {
                            continue;
                        }
                        for mut node in self.db.list_catalog_nodes(&item.id).await? {
                            if let Some(&(mon, created_at)) = preserved_nodes.get(&node.id) {
                                if node.monitored != mon || node.created_at != created_at {
                                    node.monitored = mon;
                                    node.created_at = created_at;
                                    restored.push(node);
                                }
                            }
                        }
                    }
                    if !restored.is_empty() {
                        self.db.upsert_catalog_nodes_batch(&restored).await?;
                    }
                }
            }
            ArrSourceKind::Radarr => {
                let collections = optional_object_array(obj, "collection")?;
                let exclusions = optional_object_array(obj, "exclusions")?;
                validate_radarr_collections_and_exclusions(
                    approved_root,
                    &collections,
                    &exclusions,
                )?;

                let mut seen_mf_ids: HashSet<u64> = HashSet::new();
                for (idx, row) in norm_parent_rows.iter_mut().enumerate() {
                    let has_file = row.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
                    let mf_present = row.get("movieFile").is_some_and(|v| !v.is_null());
                    if has_file && !mf_present {
                        return Err(MonarrError::Policy(
                            "movie hasFile=true without movieFile".into(),
                        ));
                    }
                    if !has_file && mf_present {
                        return Err(MonarrError::Policy(
                            "movie hasFile=false with movieFile present".into(),
                        ));
                    }
                    if !mf_present {
                        continue;
                    }
                    let mf = row
                        .get("movieFile")
                        .and_then(Value::as_object)
                        .ok_or_else(|| {
                            MonarrError::Parse("movieFile must be a JSON object".into())
                        })?;
                    let mf_val = Value::Object(mf.clone());
                    if super::is_restricted_or_path_alias_row(&mf_val) {
                        return Err(MonarrError::Policy(
                            "restricted movieFile row rejected".into(),
                        ));
                    }
                    if let Some(mf_id) = mf_val.get("id").and_then(Value::as_u64) {
                        if mf_id == 0 || !seen_mf_ids.insert(mf_id) {
                            return Err(MonarrError::Policy(format!(
                                "invalid or duplicate movieFile id {mf_id}"
                            )));
                        }
                    }

                    let declared_size = parse_positive_size(mf_val.get("size"), "movieFile")?;
                    let parent_item = &synced_items[idx];
                    let raw_file_path = resolve_row_file_path(&mf_val, &parent_item.root_path)?;
                    let (canon_file, dev, ino) = validate_contained_regular_file(
                        approved_root,
                        &parent_item.root_path,
                        &raw_file_path,
                        declared_size,
                    )?;

                    if !seen_file_paths.insert(canon_file.clone())
                        || !seen_inodes.insert((dev, ino))
                    {
                        return Err(MonarrError::Policy(
                            "duplicate media file mapping in snapshot".into(),
                        ));
                    }
                    if let Some(owner) = existing_inodes.get(&(dev, ino)) {
                        if owner != &parent_item.id {
                            return Err(MonarrError::Policy(
                                "media file inode belongs to a different catalog item".into(),
                            ));
                        }
                    }

                    if let Some(mf_obj) = row.get_mut("movieFile").and_then(Value::as_object_mut) {
                        mf_obj.insert(
                            "path".to_string(),
                            Value::String(canon_file.to_string_lossy().to_string()),
                        );
                    }
                }

                self.media
                    .ingest_v3_arr_rules(
                        &src,
                        media_kind,
                        &tag_map,
                        &Value::Array(quality_profiles),
                        &Value::Array(quality_definitions),
                        &Value::Array(custom_formats),
                        &Value::Array(delay_profiles),
                        &Value::Array(release_profiles),
                        &naming_cfg,
                        &blocklist,
                    )
                    .await?;
                self.db.upsert_catalog_items_batch(&synced_items).await?;
                self.media
                    .sync_radarr_movies_deep(
                        &src,
                        &tag_map,
                        &norm_parent_rows,
                        &synced_items,
                        &collections,
                        &exclusions,
                    )
                    .await?;
            }
            ArrSourceKind::Prowlarr => unreachable!(),
        }

        Ok(synced_items.len())
    }
}

fn synthetic_arr_source(kind: ArrSourceKind) -> ArrSourceConfig {
    let (id, name, app_kind) = match kind {
        ArrSourceKind::Sonarr => ("sonarr", "Sonarr", ArrAppKind::Sonarr),
        ArrSourceKind::Radarr => ("radarr", "Radarr", ArrAppKind::Radarr),
        ArrSourceKind::Prowlarr => unreachable!(),
    };
    ArrSourceConfig {
        id: id.to_string(),
        name: name.to_string(),
        kind: app_kind,
        url: String::new(),
        api_key: SecretString::new(""),
        enabled: false,
        sync_indexers: false,
        sync_library: false,
    }
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn validate_approved_root(root: &Path, label: &str) -> Result<PathBuf> {
    if root.as_os_str().is_empty() {
        return Err(MonarrError::Policy(format!("{label} cannot be empty")));
    }
    if !root.is_absolute() {
        return Err(MonarrError::Policy(format!("{label} must be absolute")));
    }
    if has_parent_dir(root) {
        return Err(MonarrError::Policy(format!(
            "{label} cannot contain parent traversal"
        )));
    }
    if root.parent().is_none() {
        return Err(MonarrError::Policy(format!(
            "{label} cannot be filesystem root"
        )));
    }
    if is_restricted_catalog_path(root) {
        return Err(MonarrError::Policy(format!("{label} is restricted")));
    }
    let meta = std::fs::symlink_metadata(root)
        .map_err(|_| MonarrError::Policy(format!("{label} directory unavailable")))?;
    if meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(format!("{label} symlink rejected")));
    }
    if !meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "{label} must be a regular directory"
        )));
    }
    let canon = std::fs::canonicalize(root)
        .map_err(|_| MonarrError::Policy(format!("{label} directory unavailable")))?;
    if canon.parent().is_none() || is_restricted_catalog_path(&canon) {
        return Err(MonarrError::Policy(format!("{label} is not allowed")));
    }
    Ok(canon)
}

fn validate_contained_dir(
    approved_root: &Path,
    raw_path: &Path,
    allow_root_itself: bool,
) -> Result<PathBuf> {
    if raw_path.as_os_str().is_empty() || !raw_path.is_absolute() || has_parent_dir(raw_path) {
        return Err(MonarrError::Policy(
            "directory path must be explicit, absolute, and traversal-free".into(),
        ));
    }
    if is_restricted_catalog_path(raw_path) {
        return Err(MonarrError::Policy(
            "restricted directory path rejected".into(),
        ));
    }

    let mut existing = raw_path.to_path_buf();
    let mut tail = Vec::new();
    while std::fs::symlink_metadata(&existing).is_err() {
        let Some(name) = existing.file_name().map(|s| s.to_os_string()) else {
            return Err(MonarrError::Policy("path outside approved root".into()));
        };
        tail.push(name);
        if !existing.pop() {
            return Err(MonarrError::Policy("path outside approved root".into()));
        }
    }

    // Walk up existing components until canonical path reaches approved_root, rejecting symlinks.
    let mut walk = existing.clone();
    loop {
        let canon_walk = std::fs::canonicalize(&walk)
            .map_err(|_| MonarrError::Policy("directory path unavailable".into()))?;
        if canon_walk == approved_root {
            break;
        }
        let meta = std::fs::symlink_metadata(&walk)
            .map_err(|_| MonarrError::Policy("directory path unavailable".into()))?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy("symlinked directory rejected".into()));
        }
        if !meta.is_dir() {
            return Err(MonarrError::Policy("expected regular directory".into()));
        }
        if !walk.pop() {
            return Err(MonarrError::Policy("path outside approved root".into()));
        }
    }

    let mut canon = std::fs::canonicalize(&existing)
        .map_err(|_| MonarrError::Policy("directory path unavailable".into()))?;
    for seg in tail.into_iter().rev() {
        canon.push(seg);
    }
    if !canon.starts_with(approved_root) || (!allow_root_itself && canon == approved_root) {
        return Err(MonarrError::Policy("path outside approved root".into()));
    }
    if is_restricted_catalog_path(&canon) {
        return Err(MonarrError::Policy(
            "restricted directory path rejected".into(),
        ));
    }
    Ok(canon)
}

fn resolve_row_file_path(row: &Value, parent_canon_dir: &Path) -> Result<PathBuf> {
    if let Some(p) = row
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(PathBuf::from(p));
    }
    if let Some(rel) = row
        .get("relativePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() || has_parent_dir(rel_path) {
            return Err(MonarrError::Policy(
                "relativePath must be relative without parent traversal".into(),
            ));
        }
        return Ok(parent_canon_dir.join(rel_path));
    }
    Err(MonarrError::Parse(
        "media file entry requires path or relativePath".into(),
    ))
}

fn validate_contained_regular_file(
    approved_root: &Path,
    item_canon_dir: &Path,
    raw_file_path: &Path,
    declared_size: u64,
) -> Result<(PathBuf, u64, u64)> {
    if declared_size == 0 {
        return Err(MonarrError::Policy(
            "media file declared size must be positive".into(),
        ));
    }
    if raw_file_path.as_os_str().is_empty()
        || !raw_file_path.is_absolute()
        || has_parent_dir(raw_file_path)
    {
        return Err(MonarrError::Policy(
            "media file path must be explicit, absolute, and traversal-free".into(),
        ));
    }
    if is_restricted_catalog_path(raw_file_path) {
        return Err(MonarrError::Policy(
            "restricted media file path rejected".into(),
        ));
    }

    let leaf_meta = std::fs::symlink_metadata(raw_file_path)
        .map_err(|_| MonarrError::Policy("referenced media file is missing".into()))?;
    if leaf_meta.file_type().is_symlink() {
        return Err(MonarrError::Policy("media file symlink rejected".into()));
    }
    if !leaf_meta.is_file() {
        return Err(MonarrError::Policy(
            "referenced media file must be a regular file".into(),
        ));
    }

    let mut cur = raw_file_path.to_path_buf();
    let mut reached_parent = false;
    while cur.pop() {
        let canon_cur = std::fs::canonicalize(&cur)
            .map_err(|_| MonarrError::Policy("media file parent unavailable".into()))?;
        if canon_cur == item_canon_dir {
            reached_parent = true;
            break;
        }
        let meta = std::fs::symlink_metadata(&cur)
            .map_err(|_| MonarrError::Policy("media file parent unavailable".into()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(MonarrError::Policy(
                "media file parent symlink or non-directory rejected".into(),
            ));
        }
    }
    if !reached_parent {
        return Err(MonarrError::Policy(
            "media file outside parent catalog item directory".into(),
        ));
    }

    let canon_file = std::fs::canonicalize(raw_file_path)
        .map_err(|_| MonarrError::Policy("referenced media file unavailable".into()))?;
    if !canon_file.starts_with(approved_root)
        || !canon_file.starts_with(item_canon_dir)
        || canon_file == item_canon_dir
    {
        return Err(MonarrError::Policy(
            "media file outside approved root".into(),
        ));
    }

    let id = StorageEngine::inspect_file(&canon_file)?;
    if id.ino == 0 || id.size_bytes != declared_size {
        return Err(MonarrError::Policy(
            "media file size mismatch against declared snapshot size".into(),
        ));
    }
    Ok((canon_file, id.dev, id.ino))
}

fn parse_positive_size(val: Option<&Value>, label: &str) -> Result<u64> {
    val.and_then(Value::as_u64)
        .filter(|&sz| sz > 0)
        .ok_or_else(|| MonarrError::Parse(format!("{label} requires positive integer size")))
}

fn require_object_array(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<Value>> {
    let arr = obj
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| MonarrError::Parse(format!("snapshot requires '{key}' array")))?;
    if arr.iter().any(|v| !v.is_object()) {
        return Err(MonarrError::Parse(format!(
            "'{key}' elements must be JSON objects"
        )));
    }
    Ok(arr.clone())
}

fn optional_object_array(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<Value>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            if arr.iter().any(|v| !v.is_object()) {
                return Err(MonarrError::Parse(format!(
                    "'{key}' elements must be JSON objects"
                )));
            }
            Ok(arr.clone())
        }
        Some(_) => Err(MonarrError::Parse(format!("'{key}' must be a JSON array"))),
    }
}

fn optional_object(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Value> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(v) if v.is_object() => Ok(v.clone()),
        Some(_) => Err(MonarrError::Parse(format!("'{key}' must be a JSON object"))),
    }
}

fn optional_blocklist_object(obj: &serde_json::Map<String, Value>) -> Result<Value> {
    let Some(bl) = obj.get("blocklist").filter(|v| !v.is_null()) else {
        return Ok(Value::Null);
    };
    let Some(bl_obj) = bl.as_object() else {
        return Err(MonarrError::Parse(
            "'blocklist' must be a JSON object containing 'records'".into(),
        ));
    };
    let records = bl_obj
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MonarrError::Parse("'blocklist' object must contain 'records' array".into())
        })?;
    if records.iter().any(|v| !v.is_object()) {
        return Err(MonarrError::Parse(
            "'blocklist.records' elements must be JSON objects".into(),
        ));
    }
    check_unique_positive_ids(records, "blocklist.records")?;
    for rec in records {
        if super::is_restricted_or_path_alias_row(rec) {
            return Err(MonarrError::Policy(
                "restricted blocklist record rejected".into(),
            ));
        }
    }
    Ok(bl.clone())
}

fn check_unique_positive_ids(rows: &[Value], label: &str) -> Result<()> {
    let mut seen = HashSet::new();
    for row in rows {
        let Some(id) = row.get("id").and_then(Value::as_u64).filter(|&id| id > 0) else {
            return Err(MonarrError::Parse(format!(
                "{label} entry requires positive integer id"
            )));
        };
        if !seen.insert(id) {
            return Err(MonarrError::Policy(format!("duplicate id {id} in {label}")));
        }
    }
    Ok(())
}

fn parse_tag_map(tags: &[Value]) -> Result<HashMap<u64, String>> {
    let mut map = HashMap::with_capacity(tags.len());
    for tag in tags {
        let id = tag
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("tag requires positive integer id".into()))?;
        let label = tag
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("tag requires non-empty label".into()))?;
        if map.insert(id, label.to_string()).is_some() {
            return Err(MonarrError::Policy(format!("duplicate tag id {id}")));
        }
    }
    Ok(map)
}

fn parse_profile_names(profiles: &[Value]) -> Result<HashMap<u64, String>> {
    let mut map = HashMap::with_capacity(profiles.len());
    for qp in profiles {
        let id = qp
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                MonarrError::Parse("qualityprofile requires positive integer id".into())
            })?;
        let name = qp
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("qualityprofile requires non-empty name".into()))?;
        if map.insert(id, name.to_string()).is_some() {
            return Err(MonarrError::Policy(format!(
                "duplicate qualityprofile id {id}"
            )));
        }
    }
    Ok(map)
}

fn validate_radarr_collections_and_exclusions(
    approved_root: &Path,
    collections: &[Value],
    exclusions: &[Value],
) -> Result<()> {
    let mut seen_cols = HashSet::new();
    for c in collections {
        if super::is_restricted_or_path_alias_row(c) {
            return Err(MonarrError::Policy(
                "restricted collection row rejected".into(),
            ));
        }
        let tmdb_id = c
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("collection requires positive tmdbId".into()))?;
        if !seen_cols.insert(tmdb_id) {
            return Err(MonarrError::Policy(format!(
                "duplicate collection tmdbId {tmdb_id}"
            )));
        }
        if let Some(rf) = c
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_contained_dir(approved_root, Path::new(rf), true)?;
        }
    }

    let mut seen_excl = HashSet::new();
    for ex in exclusions {
        if super::is_restricted_or_path_alias_row(ex) {
            return Err(MonarrError::Policy(
                "restricted exclusion row rejected".into(),
            ));
        }
        let tmdb_id = ex
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("exclusion requires positive tmdbId".into()))?;
        if !seen_excl.insert(tmdb_id) {
            return Err(MonarrError::Policy(format!(
                "duplicate exclusion tmdbId {tmdb_id}"
            )));
        }
    }
    Ok(())
}

fn is_credential_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("passkey")
        || lower.contains("token")
        || lower.contains("cookie")
        || lower.contains("secret")
        || lower.contains("credential")
}

fn has_non_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    }
}

fn reject_unsecured_urls_and_credentials(val: &Value) -> Result<()> {
    match val {
        Value::Object(map) => {
            if map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(is_credential_key)
                && map.get("value").is_some_and(has_non_empty_value)
            {
                return Err(MonarrError::Policy(
                    "snapshot contains disallowed credential field".into(),
                ));
            }
            for (k, v) in map {
                if is_credential_key(k) && has_non_empty_value(v) {
                    return Err(MonarrError::Policy(
                        "snapshot contains disallowed credential field".into(),
                    ));
                }
                reject_unsecured_urls_and_credentials(v)?;
            }
        }
        Value::Array(arr) => {
            for item in arr {
                reject_unsecured_urls_and_credentials(item)?;
            }
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("http://") {
                return Err(MonarrError::Policy(
                    "unsecured http URL rejected in snapshot".into(),
                ));
            }
            if lower.starts_with("https://") {
                let parsed = monarr_kernel::validate_http_url_with_policy(
                    trimmed,
                    IpScopePolicy::PublicOnly,
                )
                .map_err(|_| MonarrError::Policy("unsafe URL rejected in snapshot".into()))?;
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(MonarrError::Policy(
                        "URL credentials rejected in snapshot".into(),
                    ));
                }
                for (k, _) in parsed.query_pairs() {
                    if is_credential_key(&k) {
                        return Err(MonarrError::Policy(
                            "URL credential query parameter rejected in snapshot".into(),
                        ));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn write_json(dir: &Path, name: &str, val: &Value) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, serde_json::to_vec(val).unwrap()).unwrap();
        p
    }

    #[tokio::test]
    async fn video_review_ingests_sonarr_and_radarr_graphs_and_preserves_replay_choices() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        let movie_dir = movie_root.join("Arrival (2016)");
        std::fs::create_dir_all(&season_dir).unwrap();
        std::fs::create_dir_all(&movie_dir).unwrap();

        let ep_path = season_dir.join("Severance - S01E01.mkv");
        let mv_path = movie_dir.join("Arrival (2016).mkv");
        std::fs::write(&ep_path, b"severance-episode-bytes").unwrap();
        std::fs::write(&mv_path, b"arrival-movie-bytes").unwrap();
        let ep_id = StorageEngine::inspect_file(&ep_path).unwrap();
        let mv_id = StorageEngine::inspect_file(&mv_path).unwrap();

        let sonarr_snap = write_json(
            dir.path(),
            "sonarr_v3.json",
            &json!({
                "tag": [{ "id": 1, "label": "sci-fi" }],
                "qualityprofile": [{ "id": 10, "name": "HD-1080p", "upgradeAllowed": true, "cutoff": 7, "items": [] }],
                "qualitydefinition": [{ "id": 7, "title": "Bluray-1080p", "minSize": 0.0, "maxSize": 100.0, "preferredSize": 90.0 }],
                "customformat": [{ "id": 2, "name": "x265", "includeCustomFormatWhenRenaming": false, "specifications": [] }],
                "delayprofile": [{ "id": 3, "order": 1, "enableUsenet": true, "enableTorrent": true, "preferredProtocol": "torrent", "usenetDelay": 0, "torrentDelay": 0, "tags": [] }],
                "releaseprofile": [{ "id": 4, "name": "RP", "enabled": true, "required": [], "ignored": [], "tags": [] }],
                "naming": { "renameEpisodes": true, "standardEpisodeFormat": "{Series Title} - S{season:00}E{episode:00}" },
                "blocklist": { "records": [{ "id": 5, "sourceTitle": "Bad.Release.S01E01", "protocol": "torrent" }] },
                "series": [{
                    "id": 1,
                    "title": "Severance",
                    "year": 2022,
                    "tvdbId": 371980,
                    "imdbId": "tt11280740",
                    "qualityProfileId": 10,
                    "monitored": true,
                    "path": show_dir.to_string_lossy(),
                    "rootFolderPath": tv_root.to_string_lossy(),
                    "seasons": [{ "seasonNumber": 1, "monitored": true }],
                    "images": [{ "coverType": "poster", "remoteUrl": "https://image.tmdb.org/t/p/original/sev.jpg" }]
                }],
                "episode": [{
                    "id": 100,
                    "seriesId": 1,
                    "seasonNumber": 1,
                    "episodeNumber": 1,
                    "title": "Good News About Hell",
                    "monitored": true,
                    "hasFile": true,
                    "episodeFileId": 200
                }],
                "episodefile": [{
                    "id": 200,
                    "seriesId": 1,
                    "path": ep_path.to_string_lossy(),
                    "size": ep_id.size_bytes,
                    "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                }]
            }),
        );

        let radarr_snap = write_json(
            dir.path(),
            "radarr_v3.json",
            &json!({
                "tag": [{ "id": 2, "label": "uhd" }],
                "qualityprofile": [{ "id": 20, "name": "UHD-2160p", "upgradeAllowed": true, "cutoff": 19, "items": [] }],
                "movie": [{
                    "id": 11,
                    "title": "Arrival",
                    "year": 2016,
                    "tmdbId": 329865,
                    "imdbId": "tt2543164",
                    "qualityProfileId": 20,
                    "monitored": true,
                    "hasFile": true,
                    "path": movie_dir.to_string_lossy(),
                    "rootFolderPath": movie_root.to_string_lossy(),
                    "tags": [2],
                    "movieFile": {
                        "id": 300,
                        "path": mv_path.to_string_lossy(),
                        "size": mv_id.size_bytes,
                        "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                    }
                }],
                "collection": [{ "tmdbId": 422837, "title": "Arrival Collection", "monitored": true, "rootFolderPath": movie_root.to_string_lossy() }],
                "exclusions": [{ "tmdbId": 999001, "movieTitle": "Excluded Film", "movieYear": 2020 }]
            }),
        );

        let review = VideoSnapshotReview::open(Some(&tv_root), Some(&movie_root)).unwrap();
        assert_eq!(
            review
                .ingest(ArrSourceKind::Sonarr, &sonarr_snap)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            review
                .ingest(ArrSourceKind::Radarr, &radarr_snap)
                .await
                .unwrap(),
            1
        );

        let tv_items = review
            .db()
            .list_catalog_items(Some(MediaKind::Tv))
            .await
            .unwrap();
        assert_eq!(tv_items.len(), 1);
        let mut tv_item = tv_items[0].clone();
        assert_eq!(tv_item.quality_profile, "HD-1080p");

        let tv_files = review
            .db()
            .list_media_files(Some(tv_item.id.clone()))
            .await
            .unwrap();
        assert_eq!(tv_files.len(), 1);
        assert_eq!((tv_files[0].dev, tv_files[0].ino), (ep_id.dev, ep_id.ino));

        let mv_items = review
            .db()
            .list_catalog_items(Some(MediaKind::Movie))
            .await
            .unwrap();
        assert_eq!(mv_items.len(), 1);
        let mv_files = review
            .db()
            .list_media_files(Some(mv_items[0].id.clone()))
            .await
            .unwrap();
        assert_eq!(mv_files.len(), 1);
        assert_eq!((mv_files[0].dev, mv_files[0].ino), (mv_id.dev, mv_id.ino));

        // Manual choices on item and episode node survive identical replay without duplicates.
        tv_item.monitored = false;
        tv_item.quality_profile = "manual-profile".to_string();
        review.db().upsert_catalog_item(&tv_item).await.unwrap();
        let mut nodes = review.db().list_catalog_nodes(&tv_item.id).await.unwrap();
        for n in &mut nodes {
            n.monitored = false;
        }
        review
            .db()
            .upsert_catalog_nodes_batch(&nodes)
            .await
            .unwrap();

        assert_eq!(
            review
                .ingest(ArrSourceKind::Sonarr, &sonarr_snap)
                .await
                .unwrap(),
            1
        );
        let replayed_tv = review
            .db()
            .list_catalog_items(Some(MediaKind::Tv))
            .await
            .unwrap();
        assert_eq!(replayed_tv.len(), 1);
        assert!(!replayed_tv[0].monitored);
        assert_eq!(replayed_tv[0].quality_profile, "manual-profile");
        let replayed_nodes = review.db().list_catalog_nodes(&tv_item.id).await.unwrap();
        assert!(replayed_nodes.iter().all(|n| !n.monitored));
        assert_eq!(
            review
                .db()
                .list_media_files(Some(tv_item.id))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn video_review_rejects_invalid_roots_and_kinds() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root).unwrap();

        assert!(VideoSnapshotReview::open(Some(Path::new("")), None).is_err());
        assert!(VideoSnapshotReview::open(Some(Path::new("relative/tv")), None).is_err());
        assert!(VideoSnapshotReview::open(Some(Path::new("/")), None).is_err());
        assert!(VideoSnapshotReview::open(Some(&dir.path().join("adult")), None).is_err());
        assert!(VideoSnapshotReview::open(Some(&dir.path().join("missing")), None).is_err());

        #[cfg(unix)]
        {
            let link_root = dir.path().join("tv_link");
            std::os::unix::fs::symlink(&tv_root, &link_root).unwrap();
            assert!(VideoSnapshotReview::open(Some(&link_root), None).is_err());
        }

        let review = VideoSnapshotReview::open(Some(&tv_root), None).unwrap();
        let radarr_snap = write_json(dir.path(), "radarr.json", &json!({ "movie": [] }));
        let sonarr_snap = write_json(dir.path(), "sonarr.json", &json!({ "series": [] }));

        assert!(review
            .ingest(ArrSourceKind::Prowlarr, &sonarr_snap)
            .await
            .is_err());
        assert!(review
            .ingest(ArrSourceKind::Radarr, &radarr_snap)
            .await
            .is_err());
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &radarr_snap)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn video_review_rejects_escape_symlinks_bad_sizes_false_has_file_leaks_and_urls() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let outside = dir.path().join("outside");
        let s1_dir = tv_root.join("ShowOne");
        let s2_dir = tv_root.join("ShowTwo");
        std::fs::create_dir_all(&s1_dir).unwrap();
        std::fs::create_dir_all(&s2_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let ep1 = s1_dir.join("S01E01.mkv");
        let ep2 = s2_dir.join("S01E01.mkv");
        let out_file = outside.join("Secret.mkv");
        std::fs::write(&ep1, b"ep1-payload").unwrap();
        std::fs::write(&ep2, b"ep2-payload").unwrap();
        std::fs::write(&out_file, b"outside-payload").unwrap();
        let ep1_sz = std::fs::metadata(&ep1).unwrap().len();
        let ep2_sz = std::fs::metadata(&ep2).unwrap().len();

        let review = VideoSnapshotReview::open(Some(&tv_root), None).unwrap();

        // Missing file
        let missing_snap = write_json(
            dir.path(),
            "missing.json",
            &json!({
                "series": [{ "id": 1, "title": "ShowOne", "path": s1_dir.to_string_lossy() }],
                "episodefile": [{ "id": 10, "seriesId": 1, "path": s1_dir.join("Nope.mkv").to_string_lossy(), "size": 10 }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &missing_snap)
            .await
            .is_err());

        // Malformed/mismatched size
        let bad_size_snap = write_json(
            dir.path(),
            "bad_size.json",
            &json!({
                "series": [{ "id": 1, "title": "ShowOne", "path": s1_dir.to_string_lossy() }],
                "episodefile": [{ "id": 10, "seriesId": 1, "path": ep1.to_string_lossy(), "size": ep1_sz + 1 }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &bad_size_snap)
            .await
            .is_err());

        // False hasFile
        let false_has_file = write_json(
            dir.path(),
            "false_has_file.json",
            &json!({
                "series": [{ "id": 1, "title": "ShowOne", "path": s1_dir.to_string_lossy() }],
                "episode": [{ "id": 5, "seriesId": 1, "seasonNumber": 1, "episodeNumber": 1, "hasFile": true }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &false_has_file)
            .await
            .is_err());

        // Cross-series leak (episode in series 1 pointing to episodefile in series 2)
        let cross_series = write_json(
            dir.path(),
            "cross_series.json",
            &json!({
                "series": [
                    { "id": 1, "title": "ShowOne", "tvdbId": 111, "path": s1_dir.to_string_lossy() },
                    { "id": 2, "title": "ShowTwo", "tvdbId": 222, "path": s2_dir.to_string_lossy() }
                ],
                "episodefile": [{ "id": 20, "seriesId": 2, "path": ep2.to_string_lossy(), "size": ep2_sz }],
                "episode": [{ "id": 5, "seriesId": 1, "seasonNumber": 1, "episodeNumber": 1, "hasFile": true, "episodeFileId": 20 }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &cross_series)
            .await
            .is_err());

        // Restricted row
        let restricted = write_json(
            dir.path(),
            "restricted.json",
            &json!({
                "series": [{ "id": 1, "title": "Hidden", "adult": true, "path": s1_dir.to_string_lossy() }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &restricted)
            .await
            .is_err());

        // Unsecured URL & credential
        let unsafe_url = write_json(
            dir.path(),
            "unsafe_url.json",
            &json!({
                "series": [{
                    "id": 1,
                    "title": "ShowOne",
                    "path": s1_dir.to_string_lossy(),
                    "images": [{ "coverType": "poster", "remoteUrl": "http://127.0.0.1:8989/poster.jpg" }]
                }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &unsafe_url)
            .await
            .is_err());

        let cred_snap = write_json(
            dir.path(),
            "cred.json",
            &json!({
                "apiKey": "leaked-key",
                "series": []
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &cred_snap)
            .await
            .is_err());

        // Traversal & symlink escape
        let traversal = write_json(
            dir.path(),
            "traversal.json",
            &json!({
                "series": [{ "id": 1, "title": "ShowOne", "path": s1_dir.to_string_lossy() }],
                "episodefile": [{ "id": 10, "seriesId": 1, "relativePath": "../../outside/Secret.mkv", "size": 15 }]
            }),
        );
        assert!(review
            .ingest(ArrSourceKind::Sonarr, &traversal)
            .await
            .is_err());

        #[cfg(unix)]
        {
            let link_ep = s1_dir.join("Linked.mkv");
            std::os::unix::fs::symlink(&out_file, &link_ep).unwrap();
            let sym_snap = write_json(
                dir.path(),
                "symlink.json",
                &json!({
                    "series": [{ "id": 1, "title": "ShowOne", "path": s1_dir.to_string_lossy() }],
                    "episodefile": [{ "id": 10, "seriesId": 1, "path": link_ep.to_string_lossy(), "size": 15 }]
                }),
            );
            assert!(review
                .ingest(ArrSourceKind::Sonarr, &sym_snap)
                .await
                .is_err());
        }
    }
}
