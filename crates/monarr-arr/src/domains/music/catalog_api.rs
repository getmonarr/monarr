mod history;
mod rescan;
pub use history::music_history_records;
pub use rescan::rescan_artist_folder;

use super::MusicCatalogModule;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdScheme, MediaKind, MonarrError, Result,
};
use monarr_db::{CatalogCoverage, Database, MediaFileDetailsRow, MediaFileEntry};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Component;

const COMPAT_DOMAIN: &str = "lidarr";
const ENTITY_ARTIST: &str = "artist";
const ENTITY_ALBUM: &str = "album";
const ENTITY_EDITION: &str = "edition";
const ENTITY_TRACK: &str = "track";
const ENTITY_TRACK_FILE: &str = "track_file";

/// Build a read-only Lidarr v1 compatible music catalog snapshot from native Monarr tables
/// and live verified filesystem evidence.
pub async fn music_catalog_snapshot(
    db: &Database,
    artist_id: Option<u64>,
) -> Result<serde_json::Value> {
    if let Some(id) = artist_id {
        if id == 0 || i32::try_from(id).is_err() {
            return Ok(empty_snapshot());
        }
    }

    let mut artists = db.list_catalog_items(Some(MediaKind::Music)).await?;
    artists.sort_by(|a, b| a.id.cmp(&b.id));

    if artists.is_empty() {
        return Ok(empty_snapshot());
    }

    validate_artist_items(&artists)?;

    let artist_compat_entries: Vec<(String, Option<u64>)> = artists
        .iter()
        .map(|item| {
            (
                item.id.clone(),
                preferred_compat_id(item.metadata_json.get("source_artist_id")),
            )
        })
        .collect();
    let artist_compat_map = db
        .get_or_assign_compat_ids_batch(COMPAT_DOMAIN, ENTITY_ARTIST, &artist_compat_entries)
        .await?;

    let mut scoped_artists: Vec<(i32, CatalogItem)> = Vec::new();
    let mut seen_artist_compat = HashSet::new();
    for item in artists {
        let raw_id = *artist_compat_map.get(&item.id).ok_or_else(|| {
            MonarrError::Policy(format!("missing artist compat id for '{}'", item.id))
        })?;
        let cid = compat_id_i32(raw_id, ENTITY_ARTIST, &item.id)?;
        if !seen_artist_compat.insert(cid) {
            return Err(MonarrError::Policy(format!(
                "duplicate artist compat id {cid}"
            )));
        }
        if artist_id.is_none_or(|target| target == cid as u64) {
            scoped_artists.push((cid, item));
        }
    }

    if scoped_artists.is_empty() {
        return Ok(empty_snapshot());
    }

    scoped_artists.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));

    let mut artist_resources = Vec::with_capacity(scoped_artists.len());
    let mut album_resources = Vec::new();
    let mut track_resources = Vec::new();
    let mut track_file_resources = Vec::new();

    let profiles = db.list_quality_profiles(Some(MediaKind::Music)).await?;
    let mut item_tags = db.list_item_tags_by_kind(Some(MediaKind::Music)).await?;
    let tags = db.list_tags().await?;

    for (artist_cid, item) in &scoped_artists {
        let mut projected = project_artist_catalog(db, *artist_cid, item).await?;
        let wanted = item.quality_profile.trim();
        if let Some(profile) = profiles.iter().find(|p| {
            p.compat_id.to_string() == wanted
                || p.id == wanted
                || p.name.eq_ignore_ascii_case(wanted)
        }) {
            projected.artist["qualityProfileId"] = json!(profile.compat_id);
        }
        let labels = item_tags.remove(&item.id).unwrap_or_default();
        let numbers: Vec<u64> = tags
            .iter()
            .filter(|tag| !tag.id.starts_with("radarr:") && labels.contains(&tag.label))
            .map(|tag| monarr_db::tag_compat_id(&tag.id, "sonarr:"))
            .collect();
        projected.artist["tags"] = json!(numbers);
        artist_resources.push(projected.artist);
        album_resources.extend(projected.albums);
        track_resources.extend(projected.tracks);
        track_file_resources.extend(projected.track_files);
    }

    Ok(json!({
        "artists": artist_resources,
        "albums": album_resources,
        "tracks": track_resources,
        "trackFiles": track_file_resources,
    }))
}

fn empty_snapshot() -> Value {
    json!({
        "artists": [],
        "albums": [],
        "tracks": [],
        "trackFiles": [],
    })
}

struct ProjectedArtistCatalog {
    artist: Value,
    albums: Vec<Value>,
    tracks: Vec<Value>,
    track_files: Vec<Value>,
}

struct VerifiedTrackEvidence<'a> {
    file: &'a MediaFileEntry,
    detail: &'a MediaFileDetailsRow,
    compat_id: i32,
}

