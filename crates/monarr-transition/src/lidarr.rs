//! Read-only Lidarr v1 shadow projection for P10-C.
//!
//! Projects pinned Lidarr v1 artist, album (release group), release (edition),
//! and paged track resources into Monarr core `CatalogItem`, `CatalogNode`,
//! `ExternalIdRef`, and `CatalogOccurrence` records without issuing network
//! requests, download grants, or live catalog mutations.

use chrono::{DateTime, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, CatalogOccurrence, ExternalIdRef, ExternalIdScheme,
    MediaKind, MonarrError, NodeStatus, Result,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub const LIDARR_SHADOW_SCHEMA: &str = "monarr.lidarr.shadow-projection.v1";

/// Pinned Lidarr v1 `GET /api/v1/artist` record subset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LidarrArtistResource {
    pub id: i64,
    #[serde(rename = "artistName", default)]
    pub artist_name: String,
    #[serde(rename = "foreignArtistId", default)]
    pub foreign_artist_id: Option<String>,
    #[serde(default)]
    pub monitored: bool,
}

/// Pinned Lidarr v1 `AlbumReleaseResource` nested in `album.releases[]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LidarrAlbumReleaseResource {
    pub id: i64,
    #[serde(rename = "albumId")]
    pub album_id: i64,
    #[serde(rename = "foreignReleaseId", default)]
    pub foreign_release_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub monitored: bool,
    #[serde(rename = "mediumCount", default)]
    pub medium_count: i32,
    #[serde(rename = "trackCount", default)]
    pub track_count: i32,
}

/// Pinned Lidarr v1 `GET /api/v1/album` record subset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LidarrAlbumResource {
    pub id: i64,
    #[serde(rename = "artistId")]
    pub artist_id: i64,
    #[serde(rename = "foreignAlbumId", default)]
    pub foreign_album_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub monitored: bool,
    #[serde(rename = "albumType", default)]
    pub album_type: Option<String>,
    #[serde(rename = "secondaryTypes", default)]
    pub secondary_types: Vec<String>,
    #[serde(default)]
    pub releases: Vec<LidarrAlbumReleaseResource>,
}

/// Pinned Lidarr v1 `GET /api/v1/track?albumReleaseId=...` record subset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LidarrTrackResource {
    pub id: i64,
    #[serde(rename = "albumId")]
    pub album_id: i64,
    #[serde(rename = "artistId")]
    pub artist_id: i64,
    #[serde(rename = "foreignRecordingId", default)]
    pub foreign_recording_id: Option<String>,
    #[serde(rename = "foreignTrackId", default)]
    pub foreign_track_id: Option<String>,
    #[serde(rename = "mediumNumber")]
    pub medium_number: i32,
    #[serde(rename = "trackNumber", default)]
    pub track_number: String,
    #[serde(rename = "absoluteTrackNumber", default)]
    pub absolute_track_number: Option<i32>,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "hasFile", default)]
    pub has_file: bool,
    #[serde(rename = "trackFileId", default)]
    pub track_file_id: Option<i64>,
}

/// Source-scoped Lidarr v1 library snapshot for read-only shadow projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LidarrLibrarySnapshot {
    pub source_instance: String,
    pub artists: Vec<LidarrArtistResource>,
    pub albums: Vec<LidarrAlbumResource>,
    /// Track query pages keyed by `albumReleaseId`.
    pub tracks_by_release: BTreeMap<i64, Vec<LidarrTrackResource>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LidarrEntityKind {
    Artist,
    Album,
    Edition,
    Track,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LidarrHoldKind {
    AmbiguousRedirect,
    InconsistentMembership,
    MissingIdentifier,
    InvalidNumericLabel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LidarrProjectionHold {
    pub kind: LidarrHoldKind,
    pub entity_kind: LidarrEntityKind,
    pub source_id: Option<i64>,
    pub foreign_id: Option<String>,
    pub reason: String,
}

/// Deterministic, read-only shadow projection ready for inspection or subsequent DB import.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LidarrShadowProjection {
    pub schema: String,
    pub source_instance: String,
    pub read_only: bool,
    pub grants_issued: usize,
    pub items: Vec<CatalogItem>,
    pub nodes: Vec<CatalogNode>,
    pub external_ids: Vec<ExternalIdRef>,
    pub occurrences: Vec<CatalogOccurrence>,
    pub holds: Vec<LidarrProjectionHold>,
}

/// Result of staging or applying a validated Lidarr shadow projection into a disposable DB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LidarrShadowImportOutcome {
    pub schema: String,
    pub source_instance: String,
    pub dry_run: bool,
    pub applied: bool,
    pub grants_issued: usize,
    pub items_staged: usize,
    pub monitored_items_staged: usize,
    pub nodes_staged: usize,
    pub monitored_target_node_ids: BTreeSet<String>,
    pub external_ids_staged: usize,
    pub occurrences_staged: usize,
    pub holds: Vec<LidarrProjectionHold>,
}

struct AcceptedArtist<'a> {
    resource: &'a LidarrArtistResource,
    foreign_id: String,
    item_id: String,
}

struct AcceptedAlbum<'a> {
    resource: &'a LidarrAlbumResource,
    artist_item_id: String,
    foreign_id: String,
    node_id: String,
}

struct AcceptedEdition<'a> {
    resource: &'a LidarrAlbumReleaseResource,
    album_id: i64,
    artist_id: i64,
    artist_item_id: String,
    node_id: String,
}

fn validate_detached_source_instance(source_instance: &str) -> Result<()> {
    if source_instance.is_empty()
        || !source_instance.is_ascii()
        || source_instance.chars().any(char::is_control)
        || source_instance.contains("://")
        || source_instance.contains(['/', '\\', '@', '?', '#'])
        || source_instance.contains("..")
    {
        return Err(MonarrError::Policy(
            "retired Lidarr shadow import requires a detached source_instance identifier without URLs, credentials, or traversal"
                .into(),
        ));
    }
    Ok(())
}

/// Project a sanitized Lidarr v1 snapshot into Monarr core catalog structures.
///
/// Preview-only: issues zero grabs, zero requests, and zero catalog mutations.
/// Source `hasFile` is recorded only as unverified telemetry and never proves coverage.
pub fn project_lidarr_library(
    snapshot: &LidarrLibrarySnapshot,
    projected_at: DateTime<Utc>,
) -> Result<LidarrShadowProjection> {
    let source_instance = snapshot.source_instance.trim();
    validate_detached_source_instance(source_instance)?;

    let mut holds = Vec::new();
    let accepted_artists = validate_artists(source_instance, &snapshot.artists, &mut holds);
    let raw_artist_ids: BTreeSet<i64> = snapshot.artists.iter().map(|a| a.id).collect();
    let accepted_albums = validate_albums(
        source_instance,
        &snapshot.albums,
        &accepted_artists,
        &raw_artist_ids,
        &mut holds,
    );

    let mut items = Vec::with_capacity(accepted_artists.len());
    let mut external_ids = Vec::with_capacity(accepted_artists.len());
    for artist in accepted_artists.values() {
        items.push(build_artist_item(source_instance, artist, projected_at));
        external_ids.push(ExternalIdRef {
            catalog_item_id: artist.item_id.clone(),
            scheme: ExternalIdScheme::MusicBrainzArtist,
            value: artist.foreign_id.clone(),
        });
    }

    let mut nodes = Vec::new();
    let mut occurrences = Vec::new();
    let accepted_editions = collect_editions(
        source_instance,
        &accepted_albums,
        &mut nodes,
        &mut holds,
        projected_at,
    );

    project_tracks(
        source_instance,
        &snapshot.tracks_by_release,
        &accepted_editions,
        &mut nodes,
        &mut occurrences,
        &mut holds,
        projected_at,
    );

    Ok(LidarrShadowProjection {
        schema: LIDARR_SHADOW_SCHEMA.to_string(),
        source_instance: source_instance.to_string(),
        read_only: true,
        grants_issued: 0,
        items,
        nodes,
        external_ids,
        occurrences,
        holds,
    })
}

