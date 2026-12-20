use super::track_proof;
use crate::MediaManager;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, Result};
use monarr_storage::StorageEngine;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const MIN_PACK_TRACKS: usize = 2;
const MAX_PACK_TRACKS: usize = 256;

fn is_flac_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
}

fn positive_u32(val: Option<i32>, label: &str) -> Result<Option<u32>> {
    match val {
        None => Ok(None),
        Some(n) if n > 0 => Ok(Some(n as u32)),
        Some(n) => Err(MonarrError::Policy(format!(
            "invalid {label} position {n} for music pack"
        ))),
    }
}

fn meta_scalar(node: &CatalogNode, key: &str, case_insensitive: bool) -> Option<String> {
    let val = node.domain_meta.get(key)?;
    match val {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if case_insensitive {
                Some(trimmed.to_ascii_lowercase())
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        other => Some(other.to_string()),
    }
}

fn validate_music_pack_targets<'a>(
    item: &CatalogItem,
    nodes: &'a [CatalogNode],
    ids: &[String],
) -> Result<HashMap<(u32, u32), &'a CatalogNode>> {
    if item.kind != MediaKind::Music {
        return Err(MonarrError::Policy(
            "music pack slot resolution only supports music items".into(),
        ));
    }
    if !item.monitored {
        return Err(MonarrError::Policy("catalog item is unmonitored".into()));
    }
    if !(MIN_PACK_TRACKS..=MAX_PACK_TRACKS).contains(&ids.len()) {
        return Err(MonarrError::Policy(format!(
            "music pack slot resolution requires {MIN_PACK_TRACKS}..={MAX_PACK_TRACKS} target tracks"
        )));
    }

    let mut seen_ids = HashSet::with_capacity(ids.len());
    for id in ids {
        if id.trim().is_empty() {
            return Err(MonarrError::Policy("target ID cannot be empty".into()));
        }
        if !seen_ids.insert(id.as_str()) {
            return Err(MonarrError::Policy(format!("repeated target ID: {id}")));
        }
    }

    type TrackGroupIdentity<'a> = (
        Option<&'a str>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let by_id: HashMap<&str, &CatalogNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut first_group: Option<TrackGroupIdentity<'_>> = None;
    let mut slot_by_pos: HashMap<(u32, u32), &'a CatalogNode> = HashMap::with_capacity(ids.len());

    for id in ids {
        let node = by_id
            .get(id.as_str())
            .copied()
            .ok_or_else(|| MonarrError::NotFound(format!("catalog target node '{id}'")))?;
        if node.catalog_item_id != item.id {
            return Err(MonarrError::Policy(format!(
                "target node '{id}' belongs to a different catalog item"
            )));
        }
        if node.node_kind != CatalogNodeKind::Track {
            return Err(MonarrError::Policy(format!(
                "target node '{id}' is not a music track"
            )));
        }
        if !node.monitored {
            return Err(MonarrError::Policy(format!(
                "target node '{id}' is unmonitored"
            )));
        }

        let mut visited = HashSet::new();
        visited.insert(node.id.as_str());
        let mut cursor = node;
        while let Some(parent_id) = cursor.parent_node_id.as_deref() {
            if parent_id.trim().is_empty() {
                return Err(MonarrError::Policy(format!(
                    "node '{}' has empty parent_node_id",
                    cursor.id
                )));
            }
            if !visited.insert(parent_id) {
                return Err(MonarrError::Policy(format!(
                    "cycle detected in catalog node hierarchy at '{parent_id}'"
                )));
            }
            let parent = by_id.get(parent_id).copied().ok_or_else(|| {
                MonarrError::Policy(format!(
                    "missing parent node '{parent_id}' for node '{}'",
                    cursor.id
                ))
            })?;
            if parent.catalog_item_id != item.id {
                return Err(MonarrError::Policy(format!(
                    "parent node '{parent_id}' belongs to a different catalog item"
                )));
            }
            if !parent.monitored {
                return Err(MonarrError::Policy(format!(
                    "ancestor node '{parent_id}' is unmonitored"
                )));
            }
            cursor = parent;
        }

        let edition_id = meta_scalar(node, "edition_id", false);
        if let (Some(parent_id), Some(meta_ed)) =
            (node.parent_node_id.as_deref(), edition_id.as_deref())
        {
            if parent_id.trim() != meta_ed {
                return Err(MonarrError::Policy(format!(
                    "target node '{id}' edition_id conflicts with parent_node_id"
                )));
            }
        }

        let key = (
            node.parent_node_id.as_deref(),
            edition_id,
            meta_scalar(node, "language", true),
            meta_scalar(node, "revision", false),
        );
        match &first_group {
            None => first_group = Some(key),
            Some(expected) if *expected != key => {
                return Err(MonarrError::Policy(
                    "music pack cannot cross parent, edition_id, language, or revision".into(),
                ));
            }
            Some(_) => {}
        }

        let track = positive_u32(node.index_number, "track")?.ok_or_else(|| {
            MonarrError::Policy(format!(
                "catalog track '{id}' missing index_number for music pack mapping"
            ))
        })?;
        let disc = positive_u32(node.secondary_index, "disc")?.unwrap_or(1);
        if slot_by_pos.insert((disc, track), node).is_some() {
            return Err(MonarrError::Policy(format!(
                "ambiguous music pack target position disc {disc} track {track}"
            )));
        }
    }

    Ok(slot_by_pos)
}

