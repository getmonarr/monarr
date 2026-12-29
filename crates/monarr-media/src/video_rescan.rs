use crate::{
    has_parent_dir_component, is_restricted_catalog_path, normalize_lexical_path,
    normalize_path_key, read_dir_entries_sorted, resolve_path_for_containment,
    should_skip_dir_name, MediaManager,
};
use chrono::Utc;
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::RadarrDomain;
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{SonarrDomain, SonarrSeriesMeta};
use monarr_core::{is_media_path, CatalogItem, MediaKind, MonarrError, Result};
#[cfg(feature = "tv")]
use monarr_core::{CatalogNode, CatalogNodeKind, ExternalIdScheme, NodeStatus};
use monarr_db::rusqlite::params;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_db::MediaFileDetailsRow;
use monarr_db::MediaFileEntry;
#[cfg(feature = "tv")]
use monarr_db::SceneMappingRow;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_scoring::canonical_title_matches;
use monarr_scoring::is_sample_filename;
#[cfg(feature = "tv")]
use monarr_scoring::parse_episode_title;
#[cfg(feature = "movies")]
use monarr_scoring::parse_movie_title;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
struct ExistingPathRow {
    id: String,
    catalog_item_id: String,
    size_bytes: u64,
    dev: u64,
    ino: u64,
    superseded: i64,
    has_revision: bool,
}

#[derive(Debug, Clone)]
struct ScannedFile {
    path: PathBuf,
    meta: std::fs::Metadata,
}

#[derive(Debug, Clone)]
enum DiscoveredCandidate {
    /// Regular non-symlink video file ready for classification.
    Regular(ScannedFile),
    /// Symlink, zero-byte, or non-regular entry at a media-like path.
    Held,
}

#[derive(Debug, Clone)]
#[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(dead_code))]
struct AdmittedNewFile {
    entry: MediaFileEntry,
    #[cfg_attr(not(feature = "tv"), allow(dead_code))]
    node_ids: Vec<String>,
    quality_json: Value,
    release_group: Option<String>,
    edition: Option<String>,
    languages_json: Value,
    scene_name: String,
}

fn is_excluded_tv_subdir(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "extras"
            | "featurettes"
            | "trailers"
            | "behind the scenes"
            | "deleted scenes"
            | "samples"
            | "sample"
            | "subs"
            | "subtitles"
    )
}

fn is_video_candidate_name(path: &Path) -> bool {
    let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if fname.starts_with('.') {
        return false;
    }
    if !is_media_path(path) {
        return false;
    }
    if is_sample_filename(path, None) || crate::is_trailer_extra_path(path) {
        return false;
    }
    true
}

#[cfg(feature = "tv")]
fn compute_rescan_tv_item_status(
    nodes: &[CatalogNode],
    series_monitored: bool,
    now: chrono::DateTime<Utc>,
) -> &'static str {
    let episodes: Vec<&CatalogNode> = nodes
        .iter()
        .filter(|n| n.node_kind == CatalogNodeKind::Episode)
        .collect();
    if episodes.is_empty() {
        return "available";
    }
    let status = SonarrDomain::compute_tv_item_status(nodes, series_monitored, now);
    if status != "partial" {
        return status;
    }
    let has_aired_monitored = episodes
        .iter()
        .any(|e| e.monitored && e.air_or_release_at.is_some_and(|dt| dt <= now));
    if has_aired_monitored {
        return status;
    }
    let all_non_future_monitored_available = episodes
        .iter()
        .filter(|e| e.monitored && e.air_or_release_at.is_none_or(|dt| dt <= now))
        .all(|e| matches!(e.status, NodeStatus::Available | NodeStatus::Upgradeable));
    if all_non_future_monitored_available {
        "available"
    } else {
        "partial"
    }
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn extract_alt_titles(item: &CatalogItem) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["alternative_titles", "alternate_titles"] {
        if let Some(arr) = item.metadata_json.get(key).and_then(Value::as_array) {
            for val in arr {
                if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(s.to_string());
                }
            }
        }
    }
    out
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn build_details_row(
    media_file_id: String,
    cand: &AdmittedNewFile,
    now: chrono::DateTime<Utc>,
) -> MediaFileDetailsRow {
    MediaFileDetailsRow {
        media_file_id,
        node_ids: cand.node_ids.clone(),
        quality_json: cand.quality_json.clone(),
        custom_formats_json: json!([]),
        release_group: cand.release_group.clone(),
        scene_name: Some(cand.scene_name.clone()),
        edition: cand.edition.clone(),
        languages_json: cand.languages_json.clone(),
        original_file_path: Some(cand.entry.path.to_string_lossy().into_owned()),
        updated_at: now,
    }
}

#[cfg(feature = "tv")]
type TvRescanContext = (
    Vec<CatalogNode>,
    Vec<SceneMappingRow>,
    bool,
    HashSet<String>,
);