/// Stage or idempotently apply a validated Lidarr shadow projection into `db`.
///
/// Refuses non-read-only projections, non-zero grants, and any `AmbiguousRedirect`
/// holds before touching the database. When `dry_run` is `true`, performs no writes.
pub async fn apply_lidarr_shadow_projection(
    db: &Database,
    projection: &LidarrShadowProjection,
    dry_run: bool,
) -> Result<LidarrShadowImportOutcome> {
    validate_detached_source_instance(projection.source_instance.trim())?;
    if projection.schema != LIDARR_SHADOW_SCHEMA {
        return Err(MonarrError::Policy(format!(
            "unsupported lidarr shadow projection schema '{}'",
            projection.schema
        )));
    }
    if !projection.read_only || projection.grants_issued != 0 {
        return Err(MonarrError::Policy(
            "lidarr shadow import requires a read-only projection with zero grants".into(),
        ));
    }
    if projection
        .holds
        .iter()
        .any(|h| h.kind == LidarrHoldKind::AmbiguousRedirect)
    {
        return Err(MonarrError::Policy(
            "lidarr shadow import held on ambiguous redirect".into(),
        ));
    }

    let monitored_item_ids: BTreeSet<&str> = projection
        .items
        .iter()
        .filter(|item| item.monitored)
        .map(|item| item.id.as_str())
        .collect();
    let monitored_target_node_ids: BTreeSet<String> = projection
        .nodes
        .iter()
        .filter(|node| {
            node.monitored
                && node.node_kind == CatalogNodeKind::Track
                && monitored_item_ids.contains(node.catalog_item_id.as_str())
        })
        .map(|node| node.id.clone())
        .collect();

    if !dry_run {
        let items = projection.items.clone();
        let nodes = projection.nodes.clone();
        let external_ids = projection.external_ids.clone();
        db.with_conn(move |conn| {
            use monarr_db::rusqlite::params;
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut item_stmt = tx
                    .prepare(
                        "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                         ON CONFLICT(id) DO UPDATE SET
                           title = excluded.title,
                           year = excluded.year,
                           external_id = excluded.external_id,
                           monitored = excluded.monitored,
                           quality_profile = excluded.quality_profile,
                           root_path = excluded.root_path,
                           status = excluded.status,
                           metadata_json = excluded.metadata_json,
                           updated_at = excluded.updated_at
                         WHERE NOT monarr_restricted_kind(catalog_items.kind)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for item in &items {
                    let meta_str = serde_json::to_string(&item.metadata_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let written = item_stmt
                        .execute(params![
                            item.id,
                            item.kind.as_str(),
                            item.title,
                            item.year,
                            item.external_id,
                            i64::from(item.monitored),
                            item.quality_profile,
                            item.root_path.to_string_lossy().as_ref(),
                            item.status,
                            meta_str,
                            item.created_at.to_rfc3339(),
                            item.updated_at.to_rfc3339(),
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if written != 1 {
                        return Err(MonarrError::Policy("catalog scope unavailable".into()));
                    }
                }
            }
            {
                let mut node_stmt = tx
                    .prepare(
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
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for n in &nodes {
                    let meta_s = serde_json::to_string(&n.domain_meta)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let written = node_stmt
                        .execute(params![
                            n.id,
                            n.catalog_item_id,
                            n.parent_node_id,
                            n.node_kind.as_str(),
                            n.index_number,
                            n.secondary_index,
                            n.title,
                            i64::from(n.monitored),
                            n.air_or_release_at.map(|t| t.to_rfc3339()),
                            n.status.as_str(),
                            i64::from(n.cutoff_met),
                            meta_s,
                            n.created_at.to_rfc3339(),
                            n.updated_at.to_rfc3339(),
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if written != 1 {
                        return Err(MonarrError::Policy("catalog scope unavailable".into()));
                    }
                }
            }
            {
                let mut ext_stmt = tx
                    .prepare(
                        "INSERT INTO external_ids (id, catalog_item_id, scheme, value)
                         SELECT ?1, ?2, ?3, ?4
                         WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                         ON CONFLICT(catalog_item_id, scheme, value) DO NOTHING",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in &external_ids {
                    ext_stmt
                        .execute(params![
                            uuid::Uuid::new_v4().to_string(),
                            r.catalog_item_id,
                            r.scheme.as_str(),
                            r.value,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    }

    Ok(LidarrShadowImportOutcome {
        schema: projection.schema.clone(),
        source_instance: projection.source_instance.clone(),
        dry_run,
        applied: !dry_run,
        grants_issued: 0,
        items_staged: projection.items.len(),
        monitored_items_staged: monitored_item_ids.len(),
        nodes_staged: projection.nodes.len(),
        monitored_target_node_ids,
        external_ids_staged: projection.external_ids.len(),
        // No dedicated track-occurrence table exists in monarr.db yet; report accurately.
        occurrences_staged: 0,
        holds: projection.holds.clone(),
    })
}

/// Project and stage/apply a sanitized Lidarr snapshot into `db` with zero grants or grabs.
pub async fn stage_lidarr_shadow_import(
    db: &Database,
    snapshot: &LidarrLibrarySnapshot,
    projected_at: DateTime<Utc>,
    dry_run: bool,
) -> Result<LidarrShadowImportOutcome> {
    let projection = project_lidarr_library(snapshot, projected_at)?;
    apply_lidarr_shadow_projection(db, &projection, dry_run).await
}

fn validate_artists<'a>(
    source_instance: &str,
    artists: &'a [LidarrArtistResource],
    holds: &mut Vec<LidarrProjectionHold>,
) -> BTreeMap<i64, AcceptedArtist<'a>> {
    let mut id_counts: BTreeMap<i64, usize> = BTreeMap::new();
    let mut foreign_counts: BTreeMap<String, usize> = BTreeMap::new();
    for artist in artists {
        *id_counts.entry(artist.id).or_default() += 1;
        if let Some(foreign) = clean_id(artist.foreign_artist_id.as_deref()) {
            *foreign_counts.entry(foreign).or_default() += 1;
        }
    }

    let mut accepted = BTreeMap::new();
    for artist in artists {
        if artist.id <= 0 {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::MissingIdentifier,
                entity_kind: LidarrEntityKind::Artist,
                source_id: Some(artist.id),
                foreign_id: clean_id(artist.foreign_artist_id.as_deref()),
                reason: "artist has non-positive source id".into(),
            });
            continue;
        }
        let Some(foreign_id) = clean_id(artist.foreign_artist_id.as_deref()) else {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::MissingIdentifier,
                entity_kind: LidarrEntityKind::Artist,
                source_id: Some(artist.id),
                foreign_id: None,
                reason: "artist missing foreignArtistId".into(),
            });
            continue;
        };
        if artist.artist_name.trim().is_empty() {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::MissingIdentifier,
                entity_kind: LidarrEntityKind::Artist,
                source_id: Some(artist.id),
                foreign_id: Some(foreign_id),
                reason: "artist missing artistName".into(),
            });
            continue;
        }
        if id_counts.get(&artist.id).copied().unwrap_or(0) > 1
            || foreign_counts.get(&foreign_id).copied().unwrap_or(0) > 1
        {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::AmbiguousRedirect,
                entity_kind: LidarrEntityKind::Artist,
                source_id: Some(artist.id),
                foreign_id: Some(foreign_id),
                reason: "duplicate artist id or foreignArtistId in source snapshot".into(),
            });
            continue;
        }
        let item_id = stable_id(
            "lidarr-artist",
            &[source_instance, "musicbrainz_artist", &foreign_id],
        );
        accepted.insert(
            artist.id,
            AcceptedArtist {
                resource: artist,
                foreign_id,
                item_id,
            },
        );
    }
    accepted
}

fn validate_albums<'a>(
    source_instance: &str,
    albums: &'a [LidarrAlbumResource],
    accepted_artists: &BTreeMap<i64, AcceptedArtist<'_>>,
    raw_artist_ids: &BTreeSet<i64>,
    holds: &mut Vec<LidarrProjectionHold>,
) -> BTreeMap<i64, AcceptedAlbum<'a>> {
    let mut id_counts: BTreeMap<i64, usize> = BTreeMap::new();
    let mut foreign_counts: BTreeMap<(i64, String), usize> = BTreeMap::new();
    for album in albums {
        *id_counts.entry(album.id).or_default() += 1;
        if let Some(foreign) = clean_id(album.foreign_album_id.as_deref()) {
            *foreign_counts
                .entry((album.artist_id, foreign))
                .or_default() += 1;
        }
    }

    let mut accepted = BTreeMap::new();
    for album in albums {
        if album.id <= 0 {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::MissingIdentifier,
                entity_kind: LidarrEntityKind::Album,
                source_id: Some(album.id),
                foreign_id: clean_id(album.foreign_album_id.as_deref()),
                reason: "album has non-positive source id".into(),
            });
            continue;
        }
        let Some(foreign_id) = clean_id(album.foreign_album_id.as_deref()) else {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::MissingIdentifier,
                entity_kind: LidarrEntityKind::Album,
                source_id: Some(album.id),
                foreign_id: None,
                reason: "album missing foreignAlbumId".into(),
            });
            continue;
        };
        if !raw_artist_ids.contains(&album.artist_id) {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::InconsistentMembership,
                entity_kind: LidarrEntityKind::Album,
                source_id: Some(album.id),
                foreign_id: Some(foreign_id),
                reason: format!(
                    "album artistId {} does not exist in snapshot",
                    album.artist_id
                ),
            });
            continue;
        }
        let Some(artist) = accepted_artists.get(&album.artist_id) else {
            // Parent artist was already held; avoid projecting orphaned album nodes.
            continue;
        };
        if id_counts.get(&album.id).copied().unwrap_or(0) > 1
            || foreign_counts
                .get(&(album.artist_id, foreign_id.clone()))
                .copied()
                .unwrap_or(0)
                > 1
        {
            holds.push(LidarrProjectionHold {
                kind: LidarrHoldKind::AmbiguousRedirect,
                entity_kind: LidarrEntityKind::Album,
                source_id: Some(album.id),
                foreign_id: Some(foreign_id),
                reason: "duplicate album id or foreignAlbumId under artist".into(),
            });
            continue;
        }
        let node_id = stable_id(
            "lidarr-album",
            &[
                source_instance,
                &artist.item_id,
                "musicbrainz_release_group",
                &foreign_id,
            ],
        );
        accepted.insert(
            album.id,
            AcceptedAlbum {
                resource: album,
                artist_item_id: artist.item_id.clone(),
                foreign_id,
                node_id,
            },
        );
    }
    accepted
}

