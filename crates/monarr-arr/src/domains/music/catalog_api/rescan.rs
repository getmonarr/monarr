use super::super::MusicCatalogModule;
use super::validated_artist_folder;
use monarr_core::{CatalogItem, MediaKind, MonarrError, Result};
use monarr_db::{CatalogCoverage, Database, MediaFileDetailsRow, MediaFileEntry};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

const MAX_WALK_DEPTH: usize = 32;
const MAX_WALK_ENTRIES: usize = 50_000;
const MAX_SIDECAR_ART_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SIDECAR_TEXT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SIDECAR_FILES: usize = 5_000;

fn sidecar_size_cap(path: &Path) -> Option<u64> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)?;
    if matches!(
        file_name.as_str(),
        ".ds_store" | "thumbs.db" | "desktop.ini" | "._."
    ) || file_name.starts_with("._")
    {
        return Some(MAX_SIDECAR_TEXT_BYTES);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)?;

    if stem.is_empty() {
        return None;
    }

    match ext.as_str() {
        "lrc" | "cue" | "log" | "nfo" | "m3u" | "m3u8" | "sfv" | "md5" | "sha1" | "sha256"
        | "txt" | "accurip" => Some(MAX_SIDECAR_TEXT_BYTES),
        "pdf" => Some(MAX_SIDECAR_ART_BYTES),
        "jpg" | "jpeg" | "png" | "webp" => {
            if matches!(
                stem.as_str(),
                "cover"
                    | "folder"
                    | "front"
                    | "back"
                    | "albumart"
                    | "artist"
                    | "fanart"
                    | "banner"
                    | "thumb"
                    | "disc"
                    | "booklet"
                    | "inlay"
            ) || stem.starts_with("cover-")
                || stem.starts_with("cover_")
                || stem.starts_with("front-")
                || stem.starts_with("back-")
                || stem.starts_with("disc")
                || stem.starts_with("cd")
            {
                Some(MAX_SIDECAR_ART_BYTES)
            } else {
                None
            }
        }
        _ => None,
    }
}

struct WalkedFile {
    path: PathBuf,
    canon_path: PathBuf,
    size_bytes: u64,
    dev: u64,
    ino: u64,
}

struct WalkOutcome {
    canon_folder: PathBuf,
    files: Vec<WalkedFile>,
}

fn validate_expected_folder_shape(expected_folder: &Path) -> Result<()> {
    if expected_folder.as_os_str().is_empty() || !expected_folder.is_absolute() {
        return Err(MonarrError::Policy(
            "expected artist folder must be an absolute path".to_string(),
        ));
    }
    if expected_folder
        .to_string_lossy()
        .chars()
        .any(|c| c.is_control())
    {
        return Err(MonarrError::Policy(
            "expected artist folder contains control characters".to_string(),
        ));
    }
    if expected_folder
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(MonarrError::Policy(
            "expected artist folder contains dot or traversal component".to_string(),
        ));
    }
    Ok(())
}

fn validate_music_owner(item: &CatalogItem, expected_folder: &Path) -> Result<(String, PathBuf)> {
    if item.kind != MediaKind::Music {
        return Err(MonarrError::Policy(format!(
            "catalog item '{}' is '{}', expected music",
            item.id,
            item.kind.as_str()
        )));
    }
    if item.title.trim().is_empty() {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' missing artist title",
            item.id
        )));
    }
    let safe_title = validated_artist_folder(item)?;
    let projected_folder = item.root_path.join(&safe_title);
    if expected_folder != projected_folder {
        return Err(MonarrError::Policy(
            "rescan folder does not match projected artist folder".to_string(),
        ));
    }
    Ok((safe_title, projected_folder))
}