async fn project_artist_catalog(
    db: &Database,
    artist_cid: i32,
    item: &CatalogItem,
) -> Result<ProjectedArtistCatalog> {
    let safe_title = validated_artist_folder(item)?;
    let nodes = db.list_catalog_nodes(&item.id).await?;
    let external_ids = db.list_external_ids(&item.id).await?;
    let details = db.list_media_file_details_for_item(&item.id).await?;
    let file_ids: Vec<String> = details.iter().map(|d| d.media_file_id.clone()).collect();
    let verified_files = db.verified_media_files(&file_ids).await?;
    let inspection = {
        let item_c = item.clone();
        let nodes_c = nodes.clone();
        let details_c = details.clone();
        let verified_c = verified_files.clone();
        tokio::task::spawn_blocking(move || {
            MusicCatalogModule::inspect_artist_with_evidence(
                &item_c,
                &nodes_c,
                &details_c,
                &verified_c,
            )
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("music inspection task failed: {e}")))??
    };

    let validated = validate_artist_nodes(item, &nodes)?;

    let album_entries: Vec<(String, Option<u64>)> = validated
        .albums
        .iter()
        .map(|n| {
            (
                n.id.clone(),
                preferred_compat_id(n.domain_meta.get("source_album_id")),
            )
        })
        .collect();
    let album_compat = db
        .get_or_assign_compat_ids_batch(COMPAT_DOMAIN, ENTITY_ALBUM, &album_entries)
        .await?;

    let edition_entries: Vec<(String, Option<u64>)> = validated
        .editions
        .iter()
        .map(|n| {
            (
                n.id.clone(),
                preferred_compat_id(n.domain_meta.get("source_release_id")),
            )
        })
        .collect();
    let edition_compat = db
        .get_or_assign_compat_ids_batch(COMPAT_DOMAIN, ENTITY_EDITION, &edition_entries)
        .await?;

    let track_entries: Vec<(String, Option<u64>)> = validated
        .tracks
        .iter()
        .map(|n| {
            (
                n.id.clone(),
                preferred_compat_id(n.domain_meta.get("source_track_id")),
            )
        })
        .collect();
    let track_compat = db
        .get_or_assign_compat_ids_batch(COMPAT_DOMAIN, ENTITY_TRACK, &track_entries)
        .await?;

    let obligation_by_node: HashMap<&str, &super::MusicPositionObligation> = inspection
        .obligations
        .iter()
        .map(|ob| (ob.node_id.as_str(), ob))
        .collect();

    let canonical_root = (!item
        .root_path
        .components()
        .any(|c| c == Component::ParentDir))
    .then(|| std::fs::canonicalize(&item.root_path).ok())
    .flatten();

    let matched_files = match_verified_track_files(
        item,
        canonical_root.as_deref(),
        &validated.track_by_id,
        &obligation_by_node,
        &details,
        &verified_files,
    );

    let mut active_file_entries: Vec<(String, Option<u64>)> = matched_files
        .values()
        .map(|(file, _)| (file.id.clone(), None))
        .collect();
    active_file_entries.sort_by(|a, b| a.0.cmp(&b.0));
    active_file_entries.dedup_by(|a, b| a.0 == b.0);
    let track_file_compat = db
        .get_or_assign_compat_ids_batch(COMPAT_DOMAIN, ENTITY_TRACK_FILE, &active_file_entries)
        .await?;
    let badge_ids: Vec<_> = active_file_entries.into_iter().map(|(id, _)| id).collect();
    let badges = db.monarr_verified_files(&badge_ids).await?;

    let mut evidence_by_track_id: HashMap<&str, VerifiedTrackEvidence<'_>> = HashMap::new();
    for (track_node_id, (file, detail)) in &matched_files {
        let raw_tf_id = *track_file_compat.get(&file.id).ok_or_else(|| {
            MonarrError::Policy(format!("missing track file compat id for '{}'", file.id))
        })?;
        let tf_cid = compat_id_i32(raw_tf_id, ENTITY_TRACK_FILE, &file.id)?;
        evidence_by_track_id.insert(
            *track_node_id,
            VerifiedTrackEvidence {
                file,
                detail,
                compat_id: tf_cid,
            },
        );
    }

    let mut album_cid_by_node: HashMap<&str, i32> = HashMap::new();
    for album_node in &validated.albums {
        let raw = *album_compat.get(&album_node.id).ok_or_else(|| {
            MonarrError::Policy(format!("missing album compat id for '{}'", album_node.id))
        })?;
        album_cid_by_node.insert(
            album_node.id.as_str(),
            compat_id_i32(raw, ENTITY_ALBUM, &album_node.id)?,
        );
    }

    let mut edition_cid_by_node: HashMap<&str, i32> = HashMap::new();
    for edition_node in &validated.editions {
        let raw = *edition_compat.get(&edition_node.id).ok_or_else(|| {
            MonarrError::Policy(format!(
                "missing edition compat id for '{}'",
                edition_node.id
            ))
        })?;
        edition_cid_by_node.insert(
            edition_node.id.as_str(),
            compat_id_i32(raw, ENTITY_EDITION, &edition_node.id)?,
        );
    }

    let mut track_cid_by_node: HashMap<&str, i32> = HashMap::new();
    for track_node in &validated.tracks {
        let raw = *track_compat.get(&track_node.id).ok_or_else(|| {
            MonarrError::Policy(format!("missing track compat id for '{}'", track_node.id))
        })?;
        track_cid_by_node.insert(
            track_node.id.as_str(),
            compat_id_i32(raw, ENTITY_TRACK, &track_node.id)?,
        );
    }

    let mut editions_by_album: HashMap<&str, Vec<&CatalogNode>> = HashMap::new();
    for edition_node in &validated.editions {
        let album_node_id = edition_node.parent_node_id.as_deref().unwrap_or_default();
        editions_by_album
            .entry(album_node_id)
            .or_default()
            .push(*edition_node);
    }
    for list in editions_by_album.values_mut() {
        list.sort_by_key(|e| edition_cid_by_node[e.id.as_str()]);
    }

    let mut tracks_by_edition: HashMap<&str, Vec<&CatalogNode>> = HashMap::new();
    for track_node in &validated.tracks {
        let edition_node_id = track_node.parent_node_id.as_deref().unwrap_or_default();
        tracks_by_edition
            .entry(edition_node_id)
            .or_default()
            .push(*track_node);
    }
    for list in tracks_by_edition.values_mut() {
        list.sort_by_key(|t| {
            (
                t.secondary_index.unwrap_or(0),
                t.index_number.unwrap_or(0),
                track_cid_by_node[t.id.as_str()],
            )
        });
    }

    let mut sorted_albums: Vec<&CatalogNode> = validated.albums.clone();
    sorted_albums.sort_by_key(|a| album_cid_by_node[a.id.as_str()]);

    let mut album_resources = Vec::with_capacity(sorted_albums.len());
    let mut track_resources = Vec::new();
    let mut track_file_by_cid: BTreeMap<i32, Value> = BTreeMap::new();

    let mut artist_track_count: i32 = 0;
    let mut artist_total_track_count: i32 = 0;
    let mut artist_track_file_count: i32 = 0;
    let mut artist_file_sizes: HashMap<i32, i64> = HashMap::new();

    for album_node in sorted_albums {
        let album_cid = album_cid_by_node[album_node.id.as_str()];
        let album_editions = editions_by_album
            .get(album_node.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut release_resources = Vec::with_capacity(album_editions.len());
        let mut primary_media: Option<Vec<Value>> = None;
        let mut max_medium_count: i32 = 0;

        let mut album_track_count: i32 = 0;
        let mut album_total_track_count: i32 = 0;
        let mut album_track_file_count: i32 = 0;
        let mut album_file_sizes: HashMap<i32, i64> = HashMap::new();

        for edition_node in album_editions {
            let edition_cid = edition_cid_by_node[edition_node.id.as_str()];
            let edition_tracks = tracks_by_edition
                .get(edition_node.id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let media = build_media_resources(edition_tracks);
            let medium_count = if !media.is_empty() {
                media.len() as i32
            } else {
                meta_i32(&edition_node.domain_meta, "medium_count").max(0)
            };
            max_medium_count = max_medium_count.max(medium_count);
            if primary_media.is_none() || edition_node.monitored {
                primary_media = Some(media.clone());
            }

            let release_track_count = if !edition_tracks.is_empty() {
                edition_tracks.len() as i32
            } else {
                meta_i32(&edition_node.domain_meta, "track_count").max(0)
            };

            release_resources.push(build_album_release_resource(
                edition_cid,
                album_cid,
                edition_node,
                release_track_count,
                medium_count,
                media,
            ));

            for track_node in edition_tracks {
                let track_cid = track_cid_by_node[track_node.id.as_str()];
                let evidence = evidence_by_track_id.get(track_node.id.as_str());
                let (track_file_id, track_file_json, has_file) = match evidence {
                    Some(ev) => {
                        let tf_json = build_track_file_resource(
                            ev.compat_id,
                            artist_cid,
                            album_cid,
                            ev.file,
                            ev.detail,
                            track_node,
                            ev.file.is_monarr_verified(&badges),
                        );
                        let sz = i64::try_from(ev.file.size_bytes).unwrap_or(i64::MAX);
                        album_file_sizes.entry(ev.compat_id).or_insert(sz);
                        artist_file_sizes.entry(ev.compat_id).or_insert(sz);
                        track_file_by_cid
                            .entry(ev.compat_id)
                            .or_insert_with(|| tf_json.clone());
                        (ev.compat_id, tf_json, true)
                    }
                    None => (0, Value::Null, false),
                };

                // Only monitored tracks on monitored editions/albums/artists count as wanted.
                let is_wanted_track = item.monitored
                    && album_node.monitored
                    && edition_node.monitored
                    && track_node.monitored;
                if is_wanted_track {
                    album_track_count += 1;
                    if has_file {
                        album_track_file_count += 1;
                    }
                }
                if edition_node.monitored {
                    album_total_track_count += 1;
                }

                track_resources.push(build_track_resource(
                    track_cid,
                    artist_cid,
                    album_cid,
                    edition_cid,
                    track_node,
                    track_file_id,
                    track_file_json,
                    has_file,
                ));
            }
        }

        let album_size_on_disk: i64 = album_file_sizes.values().sum();
        let album_percent = if album_track_count > 0 {
            (f64::from(album_track_file_count) / f64::from(album_track_count)) * 100.0
        } else {
            0.0
        };

        artist_track_count += album_track_count;
        artist_total_track_count += album_total_track_count;
        artist_track_file_count += album_track_file_count;

        album_resources.push(build_album_resource(
            album_cid,
            artist_cid,
            album_node,
            max_medium_count,
            primary_media.unwrap_or_default(),
            release_resources,
            json!({
                "trackFileCount": album_track_file_count,
                "trackCount": album_track_count,
                "totalTrackCount": album_total_track_count,
                "sizeOnDisk": album_size_on_disk,
                "percentOfTracks": album_percent,
            }),
        ));
    }

    track_resources.sort_by_key(|t| {
        (
            t["artistId"].as_i64().unwrap_or(0),
            t["albumId"].as_i64().unwrap_or(0),
            t["albumReleaseId"].as_i64().unwrap_or(0),
            t["mediumNumber"].as_i64().unwrap_or(0),
            t["trackNumber"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0),
            t["id"].as_i64().unwrap_or(0),
        )
    });

    let track_file_resources: Vec<Value> = track_file_by_cid.into_values().collect();
    let artist_size_on_disk: i64 = artist_file_sizes.values().sum();
    let artist_percent = if artist_track_count > 0 {
        (f64::from(artist_track_file_count) / f64::from(artist_track_count)) * 100.0
    } else {
        0.0
    };

    let artist_resource = build_artist_resource(
        artist_cid,
        item,
        &safe_title,
        &external_ids,
        json!({
            "albumCount": album_resources.len() as i32,
            "trackFileCount": artist_track_file_count,
            "trackCount": artist_track_count,
            "totalTrackCount": artist_total_track_count,
            "sizeOnDisk": artist_size_on_disk,
            "percentOfTracks": artist_percent,
        }),
    );

    Ok(ProjectedArtistCatalog {
        artist: artist_resource,
        albums: album_resources,
        tracks: track_resources,
        track_files: track_file_resources,
    })
}

fn validate_artist_items(artists: &[CatalogItem]) -> Result<()> {
    let mut seen_ids = HashSet::new();
    let mut seen_foreign_ids = HashSet::new();
    for item in artists {
        if item.kind != MediaKind::Music {
            return Err(MonarrError::Policy(format!(
                "expected music catalog item, got '{}'",
                item.kind.as_str()
            )));
        }
        if item.id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "music catalog item id must not be empty".to_string(),
            ));
        }
        if item.title.trim().is_empty() {
            return Err(MonarrError::Policy(format!(
                "music catalog item '{}' missing artist title",
                item.id
            )));
        }
        validated_artist_folder(item)?;
        if !seen_ids.insert(item.id.as_str()) {
            return Err(MonarrError::Policy(format!(
                "duplicate music catalog item id '{}'",
                item.id
            )));
        }
        if let Some(foreign) = extract_artist_foreign_id(item, &[]) {
            if !seen_foreign_ids.insert(foreign.clone()) {
                return Err(MonarrError::Policy(format!(
                    "ambiguous duplicate music foreignArtistId '{foreign}'"
                )));
            }
        }
    }
    Ok(())
}