#[cfg(any(feature = "tv", feature = "movies"))]
#[allow(clippy::too_many_arguments)]
fn classify_video_candidate(
    db_item: &CatalogItem,
    path: PathBuf,
    meta: &std::fs::Metadata,
    alt_titles: &[String],
    #[cfg(feature = "movies")] movie_count_ok: bool,
    #[cfg(feature = "tv")] tv_context: Option<&TvRescanContext>,
    #[cfg(feature = "tv")] claimed_tv_nodes_in_scan: &mut HashSet<String>,
) -> Option<AdmittedNewFile> {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    match db_item.kind {
        #[cfg(feature = "movies")]
        MediaKind::Movie => {
            let parsed = parse_movie_title(&fname);
            let title_ok = !parsed.clean_title.is_empty()
                && canonical_title_matches(&parsed.clean_title, &db_item.title, alt_titles);
            let year_ok = match (db_item.year, parsed.year) {
                (Some(ya), Some(yb)) => ya == yb,
                _ => true,
            };
            if !title_ok || !year_ok || !movie_count_ok {
                return None;
            }
            let mut entry = MediaFileEntry::discovered(&db_item.id, path, meta);
            entry.quality_label = parsed.quality.quality.title().to_string();
            Some(AdmittedNewFile {
                entry,
                node_ids: Vec::new(),
                quality_json: json!(parsed.quality),
                release_group: parsed.release_group,
                edition: parsed.edition,
                languages_json: json!(parsed.languages),
                scene_name: fname,
            })
        }
        #[cfg(feature = "tv")]
        MediaKind::Tv => {
            let parsed = parse_episode_title(&fname);
            let title_ok = parsed.clean_series_title.is_empty()
                || canonical_title_matches(&parsed.clean_series_title, &db_item.title, alt_titles);
            if !title_ok {
                return None;
            }
            let (nodes, scene_mappings, use_scene, covered_nodes) = tv_context?;
            let ep_ids =
                SonarrDomain::resolve_file_to_episodes(&parsed, nodes, scene_mappings, *use_scene);
            if ep_ids.is_empty()
                || ep_ids
                    .iter()
                    .any(|id| covered_nodes.contains(id) || claimed_tv_nodes_in_scan.contains(id))
            {
                return None;
            }
            claimed_tv_nodes_in_scan.extend(ep_ids.iter().cloned());
            let mut entry = MediaFileEntry::discovered(&db_item.id, path, meta);
            entry.quality_label = parsed.quality.quality.title().to_string();
            Some(AdmittedNewFile {
                entry,
                node_ids: ep_ids,
                quality_json: json!(parsed.quality),
                release_group: parsed.release_group,
                edition: None,
                languages_json: json!(parsed.languages),
                scene_name: fname,
            })
        }
        _ => None,
    }
}

fn match_configured_root_sync(item_root: &Path, configured_roots: &[PathBuf]) -> Option<PathBuf> {
    let norm_item = normalize_lexical_path(item_root);
    let resolved_item = resolve_path_for_containment(&norm_item);

    let mut best: Option<(usize, PathBuf)> = None;
    for root in configured_roots {
        let norm_root = normalize_lexical_path(root);
        let resolved_root = resolve_path_for_containment(&norm_root);
        if norm_item.starts_with(&norm_root) && resolved_item.starts_with(&resolved_root) {
            let depth = resolved_root.components().count();
            if best.as_ref().is_none_or(|(d, _)| depth > *d) {
                best = Some((depth, norm_root));
            }
        }
    }
    best.map(|(_, r)| r)
}

fn verify_no_symlink_under_root_sync(root: &Path, target: &Path) -> Result<bool> {
    let norm_root = normalize_lexical_path(root);
    let norm_target = normalize_lexical_path(target);
    let Ok(rel) = norm_target.strip_prefix(&norm_root) else {
        return Err(MonarrError::Policy(
            "target directory escapes configured media root".into(),
        ));
    };

    let mut cur = norm_root.clone();
    for comp in rel.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => cur.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(MonarrError::Policy(
                    "invalid path component in owned directory".into(),
                ));
            }
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Policy(
                        "symlink encountered in owned media directory path".into(),
                    ));
                }
                if !meta.is_dir() {
                    return Err(MonarrError::Policy(
                        "owned media path component is not a directory".into(),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) => {
                return Err(MonarrError::Storage(format!(
                    "failed to inspect owned media directory: {err}"
                )));
            }
        }
    }

    let canon_root = std::fs::canonicalize(&norm_root)
        .map_err(|e| MonarrError::Storage(format!("configured media root unavailable: {e}")))?;
    let canon_target = std::fs::canonicalize(&norm_target)
        .map_err(|e| MonarrError::Storage(format!("owned media directory unavailable: {e}")))?;
    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        return Err(MonarrError::Policy(
            "owned media directory must be strictly contained within configured root".into(),
        ));
    }
    Ok(true)
}

fn scan_owned_directory_sync(
    matched_root: &Path,
    owned_dir: &Path,
    kind: MediaKind,
) -> Result<Vec<DiscoveredCandidate>> {
    if !verify_no_symlink_under_root_sync(matched_root, owned_dir)? {
        return Ok(Vec::new());
    }
    if std::fs::read_dir(owned_dir).is_err() {
        return Err(MonarrError::Storage(
            "owned media directory is unreadable".into(),
        ));
    }

    let mut out = Vec::new();
    let max_depth = match kind {
        MediaKind::Movie => 0,
        MediaKind::Tv => 1,
        _ => 0,
    };
    scan_dir_bounded(owned_dir, 0, max_depth, kind, &mut out)?;
    Ok(out)
}

fn scan_dir_bounded(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    kind: MediaKind,
    out: &mut Vec<DiscoveredCandidate>,
) -> Result<()> {
    let Some(entries) = read_dir_entries_sorted(dir) else {
        return Err(MonarrError::Storage(
            "failed to read owned media directory".into(),
        ));
    };
    for (path, file_type) in entries {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if should_skip_dir_name(fname) {
            continue;
        }
        // Avoid redundant lstat syscalls when DirEntry::file_type() already tells us
        // this entry is a symlink, directory, or non-video regular file.
        if let Some(ft) = file_type {
            if ft.is_symlink() {
                if is_video_candidate_name(&path) {
                    out.push(DiscoveredCandidate::Held);
                }
                continue;
            }
            if ft.is_dir() {
                if depth < max_depth && kind == MediaKind::Tv && !is_excluded_tv_subdir(fname) {
                    scan_dir_bounded(&path, depth + 1, max_depth, kind, out)?;
                }
                continue;
            }
            if ft.is_file() && !is_video_candidate_name(&path) {
                continue;
            }
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "failed to stat media entry: {e}"
                )));
            }
        };
        if meta.file_type().is_symlink() {
            if is_video_candidate_name(&path) {
                out.push(DiscoveredCandidate::Held);
            }
            continue;
        }
        if meta.is_dir() {
            if depth < max_depth && kind == MediaKind::Tv && !is_excluded_tv_subdir(fname) {
                scan_dir_bounded(&path, depth + 1, max_depth, kind, out)?;
            }
            continue;
        }
        if !is_video_candidate_name(&path) {
            continue;
        }
        if !meta.is_file() || meta.len() == 0 {
            out.push(DiscoveredCandidate::Held);
            continue;
        }
        out.push(DiscoveredCandidate::Regular(ScannedFile { path, meta }));
    }
    Ok(())
}