async fn probe_flac_tags_bounded(
    mgr: &MediaManager,
    kind: MediaKind,
    path: &Path,
) -> Result<monarr_probe::FlacTrackTags> {
    let initial_identity = mgr.catalog_source(kind, path).await?;
    let permit = match mgr.admission_controller() {
        Some(admission) => Some(
            admission
                .acquire(monarr_kernel::AdmissionKind::DiskProbe)
                .await?,
        ),
        None => None,
    };

    let probe_path = path.to_path_buf();
    let download_roots = mgr.storage_download_roots();
    let (before, tags_opt, after) = tokio::task::spawn_blocking(move || -> Result<_> {
        let _permit = permit;
        let before = StorageEngine::catalog_source_identity(&probe_path, &download_roots)?;
        let tags = monarr_probe::flac_track_tags(&probe_path)?;
        let after = StorageEngine::catalog_source_identity(&probe_path, &download_roots)?;
        Ok((before, tags, after))
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("FLAC pack probe task failed: {e}")))??;

    if !initial_identity.same_revision(&before) || !before.same_revision(&after) {
        return Err(MonarrError::Policy(
            "source file identity or revision changed during FLAC tag inspection".into(),
        ));
    }

    tags_opt.ok_or_else(|| {
        MonarrError::Policy(
            "FLAC track metadata missing or unreadable for music pack candidate".into(),
        )
    })
}