struct ValidatedArtistNodes<'a> {
    albums: Vec<&'a CatalogNode>,
    editions: Vec<&'a CatalogNode>,
    tracks: Vec<&'a CatalogNode>,
    track_by_id: HashMap<&'a str, &'a CatalogNode>,
}

fn validate_artist_nodes<'a>(
    item: &CatalogItem,
    nodes: &'a [CatalogNode],
) -> Result<ValidatedArtistNodes<'a>> {
    let mut seen_node_ids = HashSet::new();
    let mut albums = Vec::new();
    let mut editions = Vec::new();
    let mut tracks = Vec::new();
    let mut album_ids = HashSet::new();
    let mut edition_ids = HashSet::new();
    let mut seen_album_foreign = HashSet::new();
    let mut seen_edition_foreign = HashSet::new();
    let mut track_by_id = HashMap::new();

    for node in nodes {
        if node.id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "music catalog node id must not be empty".to_string(),
            ));
        }
        if node.catalog_item_id != item.id {
            return Err(MonarrError::Policy(format!(
                "music catalog node '{}' belongs to item '{}' instead of '{}'",
                node.id, node.catalog_item_id, item.id
            )));
        }
        if !seen_node_ids.insert(node.id.as_str()) {
            return Err(MonarrError::Policy(format!(
                "duplicate music catalog node id '{}'",
                node.id
            )));
        }
        match node.node_kind {
            CatalogNodeKind::Album => {
                if node
                    .parent_node_id
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty())
                {
                    return Err(MonarrError::Policy(format!(
                        "music album '{}' must not have a parent_node_id",
                        node.id
                    )));
                }
                if let Some(foreign) = clean_meta_str(&node.domain_meta, "foreign_album_id") {
                    if !seen_album_foreign.insert(foreign.to_ascii_lowercase()) {
                        return Err(MonarrError::Policy(format!(
                            "duplicate music foreignAlbumId '{foreign}' under artist '{}'",
                            item.id
                        )));
                    }
                }
                album_ids.insert(node.id.as_str());
                albums.push(node);
            }
            CatalogNodeKind::Edition => {
                if let Some(foreign) = clean_meta_str(&node.domain_meta, "foreign_release_id") {
                    if !seen_edition_foreign.insert(foreign.to_ascii_lowercase()) {
                        return Err(MonarrError::Policy(format!(
                            "duplicate music foreignReleaseId '{foreign}' under artist '{}'",
                            item.id
                        )));
                    }
                }
                edition_ids.insert(node.id.as_str());
                editions.push(node);
            }
            CatalogNodeKind::Track => {
                track_by_id.insert(node.id.as_str(), node);
                tracks.push(node);
            }
            other => {
                return Err(MonarrError::Policy(format!(
                    "unexpected music catalog node kind '{}' for node '{}'",
                    other.as_str(),
                    node.id
                )));
            }
        }
    }

    for edition in &editions {
        let parent = edition
            .parent_node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(format!(
                    "orphaned music edition '{}' missing parent album id",
                    edition.id
                ))
            })?;
        if !album_ids.contains(parent) {
            return Err(MonarrError::Policy(format!(
                "orphaned or cross-linked music edition '{}' references missing album '{}'",
                edition.id, parent
            )));
        }
    }

    let mut seen_slots = HashSet::new();
    let mut seen_foreign_tracks = HashSet::new();
    for track in &tracks {
        let edition_id = track
            .parent_node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(format!(
                    "orphaned music track '{}' missing parent edition id",
                    track.id
                ))
            })?;
        if let Some(meta_ed) = clean_meta_str(&track.domain_meta, "edition_id") {
            if meta_ed != edition_id {
                return Err(MonarrError::Policy(format!(
                    "music track '{}' edition_id mismatch between parent_node_id and domain_meta",
                    track.id
                )));
            }
        }
        if !edition_ids.contains(edition_id) {
            return Err(MonarrError::Policy(format!(
                "orphaned or cross-linked music track '{}' references missing edition '{}'",
                track.id, edition_id
            )));
        }
        let pos = track.index_number.filter(|&p| p > 0).ok_or_else(|| {
            MonarrError::Policy(format!(
                "music track '{}' missing positive track position",
                track.id
            ))
        })?;
        let medium = track.secondary_index.filter(|&m| m > 0).ok_or_else(|| {
            MonarrError::Policy(format!(
                "music track '{}' missing positive medium number",
                track.id
            ))
        })?;
        if !seen_slots.insert((edition_id, medium, pos)) {
            return Err(MonarrError::Policy(format!(
                "duplicate music track slot ({medium}, {pos}) in edition '{edition_id}'"
            )));
        }
        if let Some(foreign_track_id) = clean_meta_str(&track.domain_meta, "foreign_track_id") {
            if !seen_foreign_tracks.insert((edition_id, foreign_track_id.to_ascii_lowercase())) {
                return Err(MonarrError::Policy(format!(
                    "duplicate music foreignTrackId '{foreign_track_id}' in edition '{edition_id}'"
                )));
            }
        }
    }

    Ok(ValidatedArtistNodes {
        albums,
        editions,
        tracks,
        track_by_id,
    })
}