fn matches_existing_identity(existing: &ExistingPathRow, meta: &std::fs::Metadata) -> bool {
    if meta.len() != existing.size_bytes || meta.len() == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (existing.dev, existing.ino) {
            return false;
        }
    }
    true
}

impl MediaManager {
    async fn resolve_owned_video_dir(
        &self,
        item: &CatalogItem,
        configured_roots: &[PathBuf],
        matched_root: &Path,
    ) -> Result<PathBuf> {
        let summaries = self.db.list_catalog_drift_summaries().await?;
        let norm_item_root = resolve_path_for_containment(&item.root_path);
        let norm_root_keys: HashSet<PathBuf> = configured_roots
            .iter()
            .map(|r| resolve_path_for_containment(r))
            .collect();

        let is_configured_root = norm_root_keys.contains(&norm_item_root);
        let is_ancestor_of_other = summaries.iter().any(|other| {
            if other.id == item.id {
                return false;
            }
            let norm_other = resolve_path_for_containment(&other.root_path);
            norm_other != norm_item_root && norm_other.starts_with(&norm_item_root)
        });

        let owned_dir = if is_configured_root || is_ancestor_of_other {
            self.derive_sole_owned_dir(item).await?
        } else {
            let conflicting = summaries.iter().any(|other| {
                if other.id == item.id {
                    return false;
                }
                let norm_other = resolve_path_for_containment(&other.root_path);
                if norm_root_keys.contains(&norm_other) {
                    return false;
                }
                norm_other == norm_item_root
                    || norm_other.starts_with(&norm_item_root)
                    || norm_item_root.starts_with(&norm_other)
            });
            if conflicting {
                return Err(MonarrError::Policy(
                    "catalog item directory conflicts with another catalog item".into(),
                ));
            }
            item.root_path.clone()
        };

        let norm_owned = resolve_path_for_containment(&owned_dir);
        if norm_root_keys.contains(&norm_owned) {
            return Err(MonarrError::Policy(
                "refusing to scan shared media root directly".into(),
            ));
        }
        let norm_matched = resolve_path_for_containment(matched_root);
        if !norm_owned.starts_with(&norm_matched) || norm_owned == norm_matched {
            return Err(MonarrError::Policy(
                "derived owned directory is outside configured media root".into(),
            ));
        }
        if has_parent_dir_component(&owned_dir) || is_restricted_catalog_path(&owned_dir) {
            return Err(MonarrError::Policy(
                "derived owned directory failed safety validation".into(),
            ));
        }

        let owned_conflict = summaries.iter().any(|other| {
            if other.id == item.id {
                return false;
            }
            let norm_other = resolve_path_for_containment(&other.root_path);
            if norm_root_keys.contains(&norm_other) {
                return false;
            }
            norm_other == norm_owned
                || norm_other.starts_with(&norm_owned)
                || norm_owned.starts_with(&norm_other)
        });
        if owned_conflict {
            return Err(MonarrError::Policy(
                "derived owned directory conflicts with another catalog item".into(),
            ));
        }

        Ok(owned_dir)
    }