/// Prove an exact one-to-one mapping between validated multi-track Music catalog
/// slots and eligible regular FLAC candidate paths before any import publication.
pub(crate) async fn resolve_music_pack_slots(
    mgr: &MediaManager,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    candidates: &[PathBuf],
    source_hash: &str,
) -> Result<HashMap<PathBuf, String>> {
    if source_hash.trim().is_empty() {
        return Err(MonarrError::Policy(
            "music pack slot resolution requires a non-empty source hash".into(),
        ));
    }

    let slot_by_pos = validate_music_pack_targets(item, nodes, ids)?;
    if candidates.len() != slot_by_pos.len() {
        return Err(MonarrError::Policy(format!(
            "music pack candidate count {} does not match {} selected tracks",
            candidates.len(),
            slot_by_pos.len()
        )));
    }

    let mut seen_paths = HashSet::with_capacity(candidates.len());
    let mut seen_canonical = HashSet::with_capacity(candidates.len());
    #[cfg(unix)]
    let mut seen_inodes = HashSet::with_capacity(candidates.len());
    let mut matched_positions = HashSet::with_capacity(candidates.len());
    let mut resolved = HashMap::with_capacity(candidates.len());

    for candidate in candidates {
        if !seen_paths.insert(candidate.as_path()) {
            return Err(MonarrError::Policy(
                "repeated candidate file in music pack".into(),
            ));
        }
        if !is_flac_path(candidate) {
            return Err(MonarrError::Policy(
                "music pack candidate must be a FLAC file".into(),
            ));
        }

        let meta = tokio::fs::symlink_metadata(candidate).await?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(
                "music pack candidate cannot be a symlink".into(),
            ));
        }
        if !meta.is_file() || meta.len() == 0 {
            return Err(MonarrError::Policy(
                "music pack candidate must be a nonempty regular file".into(),
            ));
        }

        let canonical = tokio::fs::canonicalize(candidate).await?;
        if !seen_canonical.insert(canonical) {
            return Err(MonarrError::Policy(
                "repeated canonical file in music pack".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.ino() != 0 && !seen_inodes.insert((meta.dev(), meta.ino())) {
                return Err(MonarrError::Policy(
                    "repeated file inode in music pack".into(),
                ));
            }
        }

        let tags = probe_flac_tags_bounded(mgr, item.kind, candidate).await?;
        let track = tags.track.filter(|&t| t > 0).ok_or_else(|| {
            MonarrError::Policy("FLAC candidate missing valid track number".into())
        })?;
        let disc = tags.disc.filter(|&d| d > 0).ok_or_else(|| {
            MonarrError::Policy("FLAC candidate missing valid disc number".into())
        })?;

        let node = slot_by_pos.get(&(disc, track)).copied().ok_or_else(|| {
            MonarrError::Policy(format!(
                "FLAC disc {disc} track {track} does not match any selected target track"
            ))
        })?;
        if !matched_positions.insert((disc, track)) {
            return Err(MonarrError::Policy(format!(
                "duplicate FLAC candidate for disc {disc} track {track}"
            )));
        }

        track_proof::verify_music_track_proof(mgr, item, node, nodes, candidate, Some(source_hash))
            .await?;

        resolved.insert(candidate.clone(), node.id.clone());
    }

    if resolved.len() != slot_by_pos.len() {
        return Err(MonarrError::Policy(
            "music pack slot resolution remained incomplete".into(),
        ));
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_clients::TransferRouter;
    use monarr_core::config::MediaConfig;
    use monarr_core::{EventBus, ImportMode, NodeStatus};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;

    fn make_test_mgr(db: &Database) -> Result<MediaManager> {
        let events = EventBus::default();
        Ok(MediaManager::new(
            MediaConfig {
                discovery_roots: vec![std::env::temp_dir()],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        ))
    }

    fn build_tagged_flac(tags: &[(&str, &str)]) -> Vec<u8> {
        const SILENCE: &[u8] = b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
            kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";
        let mut bytes = SILENCE.to_vec();
        if tags.is_empty() {
            return bytes;
        }
        bytes[4] = 0;
        let mut comment_block = Vec::new();
        comment_block.extend_from_slice(&0u32.to_le_bytes());
        comment_block.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for (k, v) in tags {
            let entry = format!("{k}={v}");
            comment_block.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comment_block.extend_from_slice(entry.as_bytes());
        }
        let len = comment_block.len() as u32;
        let header = [
            0x84,
            ((len >> 16) & 0xff) as u8,
            ((len >> 8) & 0xff) as u8,
            (len & 0xff) as u8,
        ];
        bytes.splice(42..42, header.into_iter().chain(comment_block));
        bytes
    }

    fn make_musicbrainz_nodes(item_id: &str, release_id: &str) -> (Vec<CatalogNode>, Vec<String>) {
        let now = Utc::now();
        let edition = CatalogNode {
            id: "ed-main".into(),
            catalog_item_id: item_id.into(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Main 2CD".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": release_id,
            }),
            created_at: now,
            updated_at: now,
        };
        let specs = [
            (
                "track-d1-1",
                1,
                1,
                "22222222-2222-2222-2222-222222222221",
                "33333333-3333-3333-3333-333333333331",
            ),
            (
                "track-d1-2",
                2,
                1,
                "22222222-2222-2222-2222-222222222222",
                "33333333-3333-3333-3333-333333333332",
            ),
            (
                "track-d2-1",
                1,
                2,
                "22222222-2222-2222-2222-222222222223",
                "33333333-3333-3333-3333-333333333333",
            ),
        ];
        let mut nodes = vec![edition];
        let mut ids = Vec::new();
        for (id, track, disc, rec, ftrack) in specs {
            ids.push(id.to_string());
            nodes.push(CatalogNode {
                id: id.into(),
                catalog_item_id: item_id.into(),
                node_kind: CatalogNodeKind::Track,
                parent_node_id: Some("ed-main".into()),
                index_number: Some(track),
                secondary_index: Some(disc),
                monitored: true,
                title: format!("Track {disc}-{track}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "provider": "musicbrainz",
                    "edition_id": "ed-main",
                    "recording_id": rec,
                    "foreign_track_id": ftrack,
                }),
                created_at: now,
                updated_at: now,
            });
        }
        (nodes, ids)
    }

    #[tokio::test]
    async fn music_pack_resolves_bijective_disc_track_slots_ignoring_filenames() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Double Pack".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;
        let release_id = "11111111-1111-1111-1111-111111111111";
        let (nodes, ids) = make_musicbrainz_nodes(&item.id, release_id);

        // Intentionally misleading filenames and order.
        let p_d2_1 = root_dir.join("00-wrong-name-first.flac");
        let p_d1_2 = root_dir.join("99-wrong-name-second.flac");
        let p_d1_1 = root_dir.join("50-wrong-name-third.flac");
        std::fs::write(
            &p_d2_1,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "2"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222223",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333333",
                ),
            ]),
        )?;
        std::fs::write(
            &p_d1_2,
            build_tagged_flac(&[
                ("TRACKNUMBER", "2"),
                ("DISCNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222222",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333332",
                ),
            ]),
        )?;
        std::fs::write(
            &p_d1_1,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222221",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333331",
                ),
            ]),
        )?;

        let mapping = resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p_d2_1.clone(), p_d1_2.clone(), p_d1_1.clone()],
            "pack-hash-1",
        )
        .await?;

        assert_eq!(mapping.len(), 3);
        assert_eq!(mapping.get(&p_d1_1).map(String::as_str), Some("track-d1-1"));
        assert_eq!(mapping.get(&p_d1_2).map(String::as_str), Some("track-d1-2"));
        assert_eq!(mapping.get(&p_d2_1).map(String::as_str), Some("track-d2-1"));

        // Single-track selection must be rejected.
        let single_err = resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids[..1],
            std::slice::from_ref(&p_d1_1),
            "pack-hash-1",
        )
        .await
        .unwrap_err();
        assert!(matches!(single_err, MonarrError::Policy(_)));

        Ok(())
    }

    #[tokio::test]
    async fn music_pack_rejects_missing_extra_duplicate_symlink_and_wrong_edition() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Strict Pack".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;
        let release_id = "11111111-1111-1111-1111-111111111111";
        let wrong_release_id = "99999999-9999-9999-9999-999999999999";
        let (nodes, ids) = make_musicbrainz_nodes(&item.id, release_id);

        let p1 = root_dir.join("t1.flac");
        let p2 = root_dir.join("t2.flac");
        let p3 = root_dir.join("t3.flac");
        let p_dup_pos = root_dir.join("t2-dup-pos.flac");
        let p_wrong_ed = root_dir.join("t3-wrong-ed.flac");
        let p_no_disc = root_dir.join("t3-no-disc.flac");

        std::fs::write(
            &p1,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222221",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333331",
                ),
            ]),
        )?;
        std::fs::write(
            &p2,
            build_tagged_flac(&[
                ("TRACKNUMBER", "2"),
                ("DISCNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222222",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333332",
                ),
            ]),
        )?;
        std::fs::write(
            &p3,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "2"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222223",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333333",
                ),
            ]),
        )?;
        std::fs::write(
            &p_dup_pos,
            build_tagged_flac(&[
                ("TRACKNUMBER", "2"),
                ("DISCNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222222",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333332",
                ),
            ]),
        )?;
        std::fs::write(
            &p_wrong_ed,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "2"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222223",
                ),
                ("MUSICBRAINZ_ALBUMID", wrong_release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333333",
                ),
            ]),
        )?;
        std::fs::write(
            &p_no_disc,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                (
                    "MUSICBRAINZ_TRACKID",
                    "22222222-2222-2222-2222-222222222223",
                ),
                ("MUSICBRAINZ_ALBUMID", release_id),
                (
                    "MUSICBRAINZ_RELEASETRACKID",
                    "33333333-3333-3333-3333-333333333333",
                ),
            ]),
        )?;

        // Missing file.
        assert!(resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p1.clone(), p2.clone()],
            "pack-hash-missing",
        )
        .await
        .is_err());

        // Extra file.
        assert!(resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p1.clone(), p2.clone(), p3.clone(), p_dup_pos.clone()],
            "pack-hash-extra",
        )
        .await
        .is_err());

        // Repeated same file.
        assert!(resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p1.clone(), p2.clone(), p2.clone()],
            "pack-hash-repeat",
        )
        .await
        .is_err());

        // Duplicate disc/track position across distinct files.
        assert!(resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p1.clone(), p2.clone(), p_dup_pos],
            "pack-hash-dup-pos",
        )
        .await
        .is_err());

        // Wrong edition release_id.
        assert!(resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p1.clone(), p2.clone(), p_wrong_ed],
            "pack-hash-wrong-ed",
        )
        .await
        .is_err());

        // Missing disc tag.
        assert!(resolve_music_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p1.clone(), p2.clone(), p_no_disc],
            "pack-hash-no-disc",
        )
        .await
        .is_err());

        // Symlink candidate.
        #[cfg(unix)]
        {
            let link_p3 = root_dir.join("t3-link.flac");
            std::os::unix::fs::symlink(&p3, &link_p3)?;
            assert!(resolve_music_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &[p1, p2, link_p3],
                "pack-hash-symlink",
            )
            .await
            .is_err());
        }

        Ok(())
    }
}