fn match_verified_track_files<'a>(
    item: &CatalogItem,
    canonical_root: Option<&std::path::Path>,
    track_by_id: &HashMap<&str, &CatalogNode>,
    obligation_by_node: &HashMap<&str, &super::MusicPositionObligation>,
    details: &'a [MediaFileDetailsRow],
    verified_files: &'a HashMap<String, MediaFileEntry>,
) -> HashMap<&'a str, (&'a MediaFileEntry, &'a MediaFileDetailsRow)> {
    let mut matched: HashMap<&str, (&MediaFileEntry, &MediaFileDetailsRow)> = HashMap::new();
    let Some(root_canon) = canonical_root else {
        return matched;
    };

    for detail in details {
        let Some(file) = verified_files.get(&detail.media_file_id) else {
            continue;
        };
        if file.catalog_item_id != item.id
            || !CatalogCoverage::accepts(MediaKind::Music, &file.path)
        {
            continue;
        }
        let Some(rel_path) =
            MusicCatalogModule::validated_relative_path(root_canon, &item.root_path, &file.path)
        else {
            continue;
        };

        for node_id in &detail.node_ids {
            let Some(node) = track_by_id.get(node_id.as_str()).copied() else {
                continue;
            };
            if !CatalogCoverage::detail_matches_node(detail, node) {
                continue;
            }
            let Some(ob) = obligation_by_node.get(node_id.as_str()) else {
                continue;
            };
            if !ob.covered || ob.relative_path.as_deref() != Some(rel_path.as_str()) {
                continue;
            }
            matched.entry(node_id.as_str()).or_insert((file, detail));
        }
    }

    matched
}

fn build_media_resources(tracks: &[&CatalogNode]) -> Vec<Value> {
    let mut mediums = BTreeSet::new();
    for track in tracks {
        if let Some(m) = track.secondary_index.filter(|&m| m > 0) {
            mediums.insert(m);
        }
    }
    mediums
        .into_iter()
        .map(|medium_number| {
            json!({
                "mediumNumber": medium_number,
                "mediumName": "",
                "mediumFormat": "",
            })
        })
        .collect()
}

fn validated_artist_folder(item: &CatalogItem) -> Result<String> {
    if item.root_path.as_os_str().is_empty() {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' missing root_path",
            item.id
        )));
    }
    if !item.root_path.is_absolute() {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' root_path must be absolute",
            item.id
        )));
    }
    if item
        .root_path
        .to_string_lossy()
        .chars()
        .any(|c| c.is_control())
    {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' root_path contains control characters",
            item.id
        )));
    }
    if item
        .root_path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' root_path contains dot or traversal component",
            item.id
        )));
    }
    if item.title.chars().any(|c| c.is_control()) {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' title contains control characters",
            item.id
        )));
    }
    let raw_trimmed = item.title.trim();
    if raw_trimmed.is_empty() || raw_trimmed == "." || raw_trimmed == ".." {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' has unsafe artist title '{}'",
            item.id, raw_trimmed
        )));
    }

    let safe_title = crate::sanitize_path_segment(&item.title);
    if safe_title.is_empty() || safe_title == "." || safe_title == ".." {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' produces unsafe artist folder '{}'",
            item.id, safe_title
        )));
    }
    if safe_title.chars().any(|c| c.is_control()) {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' artist folder contains control characters",
            item.id
        )));
    }
    let mut comps = std::path::Path::new(&safe_title).components();
    if !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(MonarrError::Policy(format!(
            "music catalog item '{}' artist folder '{}' is not a single normal path segment",
            item.id, safe_title
        )));
    }

    let artist_dir = item.root_path.join(&safe_title);
    if let Ok(meta) = std::fs::symlink_metadata(&artist_dir) {
        let is_symlink = meta.file_type().is_symlink();
        let canon_root = std::fs::canonicalize(&item.root_path).map_err(|e| {
            MonarrError::Policy(format!(
                "music catalog item '{}' root_path canonicalization failed: {e}",
                item.id
            ))
        })?;
        let canon_artist = std::fs::canonicalize(&artist_dir).map_err(|e| {
            MonarrError::Policy(format!(
                "music catalog item '{}' artist folder '{}' failed symlink/path verification: {e}",
                item.id, safe_title
            ))
        })?;
        if !canon_artist.starts_with(&canon_root) || (is_symlink && canon_artist == canon_root) {
            return Err(MonarrError::Policy(format!(
                "music catalog item '{}' artist folder '{}' escapes root_path via symlink",
                item.id, safe_title
            )));
        }
    }

    Ok(safe_title)
}

fn normalize_artist_status(item: &CatalogItem) -> Option<&'static str> {
    let candidate = clean_meta_str(&item.metadata_json, "artist_status")
        .or_else(|| clean_meta_str(&item.metadata_json, "status"))
        .unwrap_or_else(|| item.status.trim().to_string());
    match candidate.to_ascii_lowercase().as_str() {
        "continuing" => Some("continuing"),
        "ended" => Some("ended"),
        "deleted" => Some("deleted"),
        _ => None,
    }
}

fn normalize_monitor_new_items(meta: &Value) -> Option<&'static str> {
    let candidate = clean_meta_str(meta, "monitor_new_items")
        .or_else(|| clean_meta_str(meta, "monitorNewItems"))?;
    match candidate.to_ascii_lowercase().as_str() {
        "all" => Some("all"),
        "none" => Some("none"),
        "new" => Some("new"),
        _ => None,
    }
}

fn normalize_custom_formats(val: &Value) -> Vec<Value> {
    let Some(items) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in items {
        match entry {
            Value::String(label) => {
                let trimmed = label.trim();
                if !trimmed.is_empty() {
                    out.push(json!({ "name": trimmed }));
                }
            }
            Value::Object(map) => {
                let Some(name) = map
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let mut cf = Map::new();
                if let Some(id) = map.get("id").and_then(Value::as_i64).filter(|&id| id > 0) {
                    cf.insert("id".to_string(), json!(id));
                }
                cf.insert("name".to_string(), json!(name));
                out.push(Value::Object(cf));
            }
            _ => {}
        }
    }
    out
}