fn collect_editions<'a>(
    source_instance: &str,
    accepted_albums: &BTreeMap<i64, AcceptedAlbum<'a>>,
    nodes: &mut Vec<CatalogNode>,
    holds: &mut Vec<LidarrProjectionHold>,
    projected_at: DateTime<Utc>,
) -> BTreeMap<i64, AcceptedEdition<'a>> {
    let mut release_id_counts: BTreeMap<i64, usize> = BTreeMap::new();
    let mut release_foreign_counts: BTreeMap<String, usize> = BTreeMap::new();
    for album in accepted_albums.values() {
        for release in &album.resource.releases {
            *release_id_counts.entry(release.id).or_default() += 1;
            if let Some(foreign) = clean_id(release.foreign_release_id.as_deref()) {
                *release_foreign_counts.entry(foreign).or_default() += 1;
            }
        }
    }

    let mut accepted_editions = BTreeMap::new();
    for album in accepted_albums.values() {
        nodes.push(build_album_node(source_instance, album, projected_at));

        let mut sorted_releases: Vec<&LidarrAlbumReleaseResource> =
            album.resource.releases.iter().collect();
        sorted_releases.sort_by_key(|r| r.id);

        for release in sorted_releases {
            if release.id <= 0 {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::MissingIdentifier,
                    entity_kind: LidarrEntityKind::Edition,
                    source_id: Some(release.id),
                    foreign_id: clean_id(release.foreign_release_id.as_deref()),
                    reason: "edition has non-positive source id".into(),
                });
                continue;
            }
            if release.album_id != album.resource.id {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InconsistentMembership,
                    entity_kind: LidarrEntityKind::Edition,
                    source_id: Some(release.id),
                    foreign_id: clean_id(release.foreign_release_id.as_deref()),
                    reason: format!(
                        "edition albumId {} does not match parent album {}",
                        release.album_id, album.resource.id
                    ),
                });
                continue;
            }
            let Some(foreign_release_id) = clean_id(release.foreign_release_id.as_deref()) else {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::MissingIdentifier,
                    entity_kind: LidarrEntityKind::Edition,
                    source_id: Some(release.id),
                    foreign_id: None,
                    reason: "edition missing foreignReleaseId".into(),
                });
                continue;
            };
            if release.medium_count < 0 || release.track_count < 0 {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InvalidNumericLabel,
                    entity_kind: LidarrEntityKind::Edition,
                    source_id: Some(release.id),
                    foreign_id: Some(foreign_release_id),
                    reason: "edition has negative mediumCount or trackCount".into(),
                });
                continue;
            }
            if release_id_counts.get(&release.id).copied().unwrap_or(0) > 1
                || release_foreign_counts
                    .get(&foreign_release_id)
                    .copied()
                    .unwrap_or(0)
                    > 1
            {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::AmbiguousRedirect,
                    entity_kind: LidarrEntityKind::Edition,
                    source_id: Some(release.id),
                    foreign_id: Some(foreign_release_id),
                    reason: "duplicate edition id or foreignReleaseId".into(),
                });
                continue;
            }

            let edition_node_id = stable_id(
                "lidarr-edition",
                &[
                    source_instance,
                    &album.node_id,
                    "musicbrainz_release",
                    &foreign_release_id,
                ],
            );
            nodes.push(build_edition_node(
                source_instance,
                album,
                release,
                &foreign_release_id,
                &edition_node_id,
                projected_at,
            ));
            accepted_editions.insert(
                release.id,
                AcceptedEdition {
                    resource: release,
                    album_id: album.resource.id,
                    artist_id: album.resource.artist_id,
                    artist_item_id: album.artist_item_id.clone(),
                    node_id: edition_node_id,
                },
            );
        }
    }
    accepted_editions
}