fn file_identity(meta: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

fn walk_artist_folder_blocking(
    root_path: &Path,
    projected_folder: &Path,
    safe_title: &str,
) -> Result<WalkOutcome> {
    let root_meta = std::fs::symlink_metadata(root_path).map_err(|_| {
        MonarrError::Policy("artist root folder is missing or offline; review required".to_string())
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(MonarrError::Policy(
            "artist root folder is not a real directory; review required".to_string(),
        ));
    }

    let folder_meta = std::fs::symlink_metadata(projected_folder).map_err(|_| {
        MonarrError::Policy("artist folder is missing or offline; review required".to_string())
    })?;
    if folder_meta.file_type().is_symlink() || !folder_meta.is_dir() {
        return Err(MonarrError::Policy(
            "artist folder is not a real directory; review required".to_string(),
        ));
    }

    let canon_root = std::fs::canonicalize(root_path).map_err(|_| {
        MonarrError::Policy(
            "artist root folder canonicalization failed; review required".to_string(),
        )
    })?;
    let canon_folder = std::fs::canonicalize(projected_folder).map_err(|_| {
        MonarrError::Policy("artist folder canonicalization failed; review required".to_string())
    })?;

    if !canon_folder.starts_with(&canon_root)
        || canon_folder == canon_root
        || canon_folder != canon_root.join(safe_title)
    {
        return Err(MonarrError::Policy(
            "artist folder fails root containment verification; review required".to_string(),
        ));
    }

    let mut files = Vec::new();
    let mut stack = vec![(projected_folder.to_path_buf(), 0usize)];
    let mut entry_count = 0usize;

    while let Some((dir, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|_| {
            MonarrError::Policy(
                "failed to read artist folder directory; review required".to_string(),
            )
        })?;

        for entry_res in entries {
            entry_count += 1;
            if entry_count > MAX_WALK_ENTRIES {
                return Err(MonarrError::Policy(
                    "artist folder entry limit exceeded; review required".to_string(),
                ));
            }

            let entry = entry_res.map_err(|_| {
                MonarrError::Policy(
                    "failed to inspect artist folder entry; review required".to_string(),
                )
            })?;
            let path = entry.path();
            if path.to_string_lossy().chars().any(|c| c.is_control()) {
                return Err(MonarrError::Policy(
                    "unsafe path control character in artist folder; review required".to_string(),
                ));
            }

            let meta = std::fs::symlink_metadata(&path).map_err(|_| {
                MonarrError::Policy(
                    "failed to stat artist folder entry; review required".to_string(),
                )
            })?;
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(
                    "symlink encountered in artist folder; review required".to_string(),
                ));
            }

            let canon_path = std::fs::canonicalize(&path).map_err(|_| {
                MonarrError::Policy(
                    "failed to canonicalize artist folder entry; review required".to_string(),
                )
            })?;
            if !canon_path.starts_with(&canon_folder) {
                return Err(MonarrError::Policy(
                    "entry escapes artist folder; review required".to_string(),
                ));
            }

            if meta.is_dir() {
                if depth + 1 > MAX_WALK_DEPTH {
                    return Err(MonarrError::Policy(
                        "artist folder depth limit exceeded; review required".to_string(),
                    ));
                }
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                let (dev, ino) = file_identity(&meta);
                files.push(WalkedFile {
                    path,
                    canon_path,
                    size_bytes: meta.len(),
                    dev,
                    ino,
                });
            } else {
                return Err(MonarrError::Policy(
                    "unsupported filesystem entry in artist folder; review required".to_string(),
                ));
            }
        }
    }

    Ok(WalkOutcome {
        canon_folder,
        files,
    })
}