    async fn derive_sole_owned_dir(&self, item: &CatalogItem) -> Result<PathBuf> {
        let existing_files = self.db.list_media_files(Some(item.id.clone())).await?;
        let norm_base = normalize_lexical_path(&item.root_path);
        let mut derived_from_files: Option<PathBuf> = None;

        for f in &existing_files {
            let norm_f = normalize_lexical_path(&f.path);
            let Ok(rel) = norm_f.strip_prefix(&norm_base) else {
                continue;
            };
            let Some(Component::Normal(first_seg)) = rel.components().next() else {
                continue;
            };
            // A file placed directly in the shared root has no owned subdirectory.
            if rel.components().count() < 2 {
                return Err(MonarrError::Policy(
                    "media file resides directly in shared media root".into(),
                ));
            }
            let cand = item.root_path.join(first_seg);
            match &derived_from_files {
                None => derived_from_files = Some(cand),
                Some(prev) if prev == &cand => {}
                Some(_) => {
                    return Err(MonarrError::Policy(
                        "ambiguous owned directories across existing media files".into(),
                    ));
                }
            }
        }
        if let Some(dir) = derived_from_files {
            return Ok(dir);
        }

        match item.kind {
            #[cfg(feature = "movies")]
            MediaKind::Movie => {
                let naming = self.load_radarr_naming().await;
                let planned = RadarrDomain::plan_radarr_import_path_with_mediainfo(
                    item,
                    Path::new("movie.mkv"),
                    &naming,
                    &item.title,
                    &[],
                    None,
                );
                let dir = planned.parent().map(Path::to_path_buf).ok_or_else(|| {
                    MonarrError::Policy("unable to derive movie directory".into())
                })?;
                if normalize_lexical_path(&dir) == norm_base {
                    return Err(MonarrError::Policy(
                        "planned movie directory equals shared root".into(),
                    ));
                }
                Ok(dir)
            }
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                let naming = self.load_sonarr_naming().await;
                let meta = SonarrSeriesMeta::from_catalog_item(item);
                let planned = crate::sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
                    item,
                    &[],
                    Path::new("episode.mkv"),
                    &naming,
                    &format!("{} - S01E01.mkv", item.title),
                    &[],
                    None,
                );
                let series_dir = if meta.season_folder {
                    planned.parent().and_then(Path::parent)
                } else {
                    planned.parent()
                }
                .map(Path::to_path_buf)
                .ok_or_else(|| MonarrError::Policy("unable to derive series directory".into()))?;
                if normalize_lexical_path(&series_dir) == norm_base {
                    return Err(MonarrError::Policy(
                        "planned series directory equals shared root".into(),
                    ));
                }
                Ok(series_dir)
            }
            _ => Err(MonarrError::Policy(
                "unsupported media kind for video rescan".into(),
            )),
        }
    }

    async fn load_existing_rows_for_paths(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<String, ExistingPathRow>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let path_strs: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.db
            .with_conn(move |conn| {
                let mut map = HashMap::with_capacity(path_strs.len());
                for chunk in path_strs.chunks(100) {
                    let placeholders = (1..=chunk.len())
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    let sql = format!(
                        "SELECT f.id, f.catalog_item_id, f.path, f.size_bytes, f.dev, f.ino, f.superseded,
                                EXISTS(SELECT 1 FROM media_file_revisions r WHERE r.media_file_id = f.id)
                         FROM media_files f
                         WHERE f.path IN ({placeholders})"
                    );
                    let mut stmt = conn
                        .prepare_cached(&sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(
                            monarr_db::rusqlite::params_from_iter(chunk.iter()),
                            |r| {
                                Ok((
                                    r.get::<_, String>(2)?,
                                    ExistingPathRow {
                                        id: r.get(0)?,
                                        catalog_item_id: r.get(1)?,
                                        size_bytes: r.get::<_, i64>(3)?.max(0) as u64,
                                        dev: r.get::<_, i64>(4)?.max(0) as u64,
                                        ino: r.get::<_, i64>(5)?.max(0) as u64,
                                        superseded: r.get(6)?,
                                        has_revision: r.get::<_, i64>(7)? != 0,
                                    },
                                ))
                            },
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in rows {
                        let (path_s, entry) =
                            row.map_err(|e| MonarrError::Database(e.to_string()))?;
                        map.insert(path_s, entry);
                    }
                }
                Ok(map)
            })
            .await
    }

    async fn validate_rescan_ownership(
        &self,
        item: &CatalogItem,
    ) -> Result<(CatalogItem, PathBuf, PathBuf)> {
        let db_item = self.db.get_catalog_item(&item.id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("catalog item '{}' not found", item.id))
        })?;
        if db_item.kind != item.kind
            || normalize_path_key(&db_item.root_path) != normalize_path_key(&item.root_path)
        {
            return Err(MonarrError::Policy(
                "catalog item identity or root_path does not match stored item".into(),
            ));
        }

        if !self.failed_search_root_available(&db_item).await {
            return Err(MonarrError::Storage(
                "configured media root is unavailable".into(),
            ));
        }

        let mut configured_roots = self.configured_media_roots(db_item.kind);
        if let Ok(default_root) = self.default_root_for(db_item.kind) {
            configured_roots.push(default_root);
        }
        configured_roots.retain(|r| {
            !r.as_os_str().is_empty()
                && !has_parent_dir_component(r)
                && !is_restricted_catalog_path(r)
        });

        let item_root_for_match = db_item.root_path.clone();
        let roots_for_match = configured_roots.clone();
        let matched_root = tokio::task::spawn_blocking(move || {
            match_configured_root_sync(&item_root_for_match, &roots_for_match)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("root match task failed: {e}")))?
        .ok_or_else(|| {
            MonarrError::Storage("item root_path is not under an available configured root".into())
        })?;

        let owned_dir = self
            .resolve_owned_video_dir(&db_item, &configured_roots, &matched_root)
            .await?;

        Ok((db_item, matched_root, owned_dir))
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn reconcile_status_updates(
        &self,
        item_id: &str,
        node_ids_to_available: &[String],
        next_item_status: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        if node_ids_to_available.is_empty() && next_item_status.is_none() {
            return Ok(());
        }
        let item_id = item_id.to_string();
        let node_ids = node_ids_to_available.to_vec();
        let next_status = next_item_status.map(str::to_string);
        let now_rfc = now.to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn.transaction().map_err(db_err)?;
                if !node_ids.is_empty() {
                    let mut stmt = tx
                        .prepare_cached(
                            "UPDATE catalog_nodes
                             SET status = 'available', updated_at = ?1
                             WHERE id = ?2
                               AND catalog_item_id = ?3
                               AND status NOT IN ('available', 'upgradeable')",
                        )
                        .map_err(db_err)?;
                    for node_id in &node_ids {
                        stmt.execute(params![now_rfc, node_id, item_id])
                            .map_err(db_err)?;
                    }
                }
                if let Some(status) = next_status {
                    tx.execute(
                        "UPDATE catalog_items
                         SET status = ?1, updated_at = ?2
                         WHERE id = ?3
                           AND status != ?1
                           AND NOT monarr_restricted_kind(kind)
                           AND (?1 != 'available'
                                OR EXISTS (SELECT 1 FROM media_files a
                                           WHERE a.catalog_item_id = ?3 AND a.superseded = 0))",
                        params![status, now_rfc, item_id],
                    )
                    .map_err(db_err)?;
                }
                tx.commit().map_err(db_err)
            })
            .await
    }

    pub(crate) async fn rescan_video_item(
        &self,
        item: &CatalogItem,
        preview: bool,
    ) -> Result<Value> {
        if item.id.trim().is_empty() {
            return Err(MonarrError::Parse("catalog item id cannot be empty".into()));
        }
        match item.kind {
            MediaKind::Tv => {
                if !cfg!(feature = "tv") {
                    return Err(MonarrError::Policy(
                        "TV rescan requires the tv feature".into(),
                    ));
                }
            }
            MediaKind::Movie => {
                if !cfg!(feature = "movies") {
                    return Err(MonarrError::Policy(
                        "movie rescan requires the movies feature".into(),
                    ));
                }
            }
            other => {
                return Err(MonarrError::Policy(format!(
                    "rescan_video_item only supports TV and Movie items, got {other:?}"
                )));
            }
        }

        if item.root_path.as_os_str().is_empty()
            || !item.root_path.is_absolute()
            || has_parent_dir_component(&item.root_path)
            || is_restricted_catalog_path(&item.root_path)
        {
            return Err(MonarrError::Policy(
                "invalid or restricted catalog item root_path".into(),
            ));
        }

        let (mut db_item, matched_root, owned_dir) = self.validate_rescan_ownership(item).await?;

        let kind = db_item.kind;
        let scan_root = matched_root.clone();
        let scan_dir = owned_dir.clone();
        let candidates = tokio::task::spawn_blocking(move || {
            scan_owned_directory_sync(&scan_root, &scan_dir, kind)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("video rescan task failed: {e}")))??;

        let mut scanned: u64 = 0;
        let mut held: u64 = 0;
        let mut unchanged: u64 = 0;
        let mut regular_files = Vec::new();
        for cand in candidates {
            scanned += 1;
            match cand {
                DiscoveredCandidate::Held => held += 1,
                DiscoveredCandidate::Regular(file) => regular_files.push(file),
            }
        }

        if regular_files.is_empty() {
            return Ok(json!({
                "preview": preview,
                "scanned": scanned,
                "added": 0u64,
                "unchanged": 0u64,
                "held": held,
            }));
        }

        let _guard = if preview {
            None
        } else {
            let guard = self.completion_lock.lock().await;
            let (fresh_item, _fresh_root, fresh_owned_dir) =
                self.validate_rescan_ownership(item).await?;
            if normalize_path_key(&fresh_owned_dir) != normalize_path_key(&owned_dir) {
                return Err(MonarrError::Policy(
                    "owned media directory changed during rescan".into(),
                ));
            }
            db_item = fresh_item;
            Some(guard)
        };

        let pending_pub = self.db.discovery_publication_paths().await?;
        let candidate_paths: Vec<PathBuf> = regular_files.iter().map(|f| f.path.clone()).collect();
        let existing_by_path = self.load_existing_rows_for_paths(&candidate_paths).await?;

        #[cfg(any(feature = "tv", feature = "movies"))]
        let active_item_files = self.db.list_media_files(Some(db_item.id.clone())).await?;
        #[cfg(feature = "movies")]
        let active_movie_file_count = active_item_files.len();
        #[cfg(any(feature = "tv", feature = "movies"))]
        let alt_titles = extract_alt_titles(&db_item);
        #[cfg(any(feature = "tv", feature = "movies"))]
        let item_details = self
            .db
            .list_media_file_details_for_item(&db_item.id)
            .await?;
        #[cfg(any(feature = "tv", feature = "movies"))]
        let detailed_file_ids: HashSet<String> = item_details
            .iter()
            .map(|d| d.media_file_id.clone())
            .collect();

        #[cfg(feature = "tv")]
        let tv_context = if db_item.kind == MediaKind::Tv {
            let nodes = self.db.list_catalog_nodes(&db_item.id).await?;
            let meta = SonarrSeriesMeta::from_catalog_item(&db_item);
            let tvdb_id = match meta.tvdb_id {
                Some(id) => Some(id),
                None => self
                    .db
                    .list_external_ids(&db_item.id)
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
            let mut covered_node_ids: HashSet<String> = HashSet::new();
            let active_ids: HashSet<&str> =
                active_item_files.iter().map(|f| f.id.as_str()).collect();
            for d in &item_details {
                if active_ids.contains(d.media_file_id.as_str()) {
                    covered_node_ids.extend(d.node_ids.iter().cloned());
                }
            }
            Some((
                nodes,
                scene_mappings,
                meta.use_scene_numbering,
                covered_node_ids,
            ))
        } else {
            None
        };

        let mut changed_entries: Vec<MediaFileEntry> = Vec::new();
        let mut new_candidates: Vec<AdmittedNewFile> = Vec::new();
        #[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(unused_mut))]
        let mut reconcile_candidates: HashMap<PathBuf, (String, AdmittedNewFile)> = HashMap::new();
        #[cfg(feature = "tv")]
        let mut claimed_tv_nodes_in_scan: HashSet<String> = HashSet::new();

        for ScannedFile { path, meta } in regular_files {
            if pending_pub.contains(&path) {
                held += 1;
                continue;
            }
            let path_key = path.to_string_lossy();
            if let Some(existing) = existing_by_path.get(path_key.as_ref()) {
                if existing.catalog_item_id != db_item.id || existing.superseded != 0 {
                    held += 1;
                    continue;
                }
                if !matches_existing_identity(existing, &meta) {
                    if preview {
                        held += 1;
                    } else {
                        changed_entries.push(MediaFileEntry::discovered(&db_item.id, path, &meta));
                    }
                } else if preview {
                    unchanged += 1;
                } else {
                    // Re-pass unchanged active files to register_discovered_media so
                    // same-size byte rewrites are still caught by revision digests.
                    changed_entries.push(MediaFileEntry::discovered(
                        &db_item.id,
                        path.clone(),
                        &meta,
                    ));
                    #[cfg(any(feature = "tv", feature = "movies"))]
                    if existing.has_revision && !detailed_file_ids.contains(&existing.id) {
                        if let Some(cand) = classify_video_candidate(
                            &db_item,
                            path.clone(),
                            &meta,
                            &alt_titles,
                            #[cfg(feature = "movies")]
                            (active_movie_file_count == 1),
                            #[cfg(feature = "tv")]
                            tv_context.as_ref(),
                            #[cfg(feature = "tv")]
                            &mut claimed_tv_nodes_in_scan,
                        ) {
                            reconcile_candidates.insert(path, (existing.id.clone(), cand));
                        }
                    }
                }
                continue;
            }

            #[cfg(any(feature = "tv", feature = "movies"))]
            if let Some(cand) = classify_video_candidate(
                &db_item,
                path,
                &meta,
                &alt_titles,
                #[cfg(feature = "movies")]
                (active_movie_file_count == 0),
                #[cfg(feature = "tv")]
                tv_context.as_ref(),
                #[cfg(feature = "tv")]
                &mut claimed_tv_nodes_in_scan,
            ) {
                new_candidates.push(cand);
            } else {
                held += 1;
            }
            #[cfg(not(any(feature = "tv", feature = "movies")))]
            {
                let _ = (path, meta);
                held += 1;
            }
        }

        // For movies, multiple competing new files in one directory are ambiguous.
        if db_item.kind == MediaKind::Movie && new_candidates.len() > 1 {
            held += new_candidates.len() as u64;
            new_candidates.clear();
        }

        if preview {
            let added = new_candidates.len() as u64;
            return Ok(json!({
                "preview": true,
                "scanned": scanned,
                "added": added,
                "unchanged": unchanged,
                "held": held,
            }));
        }

        let new_paths: HashSet<PathBuf> = new_candidates
            .iter()
            .map(|c| c.entry.path.clone())
            .collect();
        let mut to_register: Vec<MediaFileEntry> =
            Vec::with_capacity(changed_entries.len() + new_candidates.len());
        to_register.extend(changed_entries.iter().cloned());
        to_register.extend(new_candidates.iter().map(|c| c.entry.clone()));

        if !to_register.is_empty() {
            self.db
                .register_discovered_media(&[], to_register.clone())
                .await?;
        }

        let registered_paths: Vec<PathBuf> = to_register.iter().map(|e| e.path.clone()).collect();
        let post_by_path = self.load_existing_rows_for_paths(&registered_paths).await?;

        #[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(unused_mut))]
        let mut admitted_for_nodes: Vec<(String, AdmittedNewFile)> = Vec::new();
        for entry in &changed_entries {
            let path_key = entry.path.to_string_lossy();
            match post_by_path.get(path_key.as_ref()) {
                Some(row) if row.catalog_item_id == db_item.id && row.superseded == 0 => {
                    unchanged += 1;
                    if let Some((expected_id, cand)) = reconcile_candidates.remove(&entry.path) {
                        if row.has_revision && row.id == expected_id {
                            admitted_for_nodes.push((row.id.clone(), cand));
                        }
                    }
                }
                _ => {
                    reconcile_candidates.remove(&entry.path);
                    held += 1;
                }
            }
        }

        let mut added: u64 = 0;
        for cand in new_candidates {
            if !new_paths.contains(&cand.entry.path) {
                continue;
            }
            let path_key = cand.entry.path.to_string_lossy();
            match post_by_path.get(path_key.as_ref()) {
                Some(row) if row.catalog_item_id == db_item.id && row.superseded == 0 => {
                    added += 1;
                    admitted_for_nodes.push((row.id.clone(), cand));
                }
                _ => {
                    held += 1;
                }
            }
        }

        #[cfg(any(feature = "tv", feature = "movies"))]
        {
            let now = Utc::now();
            if !admitted_for_nodes.is_empty() {
                let details_batch: Vec<MediaFileDetailsRow> = admitted_for_nodes
                    .iter()
                    .map(|(mf_id, cand)| build_details_row(mf_id.clone(), cand, now))
                    .collect();
                self.db
                    .upsert_media_file_details_batch(&details_batch)
                    .await?;
            }

            match db_item.kind {
                #[cfg(feature = "tv")]
                MediaKind::Tv => {
                    if !admitted_for_nodes.is_empty() || unchanged > 0 {
                        let newly_covered_node_ids: HashSet<String> = admitted_for_nodes
                            .iter()
                            .flat_map(|(_, cand)| cand.node_ids.iter().cloned())
                            .collect();
                        let (mut nodes, _, _, covered_node_ids) =
                            tv_context.expect("tv_context must exist for TV item");
                        let mut node_ids_to_available = Vec::new();
                        for n in &mut nodes {
                            let should_mark = (newly_covered_node_ids.contains(&n.id)
                                && !matches!(
                                    n.status,
                                    NodeStatus::Available | NodeStatus::Upgradeable
                                ))
                                || (covered_node_ids.contains(&n.id)
                                    && matches!(
                                        n.status,
                                        NodeStatus::Wanted
                                            | NodeStatus::Missing
                                            | NodeStatus::Snatched
                                            | NodeStatus::Downloading
                                            | NodeStatus::Importing
                                    ));
                            if should_mark {
                                n.status = NodeStatus::Available;
                                node_ids_to_available.push(n.id.clone());
                            }
                        }
                        let next_status =
                            compute_rescan_tv_item_status(&nodes, db_item.monitored, now)
                                .to_string();
                        let next_item_status =
                            (db_item.status != next_status).then_some(next_status);
                        self.reconcile_status_updates(
                            &db_item.id,
                            &node_ids_to_available,
                            next_item_status.as_deref(),
                            now,
                        )
                        .await?;
                    }
                }
                #[cfg(feature = "movies")]
                MediaKind::Movie
                    if (!admitted_for_nodes.is_empty() || unchanged > 0)
                        && db_item.status != "available" =>
                {
                    self.reconcile_status_updates(&db_item.id, &[], Some("available"), now)
                        .await?;
                }
                _ => {}
            }
        }

        Ok(json!({
            "preview": false,
            "scanned": scanned,
            "added": added,
            "unchanged": unchanged,
            "held": held,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, MediaConfig};
    use monarr_core::{EventBus, ImportMode};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use tempfile::tempdir;

    fn test_manager(tv_root: PathBuf, movie_root: PathBuf) -> (MediaManager, Database) {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = MediaConfig {
            tv_root,
            movie_root,
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        (mgr, db)
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn rescan_tv_item_admits_matched_episode_preview_and_replay() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        std::fs::create_dir_all(&season_dir)?;
        std::fs::create_dir_all(&movie_root)?;

        let ep1 = season_dir.join("Severance - S01E01.mkv");
        let ep_unknown = season_dir.join("Severance - S99E99.mkv");
        std::fs::write(&ep1, b"episode-one-payload")?;
        std::fs::write(&ep_unknown, b"unknown-episode-payload")?;

        let (mgr, db) = test_manager(tv_root, movie_root);
        let now = Utc::now();
        let series = CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&series).await?;
        let ep_node = CatalogNode {
            id: "ep-s01e01".into(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Good News About Hell".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&ep_node).await?;

        let preview = mgr.rescan_video_item(&series, true).await?;
        assert_eq!(
            preview,
            json!({
                "preview": true,
                "scanned": 2,
                "added": 1,
                "unchanged": 0,
                "held": 1,
            })
        );
        assert!(db
            .list_media_files(Some(series.id.clone()))
            .await?
            .is_empty());

        let first = mgr.rescan_video_item(&series, false).await?;
        assert_eq!(
            first,
            json!({
                "preview": false,
                "scanned": 2,
                "added": 1,
                "unchanged": 0,
                "held": 1,
            })
        );
        let files = db.list_media_files(Some(series.id.clone())).await?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, ep1);
        let nodes = db.list_catalog_nodes(&series.id).await?;
        assert_eq!(nodes[0].status, NodeStatus::Available);

        let replay = mgr.rescan_video_item(&series, false).await?;
        assert_eq!(
            replay,
            json!({
                "preview": false,
                "scanned": 2,
                "added": 0,
                "unchanged": 1,
                "held": 1,
            })
        );
        assert_eq!(db.list_media_files(Some(series.id)).await?.len(), 1);
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn rescan_tv_item_reconciles_missing_details_and_status_after_interrupted_registration(
    ) -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        std::fs::create_dir_all(&season_dir)?;
        std::fs::create_dir_all(&movie_root)?;

        let ep1 = season_dir.join("Severance - S01E01.mkv");
        std::fs::write(&ep1, b"episode-one-payload")?;

        let (mgr, db) = test_manager(tv_root, movie_root);
        let now = Utc::now();
        let series = CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&series).await?;
        let ep_node = CatalogNode {
            id: "ep-s01e01".into(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Good News About Hell".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&ep_node).await?;

        // Simulate an interrupted rescan right after register_discovered_media.
        let meta = std::fs::symlink_metadata(&ep1)?;
        let entry = MediaFileEntry::discovered(&series.id, ep1, &meta);
        db.register_discovered_media(&[], vec![entry]).await?;
        assert_eq!(db.list_media_files(Some(series.id.clone())).await?.len(), 1);
        assert!(db
            .list_media_file_details_for_item(&series.id)
            .await?
            .is_empty());

        let retry = mgr.rescan_video_item(&series, false).await?;
        assert_eq!(
            retry,
            json!({
                "preview": false,
                "scanned": 1,
                "added": 0,
                "unchanged": 1,
                "held": 0,
            })
        );
        let details = db.list_media_file_details_for_item(&series.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].node_ids, vec!["ep-s01e01".to_string()]);
        let nodes = db.list_catalog_nodes(&series.id).await?;
        assert_eq!(nodes[0].status, NodeStatus::Available);
        assert_eq!(
            db.get_catalog_item(&series.id).await?.unwrap().status,
            "available"
        );
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn rescan_tv_item_tracks_partial_then_available_for_undated_monitored_episodes(
    ) -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        std::fs::create_dir_all(&season_dir)?;
        std::fs::create_dir_all(&movie_root)?;

        let ep1 = season_dir.join("Severance - S01E01.mkv");
        std::fs::write(&ep1, b"episode-one-payload")?;

        let (mgr, db) = test_manager(tv_root, movie_root);
        let now = Utc::now();
        let series = CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&series).await?;
        for (ep_num, ep_title) in [(1, "Good News About Hell"), (2, "Half Loop")] {
            db.upsert_catalog_node(&CatalogNode {
                id: format!("ep-s01e{ep_num:02}"),
                catalog_item_id: series.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: ep_title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        mgr.rescan_video_item(&series, false).await?;
        assert_eq!(
            db.get_catalog_item(&series.id).await?.unwrap().status,
            "partial"
        );
        let nodes_after_first = db.list_catalog_nodes(&series.id).await?;
        assert_eq!(nodes_after_first[0].status, NodeStatus::Available);
        assert_eq!(nodes_after_first[1].status, NodeStatus::Wanted);
        assert!(nodes_after_first[1].monitored);

        let ep2 = season_dir.join("Severance - S01E02.mkv");
        std::fs::write(&ep2, b"episode-two-payload")?;
        mgr.rescan_video_item(&series, false).await?;
        assert_eq!(
            db.get_catalog_item(&series.id).await?.unwrap().status,
            "available"
        );
        let nodes_after_second = db.list_catalog_nodes(&series.id).await?;
        assert!(nodes_after_second
            .iter()
            .all(|n| n.status == NodeStatus::Available));
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn rescan_movie_item_sibling_safety_and_shared_root() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let arrival_dir = movie_root.join("Arrival (2016)");
        let sibling_dir = movie_root.join("Sibling Movie (2020)");
        std::fs::create_dir_all(&tv_root)?;
        std::fs::create_dir_all(&arrival_dir)?;
        std::fs::create_dir_all(&sibling_dir)?;

        let arrival_file = arrival_dir.join("Arrival (2016).mkv");
        let sibling_file = sibling_dir.join("Sibling Movie (2020).mkv");
        std::fs::write(&arrival_file, b"arrival-movie-bytes")?;
        std::fs::write(&sibling_file, b"sibling-movie-bytes")?;

        let (mgr, db) = test_manager(tv_root, movie_root.clone());
        let now = Utc::now();
        let arrival = CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tmdb:329865".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: movie_root,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let sibling = CatalogItem {
            id: "radarr:999001".into(),
            kind: MediaKind::Movie,
            title: "Sibling Movie".into(),
            year: Some(2020),
            external_id: Some("tmdb:999001".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: sibling_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_items_batch(&[arrival.clone(), sibling.clone()])
            .await?;

        let res = mgr.rescan_video_item(&arrival, false).await?;
        assert_eq!(
            res,
            json!({
                "preview": false,
                "scanned": 1,
                "added": 1,
                "unchanged": 0,
                "held": 0,
            })
        );
        let arrival_files = db.list_media_files(Some(arrival.id)).await?;
        assert_eq!(arrival_files.len(), 1);
        assert_eq!(arrival_files[0].path, arrival_file);
        assert!(db.list_media_files(Some(sibling.id)).await?.is_empty());
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn rescan_video_item_holds_changed_file_and_rejects_symlinks() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let arrival_dir = movie_root.join("Arrival (2016)");
        std::fs::create_dir_all(&tv_root)?;
        std::fs::create_dir_all(&arrival_dir)?;

        let arrival_file = arrival_dir.join("Arrival (2016).mkv");
        std::fs::write(&arrival_file, b"arrival-v1")?;

        let (mgr, db) = test_manager(tv_root, movie_root.clone());
        let now = Utc::now();
        let arrival = CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tmdb:329865".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: arrival_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&arrival).await?;

        let initial = mgr.rescan_video_item(&arrival, false).await?;
        assert_eq!(initial["added"], 1);

        // Overwrite the file on disk to trigger changed-identity hold.
        std::fs::write(&arrival_file, b"arrival-v2-different")?;

        #[cfg(unix)]
        {
            let link_path = arrival_dir.join("Arrival (2016) [WEBDL-1080p].mkv");
            std::os::unix::fs::symlink(&arrival_file, &link_path)?;
        }
        let expected_scanned = if cfg!(unix) { 2 } else { 1 };
        let expected_held = if cfg!(unix) { 2 } else { 1 };

        let preview = mgr.rescan_video_item(&arrival, true).await?;
        assert_eq!(
            preview,
            json!({
                "preview": true,
                "scanned": expected_scanned,
                "added": 0,
                "unchanged": 0,
                "held": expected_held,
            })
        );
        assert_eq!(
            db.list_media_files(Some(arrival.id.clone())).await?.len(),
            1
        );

        let applied = mgr.rescan_video_item(&arrival, false).await?;
        assert_eq!(
            applied,
            json!({
                "preview": false,
                "scanned": expected_scanned,
                "added": 0,
                "unchanged": 0,
                "held": expected_held,
            })
        );
        assert!(db.list_media_files(Some(arrival.id)).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rescan_video_item_errors_on_unavailable_root_and_invalid_target() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let missing_movie_root = dir.path().join("missing-movies");
        let show_dir = tv_root.join("Severance");
        std::fs::create_dir_all(&show_dir)?;
        // Note: `missing_movie_root` is intentionally NOT created.

        let (mgr, db) = test_manager(tv_root.clone(), missing_movie_root.clone());
        let now = Utc::now();

        let movie = CatalogItem {
            id: "radarr:1".into(),
            kind: MediaKind::Movie,
            title: "Missing Root Movie".into(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: missing_movie_root.join("Missing Root Movie (2020)"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&movie).await?;
        assert!(mgr.rescan_video_item(&movie, false).await.is_err());

        let music = CatalogItem {
            id: "lidarr:1".into(),
            kind: MediaKind::Music,
            title: "Some Album".into(),
            year: Some(2021),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&music).await?;
        assert!(mgr.rescan_video_item(&music, false).await.is_err());
        Ok(())
    }

    #[test]
    fn is_video_candidate_name_filters_samples_trailers_and_hidden_files() {
        assert!(is_video_candidate_name(Path::new(
            "/movies/Arrival (2016)/Arrival (2016).mkv"
        )));
        assert!(!is_video_candidate_name(Path::new(
            "/movies/Arrival (2016)/Arrival.2016.Sample.mkv"
        )));
        assert!(!is_video_candidate_name(Path::new(
            "/movies/Arrival (2016)/Sample/Arrival.2016.mkv"
        )));
        assert!(!is_video_candidate_name(Path::new(
            "/movies/Arrival (2016)/Arrival.2016.Trailer.mkv"
        )));
        assert!(!is_video_candidate_name(Path::new(
            "/movies/Arrival (2016)/.Arrival.2016.mkv"
        )));
        assert!(!is_video_candidate_name(Path::new(
            "/movies/Arrival (2016)/readme.txt"
        )));
    }
}