fn build_artist_resource(
    artist_cid: i32,
    item: &CatalogItem,
    safe_title: &str,
    external_ids: &[monarr_core::ExternalIdRef],
    statistics: Value,
) -> Value {
    let root_folder_path = item.root_path.to_string_lossy().into_owned();
    let path_str = item
        .root_path
        .join(safe_title)
        .to_string_lossy()
        .into_owned();
    let clean_name: String = item
        .title
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let sort_name = item.title.trim().to_ascii_lowercase();

    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(artist_cid));
    obj.insert("artistName".to_string(), json!(item.title));
    obj.insert("path".to_string(), json!(path_str));
    obj.insert("rootFolderPath".to_string(), json!(root_folder_path));
    obj.insert("folder".to_string(), json!(safe_title));
    obj.insert("monitored".to_string(), json!(item.monitored));
    obj.insert("cleanName".to_string(), json!(clean_name));
    obj.insert("sortName".to_string(), json!(sort_name));
    obj.insert("added".to_string(), json!(item.created_at.to_rfc3339()));
    obj.insert("statistics".to_string(), statistics);

    if let Some(status) = normalize_artist_status(item) {
        obj.insert("status".to_string(), json!(status));
        obj.insert("ended".to_string(), json!(status == "ended"));
    } else if let Some(ended) = item.metadata_json.get("ended").and_then(Value::as_bool) {
        obj.insert("ended".to_string(), json!(ended));
    }

    if let Some(monitor_new_items) = normalize_monitor_new_items(&item.metadata_json) {
        obj.insert("monitorNewItems".to_string(), json!(monitor_new_items));
    }

    if let Some(foreign_artist_id) = extract_artist_foreign_id(item, external_ids) {
        obj.insert("foreignArtistId".to_string(), json!(foreign_artist_id));
        obj.insert("mbId".to_string(), json!(foreign_artist_id));
    }
    if let Some(tadb_id) = item
        .metadata_json
        .get("tadb_id")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        obj.insert("tadbId".to_string(), json!(tadb_id));
    }
    if let Some(discogs_id) = item
        .metadata_json
        .get("discogs_id")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        obj.insert("discogsId".to_string(), json!(discogs_id));
    }
    if let Some(all_music_id) = clean_meta_str(&item.metadata_json, "all_music_id") {
        obj.insert("allMusicId".to_string(), json!(all_music_id));
    }
    if let Some(overview) = clean_meta_str(&item.metadata_json, "overview") {
        obj.insert("overview".to_string(), json!(overview));
    }
    if let Some(artist_type) = clean_meta_str(&item.metadata_json, "artist_type") {
        obj.insert("artistType".to_string(), json!(artist_type));
    }
    if let Some(disambiguation) = clean_meta_str(&item.metadata_json, "disambiguation") {
        obj.insert("disambiguation".to_string(), json!(disambiguation));
    }
    if let Some(qp_id) = item
        .metadata_json
        .get("quality_profile_id")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .filter(|&v| v > 0)
    {
        obj.insert("qualityProfileId".to_string(), json!(qp_id));
    }
    if let Some(mp_id) = item
        .metadata_json
        .get("metadata_profile_id")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .filter(|&v| v > 0)
    {
        obj.insert("metadataProfileId".to_string(), json!(mp_id));
    }

    Value::Object(obj)
}

fn build_album_resource(
    album_cid: i32,
    artist_cid: i32,
    node: &CatalogNode,
    medium_count: i32,
    media: Vec<Value>,
    releases: Vec<Value>,
    statistics: Value,
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(album_cid));
    obj.insert("title".to_string(), json!(node.title));
    obj.insert("artistId".to_string(), json!(artist_cid));
    obj.insert("monitored".to_string(), json!(node.monitored));
    obj.insert("mediumCount".to_string(), json!(medium_count));
    obj.insert("media".to_string(), json!(media));
    obj.insert("releases".to_string(), json!(releases));
    obj.insert("statistics".to_string(), statistics);

    if let Some(foreign_album_id) = clean_meta_str(&node.domain_meta, "foreign_album_id") {
        obj.insert("foreignAlbumId".to_string(), json!(foreign_album_id));
    }
    if let Some(album_type) = clean_meta_str(&node.domain_meta, "album_type") {
        obj.insert("albumType".to_string(), json!(album_type));
    }
    if let Some(arr) = node
        .domain_meta
        .get("secondary_types")
        .and_then(Value::as_array)
    {
        let secondary_types: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(ToOwned::to_owned)
            .collect();
        if !secondary_types.is_empty() {
            obj.insert("secondaryTypes".to_string(), json!(secondary_types));
        }
    }
    if let Some(release_date) = node.air_or_release_at {
        obj.insert("releaseDate".to_string(), json!(release_date.to_rfc3339()));
    }
    if let Some(overview) = clean_meta_str(&node.domain_meta, "overview") {
        obj.insert("overview".to_string(), json!(overview));
    }
    if let Some(disambiguation) = clean_meta_str(&node.domain_meta, "disambiguation") {
        obj.insert("disambiguation".to_string(), json!(disambiguation));
    }
    if let Some(any_release_ok) = node
        .domain_meta
        .get("any_release_ok")
        .and_then(Value::as_bool)
    {
        obj.insert("anyReleaseOk".to_string(), json!(any_release_ok));
    }
    if let Some(duration) = node
        .domain_meta
        .get("duration")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        obj.insert("duration".to_string(), json!(duration));
    }

    Value::Object(obj)
}

fn build_album_release_resource(
    edition_cid: i32,
    album_cid: i32,
    node: &CatalogNode,
    track_count: i32,
    medium_count: i32,
    media: Vec<Value>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(edition_cid));
    obj.insert("albumId".to_string(), json!(album_cid));
    obj.insert("title".to_string(), json!(node.title));
    obj.insert("trackCount".to_string(), json!(track_count));
    obj.insert("media".to_string(), json!(media));
    obj.insert("mediumCount".to_string(), json!(medium_count));
    obj.insert("monitored".to_string(), json!(node.monitored));

    if let Some(foreign_release_id) = clean_meta_str(&node.domain_meta, "foreign_release_id") {
        obj.insert("foreignReleaseId".to_string(), json!(foreign_release_id));
    }
    if let Some(release_status) = clean_meta_str(&node.domain_meta, "release_status")
        .or_else(|| clean_meta_str(&node.domain_meta, "status"))
    {
        obj.insert("status".to_string(), json!(release_status));
    }
    if let Some(duration) = node
        .domain_meta
        .get("duration")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        obj.insert("duration".to_string(), json!(duration));
    }
    if let Some(disambiguation) = clean_meta_str(&node.domain_meta, "disambiguation") {
        obj.insert("disambiguation".to_string(), json!(disambiguation));
    }
    if let Some(format) = clean_meta_str(&node.domain_meta, "format") {
        obj.insert("format".to_string(), json!(format));
    }

    Value::Object(obj)
}

#[allow(clippy::too_many_arguments)]
fn build_track_resource(
    track_cid: i32,
    artist_cid: i32,
    album_cid: i32,
    edition_cid: i32,
    node: &CatalogNode,
    track_file_id: i32,
    track_file_json: Value,
    has_file: bool,
) -> Value {
    let position = node.index_number.unwrap_or(0);
    let medium_number = node.secondary_index.unwrap_or(0);
    let track_number =
        clean_meta_str(&node.domain_meta, "track_number").unwrap_or_else(|| position.to_string());
    let absolute_track_number = node
        .domain_meta
        .get("absolute_track_number")
        .and_then(|v| v.as_i64())
        .and_then(|v| i32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(position);

    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(track_cid));
    obj.insert("artistId".to_string(), json!(artist_cid));
    obj.insert("trackFileId".to_string(), json!(track_file_id));
    obj.insert("albumId".to_string(), json!(album_cid));
    obj.insert("albumReleaseId".to_string(), json!(edition_cid));
    obj.insert(
        "absoluteTrackNumber".to_string(),
        json!(absolute_track_number),
    );
    obj.insert("trackNumber".to_string(), json!(track_number));
    obj.insert("title".to_string(), json!(node.title));
    obj.insert("trackFile".to_string(), track_file_json);
    obj.insert("mediumNumber".to_string(), json!(medium_number));
    obj.insert("hasFile".to_string(), json!(has_file));

    if let Some(foreign_track_id) = clean_meta_str(&node.domain_meta, "foreign_track_id") {
        obj.insert("foreignTrackId".to_string(), json!(foreign_track_id));
    }
    if let Some(foreign_recording_id) = clean_meta_str(&node.domain_meta, "recording_id") {
        obj.insert(
            "foreignRecordingId".to_string(),
            json!(foreign_recording_id),
        );
    }
    if let Some(explicit) = node.domain_meta.get("explicit").and_then(Value::as_bool) {
        obj.insert("explicit".to_string(), json!(explicit));
    }
    if let Some(duration) = node
        .domain_meta
        .get("duration")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        obj.insert("duration".to_string(), json!(duration));
    }

    Value::Object(obj)
}