fn project_tracks(
    source_instance: &str,
    tracks_by_release: &BTreeMap<i64, Vec<LidarrTrackResource>>,
    accepted_editions: &BTreeMap<i64, AcceptedEdition<'_>>,
    nodes: &mut Vec<CatalogNode>,
    occurrences: &mut Vec<CatalogOccurrence>,
    holds: &mut Vec<LidarrProjectionHold>,
    projected_at: DateTime<Utc>,
) {
    for (&release_id, tracks) in tracks_by_release {
        let Some(edition) = accepted_editions.get(&release_id) else {
            for track in tracks {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InconsistentMembership,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: clean_id(track.foreign_track_id.as_deref()),
                    reason: format!(
                        "track page release_id {release_id} has no accepted parent edition"
                    ),
                });
            }
            continue;
        };

        struct ValidTrack<'a> {
            resource: &'a LidarrTrackResource,
            foreign_track_id: String,
            foreign_recording_id: String,
            position: i32,
        }

        let mut candidates = Vec::new();
        let mut id_counts: BTreeMap<i64, usize> = BTreeMap::new();
        let mut slot_counts: BTreeMap<(i32, i32), usize> = BTreeMap::new();
        let mut foreign_track_counts: BTreeMap<String, usize> = BTreeMap::new();

        for track in tracks {
            if track.id <= 0 {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::MissingIdentifier,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: clean_id(track.foreign_track_id.as_deref()),
                    reason: "track has non-positive source id".into(),
                });
                continue;
            }
            let Some(foreign_track_id) = clean_id(track.foreign_track_id.as_deref()) else {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::MissingIdentifier,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: None,
                    reason: "track missing foreignTrackId".into(),
                });
                continue;
            };
            let Some(foreign_recording_id) = clean_id(track.foreign_recording_id.as_deref()) else {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::MissingIdentifier,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: Some(foreign_track_id),
                    reason: "track missing foreignRecordingId".into(),
                });
                continue;
            };
            if track.album_id != edition.album_id || track.artist_id != edition.artist_id {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InconsistentMembership,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: Some(foreign_track_id),
                    reason: format!(
                        "track (albumId={}, artistId={}) does not match edition (albumId={}, artistId={})",
                        track.album_id, track.artist_id, edition.album_id, edition.artist_id
                    ),
                });
                continue;
            }
            if track.medium_number <= 0 {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InvalidNumericLabel,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: Some(foreign_track_id),
                    reason: format!("invalid mediumNumber {}", track.medium_number),
                });
                continue;
            }
            if edition.resource.medium_count > 0
                && track.medium_number > edition.resource.medium_count
            {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InconsistentMembership,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: Some(foreign_track_id),
                    reason: format!(
                        "track mediumNumber {} exceeds edition mediumCount {}",
                        track.medium_number, edition.resource.medium_count
                    ),
                });
                continue;
            }
            let Some(position) = parse_positive_i32(&track.track_number) else {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InvalidNumericLabel,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: Some(foreign_track_id),
                    reason: format!("invalid trackNumber {:?}", track.track_number),
                });
                continue;
            };
            if track.absolute_track_number.is_some_and(|abs| abs <= 0) {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::InvalidNumericLabel,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(track.id),
                    foreign_id: Some(foreign_track_id),
                    reason: "non-positive absoluteTrackNumber".into(),
                });
                continue;
            }

            *id_counts.entry(track.id).or_default() += 1;
            *slot_counts
                .entry((track.medium_number, position))
                .or_default() += 1;
            *foreign_track_counts
                .entry(foreign_track_id.clone())
                .or_default() += 1;

            candidates.push(ValidTrack {
                resource: track,
                foreign_track_id,
                foreign_recording_id,
                position,
            });
        }

        let mut projected_tracks = Vec::new();
        for cand in candidates {
            if id_counts.get(&cand.resource.id).copied().unwrap_or(0) > 1
                || slot_counts
                    .get(&(cand.resource.medium_number, cand.position))
                    .copied()
                    .unwrap_or(0)
                    > 1
                || foreign_track_counts
                    .get(&cand.foreign_track_id)
                    .copied()
                    .unwrap_or(0)
                    > 1
            {
                holds.push(LidarrProjectionHold {
                    kind: LidarrHoldKind::AmbiguousRedirect,
                    entity_kind: LidarrEntityKind::Track,
                    source_id: Some(cand.resource.id),
                    foreign_id: Some(cand.foreign_track_id),
                    reason:
                        "duplicate track id, foreignTrackId, or (medium, position) slot on edition"
                            .into(),
                });
                continue;
            }
            let medium_str = cand.resource.medium_number.to_string();
            let pos_str = cand.position.to_string();
            let track_node_id = stable_id(
                "lidarr-track",
                &[
                    source_instance,
                    &edition.node_id,
                    &medium_str,
                    &pos_str,
                    &cand.foreign_track_id,
                ],
            );
            let node = build_track_node(
                source_instance,
                edition,
                cand.resource,
                cand.position,
                &cand.foreign_track_id,
                &cand.foreign_recording_id,
                &track_node_id,
                projected_at,
            );
            let occurrence = CatalogOccurrence {
                item_id: edition.artist_item_id.clone(),
                node_id: track_node_id,
                edition_id: edition.node_id.clone(),
                medium: cand.resource.medium_number as u32,
                position: cand.position as u32,
                recording_id: Some(cand.foreign_recording_id),
            };
            projected_tracks.push((cand.resource.medium_number, cand.position, node, occurrence));
        }

        projected_tracks.sort_by(|a, b| (a.0, a.1, &a.2.id).cmp(&(b.0, b.1, &b.2.id)));
        for (_, _, node, occurrence) in projected_tracks {
            nodes.push(node);
            occurrences.push(occurrence);
        }
    }
}

fn build_artist_item(
    source_instance: &str,
    artist: &AcceptedArtist<'_>,
    projected_at: DateTime<Utc>,
) -> CatalogItem {
    CatalogItem {
        id: artist.item_id.clone(),
        kind: MediaKind::Music,
        title: artist.resource.artist_name.trim().to_string(),
        year: None,
        external_id: Some(format!("musicbrainz_artist:{}", artist.foreign_id)),
        monitored: artist.resource.monitored,
        quality_profile: String::new(),
        root_path: PathBuf::new(),
        status: if artist.resource.monitored {
            "wanted"
        } else {
            "unmonitored"
        }
        .to_string(),
        metadata_json: json!({
            "provider": "musicbrainz",
            "source_instance": source_instance,
            "source_artist_id": artist.resource.id,
            "foreign_artist_id": artist.foreign_id,
            "read_only": true,
            "retired_source": true,
            "zero_traffic_boundary": true,
        }),
        created_at: projected_at,
        updated_at: projected_at,
    }
}

fn build_album_node(
    source_instance: &str,
    album: &AcceptedAlbum<'_>,
    projected_at: DateTime<Utc>,
) -> CatalogNode {
    let is_compilation = album
        .resource
        .album_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("compilation"))
        || album
            .resource
            .secondary_types
            .iter()
            .any(|t| t.eq_ignore_ascii_case("compilation"));

    CatalogNode {
        id: album.node_id.clone(),
        catalog_item_id: album.artist_item_id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Album,
        index_number: None,
        secondary_index: None,
        title: album.resource.title.trim().to_string(),
        monitored: album.resource.monitored,
        air_or_release_at: None,
        status: if album.resource.monitored {
            NodeStatus::Wanted
        } else {
            NodeStatus::Unmonitored
        },
        cutoff_met: false,
        domain_meta: json!({
            "provider": "musicbrainz",
            "source_instance": source_instance,
            "source_album_id": album.resource.id,
            "foreign_album_id": album.foreign_id,
            "album_type": album.resource.album_type,
            "secondary_types": album.resource.secondary_types,
            "is_compilation": is_compilation,
        }),
        created_at: projected_at,
        updated_at: projected_at,
    }
}

