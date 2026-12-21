//! Check the actual torrent before admission and the client's completed files
//! before import. A release title or a file count alone cannot prove coverage.
use monarr_core::{
    is_immutable_btn_tracker_domain, is_immutable_ptp_tracker_domain, AddTransferRequest,
    CatalogNode, CatalogNodeKind, MediaKind, MonarrError, NodeStatus, Result, TransferBinding,
    TransferFilePriority, TransferSource,
};
use monarr_db::Database;
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_scoring::{library_resolution, parse_episode_title, ReleaseType};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use url::Url;

fn held() -> MonarrError {
    MonarrError::Policy("720p recovery requires a complete, matching torrent manifest".into())
}

fn announce_family(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    if !matches!(url.scheme(), "https" | "http" | "udp") {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if is_immutable_btn_tracker_domain(&host) {
        Some("broadcasthe.net".into())
    } else if is_immutable_ptp_tracker_domain(&host) {
        Some("passthepopcorn.me".into())
    } else {
        (!host.is_empty()).then_some(host)
    }
}

// Check every tier, including the primary announce. A private torrent must
// never join a second tracker or expose its requests to extra web seeds.
fn check_announces(meta: &TorrentMetainfo) -> Result<bool> {
    let mut family = None;
    for raw in meta
        .announce
        .iter()
        .chain(meta.announce_list.iter().flatten())
    {
        let host = announce_family(raw).ok_or_else(held)?;
        if !meta.is_private && monarr_core::is_strict_whitelist_tracker_domain(&host) {
            return Err(held());
        }
        if meta.is_private && family.as_ref().is_some_and(|first| first != &host) {
            return Err(held());
        }
        family = Some(host);
    }
    if meta.is_private && (family.is_none() || !meta.url_list.is_empty()) {
        return Err(held());
    }
    Ok(family.as_deref() == Some("broadcasthe.net"))
}

pub(crate) async fn validate_payload(
    db: &Database,
    binding: &TransferBinding,
    request: &AddTransferRequest,
    max_bytes: u64,
    check: &dyn super::stall::StallRecheck,
) -> Result<()> {
    let TransferSource::TorrentBytes(raw) = &request.source else {
        return Err(held());
    };
    let meta = TorrentMetainfo::from_bytes(raw).map_err(|_| held())?;
    if !meta
        .info_hash_v1_hex
        .eq_ignore_ascii_case(&binding.info_hash)
        || meta.total_size == 0
        || meta.total_size >= max_bytes
        || request.skip_hash_check
        || request
            .initial_file_priorities
            .as_ref()
            .is_some_and(|priorities| {
                priorities
                    .values()
                    .any(|p| *p == TransferFilePriority::DoNotDownload)
            })
        || monarr_core::is_restricted_catalog_relative_path(Path::new(&meta.name))
    {
        return Err(held());
    }
    // The indexer may have supplied a tracker ID without a hash. Check the
    // verified hash too, before creating a reservation or contacting qBit.
    let btn = check_announces(&meta)?;
    if meta.is_private {
        let host = meta
            .announce
            .iter()
            .chain(meta.announce_list.iter().flatten())
            .next()
            .and_then(|url| announce_family(url))
            .ok_or_else(held)?;
        let root = monarr_metainfo::bencode::decode(raw).map_err(|_| held())?;
        if root.dict_get("httpseeds").is_some() || !check.allows_private_tracker(&host).await? {
            return Err(held());
        }
    }
    if (btn && super::stall::btn_snatched(db, Some(&binding.info_hash), None).await?)
        || !db
            .torrent_attempts_for_hash(&binding.info_hash)
            .await?
            .is_empty()
    {
        return Err(held());
    }

    let mut videos = Vec::new();
    for file in meta.files.into_iter().filter(|f| !f.is_padding) {
        let path = file.relative_path;
        if monarr_core::is_restricted_catalog_relative_path(&path) {
            return Err(held());
        }
        // Keep normal sidecars selected. Never silently ignore executable
        // payloads, archives or a sample video when assessing the manifest.
        if matches!(
            extension(&path).as_str(),
            "srt"
                | "vtt"
                | "ass"
                | "ssa"
                | "sub"
                | "idx"
                | "nfo"
                | "sfv"
                | "txt"
                | "jpg"
                | "jpeg"
                | "png"
        ) {
            continue;
        }
        if file.length == 0 || videos.len() >= binding.node_ids.len() {
            return Err(held());
        }
        videos.push(path);
    }
    if !matches_import(db, binding, &videos).await? {
        return Err(held());
    }
    Ok(())
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(crate) async fn matches_import(
    db: &Database,
    binding: &TransferBinding,
    candidates: &[PathBuf],
) -> Result<bool> {
    let nodes = db.list_catalog_nodes(&binding.catalog_item_id).await?;
    Ok(matches_files(
        &binding.release_title,
        &binding.node_ids,
        &nodes,
        candidates,
    ))
}

fn matches_files(
    title: &str,
    ids: &[String],
    nodes: &[CatalogNode],
    candidates: &[PathBuf],
) -> bool {
    let selected = parse_episode_title(title);
    let [season] = selected.season_numbers.as_slice() else {
        return false;
    };
    let pack = selected.release_type == ReleaseType::SeasonPack;
    if *season <= 0
        || ids.is_empty()
        || ids.len() != candidates.len()
        || selected.clean_series_title.is_empty()
        || selected.quality.quality.resolution_px() != 720
        || library_resolution(None, &Value::Null, title, Path::new("")) != 720
        || selected.is_partial_season
        || selected.is_split_episode
        || (!pack && (selected.release_type != ReleaseType::SingleEpisode || ids.len() != 1))
    {
        return false;
    }

    // A season must own every episode, including any new or unmonitored
    // entry. A single must map to exactly one unambiguous catalog number.
    let targets: HashSet<_> = ids.iter().collect();
    let mut expected = HashSet::new();
    for node in nodes.iter().filter(|n| n.index_number == Some(*season)) {
        if node.node_kind != CatalogNodeKind::Episode
            || (!pack && node.secondary_index.as_ref() != selected.episode_numbers.first())
        {
            continue;
        }
        let Some(ep) = node.secondary_index.filter(|n| *n > 0) else {
            return false;
        };
        if !targets.contains(&node.id)
            || !node.monitored
            || node.status == NodeStatus::Unmonitored
            || !expected.insert(ep)
        {
            return false;
        }
    }
    if expected.len() != ids.len() || (pack && !expected.iter().all(|ep| *ep as usize <= ids.len()))
    {
        return false;
    }

    candidates.iter().all(|path| {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            return false;
        };
        let parsed = parse_episode_title(stem);
        let [ep] = parsed.episode_numbers.as_slice() else {
            return false;
        };
        matches!(
            extension(path).as_str(),
            "mkv"
                | "mp4"
                | "avi"
                | "m4v"
                | "mov"
                | "ts"
                | "m2ts"
                | "webm"
                | "wmv"
                | "mpg"
                | "mpeg"
                | "flv"
        ) && crate::is_accepted_coverage_file(MediaKind::Tv, path)
            && library_resolution(None, &Value::Null, "", path) == 720
            && parsed.release_type == ReleaseType::SingleEpisode
            && !parsed.is_split_episode
            && parsed.clean_series_title == selected.clean_series_title
            && parsed.quality.quality == selected.quality.quality
            && parsed.season_numbers == selected.season_numbers
            && expected.remove(ep)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_metainfo::metainfo::build_torrent_bytes_from_raw_info;

    #[test]
    fn stall_recovery_requires_every_episode_exactly_once_at_720p() {
        let now = Utc::now();
        let nodes = [1, 2].map(|ep| CatalogNode {
            id: format!("ep{ep}"),
            catalog_item_id: "alpha".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(ep),
            title: format!("Episode {ep}"),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: Value::Null,
            created_at: now,
            updated_at: now,
        });
        let ids = ["ep1".to_owned(), "ep2".to_owned()];
        let pack = "Show.Alpha.S01.720p.WEB-DL-GRP";
        let single = "Show.Alpha.S01E01.720p.WEB-DL-GRP";
        let first = PathBuf::from(format!("{single}.mkv"));
        let second = PathBuf::from("Show.Alpha.S01E02.720p.WEB-DL-GRP.mkv");
        let one = std::slice::from_ref(&first);
        assert!(matches_files(single, &ids[..1], &nodes, one));
        assert!(!matches_files(single, &ids[1..], &nodes, one));
        assert!(!matches_files(pack, &ids[..1], &nodes, one));
        assert!(matches_files(pack, &ids, &nodes, &[second, first.clone()]));
        for bad in [
            "Show.Alpha.S01E01.720p.WEB-DL-GRP.mkv",
            "Show.Alpha.S01E02.1080p.WEB-DL-GRP.mkv",
            "Show.Alpha.S02E02.720p.WEB-DL-GRP.mkv",
            "Show.Alpha.S01E02E03.720p.WEB-DL-GRP.mkv",
            "Show.Beta.S01E02.720p.WEB-DL-GRP.mkv",
            "Show.Alpha.S01E02.720p.WEB-DL-GRP.exe",
        ] {
            assert!(
                !matches_files(pack, &ids, &nodes, &[first.clone(), bad.into()]),
                "{bad}"
            );
        }
    }

    #[test]
    fn stall_recovery_keeps_private_trackers_in_one_family() -> Result<()> {
        let bytes = build_torrent_bytes_from_raw_info(
            b"d6:lengthi1e4:name4:test12:piece lengthi16384e6:pieces20:012345678901234567897:privatei1ee",
            Some("https://tracker.landof.tv/announce"),
            &[vec!["https://broadcasthe.net/announce".into()]],
        );
        let mut meta = TorrentMetainfo::from_bytes(&bytes)?;
        assert!(check_announces(&meta)?);
        meta.announce_list[0].push("https://broadcasthe.net.example.org/announce".into());
        assert!(check_announces(&meta).is_err());
        meta.announce = Some("https://tracker.example.com/announce".into());
        assert!(check_announces(&meta).is_err());
        meta.announce_list.clear();
        assert!(!check_announces(&meta)?);
        meta.announce = None;
        assert!(check_announces(&meta).is_err());
        Ok(())
    }
}