fn build_track_file_resource(
    track_file_cid: i32,
    artist_cid: i32,
    album_cid: i32,
    file: &MediaFileEntry,
    detail: &MediaFileDetailsRow,
    track_node: &CatalogNode,
    monarr_verified: bool,
) -> Value {
    let custom_formats = normalize_custom_formats(&detail.custom_formats_json);

    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(track_file_cid));
    obj.insert("artistId".to_string(), json!(artist_cid));
    obj.insert("albumId".to_string(), json!(album_cid));
    obj.insert("path".to_string(), json!(file.path.to_string_lossy()));
    obj.insert("monarrVerified".to_string(), json!(monarr_verified));
    obj.insert(
        "size".to_string(),
        json!(i64::try_from(file.size_bytes).unwrap_or(i64::MAX)),
    );
    obj.insert(
        "dateAdded".to_string(),
        json!(file.imported_at.to_rfc3339()),
    );
    obj.insert("customFormats".to_string(), json!(custom_formats));
    obj.insert(
        "qualityCutoffNotMet".to_string(),
        json!(!track_node.cutoff_met),
    );

    if let Some(scene_name) = detail
        .scene_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("sceneName".to_string(), json!(scene_name));
    }
    if let Some(release_group) = detail
        .release_group
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("releaseGroup".to_string(), json!(release_group));
    }
    if detail
        .quality_json
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        obj.insert("quality".to_string(), detail.quality_json.clone());
    }

    Value::Object(obj)
}