fn build_edition_node(
    source_instance: &str,
    album: &AcceptedAlbum<'_>,
    release: &LidarrAlbumReleaseResource,
    foreign_release_id: &str,
    edition_node_id: &str,
    projected_at: DateTime<Utc>,
) -> CatalogNode {
    CatalogNode {
        id: edition_node_id.to_string(),
        catalog_item_id: album.artist_item_id.clone(),
        parent_node_id: Some(album.node_id.clone()),
        node_kind: CatalogNodeKind::Edition,
        index_number: None,
        secondary_index: None,
        title: release.title.trim().to_string(),
        monitored: release.monitored,
        air_or_release_at: None,
        status: if release.monitored {
            NodeStatus::Wanted
        } else {
            NodeStatus::Unmonitored
        },
        cutoff_met: false,
        domain_meta: json!({
            "provider": "musicbrainz",
            "source_instance": source_instance,
            "source_release_id": release.id,
            "foreign_release_id": foreign_release_id,
            "medium_count": release.medium_count,
            "track_count": release.track_count,
        }),
        created_at: projected_at,
        updated_at: projected_at,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_track_node(
    source_instance: &str,
    edition: &AcceptedEdition<'_>,
    track: &LidarrTrackResource,
    position: i32,
    foreign_track_id: &str,
    foreign_recording_id: &str,
    track_node_id: &str,
    projected_at: DateTime<Utc>,
) -> CatalogNode {
    CatalogNode {
        id: track_node_id.to_string(),
        catalog_item_id: edition.artist_item_id.clone(),
        parent_node_id: Some(edition.node_id.clone()),
        node_kind: CatalogNodeKind::Track,
        index_number: Some(position),
        secondary_index: Some(track.medium_number),
        title: track.title.trim().to_string(),
        monitored: edition.resource.monitored,
        air_or_release_at: None,
        status: if edition.resource.monitored {
            NodeStatus::Wanted
        } else {
            NodeStatus::Unmonitored
        },
        cutoff_met: false,
        domain_meta: json!({
            "provider": "musicbrainz",
            "source_instance": source_instance,
            "edition_id": edition.node_id,
            "recording_id": foreign_recording_id,
            "foreign_track_id": foreign_track_id,
            "track_number": track.track_number.trim(),
            "absolute_track_number": track.absolute_track_number,
            "source_track_id": track.id,
            "source_has_file": track.has_file,
            "source_track_file_id": track.track_file_id,
            "file_verified": false,
        }),
        created_at: projected_at,
        updated_at: projected_at,
    }
}

fn clean_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
}

fn parse_positive_i32(raw: &str) -> Option<i32> {
    let parsed = raw.trim().parse::<i32>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Deterministic 128-bit domain-separated FNV-1a identifier kept well under 100 chars
/// so `import_catalog_occurrences` key-length checks accept every projected node ID.
fn stable_id(prefix: &str, parts: &[&str]) -> String {
    let h1 = fnv1a64_parts(0xcbf2_9ce4_8422_2325, prefix, parts);
    let h2 = fnv1a64_parts(0x9e37_79b9_7f4a_7c15, prefix, parts);
    format!("{prefix}-{h1:016x}{h2:016x}")
}

fn fnv1a64_parts(seed: u64, prefix: &str, parts: &[&str]) -> u64 {
    let mut hash = seed;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    feed(prefix.as_bytes());
    for part in parts {
        feed(&(part.len() as u64).to_le_bytes());
        feed(part.as_bytes());
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 12, 12, 0, 0).unwrap()
    }

    fn track(
        id: i64,
        album_id: i64,
        artist_id: i64,
        (medium_number, track_number): (i32, &str),
        foreign_track_id: &str,
        foreign_recording_id: &str,
        has_file: bool,
    ) -> LidarrTrackResource {
        LidarrTrackResource {
            id,
            album_id,
            artist_id,
            foreign_recording_id: Some(foreign_recording_id.into()),
            foreign_track_id: Some(foreign_track_id.into()),
            medium_number,
            track_number: track_number.into(),
            absolute_track_number: None,
            title: format!("Track {medium_number}-{track_number}"),
            has_file,
            track_file_id: has_file.then_some(id * 100),
        }
    }

    #[test]
    fn lidarr_shadow_projection_preserves_namesakes_without_merging() {
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-main".into(),
            artists: vec![
                LidarrArtistResource {
                    id: 1,
                    artist_name: "Nirvana".into(),
                    foreign_artist_id: Some("mb-artist-us".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 2,
                    artist_name: "Nirvana".into(),
                    foreign_artist_id: Some("mb-artist-uk".into()),
                    monitored: false,
                },
            ],
            albums: vec![
                LidarrAlbumResource {
                    id: 10,
                    artist_id: 1,
                    foreign_album_id: Some("mb-rg-us".into()),
                    title: "Bleach".into(),
                    monitored: true,
                    album_type: Some("Album".into()),
                    secondary_types: vec![],
                    releases: vec![],
                },
                LidarrAlbumResource {
                    id: 20,
                    artist_id: 2,
                    foreign_album_id: Some("mb-rg-uk".into()),
                    title: "The Story of Simon Simopath".into(),
                    monitored: false,
                    album_type: Some("Album".into()),
                    secondary_types: vec![],
                    releases: vec![],
                },
            ],
            tracks_by_release: BTreeMap::new(),
        };

        let proj = project_lidarr_library(&snapshot, fixed_time()).unwrap();
        assert!(proj.holds.is_empty());
        assert_eq!(proj.items.len(), 2);
        assert_ne!(proj.items[0].id, proj.items[1].id);
        assert_eq!(proj.items[0].kind, MediaKind::Music);
        assert_eq!(proj.items[1].kind, MediaKind::Music);
        assert!(proj.items[0].monitored);
        assert!(!proj.items[1].monitored);
        assert_eq!(proj.nodes.len(), 2);
        assert_ne!(proj.nodes[0].catalog_item_id, proj.nodes[1].catalog_item_id);
    }

    #[test]
    fn lidarr_shadow_projection_preserves_compilations_and_unmonitored_editions() {
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-main".into(),
            artists: vec![LidarrArtistResource {
                id: 5,
                artist_name: "Various Artists".into(),
                foreign_artist_id: Some("89ad4ac3-39f7-470e-963a-56509c546377".into()),
                monitored: true,
            }],
            albums: vec![LidarrAlbumResource {
                id: 50,
                artist_id: 5,
                foreign_album_id: Some("mb-rg-comp".into()),
                title: "Summer Compilation".into(),
                monitored: true,
                album_type: Some("Album".into()),
                secondary_types: vec!["Compilation".into()],
                releases: vec![LidarrAlbumReleaseResource {
                    id: 500,
                    album_id: 50,
                    foreign_release_id: Some("mb-rel-unmon".into()),
                    title: "Unmonitored Cassette".into(),
                    monitored: false,
                    medium_count: 1,
                    track_count: 1,
                }],
            }],
            tracks_by_release: BTreeMap::from([(
                500,
                vec![track(5001, 50, 5, (1, "1"), "mb-trk-1", "mb-rec-1", true)],
            )]),
        };

        let proj = project_lidarr_library(&snapshot, fixed_time()).unwrap();
        assert!(proj.holds.is_empty());
        let album = proj
            .nodes
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Album)
            .unwrap();
        assert_eq!(album.domain_meta["is_compilation"], json!(true));

        let edition = proj
            .nodes
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Edition)
            .unwrap();
        assert!(!edition.monitored);
        assert_eq!(edition.status, NodeStatus::Unmonitored);

        let track_node = proj
            .nodes
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Track)
            .unwrap();
        assert!(!track_node.monitored);
        assert_eq!(track_node.status, NodeStatus::Unmonitored);
        assert!(!track_node.cutoff_met);
        assert_eq!(track_node.domain_meta["file_verified"], json!(false));
    }

    #[test]
    fn lidarr_shadow_projection_keeps_deluxe_and_standard_editions_separate() {
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-main".into(),
            artists: vec![LidarrArtistResource {
                id: 1,
                artist_name: "Artist".into(),
                foreign_artist_id: Some("mb-artist-1".into()),
                monitored: true,
            }],
            albums: vec![LidarrAlbumResource {
                id: 10,
                artist_id: 1,
                foreign_album_id: Some("mb-rg-1".into()),
                title: "Album".into(),
                monitored: true,
                album_type: Some("Album".into()),
                secondary_types: vec![],
                releases: vec![
                    LidarrAlbumReleaseResource {
                        id: 101,
                        album_id: 10,
                        foreign_release_id: Some("mb-rel-std".into()),
                        title: "Standard Edition".into(),
                        monitored: true,
                        medium_count: 1,
                        track_count: 1,
                    },
                    LidarrAlbumReleaseResource {
                        id: 102,
                        album_id: 10,
                        foreign_release_id: Some("mb-rel-dlx".into()),
                        title: "Deluxe Edition".into(),
                        monitored: true,
                        medium_count: 1,
                        track_count: 2,
                    },
                ],
            }],
            tracks_by_release: BTreeMap::from([
                (
                    101,
                    vec![track(
                        1001,
                        10,
                        1,
                        (1, "1"),
                        "mb-trk-std-1",
                        "mb-rec-1",
                        false,
                    )],
                ),
                (
                    102,
                    vec![
                        track(1002, 10, 1, (1, "1"), "mb-trk-dlx-1", "mb-rec-1", false),
                        track(1003, 10, 1, (1, "2"), "mb-trk-dlx-2", "mb-rec-2", false),
                    ],
                ),
            ]),
        };

        let proj = project_lidarr_library(&snapshot, fixed_time()).unwrap();
        assert!(proj.holds.is_empty());
        let editions: Vec<&CatalogNode> = proj
            .nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Edition)
            .collect();
        assert_eq!(editions.len(), 2);
        assert_ne!(editions[0].id, editions[1].id);
        assert_eq!(editions[0].parent_node_id, editions[1].parent_node_id);

        let tracks: Vec<&CatalogNode> = proj
            .nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Track)
            .collect();
        assert_eq!(tracks.len(), 3);
        assert_eq!(
            tracks[0].parent_node_id.as_deref(),
            Some(editions[0].id.as_str())
        );
        assert_eq!(
            tracks[1].parent_node_id.as_deref(),
            Some(editions[1].id.as_str())
        );
        assert_eq!(
            tracks[2].parent_node_id.as_deref(),
            Some(editions[1].id.as_str())
        );
        assert_ne!(tracks[0].id, tracks[1].id);
    }

    #[test]
    fn lidarr_shadow_projection_keeps_shared_recording_across_two_discs_distinct() {
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-main".into(),
            artists: vec![LidarrArtistResource {
                id: 1,
                artist_name: "Artist".into(),
                foreign_artist_id: Some("mb-artist-1".into()),
                monitored: true,
            }],
            albums: vec![LidarrAlbumResource {
                id: 10,
                artist_id: 1,
                foreign_album_id: Some("mb-rg-1".into()),
                title: "Double Disc".into(),
                monitored: true,
                album_type: Some("Album".into()),
                secondary_types: vec![],
                releases: vec![LidarrAlbumReleaseResource {
                    id: 101,
                    album_id: 10,
                    foreign_release_id: Some("mb-rel-2cd".into()),
                    title: "2CD".into(),
                    monitored: true,
                    medium_count: 2,
                    track_count: 2,
                }],
            }],
            tracks_by_release: BTreeMap::from([(
                101,
                vec![
                    track(1001, 10, 1, (1, "1"), "mb-trk-d1", "mb-rec-shared", true),
                    track(1002, 10, 1, (2, "1"), "mb-trk-d2", "mb-rec-shared", false),
                ],
            )]),
        };

        let proj = project_lidarr_library(&snapshot, fixed_time()).unwrap();
        assert!(proj.holds.is_empty());
        assert_eq!(proj.occurrences.len(), 2);
        assert_ne!(proj.occurrences[0].node_id, proj.occurrences[1].node_id);
        assert_eq!(proj.occurrences[0].medium, 1);
        assert_eq!(proj.occurrences[1].medium, 2);
        assert_eq!(proj.occurrences[0].position, 1);
        assert_eq!(proj.occurrences[1].position, 1);
        assert_eq!(
            proj.occurrences[0].recording_id.as_deref(),
            Some("mb-rec-shared")
        );
        assert_eq!(
            proj.occurrences[1].recording_id.as_deref(),
            Some("mb-rec-shared")
        );

        let tracks: Vec<&CatalogNode> = proj
            .nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Track)
            .collect();
        assert_eq!(tracks[0].secondary_index, Some(1));
        assert_eq!(tracks[1].secondary_index, Some(2));
        assert_eq!(tracks[0].index_number, Some(1));
        assert_eq!(tracks[1].index_number, Some(1));
        assert_eq!(
            tracks[0].domain_meta["recording_id"],
            json!("mb-rec-shared")
        );
        assert_eq!(
            tracks[1].domain_meta["recording_id"],
            json!("mb-rec-shared")
        );
    }

    #[test]
    fn lidarr_shadow_projection_repeats_twice_stably_with_zero_grants_and_no_file_proof() {
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-main".into(),
            artists: vec![LidarrArtistResource {
                id: 1,
                artist_name: "Artist".into(),
                foreign_artist_id: Some("MB-ARTIST-1".into()),
                monitored: true,
            }],
            albums: vec![LidarrAlbumResource {
                id: 10,
                artist_id: 1,
                foreign_album_id: Some("MB-RG-1".into()),
                title: "Album".into(),
                monitored: true,
                album_type: Some("Album".into()),
                secondary_types: vec![],
                releases: vec![LidarrAlbumReleaseResource {
                    id: 101,
                    album_id: 10,
                    foreign_release_id: Some("MB-REL-1".into()),
                    title: "CD".into(),
                    monitored: true,
                    medium_count: 1,
                    track_count: 1,
                }],
            }],
            tracks_by_release: BTreeMap::from([(
                101,
                vec![track(1001, 10, 1, (1, "01"), "MB-TRK-1", "MB-REC-1", true)],
            )]),
        };

        let first = project_lidarr_library(&snapshot, fixed_time()).unwrap();
        let second = project_lidarr_library(&snapshot, fixed_time()).unwrap();

        assert!(first.read_only);
        assert_eq!(first.grants_issued, 0);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
        for node in &first.nodes {
            assert!(node.id.len() <= 100);
            assert!(!node.cutoff_met);
            assert_ne!(node.status, NodeStatus::Available);
        }
        let track_node = first
            .nodes
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Track)
            .unwrap();
        assert_eq!(track_node.status, NodeStatus::Wanted);
        assert_eq!(track_node.domain_meta["source_has_file"], json!(true));
        assert_eq!(track_node.domain_meta["file_verified"], json!(false));
    }

    #[test]
    fn lidarr_shadow_projection_holds_ambiguous_inconsistent_missing_and_invalid_records() {
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-main".into(),
            artists: vec![
                LidarrArtistResource {
                    id: 1,
                    artist_name: "Valid".into(),
                    foreign_artist_id: Some("mb-art-valid".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 2,
                    artist_name: "Missing".into(),
                    foreign_artist_id: Some("   ".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 3,
                    artist_name: "Redirect A".into(),
                    foreign_artist_id: Some("mb-art-dup".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 4,
                    artist_name: "Redirect B".into(),
                    foreign_artist_id: Some("mb-art-dup".into()),
                    monitored: true,
                },
            ],
            albums: vec![
                LidarrAlbumResource {
                    id: 10,
                    artist_id: 1,
                    foreign_album_id: Some("mb-rg-valid".into()),
                    title: "Valid Album".into(),
                    monitored: true,
                    album_type: None,
                    secondary_types: vec![],
                    releases: vec![
                        LidarrAlbumReleaseResource {
                            id: 100,
                            album_id: 10,
                            foreign_release_id: Some("mb-rel-valid".into()),
                            title: "Valid Release".into(),
                            monitored: true,
                            medium_count: 1,
                            track_count: 1,
                        },
                        LidarrAlbumReleaseResource {
                            id: 101,
                            album_id: 999,
                            foreign_release_id: Some("mb-rel-bad-album".into()),
                            title: "Wrong Album".into(),
                            monitored: true,
                            medium_count: 1,
                            track_count: 1,
                        },
                    ],
                },
                LidarrAlbumResource {
                    id: 11,
                    artist_id: 999,
                    foreign_album_id: Some("mb-rg-orphan".into()),
                    title: "Orphan Album".into(),
                    monitored: true,
                    album_type: None,
                    secondary_types: vec![],
                    releases: vec![],
                },
            ],
            tracks_by_release: BTreeMap::from([(
                100,
                vec![
                    track(1001, 10, 1, (1, "A1"), "mb-trk-bad-num", "mb-rec-1", false),
                    track(1002, 99, 1, (1, "1"), "mb-trk-bad-alb", "mb-rec-2", false),
                    track(
                        1003,
                        10,
                        1,
                        (1, "2"),
                        "mb-trk-dup-slot-a",
                        "mb-rec-3",
                        false,
                    ),
                    track(
                        1004,
                        10,
                        1,
                        (1, "2"),
                        "mb-trk-dup-slot-b",
                        "mb-rec-4",
                        false,
                    ),
                    LidarrTrackResource {
                        id: 1005,
                        album_id: 10,
                        artist_id: 1,
                        foreign_recording_id: None,
                        foreign_track_id: Some("mb-trk-no-rec".into()),
                        medium_number: 1,
                        track_number: "3".into(),
                        absolute_track_number: None,
                        title: "Missing Recording".into(),
                        has_file: false,
                        track_file_id: None,
                    },
                ],
            )]),
        };

        let proj = project_lidarr_library(&snapshot, fixed_time()).unwrap();
        assert_eq!(proj.items.len(), 1);
        assert_eq!(proj.occurrences.len(), 0);
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::MissingIdentifier && h.source_id == Some(2)));
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::AmbiguousRedirect && h.source_id == Some(3)));
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::InconsistentMembership && h.source_id == Some(101)));
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::InconsistentMembership && h.source_id == Some(11)));
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::InvalidNumericLabel && h.source_id == Some(1001)));
        assert!(
            proj.holds
                .iter()
                .any(|h| h.kind == LidarrHoldKind::InconsistentMembership
                    && h.source_id == Some(1002))
        );
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::AmbiguousRedirect && h.source_id == Some(1003)));
        assert!(proj
            .holds
            .iter()
            .any(|h| h.kind == LidarrHoldKind::MissingIdentifier && h.source_id == Some(1005)));
    }

    async fn assert_no_grabs_requests_or_media_files(db: &Database) {
        assert!(db.list_media_files(None).await.unwrap().is_empty());
        let (grabs, requests, transfers, bindings): (i64, i64, i64, i64) = db
            .with_conn(|conn| {
                let count = |table: &str| -> Result<i64> {
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))
                };
                Ok((
                    count("grab_history")?,
                    count("media_requests")?,
                    count("transfers")?,
                    count("transfer_bindings")?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(grabs, 0);
        assert_eq!(requests, 0);
        assert_eq!(transfers, 0);
        assert_eq!(bindings, 0);
    }

    #[tokio::test]
    async fn lidarr_shadow_stage_apply_and_replay_preserves_namesakes_compilation_editions_shared_recordings_and_missing_set(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("lidarr-stage-replay.sqlite");
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-p10c".into(),
            artists: vec![
                LidarrArtistResource {
                    id: 1,
                    artist_name: "Nirvana".into(),
                    foreign_artist_id: Some("mb-artist-us".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 2,
                    artist_name: "Nirvana".into(),
                    foreign_artist_id: Some("mb-artist-uk".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 3,
                    artist_name: "Various Artists".into(),
                    foreign_artist_id: Some("89ad4ac3-39f7-470e-963a-56509c546377".into()),
                    monitored: true,
                },
            ],
            albums: vec![
                LidarrAlbumResource {
                    id: 10,
                    artist_id: 1,
                    foreign_album_id: Some("mb-rg-us".into()),
                    title: "Namesake US".into(),
                    monitored: true,
                    album_type: Some("Album".into()),
                    secondary_types: vec![],
                    releases: vec![
                        LidarrAlbumReleaseResource {
                            id: 101,
                            album_id: 10,
                            foreign_release_id: Some("mb-rel-std".into()),
                            title: "Standard Edition".into(),
                            monitored: true,
                            medium_count: 1,
                            track_count: 1,
                        },
                        LidarrAlbumReleaseResource {
                            id: 102,
                            album_id: 10,
                            foreign_release_id: Some("mb-rel-dlx".into()),
                            title: "Deluxe Edition".into(),
                            monitored: true,
                            medium_count: 2,
                            track_count: 3,
                        },
                    ],
                },
                LidarrAlbumResource {
                    id: 20,
                    artist_id: 2,
                    foreign_album_id: Some("mb-rg-uk".into()),
                    title: "Namesake UK".into(),
                    monitored: true,
                    album_type: Some("Album".into()),
                    secondary_types: vec![],
                    releases: vec![LidarrAlbumReleaseResource {
                        id: 201,
                        album_id: 20,
                        foreign_release_id: Some("mb-rel-uk-std".into()),
                        title: "UK Standard".into(),
                        monitored: true,
                        medium_count: 1,
                        track_count: 1,
                    }],
                },
                LidarrAlbumResource {
                    id: 21,
                    artist_id: 2,
                    foreign_album_id: Some("mb-rg-uk-ep".into()),
                    title: "Unmonitored EP".into(),
                    monitored: false,
                    album_type: Some("EP".into()),
                    secondary_types: vec![],
                    releases: vec![LidarrAlbumReleaseResource {
                        id: 202,
                        album_id: 21,
                        foreign_release_id: Some("mb-rel-uk-ep".into()),
                        title: "Unmonitored EP Release".into(),
                        monitored: false,
                        medium_count: 1,
                        track_count: 1,
                    }],
                },
                LidarrAlbumResource {
                    id: 30,
                    artist_id: 3,
                    foreign_album_id: Some("mb-rg-comp".into()),
                    title: "Summer Compilation".into(),
                    monitored: true,
                    album_type: Some("Album".into()),
                    secondary_types: vec!["Compilation".into()],
                    releases: vec![LidarrAlbumReleaseResource {
                        id: 301,
                        album_id: 30,
                        foreign_release_id: Some("mb-rel-comp".into()),
                        title: "Compilation CD".into(),
                        monitored: true,
                        medium_count: 1,
                        track_count: 1,
                    }],
                },
            ],
            tracks_by_release: BTreeMap::from([
                (
                    101,
                    vec![track(
                        1001,
                        10,
                        1,
                        (1, "1"),
                        "mb-trk-std-1",
                        "mb-rec-shared",
                        true,
                    )],
                ),
                (
                    102,
                    vec![
                        track(
                            1002,
                            10,
                            1,
                            (1, "1"),
                            "mb-trk-dlx-d1-1",
                            "mb-rec-shared",
                            true,
                        ),
                        track(
                            1003,
                            10,
                            1,
                            (2, "1"),
                            "mb-trk-dlx-d2-1",
                            "mb-rec-shared",
                            false,
                        ),
                        track(
                            1004,
                            10,
                            1,
                            (2, "2"),
                            "mb-trk-dlx-d2-2",
                            "mb-rec-bonus",
                            true,
                        ),
                    ],
                ),
                (
                    201,
                    vec![track(
                        2001,
                        20,
                        2,
                        (1, "1"),
                        "mb-trk-uk-1",
                        "mb-rec-uk-1",
                        true,
                    )],
                ),
                (
                    202,
                    vec![track(
                        2002,
                        21,
                        2,
                        (1, "1"),
                        "mb-trk-uk-ep-1",
                        "mb-rec-uk-ep",
                        true,
                    )],
                ),
                (
                    301,
                    vec![track(
                        3001,
                        30,
                        3,
                        (1, "1"),
                        "mb-trk-comp-1",
                        "mb-rec-comp-1",
                        false,
                    )],
                ),
            ]),
        };

        let db = Database::open(&db_path).unwrap();
        let dry = stage_lidarr_shadow_import(&db, &snapshot, fixed_time(), true)
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert!(!dry.applied);
        assert_eq!(dry.grants_issued, 0);
        assert!(dry.holds.is_empty());
        assert_eq!(dry.monitored_target_node_ids.len(), 6);
        assert!(db
            .list_catalog_items(Some(MediaKind::Music))
            .await
            .unwrap()
            .is_empty());
        assert_no_grabs_requests_or_media_files(&db).await;

        let first = stage_lidarr_shadow_import(&db, &snapshot, fixed_time(), false)
            .await
            .unwrap();
        assert!(!first.dry_run);
        assert!(first.applied);
        assert_eq!(first.grants_issued, 0);
        assert_eq!(
            first.monitored_target_node_ids,
            dry.monitored_target_node_ids
        );

        let items_before = db.list_catalog_items(Some(MediaKind::Music)).await.unwrap();
        assert_eq!(items_before.len(), 3);
        let mut missing_before = BTreeMap::new();
        for item in &items_before {
            let cov = db.catalog_coverage(&item.id).await.unwrap();
            assert!(cov.covered.is_empty());
            missing_before.insert(item.id.clone(), cov.missing);
        }
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let replay = stage_lidarr_shadow_import(&reopened, &snapshot, fixed_time(), false)
            .await
            .unwrap();
        assert_eq!(replay, first);

        let items_after = reopened
            .list_catalog_items(Some(MediaKind::Music))
            .await
            .unwrap();
        assert_eq!(items_after.len(), 3);
        let us_item = items_after
            .iter()
            .find(|i| i.external_id.as_deref() == Some("musicbrainz_artist:mb-artist-us"))
            .unwrap();
        let uk_item = items_after
            .iter()
            .find(|i| i.external_id.as_deref() == Some("musicbrainz_artist:mb-artist-uk"))
            .unwrap();
        let va_item = items_after
            .iter()
            .find(|i| {
                i.external_id.as_deref()
                    == Some("musicbrainz_artist:89ad4ac3-39f7-470e-963a-56509c546377")
            })
            .unwrap();
        assert_ne!(us_item.id, uk_item.id);
        assert_eq!(us_item.title, "Nirvana");
        assert_eq!(uk_item.title, "Nirvana");
        assert_eq!(
            reopened.list_external_ids(&us_item.id).await.unwrap()[0].scheme,
            ExternalIdScheme::MusicBrainzArtist
        );

        let us_nodes = reopened.list_catalog_nodes(&us_item.id).await.unwrap();
        let us_editions: Vec<&CatalogNode> = us_nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Edition)
            .collect();
        assert_eq!(us_editions.len(), 2);
        assert_ne!(us_editions[0].id, us_editions[1].id);
        assert_eq!(us_editions[0].parent_node_id, us_editions[1].parent_node_id);
        let us_tracks: BTreeSet<&str> = us_nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Track)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(us_tracks.len(), 4);

        let uk_nodes = reopened.list_catalog_nodes(&uk_item.id).await.unwrap();
        let unmon_ep = uk_nodes
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Album && !n.monitored)
            .unwrap();
        assert_eq!(unmon_ep.status, NodeStatus::Unmonitored);

        let va_nodes = reopened.list_catalog_nodes(&va_item.id).await.unwrap();
        let comp_album = va_nodes
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Album)
            .unwrap();
        assert_eq!(comp_album.domain_meta["is_compilation"], json!(true));

        let mut all_missing_after = BTreeSet::new();
        for item in &items_after {
            let cov = reopened.catalog_coverage(&item.id).await.unwrap();
            assert!(cov.covered.is_empty());
            assert_eq!(cov.missing, missing_before[&item.id]);
            all_missing_after.extend(cov.missing);
        }
        assert_eq!(all_missing_after, replay.monitored_target_node_ids);
        assert_no_grabs_requests_or_media_files(&reopened).await;
    }

    #[tokio::test]
    async fn lidarr_shadow_stage_refuses_ambiguous_redirect_without_writing_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("lidarr-ambiguous.sqlite");
        let db = Database::open(&db_path).unwrap();
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-p10c".into(),
            artists: vec![
                LidarrArtistResource {
                    id: 1,
                    artist_name: "Dup A".into(),
                    foreign_artist_id: Some("mb-dup".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 2,
                    artist_name: "Dup B".into(),
                    foreign_artist_id: Some("mb-dup".into()),
                    monitored: true,
                },
            ],
            albums: vec![],
            tracks_by_release: BTreeMap::new(),
        };

        let err = stage_lidarr_shadow_import(&db, &snapshot, fixed_time(), false)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .list_catalog_items(Some(MediaKind::Music))
            .await
            .unwrap()
            .is_empty());
        assert_no_grabs_requests_or_media_files(&db).await;
    }

    #[tokio::test]
    async fn lidarr_retired_zero_traffic_boundary_rejects_live_urls_and_grants() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("lidarr-retired.sqlite")).unwrap();

        for bad_instance in [
            "",
            "   ",
            "http://127.0.0.1:8686",
            "https://lidarr.local/api/v1?apikey=secret",
            "user:pass@lidarr",
            "../lidarr-escape",
            "lidarr/prod",
        ] {
            let snap = LidarrLibrarySnapshot {
                source_instance: bad_instance.into(),
                artists: vec![],
                albums: vec![],
                tracks_by_release: BTreeMap::new(),
            };
            assert!(
                matches!(
                    project_lidarr_library(&snap, fixed_time()),
                    Err(MonarrError::Policy(_))
                ),
                "expected detached source_instance rejection for {bad_instance:?}"
            );
        }

        let valid_snap = LidarrLibrarySnapshot {
            source_instance: "lidarr-retired-snapshot".into(),
            artists: vec![LidarrArtistResource {
                id: 1,
                artist_name: "Retired Artist".into(),
                foreign_artist_id: Some("mb-artist-retired".into()),
                monitored: true,
            }],
            albums: vec![],
            tracks_by_release: BTreeMap::new(),
        };
        let mut projection = project_lidarr_library(&valid_snap, fixed_time()).unwrap();
        assert!(projection.read_only);
        assert_eq!(projection.grants_issued, 0);
        assert_eq!(
            projection.items[0].metadata_json["retired_source"],
            json!(true)
        );
        assert_eq!(
            projection.items[0].metadata_json["zero_traffic_boundary"],
            json!(true)
        );

        // Tampering with grants_issued or read_only is refused before touching DB.
        projection.grants_issued = 1;
        assert!(matches!(
            apply_lidarr_shadow_projection(&db, &projection, false).await,
            Err(MonarrError::Policy(_))
        ));
        projection.grants_issued = 0;
        projection.read_only = false;
        assert!(matches!(
            apply_lidarr_shadow_projection(&db, &projection, false).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db
            .list_catalog_items(Some(MediaKind::Music))
            .await
            .unwrap()
            .is_empty());
        assert_no_grabs_requests_or_media_files(&db).await;
    }
}
