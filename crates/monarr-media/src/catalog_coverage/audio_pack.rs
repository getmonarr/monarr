use super::audio_proof::{
    bind_chapter_and_edition, clean_opt_str, inspect_audio_part_bounded, normalize_iso_language,
    normalize_title_tokens, positive_u32, validate_audio_part_evidence,
    validate_optional_meta_bool, validate_optional_meta_str, AudioPartEvidence,
};
use crate::MediaManager;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const MIN_PACK_PARTS: usize = 2;
const MAX_PACK_PARTS: usize = 256;

fn is_mp3_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
}

fn resolve_concrete_language(node: &CatalogNode) -> Result<Option<String>> {
    let Some(raw) = validate_optional_meta_str(node, "language", "language")? else {
        return Ok(None);
    };
    let norm = normalize_iso_language(&raw).ok_or_else(|| {
        MonarrError::Policy(format!(
            "ambiguous language metadata '{raw}' on audiobook node '{}'",
            node.id
        ))
    })?;
    if norm == "und" {
        return Err(MonarrError::Policy(format!(
            "audiobook pack node '{}' cannot use undetermined language",
            node.id
        )));
    }
    Ok(Some(norm))
}

fn validate_audiobook_pack_targets<'a>(
    item: &CatalogItem,
    nodes: &'a [CatalogNode],
    ids: &[String],
) -> Result<HashMap<u32, &'a CatalogNode>> {
    if item.kind != MediaKind::Audiobook {
        return Err(MonarrError::Policy(
            "audiobook pack slot resolution only supports audiobook items".into(),
        ));
    }
    if !item.monitored {
        return Err(MonarrError::Policy("catalog item is unmonitored".into()));
    }
    if !(MIN_PACK_PARTS..=MAX_PACK_PARTS).contains(&ids.len()) {
        return Err(MonarrError::Policy(format!(
            "audiobook pack slot resolution requires {MIN_PACK_PARTS}..={MAX_PACK_PARTS} target chapters"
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

    let by_id: HashMap<&str, &CatalogNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut expected_edition: Option<&CatalogNode> = None;
    let mut expected_lang: Option<String> = None;
    let mut expected_narrator: Option<String> = None;
    let mut expected_abridged: Option<bool> = None;
    let mut slot_by_track: HashMap<u32, &'a CatalogNode> = HashMap::with_capacity(ids.len());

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
        if node.node_kind != CatalogNodeKind::Chapter {
            return Err(MonarrError::Policy(format!(
                "target node '{id}' is not an audiobook chapter"
            )));
        }
        if !node.monitored {
            return Err(MonarrError::Policy(format!(
                "target node '{id}' is unmonitored"
            )));
        }

        let (edition, siblings) = bind_chapter_and_edition(item, node, nodes)?;
        if !edition.monitored {
            return Err(MonarrError::Policy(format!(
                "parent edition '{}' is unmonitored",
                edition.id
            )));
        }

        match expected_edition {
            None => {
                if siblings.len() != ids.len() || siblings.iter().any(|s| !s.monitored) {
                    return Err(MonarrError::Policy(
                        "audiobook pack must cover all monitored chapters of a single edition without partial sets".into(),
                    ));
                }
                expected_lang = resolve_concrete_language(edition)?;
                expected_narrator = validate_optional_meta_str(edition, "narrator", "narrator")?;
                expected_abridged = validate_optional_meta_bool(edition, "abridged", "abridged")?;
                expected_edition = Some(edition);
            }
            Some(ed) if ed.id != edition.id => {
                return Err(MonarrError::Policy(
                    "audiobook pack cannot span multiple editions".into(),
                ));
            }
            Some(_) => {}
        }

        if let Some(ch_lang) = resolve_concrete_language(node)? {
            match &expected_lang {
                None => expected_lang = Some(ch_lang),
                Some(exp) if *exp != ch_lang => {
                    return Err(MonarrError::Policy(
                        "audiobook pack chapters have mismatched language metadata".into(),
                    ));
                }
                Some(_) => {}
            }
        }

        if let Some(ch_narrator) = validate_optional_meta_str(node, "narrator", "narrator")? {
            let ch_tokens = normalize_title_tokens(&ch_narrator);
            if ch_tokens.is_empty() {
                return Err(MonarrError::Policy(format!(
                    "ambiguous narrator metadata on audiobook chapter '{}'",
                    node.id
                )));
            }
            match &expected_narrator {
                None => expected_narrator = Some(ch_narrator),
                Some(exp) if normalize_title_tokens(exp) != ch_tokens => {
                    return Err(MonarrError::Policy(
                        "audiobook pack chapters have mismatched narrator metadata".into(),
                    ));
                }
                Some(_) => {}
            }
        }

        if let Some(ch_abridged) = validate_optional_meta_bool(node, "abridged", "abridged")? {
            match expected_abridged {
                None => expected_abridged = Some(ch_abridged),
                Some(exp) if exp != ch_abridged => {
                    return Err(MonarrError::Policy(
                        "audiobook pack chapters have mismatched abridged metadata".into(),
                    ));
                }
                Some(_) => {}
            }
        }

        let track = positive_u32(node.index_number, "chapter")?.ok_or_else(|| {
            MonarrError::Policy(format!(
                "audiobook chapter '{id}' missing index_number for pack mapping"
            ))
        })?;
        if slot_by_track.insert(track, node).is_some() {
            return Err(MonarrError::Policy(format!(
                "duplicate audiobook chapter index_number {track}"
            )));
        }
    }

    if expected_lang.is_none() {
        return Err(MonarrError::Policy(
            "audiobook pack requires explicit edition or chapter language metadata".into(),
        ));
    }
    if expected_narrator.is_none() {
        return Err(MonarrError::Policy(
            "audiobook pack requires explicit edition or chapter narrator metadata".into(),
        ));
    }

    let total = u32::try_from(ids.len())
        .map_err(|_| MonarrError::Policy("too many audiobook pack chapters".into()))?;
    for expected_idx in 1..=total {
        if !slot_by_track.contains_key(&expected_idx) {
            return Err(MonarrError::Policy(format!(
                "audiobook pack chapter numbering has gap or out-of-range index at {expected_idx}"
            )));
        }
    }

    Ok(slot_by_track)
}

fn validate_pack_candidate_evidence(
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    expected_total: u32,
    evidence: AudioPartEvidence<'_>,
) -> Result<()> {
    if evidence.track.is_none() {
        return Err(MonarrError::Policy(
            "MP3 pack candidate missing required track tag".into(),
        ));
    }
    let total = evidence.total_tracks.ok_or_else(|| {
        MonarrError::Policy("MP3 pack candidate missing required total_tracks tag".into())
    })?;
    if total != expected_total {
        return Err(MonarrError::Policy(format!(
            "MP3 pack candidate total_tracks {total} does not match expected {expected_total}"
        )));
    }
    if clean_opt_str(evidence.album).is_none() {
        return Err(MonarrError::Policy(
            "MP3 pack candidate missing required album title tag".into(),
        ));
    }
    let raw_lang = clean_opt_str(evidence.language).ok_or_else(|| {
        MonarrError::Policy("MP3 pack candidate missing required language tag".into())
    })?;
    match normalize_iso_language(raw_lang) {
        Some(norm) if norm != "und" => {}
        _ => {
            return Err(MonarrError::Policy(
                "MP3 pack candidate has missing or undetermined language tag".into(),
            ));
        }
    }
    if clean_opt_str(evidence.narrator).is_none() {
        return Err(MonarrError::Policy(
            "MP3 pack candidate missing required narrator tag".into(),
        ));
    }

    validate_audio_part_evidence(item, node, nodes, evidence)
}

/// Prove an exact one-to-one mapping between validated multi-chapter Audiobook
/// edition slots and eligible regular MP3 candidate paths before any import publication.
pub(crate) async fn resolve_audiobook_pack_slots(
    mgr: &MediaManager,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    candidates: &[PathBuf],
    source_hash: &str,
) -> Result<HashMap<PathBuf, String>> {
    if source_hash.trim().is_empty() {
        return Err(MonarrError::Policy(
            "audiobook pack slot resolution requires a non-empty source hash".into(),
        ));
    }

    let slot_by_track = validate_audiobook_pack_targets(item, nodes, ids)?;
    if candidates.len() != slot_by_track.len() {
        return Err(MonarrError::Policy(format!(
            "audiobook pack candidate count {} does not match {} selected chapters",
            candidates.len(),
            slot_by_track.len()
        )));
    }

    let expected_total = u32::try_from(slot_by_track.len())
        .map_err(|_| MonarrError::Policy("too many audiobook pack chapters".into()))?;
    let mut seen_paths = HashSet::with_capacity(candidates.len());
    let mut seen_canonical = HashSet::with_capacity(candidates.len());
    #[cfg(unix)]
    let mut seen_inodes = HashSet::with_capacity(candidates.len());
    let mut matched_tracks = HashSet::with_capacity(candidates.len());
    let mut resolved = HashMap::with_capacity(candidates.len());

    for candidate in candidates {
        if !seen_paths.insert(candidate.as_path()) {
            return Err(MonarrError::Policy(
                "repeated candidate file in audiobook pack".into(),
            ));
        }
        if !is_mp3_path(candidate) {
            return Err(MonarrError::Policy(
                "audiobook pack candidate must be an MP3 file".into(),
            ));
        }

        let meta = tokio::fs::symlink_metadata(candidate).await?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(
                "audiobook pack candidate cannot be a symlink".into(),
            ));
        }
        if !meta.is_file() || meta.len() == 0 {
            return Err(MonarrError::Policy(
                "audiobook pack candidate must be a nonempty regular file".into(),
            ));
        }

        let canonical = tokio::fs::canonicalize(candidate).await?;
        if !seen_canonical.insert(canonical) {
            return Err(MonarrError::Policy(
                "repeated canonical file in audiobook pack".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.ino() != 0 && !seen_inodes.insert((meta.dev(), meta.ino())) {
                return Err(MonarrError::Policy(
                    "repeated file inode in audiobook pack".into(),
                ));
            }
        }

        let (proof, _identity) =
            inspect_audio_part_bounded(mgr, item.kind, candidate, Some(source_hash))
                .await?
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "audiobook validation tools unavailable; holding import".into(),
                    )
                })?;

        let track = proof.track.filter(|&t| t > 0).ok_or_else(|| {
            MonarrError::Policy("MP3 candidate missing valid track number".into())
        })?;
        let node = slot_by_track.get(&track).copied().ok_or_else(|| {
            MonarrError::Policy(format!(
                "MP3 track {track} does not match any selected chapter"
            ))
        })?;
        if !matched_tracks.insert(track) {
            return Err(MonarrError::Policy(format!(
                "duplicate MP3 candidate for chapter track {track}"
            )));
        }

        validate_pack_candidate_evidence(
            item,
            node,
            nodes,
            expected_total,
            AudioPartEvidence {
                track: proof.track,
                total_tracks: proof.total_tracks,
                album: proof.album.as_deref(),
                language: proof.language.as_deref(),
                narrator: proof.narrator.as_deref(),
                duration_ms: proof.duration_ms,
            },
        )?;

        resolved.insert(candidate.clone(), node.id.clone());
    }

    if resolved.len() != slot_by_track.len() {
        return Err(MonarrError::Policy(
            "audiobook pack slot resolution remained incomplete".into(),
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
    use monarr_storage::StorageEngine;

    fn make_test_mgr(db: &Database) -> Result<MediaManager> {
        let events = EventBus::default();
        Ok(MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        ))
    }

    fn quiet_harbor_item() -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: "book-qh".into(),
            kind: MediaKind::Audiobook,
            title: "Quiet Harbor".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "audiobook-mp3".into(),
            root_path: PathBuf::from("/tmp/audiobooks"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn quiet_harbor_edition() -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: "ed-en".into(),
            catalog_item_id: "book-qh".into(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Unabridged".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "en",
                "edition_id": "ed-en",
                "narrator": "River Reed",
                "abridged": false
            }),
            created_at: now,
            updated_at: now,
        }
    }

    fn quiet_harbor_chapters(count: usize) -> Vec<CatalogNode> {
        let now = Utc::now();
        (1..=count)
            .map(|i| CatalogNode {
                id: format!("ch-{i}"),
                catalog_item_id: "book-qh".into(),
                node_kind: CatalogNodeKind::Chapter,
                parent_node_id: Some("ed-en".into()),
                index_number: Some(i as i32),
                secondary_index: None,
                monitored: true,
                title: format!("Chapter {i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "edition_id": "ed-en"
                }),
                created_at: now,
                updated_at: now,
            })
            .collect()
    }

    #[test]
    fn audiobook_pack_targets_validate_complete_edition_and_reject_gaps_duplicates_partial_and_ambiguous_meta(
    ) {
        let item = quiet_harbor_item();
        let edition = quiet_harbor_edition();
        let chapters = quiet_harbor_chapters(10);
        let mut nodes = vec![edition.clone()];
        nodes.extend(chapters.iter().cloned());
        let ids: Vec<String> = chapters.iter().map(|c| c.id.clone()).collect();

        let slots = validate_audiobook_pack_targets(&item, &nodes, &ids).unwrap();
        assert_eq!(slots.len(), 10);
        assert_eq!(slots[&1].id, "ch-1");
        assert_eq!(slots[&10].id, "ch-10");

        // Reject partial set (9 of 10 chapters).
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &nodes, &ids[..9]),
            Err(MonarrError::Policy(_))
        ));

        // Reject single-chapter set.
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &nodes, &ids[..1]),
            Err(MonarrError::Policy(_))
        ));

        // Reject >256 chapters.
        let oversized_chapters = quiet_harbor_chapters(257);
        let mut oversized_nodes = vec![edition.clone()];
        oversized_nodes.extend(oversized_chapters.iter().cloned());
        let oversized_ids: Vec<String> = oversized_chapters.iter().map(|c| c.id.clone()).collect();
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &oversized_nodes, &oversized_ids),
            Err(MonarrError::Policy(_))
        ));

        // Reject duplicate index_number.
        let mut dup_nodes = nodes.clone();
        dup_nodes[2].index_number = Some(1);
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &dup_nodes, &ids),
            Err(MonarrError::Policy(_))
        ));

        // Reject gap in index_number.
        let mut gap_nodes = nodes.clone();
        gap_nodes[10].index_number = Some(11);
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &gap_nodes, &ids),
            Err(MonarrError::Policy(_))
        ));

        // Reject mismatched language on chapter.
        let mut lang_nodes = nodes.clone();
        lang_nodes[1].domain_meta = serde_json::json!({"language": "fr", "edition_id": "ed-en"});
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &lang_nodes, &ids),
            Err(MonarrError::Policy(_))
        ));

        // Reject ambiguous non-boolean abridged metadata.
        let mut ambig_nodes = nodes;
        ambig_nodes[0].domain_meta = serde_json::json!({
            "language": "en",
            "edition_id": "ed-en",
            "narrator": "River Reed",
            "abridged": "no"
        });
        assert!(matches!(
            validate_audiobook_pack_targets(&item, &ambig_nodes, &ids),
            Err(MonarrError::Policy(_))
        ));
    }

    #[test]
    fn audiobook_pack_candidate_evidence_requires_strict_explicit_tags() {
        let item = quiet_harbor_item();
        let edition = quiet_harbor_edition();
        let chapters = quiet_harbor_chapters(10);
        let mut nodes = vec![edition];
        nodes.extend(chapters.iter().cloned());
        let ch4 = &chapters[3];

        assert!(validate_pack_candidate_evidence(
            &item,
            ch4,
            &nodes,
            10,
            AudioPartEvidence {
                track: Some(4),
                total_tracks: Some(10),
                album: Some("Quiet Harbor"),
                language: Some("eng"),
                narrator: Some("River Reed"),
                duration_ms: 45_000,
            }
        )
        .is_ok());

        // Missing narrator tag must fail in pack mode.
        assert!(matches!(
            validate_pack_candidate_evidence(
                &item,
                ch4,
                &nodes,
                10,
                AudioPartEvidence {
                    track: Some(4),
                    total_tracks: Some(10),
                    album: Some("Quiet Harbor"),
                    language: Some("eng"),
                    narrator: None,
                    duration_ms: 45_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));

        // Undetermined language tag must fail in pack mode.
        assert!(matches!(
            validate_pack_candidate_evidence(
                &item,
                ch4,
                &nodes,
                10,
                AudioPartEvidence {
                    track: Some(4),
                    total_tracks: Some(10),
                    album: Some("Quiet Harbor"),
                    language: Some("und"),
                    narrator: Some("River Reed"),
                    duration_ms: 45_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));

        // Missing album tag must fail in pack mode.
        assert!(matches!(
            validate_pack_candidate_evidence(
                &item,
                ch4,
                &nodes,
                10,
                AudioPartEvidence {
                    track: Some(4),
                    total_tracks: Some(10),
                    album: None,
                    language: Some("eng"),
                    narrator: Some("River Reed"),
                    duration_ms: 45_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn resolve_audiobook_pack_slots_rejects_non_mp3_empty_hash_and_missing_tools(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let item = quiet_harbor_item();
        let edition = quiet_harbor_edition();
        let chapters = quiet_harbor_chapters(2);
        let mut nodes = vec![edition];
        nodes.extend(chapters.iter().cloned());
        let ids: Vec<String> = chapters.iter().map(|c| c.id.clone()).collect();

        let p1 = dir.path().join("a.mp3");
        let p2 = dir.path().join("b.mp3");
        let m4b = dir.path().join("b.m4b");
        std::fs::write(&p1, b"mp3-1")?;
        std::fs::write(&p2, b"mp3-2")?;
        std::fs::write(&m4b, b"m4b-2")?;

        assert!(matches!(
            resolve_audiobook_pack_slots(&mgr, &item, &nodes, &ids, &[p1.clone(), p2.clone()], "")
                .await,
            Err(MonarrError::Policy(_))
        ));

        assert!(matches!(
            resolve_audiobook_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &[p1.clone(), m4b],
                "pack-hash"
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Without validation tools, pack resolution holds instead of bypassing decode proof.
        assert!(matches!(
            resolve_audiobook_pack_slots(&mgr, &item, &nodes, &ids, &[p1, p2], "pack-hash").await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }
}