fn extract_artist_foreign_id(
    item: &CatalogItem,
    external_ids: &[monarr_core::ExternalIdRef],
) -> Option<String> {
    if let Some(s) = clean_meta_str(&item.metadata_json, "foreign_artist_id") {
        return Some(s);
    }
    if let Some(ext) = external_ids
        .iter()
        .find(|e| e.scheme == ExternalIdScheme::MusicBrainzArtist && !e.value.trim().is_empty())
    {
        return Some(ext.value.trim().to_string());
    }
    item.external_id
        .as_deref()
        .and_then(|s| s.strip_prefix("musicbrainz_artist:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn clean_meta_str(meta: &Value, key: &str) -> Option<String> {
    meta.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn meta_i32(meta: &Value, key: &str) -> i32 {
    meta.get(key)
        .and_then(|v| v.as_i64())
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0)
}

fn preferred_compat_id(val: Option<&Value>) -> Option<u64> {
    let raw = val?.as_i64()?;
    if raw > 0 && raw <= i64::from(i32::MAX) {
        u64::try_from(raw).ok()
    } else {
        None
    }
}

fn compat_id_i32(raw: u64, label: &str, internal_id: &str) -> Result<i32> {
    let id = i32::try_from(raw).map_err(|_| {
        MonarrError::Policy(format!(
            "lidarr compat id {raw} for {label} '{internal_id}' exceeds int32"
        ))
    })?;
    if id <= 0 {
        return Err(MonarrError::Policy(format!(
            "lidarr compat id {id} for {label} '{internal_id}' must be positive"
        )));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::NodeStatus;
    use monarr_db::MediaFileEntry;
    use std::fs;
    use std::path::Path;

    fn make_artist(id: &str, root: &Path, mbid: &str, source_id: i64) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Music,
            title: "Test Artist".to_string(),
            year: Some(2024),
            external_id: Some(format!("musicbrainz_artist:{mbid}")),
            monitored: true,
            quality_profile: "lossless".to_string(),
            root_path: root.to_path_buf(),
            status: "wanted".to_string(),
            metadata_json: json!({
                "foreign_artist_id": mbid,
                "source_artist_id": source_id,
            }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_album_node(id: &str, artist_id: &str, title: &str, foreign_id: &str) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Album,
            index_number: None,
            secondary_index: None,
            title: title.to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "foreign_album_id": foreign_id,
                "album_type": "Album",
            }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_edition_node(
        id: &str,
        artist_id: &str,
        album_id: &str,
        title: &str,
        foreign_id: &str,
        monitored: bool,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some(album_id.to_string()),
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: title.to_string(),
            monitored,
            air_or_release_at: None,
            status: if monitored {
                NodeStatus::Wanted
            } else {
                NodeStatus::Unmonitored
            },
            cutoff_met: false,
            domain_meta: json!({
                "foreign_release_id": foreign_id,
            }),
            created_at: now,
            updated_at: now,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_track_node(
        id: &str,
        artist_id: &str,
        edition_id: &str,
        medium: i32,
        position: i32,
        monitored: bool,
        status: NodeStatus,
        foreign_track_id: &str,
        recording_id: &str,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some(edition_id.to_string()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(position),
            secondary_index: Some(medium),
            title: format!("Track {medium}-{position}"),
            monitored,
            air_or_release_at: None,
            status,
            cutoff_met: status == NodeStatus::Available,
            domain_meta: json!({
                "edition_id": edition_id,
                "foreign_track_id": foreign_track_id,
                "recording_id": recording_id,
                "track_number": position.to_string(),
            }),
            created_at: now,
            updated_at: now,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn music_catalog_snapshot_reopen_two_editions_disc_1_2_shared_recording_missing_and_disappeared_file(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("music-snapshot.sqlite");
        let root = dir.path().join("music-root");
        fs::create_dir_all(root.join("deluxe/disc1"))?;
        fs::create_dir_all(root.join("deluxe/disc2"))?;

        let db = Database::open(&db_path)?;
        let artist = make_artist("art-1", &root, "mb-artist-1", 42);
        db.upsert_catalog_item(&artist).await?;

        let album = make_album_node("alb-1", &artist.id, "Double Album", "mb-rg-1");
        let ed_monitored = make_edition_node(
            "ed-deluxe",
            &artist.id,
            &album.id,
            "Deluxe Edition",
            "mb-rel-deluxe",
            true,
        );
        let ed_alternate = make_edition_node(
            "ed-alt",
            &artist.id,
            &album.id,
            "Alternate Unmonitored Edition",
            "mb-rel-alt",
            false,
        );

        let t_d1_p1 = make_track_node(
            "trk-deluxe-d1-p1",
            &artist.id,
            &ed_monitored.id,
            1,
            1,
            true,
            NodeStatus::Available,
            "mb-trk-d1-1",
            "mb-rec-shared",
        );
        let t_d1_p2_missing = make_track_node(
            "trk-deluxe-d1-p2",
            &artist.id,
            &ed_monitored.id,
            1,
            2,
            true,
            // Deliberately set Available flag even though no file exists on disk.
            NodeStatus::Available,
            "mb-trk-d1-2",
            "mb-rec-missing",
        );
        let t_d2_p1 = make_track_node(
            "trk-deluxe-d2-p1",
            &artist.id,
            &ed_monitored.id,
            2,
            1,
            true,
            NodeStatus::Available,
            "mb-trk-d2-1",
            "mb-rec-shared",
        );
        let t_alt_d1_p1 = make_track_node(
            "trk-alt-d1-p1",
            &artist.id,
            &ed_alternate.id,
            1,
            1,
            false,
            NodeStatus::Unmonitored,
            "mb-trk-alt-1",
            "mb-rec-shared",
        );

        db.upsert_catalog_nodes_batch(&[
            album.clone(),
            ed_monitored.clone(),
            ed_alternate.clone(),
            t_d1_p1.clone(),
            t_d1_p2_missing.clone(),
            t_d2_p1.clone(),
            t_alt_d1_p1.clone(),
        ])
        .await?;

        let disc1_path = root.join("deluxe/disc1/01.flac");
        let disc2_path = root.join("deluxe/disc2/01.flac");
        let disc1_bytes = b"disc1-flac-bytes";
        let disc2_bytes = b"disc2-flac-bytes-longer";
        fs::write(&disc1_path, disc1_bytes)?;
        fs::write(&disc2_path, disc2_bytes)?;

        let f_d1 =
            MediaFileEntry::discovered(&artist.id, disc1_path.clone(), &fs::metadata(&disc1_path)?);
        let f_d2 =
            MediaFileEntry::discovered(&artist.id, disc2_path.clone(), &fs::metadata(&disc2_path)?);
        db.register_verified_media(
            std::slice::from_ref(&artist),
            vec![f_d1.clone(), f_d2.clone()],
        )
        .await?;

        let now = Utc::now();
        for (file, node, custom_formats) in [
            (
                &f_d1,
                &t_d1_p1,
                json!(["FLAC 24bit", { "id": 9, "name": "Lossless" }]),
            ),
            (&f_d2, &t_d2_p1, json!([])),
        ] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: vec![node.id.clone()],
                quality_json: json!({ "quality": { "name": "FLAC" } }),
                custom_formats_json: custom_formats,
                release_group: Some("RG".to_string()),
                scene_name: None,
                edition: Some(ed_monitored.id.clone()),
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        let snap = music_catalog_snapshot(&db, None).await?;
        let artists_arr = snap["artists"].as_array().unwrap();
        let albums_arr = snap["albums"].as_array().unwrap();
        let tracks_arr = snap["tracks"].as_array().unwrap();
        let files_arr = snap["trackFiles"].as_array().unwrap();

        assert_eq!(artists_arr.len(), 1);
        assert_eq!(albums_arr.len(), 1);
        assert_eq!(tracks_arr.len(), 4);
        assert_eq!(files_arr.len(), 2);
        for file in files_arr {
            assert!(file["monarrVerified"].is_boolean());
            let track = tracks_arr
                .iter()
                .find(|t| t["trackFileId"] == file["id"])
                .unwrap();
            assert_eq!(track["trackFile"]["monarrVerified"], file["monarrVerified"]);
        }

        let artist_id = artists_arr[0]["id"].as_i64().unwrap();
        assert_eq!(artist_id, 42);
        assert_eq!(
            artists_arr[0]["rootFolderPath"],
            json!(root.to_string_lossy().into_owned())
        );
        assert_ne!(
            artists_arr[0]["rootFolderPath"],
            json!(dir.path().to_string_lossy().into_owned())
        );
        assert_eq!(artists_arr[0]["folder"], json!("Test Artist"));
        assert_eq!(
            artists_arr[0]["path"],
            json!(root.join("Test Artist").to_string_lossy().into_owned())
        );
        // Unknown status/monitorNewItems/ids/dates must be omitted rather than {} or fabricated defaults.
        assert!(artists_arr[0].get("status").is_none());
        assert!(artists_arr[0].get("ended").is_none());
        assert!(artists_arr[0].get("monitorNewItems").is_none());
        assert!(artists_arr[0].get("tadbId").is_none());
        assert!(artists_arr[0].get("discogsId").is_none());
        assert!(albums_arr[0].get("releaseDate").is_none());
        assert!(albums_arr[0]["releases"][0].get("status").is_none());

        let d1_file = files_arr
            .iter()
            .find(|f| f["path"] == json!(disc1_path.to_string_lossy().into_owned()))
            .unwrap();
        assert_eq!(
            d1_file["customFormats"],
            json!([{ "name": "FLAC 24bit" }, { "id": 9, "name": "Lossless" }])
        );

        let album_id = albums_arr[0]["id"].as_i64().unwrap();
        assert!(album_id > 0);
        assert_eq!(albums_arr[0]["releases"].as_array().unwrap().len(), 2);

        // Alternate unmonitored edition must not inflate wanted trackCount (3 monitored, 2 files).
        assert_eq!(albums_arr[0]["statistics"]["trackCount"], json!(3));
        assert_eq!(albums_arr[0]["statistics"]["trackFileCount"], json!(2));
        let expected_bytes = (disc1_bytes.len() + disc2_bytes.len()) as i64;
        assert_eq!(
            albums_arr[0]["statistics"]["sizeOnDisk"],
            json!(expected_bytes)
        );
        assert_eq!(artists_arr[0]["statistics"]["trackCount"], json!(3));
        assert_eq!(artists_arr[0]["statistics"]["trackFileCount"], json!(2));
        assert_eq!(
            artists_arr[0]["statistics"]["sizeOnDisk"],
            json!(expected_bytes)
        );

        // Shared recording preserves separate occurrence IDs, mediumNumber, and albumReleaseId.
        let shared_tracks: Vec<&Value> = tracks_arr
            .iter()
            .filter(|t| t["foreignRecordingId"] == "mb-rec-shared")
            .collect();
        assert_eq!(shared_tracks.len(), 3);
        let unique_track_ids: HashSet<i64> = shared_tracks
            .iter()
            .map(|t| t["id"].as_i64().unwrap())
            .collect();
        assert_eq!(unique_track_ids.len(), 3);
        for t in tracks_arr {
            assert!(t["albumReleaseId"].as_i64().unwrap() > 0);
            assert!(t.get("node_id").is_none());
            assert!(t.get("catalog_item_id").is_none());
        }

        // Missing track must not be credited despite Available status flag.
        let missing_track = tracks_arr
            .iter()
            .find(|t| t["foreignTrackId"] == "mb-trk-d1-2")
            .unwrap();
        assert_eq!(missing_track["hasFile"], json!(false));
        assert_eq!(missing_track["trackFileId"], json!(0));
        assert!(missing_track["trackFile"].is_null());

        drop(db);

        // Reopen DB: compat IDs must remain durable and identical.
        let reopened = Database::open(&db_path)?;
        let scoped = music_catalog_snapshot(&reopened, Some(artist_id as u64)).await?;
        assert_eq!(scoped["artists"][0]["id"], json!(artist_id));
        assert_eq!(scoped["albums"][0]["id"], json!(album_id));
        assert_eq!(scoped["tracks"], snap["tracks"]);
        assert_eq!(scoped["trackFiles"], snap["trackFiles"]);

        // Disappear Disc 2 file from disk; snapshot must drop its bytes and file link.
        fs::remove_file(&disc2_path)?;
        let after_disappear = music_catalog_snapshot(&reopened, Some(artist_id as u64)).await?;
        assert_eq!(after_disappear["trackFiles"].as_array().unwrap().len(), 1);
        assert_eq!(
            after_disappear["albums"][0]["statistics"]["trackCount"],
            json!(3)
        );
        assert_eq!(
            after_disappear["albums"][0]["statistics"]["trackFileCount"],
            json!(1)
        );
        assert_eq!(
            after_disappear["albums"][0]["statistics"]["sizeOnDisk"],
            json!(disc1_bytes.len() as i64)
        );
        let d2_after = after_disappear["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["foreignTrackId"] == "mb-trk-d2-1")
            .unwrap();
        assert_eq!(d2_after["hasFile"], json!(false));
        assert_eq!(d2_after["trackFileId"], json!(0));
        assert!(d2_after["trackFile"].is_null());

        // Non-existent artist scope returns empty arrays.
        let missing_scope = music_catalog_snapshot(&reopened, Some(999_999)).await?;
        assert_eq!(missing_scope, empty_snapshot());

        Ok(())
    }

    #[tokio::test]
    async fn music_catalog_snapshot_rejects_orphaned_cross_linked_and_ambiguous_records(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let artist = make_artist("art-bad", dir.path(), "mb-art-bad", 1);
        db.upsert_catalog_item(&artist).await?;

        // Orphaned edition without a parent album.
        let orphan_edition = make_edition_node(
            "ed-orphan",
            &artist.id,
            "missing-album",
            "Orphan",
            "mb-rel-orphan",
            true,
        );
        db.upsert_catalog_node(&orphan_edition).await?;

        let err = music_catalog_snapshot(&db, None).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");

        Ok(())
    }

    #[tokio::test]
    async fn music_catalog_snapshot_validates_v1_enums_and_sanitized_artist_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music-root");
        fs::create_dir_all(&root)?;

        let db = Database::open_in_memory()?;
        let mut artist = make_artist("art-v1", &root, "mb-art-v1", 7);
        artist.title = "Artist: A/B".to_string();
        artist.status = "continuing".to_string();
        artist.metadata_json = json!({
            "foreign_artist_id": "mb-art-v1",
            "source_artist_id": 7,
            "monitor_new_items": "new",
        });
        artist.quality_profile = "Lossless".to_string();
        db.upsert_catalog_item(&artist).await?;
        for name in ["Any", "Lossless"] {
            db.upsert_quality_profile(&monarr_db::QualityProfileRow {
                id: format!("profile-{name}"),
                name: name.to_string(),
                kind: MediaKind::Music,
                source_app: None,
                profile_json: json!({}),
                updated_at: Utc::now(),
                compat_id: 0,
            })
            .await?;
        }
        db.upsert_tag("sonarr:12", "vinyl").await?;
        db.set_item_tags("art-v1", &["vinyl".to_string()]).await?;

        let snap = music_catalog_snapshot(&db, None).await?;
        let projected = &snap["artists"][0];
        let profiles = db.list_quality_profiles(Some(MediaKind::Music)).await?;
        let lossless = profiles.iter().find(|p| p.name == "Lossless").unwrap();
        assert_eq!(projected["qualityProfileId"], json!(lossless.compat_id));
        assert_eq!(projected["tags"], json!([12]));
        let safe_title = crate::sanitize_path_segment(&artist.title);
        assert_eq!(safe_title, "Artist_ A_B");
        assert_eq!(
            projected["rootFolderPath"],
            json!(root.to_string_lossy().into_owned())
        );
        assert_eq!(projected["folder"], json!(safe_title));
        assert_eq!(
            projected["path"],
            json!(root.join(&safe_title).to_string_lossy().into_owned())
        );
        assert_eq!(projected["status"], json!("continuing"));
        assert_eq!(projected["ended"], json!(false));
        assert_eq!(projected["monitorNewItems"], json!("new"));

        for (raw_status, expected_ended) in [("ended", true), ("deleted", false)] {
            artist.status = raw_status.to_string();
            artist.metadata_json["monitor_new_items"] = json!("all");
            db.upsert_catalog_item(&artist).await?;
            let next = music_catalog_snapshot(&db, None).await?;
            assert_eq!(next["artists"][0]["status"], json!(raw_status));
            assert_eq!(next["artists"][0]["ended"], json!(expected_ended));
            assert_eq!(next["artists"][0]["monitorNewItems"], json!("all"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn music_catalog_snapshot_rejects_unsafe_paths_control_chars_and_symlink_escapes(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music-root");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&outside)?;

        let unsafe_cases: Vec<(std::path::PathBuf, &str)> = vec![
            (std::path::PathBuf::new(), "Valid Artist"),
            (std::path::PathBuf::from("relative/music"), "Valid Artist"),
            (root.join("../escape"), "Valid Artist"),
            (root.join("bad\nroot"), "Valid Artist"),
            (root.clone(), "   "),
            (root.clone(), "."),
            (root.clone(), ".."),
            (root.clone(), "Bad\0Artist"),
        ];

        for (idx, (bad_root, bad_title)) in unsafe_cases.into_iter().enumerate() {
            let db = Database::open_in_memory()?;
            let mut artist = make_artist(&format!("art-unsafe-{idx}"), &bad_root, "mb-unsafe", 1);
            artist.title = bad_title.to_string();
            db.upsert_catalog_item(&artist).await?;
            let err = music_catalog_snapshot(&db, None).await.unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for ({bad_root:?}, {bad_title:?}), got {err:?}"
            );
        }

        #[cfg(unix)]
        {
            let link_path = root.join("Escaping Artist");
            std::os::unix::fs::symlink(&outside, &link_path)?;
            let db = Database::open_in_memory()?;
            let mut artist = make_artist("art-symlink", &root, "mb-symlink", 2);
            artist.title = "Escaping Artist".to_string();
            db.upsert_catalog_item(&artist).await?;
            let err = music_catalog_snapshot(&db, None).await.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)), "{err:?}");
        }

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn music_catalog_snapshot_unmonitored_artist_skips_file_credit_and_preserves_stable_ids(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music-root");
        fs::create_dir_all(&root)?;

        let db = Database::open_in_memory()?;
        let mut artist = make_artist("art-unmon", &root, "mb-art-unmon", 88);
        artist.monitored = false;
        db.upsert_catalog_item(&artist).await?;

        let album = make_album_node("alb-unmon", &artist.id, "Album", "mb-rg-unmon");
        let edition = make_edition_node(
            "ed-unmon",
            &artist.id,
            &album.id,
            "Standard",
            "mb-rel-unmon",
            true,
        );
        let track = make_track_node(
            "trk-unmon",
            &artist.id,
            &edition.id,
            1,
            1,
            true,
            NodeStatus::Available,
            "mb-trk-unmon",
            "mb-rec-unmon",
        );
        db.upsert_catalog_nodes_batch(&[album, edition, track])
            .await?;

        let track_path = root.join("01.flac");
        fs::write(&track_path, b"unmonitored-audio")?;
        let file =
            MediaFileEntry::discovered(&artist.id, track_path.clone(), &fs::metadata(&track_path)?);
        db.register_verified_media(std::slice::from_ref(&artist), vec![file.clone()])
            .await?;
        db.upsert_media_file_details(&monarr_db::MediaFileDetailsRow {
            media_file_id: file.id,
            node_ids: vec!["trk-unmon".to_string()],
            quality_json: json!({ "quality": "flac" }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-unmon".to_string()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: Utc::now(),
        })
        .await?;

        let first = music_catalog_snapshot(&db, Some(88)).await?;
        let second = music_catalog_snapshot(&db, Some(88)).await?;
        assert_eq!(first, second);
        assert_eq!(first["artists"][0]["id"], json!(88));
        assert_eq!(first["artists"][0]["statistics"]["trackCount"], json!(0));
        assert_eq!(
            first["artists"][0]["statistics"]["trackFileCount"],
            json!(0)
        );
        assert!(first["trackFiles"].as_array().unwrap().is_empty());
        assert_eq!(first["tracks"][0]["hasFile"], json!(false));
        assert_eq!(first["tracks"][0]["trackFileId"], json!(0));
        Ok(())
    }
}