/// Rescan one existing music artist's projected folder on disk, verifying tracked
/// file identities against active database records and track obligations without
/// importing unknown files or mutating media.
pub async fn rescan_artist_folder(
    db: &Database,
    item_id: &str,
    expected_folder: &Path,
) -> Result<Value> {
    let trimmed_id = item_id.trim();
    if trimmed_id.is_empty() || trimmed_id != item_id {
        return Err(MonarrError::Policy(
            "artist catalog item id must be non-empty".to_string(),
        ));
    }
    validate_expected_folder_shape(expected_folder)?;

    let item = db
        .get_catalog_item(trimmed_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{trimmed_id}' not found")))?;
    let (safe_title, projected_folder) = validate_music_owner(&item, expected_folder)?;

    let root_path = item.root_path.clone();
    let walk_folder = projected_folder.clone();
    let walk_title = safe_title.clone();
    let walk = tokio::task::spawn_blocking(move || {
        walk_artist_folder_blocking(&root_path, &walk_folder, &walk_title)
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("artist folder rescan task failed: {e}")))??;

    let active_files = db.list_media_files(Some(item.id.clone())).await?;
    let details = db.list_media_file_details_for_item(&item.id).await?;
    let file_ids: Vec<String> = details.iter().map(|d| d.media_file_id.clone()).collect();
    let verified_files = db.verified_media_files(&file_ids).await?;

    let mut active_by_canon: HashMap<PathBuf, &MediaFileEntry> = HashMap::new();
    for file in &active_files {
        if file.catalog_item_id != item.id {
            return Err(MonarrError::Policy(
                "cross-item media file ownership mismatch; review required".to_string(),
            ));
        }
        if !file.path.is_absolute()
            || file.path.components().any(|c| c == Component::ParentDir)
            || !file.path.starts_with(&item.root_path)
        {
            return Err(MonarrError::Policy(
                "cross-root media file detected; review required".to_string(),
            ));
        }
        if file.path.starts_with(&projected_folder) {
            if let Ok(meta) = std::fs::symlink_metadata(&file.path) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(MonarrError::Policy(
                        "tracked media path is not a regular file; review required".to_string(),
                    ));
                }
                let canon = std::fs::canonicalize(&file.path).map_err(|_| {
                    MonarrError::Policy(
                        "tracked media path canonicalization failed; review required".to_string(),
                    )
                })?;
                if !canon.starts_with(&walk.canon_folder) {
                    return Err(MonarrError::Policy(
                        "tracked media path escapes artist folder; review required".to_string(),
                    ));
                }
                if active_by_canon.insert(canon, file).is_some() {
                    return Err(MonarrError::Policy(
                        "duplicate active media file path detected; review required".to_string(),
                    ));
                }
            }
        }
    }

    let mut scanned: u64 = 0;
    let mut sidecar_count: usize = 0;
    for wf in &walk.files {
        let Some(active) = active_by_canon.get(&wf.canon_path) else {
            if CatalogCoverage::accepts(MediaKind::Music, &wf.path) {
                return Err(MonarrError::Policy(
                    "untracked audio file in artist folder; review required".to_string(),
                ));
            }
            if let Some(max_bytes) = sidecar_size_cap(&wf.path) {
                if wf.size_bytes > max_bytes {
                    return Err(MonarrError::Policy(
                        "oversized sidecar file in artist folder; review required".to_string(),
                    ));
                }
                sidecar_count += 1;
                if sidecar_count > MAX_SIDECAR_FILES {
                    return Err(MonarrError::Policy(
                        "artist folder sidecar file limit exceeded; review required".to_string(),
                    ));
                }
                continue;
            }
            return Err(MonarrError::Policy(
                "unsupported untracked file in artist folder; review required".to_string(),
            ));
        };

        if !CatalogCoverage::accepts(MediaKind::Music, &wf.path) {
            return Err(MonarrError::Policy(
                "unsupported tracked file in artist folder; review required".to_string(),
            ));
        }
        if active.size_bytes == 0 || wf.size_bytes != active.size_bytes {
            return Err(MonarrError::Policy(
                "tracked file size mismatch; review required".to_string(),
            ));
        }
        #[cfg(unix)]
        if (wf.dev, wf.ino) != (active.dev, active.ino) {
            return Err(MonarrError::Policy(
                "tracked file identity changed; review required".to_string(),
            ));
        }

        scanned += 1;
    }

    // Recheck fresh owner state before completing.
    let fresh_item = db
        .get_catalog_item(trimmed_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{trimmed_id}' not found")))?;
    let (_, fresh_projected) = validate_music_owner(&fresh_item, expected_folder)?;
    if fresh_item.root_path != item.root_path || fresh_projected != projected_folder {
        return Err(MonarrError::Policy(
            "artist folder ownership changed during rescan".to_string(),
        ));
    }

    let inspection = MusicCatalogModule::new(db.clone())
        .inspect_artist(&fresh_item.id)
        .await?;
    let covered_nodes: HashSet<&str> = inspection
        .covered_node_ids
        .iter()
        .map(String::as_str)
        .collect();

    let mut details_by_file_id: HashMap<&str, Vec<&MediaFileDetailsRow>> = HashMap::new();
    for detail in &details {
        details_by_file_id
            .entry(detail.media_file_id.as_str())
            .or_default()
            .push(detail);
    }

    let mut verified: u64 = 0;
    for wf in &walk.files {
        let Some(active) = active_by_canon.get(&wf.canon_path) else {
            continue;
        };
        if !verified_files.contains_key(&active.id) {
            continue;
        }
        let has_covered_obligation =
            details_by_file_id
                .get(active.id.as_str())
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.node_ids
                            .iter()
                            .any(|nid| covered_nodes.contains(nid.as_str()))
                    })
                });
        if has_covered_obligation {
            verified += 1;
        }
    }

    let missing_tracks = inspection.missing_node_ids.len() as u64;

    Ok(json!({
        "scanned": scanned,
        "verified": verified,
        "missingTracks": missing_tracks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{CatalogNode, CatalogNodeKind, NodeStatus};
    use std::fs;

    fn make_artist(id: &str, root: &Path) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Music,
            title: "Test Artist".to_string(),
            year: Some(2024),
            external_id: Some("musicbrainz_artist:mb-artist-1".to_string()),
            monitored: true,
            quality_profile: "lossless".to_string(),
            root_path: root.to_path_buf(),
            status: "wanted".to_string(),
            metadata_json: json!({
                "foreign_artist_id": "mb-artist-1",
                "source_artist_id": 42,
            }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_track_nodes(artist_id: &str) -> Vec<CatalogNode> {
        let now = Utc::now();
        let album = CatalogNode {
            id: "alb-1".to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Album,
            index_number: None,
            secondary_index: None,
            title: "Album".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "foreign_album_id": "mb-alb-1" }),
            created_at: now,
            updated_at: now,
        };
        let edition = CatalogNode {
            id: "ed-1".to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some("alb-1".to_string()),
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: "Standard".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "foreign_release_id": "mb-rel-1" }),
            created_at: now,
            updated_at: now,
        };
        let t1 = CatalogNode {
            id: "trk-1".to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some("ed-1".to_string()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Track 1".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({
                "edition_id": "ed-1",
                "foreign_track_id": "mb-trk-1",
                "recording_id": "mb-rec-1",
            }),
            created_at: now,
            updated_at: now,
        };
        let t2 = CatalogNode {
            id: "trk-2".to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some("ed-1".to_string()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Track 2".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "edition_id": "ed-1",
                "foreign_track_id": "mb-trk-2",
                "recording_id": "mb-rec-2",
            }),
            created_at: now,
            updated_at: now,
        };
        vec![album, edition, t1, t2]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rescan_artist_folder_verifies_already_tracked_files_and_projects_missing_tracks(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music-root");
        let artist_folder = root.join("Test Artist");
        let album_dir = artist_folder.join("Album");
        fs::create_dir_all(&album_dir)?;

        let db = Database::open_in_memory()?;
        let artist = make_artist("art-rescan-1", &root);
        db.upsert_catalog_item(&artist).await?;
        db.upsert_catalog_nodes_batch(&make_track_nodes(&artist.id))
            .await?;

        let track1_path = album_dir.join("01.flac");
        fs::write(&track1_path, b"valid-flac-bytes")?;
        let file1 = MediaFileEntry::discovered(
            &artist.id,
            track1_path.clone(),
            &fs::metadata(&track1_path)?,
        );
        db.register_verified_media(std::slice::from_ref(&artist), vec![file1.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: file1.id,
            node_ids: vec!["trk-1".to_string()],
            quality_json: json!({ "quality": { "name": "FLAC" } }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-1".to_string()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: Utc::now(),
        })
        .await?;

        let result = rescan_artist_folder(&db, &artist.id, &artist_folder).await?;
        assert_eq!(
            result,
            json!({
                "scanned": 1,
                "verified": 1,
                "missingTracks": 1,
            })
        );

        // Wrong expected folder is rejected via Policy.
        let wrong_folder = root.join("Other Artist");
        let err = rescan_artist_folder(&db, &artist.id, &wrong_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rescan_artist_folder_holds_untracked_audio_replacement_and_symlink_via_policy(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music-root");
        let outside = dir.path().join("outside");
        let artist_folder = root.join("Test Artist");
        let album_dir = artist_folder.join("Album");
        fs::create_dir_all(&album_dir)?;
        fs::create_dir_all(&outside)?;

        let db = Database::open_in_memory()?;
        let artist = make_artist("art-rescan-hold", &root);
        db.upsert_catalog_item(&artist).await?;
        db.upsert_catalog_nodes_batch(&make_track_nodes(&artist.id))
            .await?;

        let track1_path = album_dir.join("01.flac");
        fs::write(&track1_path, b"original-flac-bytes")?;
        let file1 = MediaFileEntry::discovered(
            &artist.id,
            track1_path.clone(),
            &fs::metadata(&track1_path)?,
        );
        db.register_verified_media(std::slice::from_ref(&artist), vec![file1.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: file1.id,
            node_ids: vec!["trk-1".to_string()],
            quality_json: json!({ "quality": { "name": "FLAC" } }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-1".to_string()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: Utc::now(),
        })
        .await?;

        // 1. Untracked audio file must be held via Policy.
        let untracked_path = album_dir.join("02.flac");
        fs::write(&untracked_path, b"untracked-audio")?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        fs::remove_file(&untracked_path)?;

        // 2. Symlink inside artist folder must be held via Policy.
        let link_path = album_dir.join("escape-link");
        std::os::unix::fs::symlink(&outside, &link_path)?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        fs::remove_file(&link_path)?;

        // Removing the untracked file and symlink restores a clean rescan.
        let clean = rescan_artist_folder(&db, &artist.id, &artist_folder).await?;
        assert_eq!(
            clean,
            json!({
                "scanned": 1,
                "verified": 1,
                "missingTracks": 1,
            })
        );

        // 3. Replaced bytes on tracked file must be held via Policy.
        fs::write(&track1_path, b"tampered-longer-flac-bytes")?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rescan_artist_folder_tolerates_bounded_regular_sidecars_and_holds_oversized_or_symlink_sidecar(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music-root");
        let outside = dir.path().join("outside");
        let artist_folder = root.join("Test Artist");
        let album_dir = artist_folder.join("Album");
        fs::create_dir_all(&album_dir)?;
        fs::create_dir_all(&outside)?;

        let db = Database::open_in_memory()?;
        let artist = make_artist("art-rescan-sidecar", &root);
        db.upsert_catalog_item(&artist).await?;
        db.upsert_catalog_nodes_batch(&make_track_nodes(&artist.id))
            .await?;

        let track1_path = album_dir.join("01.flac");
        fs::write(&track1_path, b"valid-flac-bytes")?;
        let file1 = MediaFileEntry::discovered(
            &artist.id,
            track1_path.clone(),
            &fs::metadata(&track1_path)?,
        );
        db.register_verified_media(std::slice::from_ref(&artist), vec![file1.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: file1.id,
            node_ids: vec!["trk-1".to_string()],
            quality_json: json!({ "quality": { "name": "FLAC" } }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-1".to_string()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: Utc::now(),
        })
        .await?;

        // Positive: regular recognized art and music sidecars amid tracked files are tolerated
        // without being counted as scanned or verified tracks.
        let cover_path = album_dir.join("cover.jpg");
        let folder_path = artist_folder.join("folder.jpg");
        let lrc_path = album_dir.join("01.lrc");
        let cue_path = album_dir.join("Album.cue");
        fs::write(&cover_path, b"cover-art-bytes")?;
        fs::write(&folder_path, b"folder-art-bytes")?;
        fs::write(&lrc_path, b"[00:01.00]Lyrics")?;
        fs::write(&cue_path, b"FILE \"01.flac\" WAVE")?;

        let result = rescan_artist_folder(&db, &artist.id, &artist_folder).await?;
        assert_eq!(
            result,
            json!({
                "scanned": 1,
                "verified": 1,
                "missingTracks": 1,
            })
        );

        // Negative: arbitrary non-art image or stray file is held via Policy.
        let stray_img = album_dir.join("snapshot.jpg");
        fs::write(&stray_img, b"arbitrary-image")?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        fs::remove_file(&stray_img)?;

        // Negative: oversized art sidecar is held via Policy.
        fs::File::create(&cover_path)?.set_len(MAX_SIDECAR_ART_BYTES + 1)?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        fs::write(&cover_path, b"cover-art-bytes")?;

        // Negative: oversized text sidecar is held via Policy.
        fs::File::create(&cue_path)?.set_len(MAX_SIDECAR_TEXT_BYTES + 1)?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        fs::remove_file(&cue_path)?;

        // Negative: symlinked sidecar is held via Policy.
        let outside_cover = outside.join("cover.jpg");
        fs::write(&outside_cover, b"outside-cover")?;
        fs::remove_file(&cover_path)?;
        std::os::unix::fs::symlink(&outside_cover, &cover_path)?;
        let err = rescan_artist_folder(&db, &artist.id, &artist_folder)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");

        Ok(())
    }
}
