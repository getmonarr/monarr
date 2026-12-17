use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use monarr_core::CatalogNodeKind;
use monarr_transition::lidarr::{
    project_lidarr_library, LidarrEntityKind, LidarrHoldKind, LidarrLibrarySnapshot,
};
use serde::de::DeserializeSeed;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::path::{Component, Path};

const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;
const MAX_SOURCE_INSTANCE_BYTES: usize = 128;

/// Execute a strictly offline, read-only preview of a local bounded Lidarr JSON export.
pub(crate) fn run(input_path: &Path) -> Result<serde_json::Value> {
    run_with_limit(input_path, MAX_EXPORT_BYTES)
}

fn run_with_limit(input_path: &Path, max_bytes: usize) -> Result<serde_json::Value> {
    let raw_bytes = read_bounded_regular_file(input_path, max_bytes)?;
    if raw_bytes.is_empty() {
        bail!("lidarr export file is empty");
    }

    validate_json_structure(&raw_bytes)?;

    let snapshot: LidarrLibrarySnapshot = serde_json::from_slice(&raw_bytes).map_err(|_| {
        anyhow!("lidarr export is not valid JSON or does not match expected schema")
    })?;

    validate_snapshot_metadata(&snapshot)?;

    let projection = project_lidarr_library(&snapshot, Utc::now())
        .map_err(|_| anyhow!("lidarr export failed shadow projection validation"))?;

    if projection
        .holds
        .iter()
        .any(|h| h.kind == LidarrHoldKind::AmbiguousRedirect)
    {
        bail!("lidarr export contains non-unique entity or foreign identifier mappings");
    }

    let input_editions: usize = snapshot.albums.iter().map(|a| a.releases.len()).sum();
    let input_tracks: usize = snapshot.tracks_by_release.values().map(Vec::len).sum();

    let mut projected_albums = 0usize;
    let mut projected_editions = 0usize;
    let mut projected_tracks = 0usize;
    for node in &projection.nodes {
        match node.node_kind {
            CatalogNodeKind::Album => projected_albums += 1,
            CatalogNodeKind::Edition => projected_editions += 1,
            CatalogNodeKind::Track => projected_tracks += 1,
            _ => {}
        }
    }

    let mut hold_counts: BTreeMap<(LidarrEntityKind, LidarrHoldKind), usize> = BTreeMap::new();
    for hold in &projection.holds {
        *hold_counts
            .entry((hold.entity_kind, hold.kind))
            .or_default() += 1;
    }

    let hold_codes: Vec<serde_json::Value> = hold_counts
        .into_iter()
        .map(|((entity_kind, hold_kind), count)| {
            serde_json::json!({
                "code": hold_code(entity_kind, hold_kind),
                "entity_kind": entity_kind,
                "hold_kind": hold_kind,
                "count": count,
                "action": hold_action(entity_kind, hold_kind),
            })
        })
        .collect();

    Ok(serde_json::json!({
        "schema": projection.schema,
        "read_only": projection.read_only,
        "offline": true,
        "grants_issued": projection.grants_issued,
        "counts": {
            "input_artists": snapshot.artists.len(),
            "input_albums": snapshot.albums.len(),
            "input_editions": input_editions,
            "input_tracks": input_tracks,
            "projected_artists": projection.items.len(),
            "projected_albums": projected_albums,
            "projected_editions": projected_editions,
            "projected_tracks": projected_tracks,
            "external_ids": projection.external_ids.len(),
            "occurrences": projection.occurrences.len(),
            "holds_total": projection.holds.len(),
        },
        "hold_codes": hold_codes,
    }))
}

fn validate_clean_path(path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        bail!("lidarr export path cannot be empty");
    }
    if raw.contains('\0') {
        bail!("lidarr export path contains forbidden NUL byte");
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            bail!("lidarr export path contains forbidden parent traversal segment");
        }
    }
    Ok(())
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    validate_clean_path(path)?;

    let link_meta = fs::symlink_metadata(path)
        .map_err(|_| anyhow!("lidarr export file does not exist or is inaccessible"))?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        bail!("lidarr export path must be a regular non-symlink file");
    }

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)
            .map_err(|_| anyhow!("failed opening lidarr export file"))?
    };
    #[cfg(not(unix))]
    let file = fs::File::open(path).map_err(|_| anyhow!("failed opening lidarr export file"))?;

    let meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting lidarr export file"))?;
    if !meta.is_file() {
        bail!("lidarr export path is not a regular file");
    }
    if meta.len() > max_bytes as u64 {
        bail!("lidarr export file exceeds maximum allowed size");
    }

    let mut raw_bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|_| anyhow!("failed reading lidarr export file"))?;
    if raw_bytes.len() > max_bytes {
        bail!("lidarr export file exceeds maximum allowed size");
    }
    Ok(raw_bytes)
}

fn validate_snapshot_metadata(snapshot: &LidarrLibrarySnapshot) -> Result<()> {
    let instance = snapshot.source_instance.trim();
    if instance.is_empty()
        || instance.len() > MAX_SOURCE_INSTANCE_BYTES
        || instance.chars().any(char::is_control)
    {
        bail!("lidarr export source_instance is missing or invalid");
    }
    if snapshot.tracks_by_release.keys().any(|&k| k <= 0) {
        bail!("lidarr export contains non-positive release id key in tracks_by_release");
    }
    Ok(())
}

fn validate_json_structure(raw_bytes: &[u8]) -> Result<()> {
    let mut de = serde_json::Deserializer::from_slice(raw_bytes);
    JsonSafetyCheck
        .deserialize(&mut de)
        .map_err(|e| anyhow!("{e}"))?;
    de.end()
        .map_err(|_| anyhow!("lidarr export contains trailing data after JSON"))?;
    Ok(())
}

fn is_forbidden_secret_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        normalized.as_str(),
        "apikey"
            | "password"
            | "secret"
            | "token"
            | "passkey"
            | "accesstoken"
            | "refreshtoken"
            | "privatekey"
            | "clientsecret"
            | "cookie"
            | "authorization"
            | "authheader"
            | "vaultkey"
            | "encryptionkey"
    )
}

struct JsonSafetyCheck;

impl<'de> DeserializeSeed<'de> for JsonSafetyCheck {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonSafetyVisitor)
    }
}

struct JsonSafetyVisitor;

impl<'de> serde::de::Visitor<'de> for JsonSafetyVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("valid JSON without duplicate keys or secret fields")
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_none<E>(self) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_some<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonSafetyVisitor)
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<(), A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element_seed(JsonSafetyCheck)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<(), A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut seen = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if is_forbidden_secret_key(&key) {
                return Err(serde::de::Error::custom(
                    "lidarr export contains forbidden secret-like field",
                ));
            }
            if !seen.insert(key) {
                return Err(serde::de::Error::custom(
                    "lidarr export contains duplicate JSON key",
                ));
            }
            map.next_value_seed(JsonSafetyCheck)?;
        }
        Ok(())
    }
}

fn hold_code(entity_kind: LidarrEntityKind, hold_kind: LidarrHoldKind) -> &'static str {
    match (entity_kind, hold_kind) {
        (LidarrEntityKind::Artist, LidarrHoldKind::AmbiguousRedirect) => {
            "lidarr.artist.ambiguous_redirect"
        }
        (LidarrEntityKind::Artist, LidarrHoldKind::InconsistentMembership) => {
            "lidarr.artist.inconsistent_membership"
        }
        (LidarrEntityKind::Artist, LidarrHoldKind::MissingIdentifier) => {
            "lidarr.artist.missing_identifier"
        }
        (LidarrEntityKind::Artist, LidarrHoldKind::InvalidNumericLabel) => {
            "lidarr.artist.invalid_numeric_label"
        }
        (LidarrEntityKind::Album, LidarrHoldKind::AmbiguousRedirect) => {
            "lidarr.album.ambiguous_redirect"
        }
        (LidarrEntityKind::Album, LidarrHoldKind::InconsistentMembership) => {
            "lidarr.album.inconsistent_membership"
        }
        (LidarrEntityKind::Album, LidarrHoldKind::MissingIdentifier) => {
            "lidarr.album.missing_identifier"
        }
        (LidarrEntityKind::Album, LidarrHoldKind::InvalidNumericLabel) => {
            "lidarr.album.invalid_numeric_label"
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::AmbiguousRedirect) => {
            "lidarr.edition.ambiguous_redirect"
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::InconsistentMembership) => {
            "lidarr.edition.inconsistent_membership"
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::MissingIdentifier) => {
            "lidarr.edition.missing_identifier"
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::InvalidNumericLabel) => {
            "lidarr.edition.invalid_numeric_label"
        }
        (LidarrEntityKind::Track, LidarrHoldKind::AmbiguousRedirect) => {
            "lidarr.track.ambiguous_redirect"
        }
        (LidarrEntityKind::Track, LidarrHoldKind::InconsistentMembership) => {
            "lidarr.track.inconsistent_membership"
        }
        (LidarrEntityKind::Track, LidarrHoldKind::MissingIdentifier) => {
            "lidarr.track.missing_identifier"
        }
        (LidarrEntityKind::Track, LidarrHoldKind::InvalidNumericLabel) => {
            "lidarr.track.invalid_numeric_label"
        }
    }
}

fn hold_action(entity_kind: LidarrEntityKind, hold_kind: LidarrHoldKind) -> &'static str {
    match (entity_kind, hold_kind) {
        (_, LidarrHoldKind::AmbiguousRedirect) => {
            "Resolve duplicate source or foreign identifiers in the Lidarr export."
        }
        (LidarrEntityKind::Artist, LidarrHoldKind::MissingIdentifier) => {
            "Ensure every artist has a positive id, non-empty artistName, and valid foreignArtistId."
        }
        (LidarrEntityKind::Album, LidarrHoldKind::MissingIdentifier) => {
            "Ensure every album has a positive id and valid foreignAlbumId."
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::MissingIdentifier) => {
            "Ensure every edition release has a positive id and valid foreignReleaseId."
        }
        (LidarrEntityKind::Track, LidarrHoldKind::MissingIdentifier) => {
            "Ensure every track has a positive id, foreignTrackId, and foreignRecordingId."
        }
        (LidarrEntityKind::Album, LidarrHoldKind::InconsistentMembership) => {
            "Ensure every album artistId references an artist present in the export."
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::InconsistentMembership) => {
            "Ensure every nested release albumId matches its parent album id."
        }
        (LidarrEntityKind::Track, LidarrHoldKind::InconsistentMembership) => {
            "Ensure track pages match an accepted edition, albumId, artistId, and mediumCount."
        }
        (LidarrEntityKind::Edition, LidarrHoldKind::InvalidNumericLabel) => {
            "Ensure edition mediumCount and trackCount are non-negative integers."
        }
        (LidarrEntityKind::Track, LidarrHoldKind::InvalidNumericLabel) => {
            "Ensure track mediumNumber, trackNumber, and optional absoluteTrackNumber are positive."
        }
        (_, LidarrHoldKind::InconsistentMembership) => {
            "Repair parent-child membership references in the Lidarr export."
        }
        (_, LidarrHoldKind::InvalidNumericLabel) => {
            "Repair non-positive or malformed numeric labels in the Lidarr export."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_dir(prefix: &str) -> (TempDirGuard, PathBuf) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        (TempDirGuard(dir.clone()), dir)
    }

    fn synthetic_export_json() -> &'static str {
        r#"{
            "source_instance": "lidarr-home-export",
            "artists": [
                {
                    "id": 1,
                    "artistName": "Synthetic Artist One",
                    "foreignArtistId": "mb-artist-001",
                    "monitored": true
                },
                {
                    "id": 2,
                    "artistName": "Missing MBID Artist",
                    "foreignArtistId": null,
                    "monitored": false
                }
            ],
            "albums": [
                {
                    "id": 10,
                    "artistId": 1,
                    "foreignAlbumId": "mb-rg-010",
                    "title": "Synthetic Album Title",
                    "monitored": true,
                    "albumType": "Album",
                    "secondaryTypes": [],
                    "releases": [
                        {
                            "id": 101,
                            "albumId": 10,
                            "foreignReleaseId": "mb-rel-101",
                            "title": "Standard Edition",
                            "monitored": true,
                            "mediumCount": 1,
                            "trackCount": 1
                        }
                    ]
                }
            ],
            "tracks_by_release": {
                "101": [
                    {
                        "id": 1001,
                        "albumId": 10,
                        "artistId": 1,
                        "foreignRecordingId": "mb-rec-1001",
                        "foreignTrackId": "mb-trk-1001",
                        "mediumNumber": 1,
                        "trackNumber": "1",
                        "title": "Synthetic Track Title",
                        "hasFile": true,
                        "trackFileId": 9001
                    }
                ]
            }
        }"#
    }

    #[test]
    fn music_preview_projects_synthetic_export_without_paths_or_personal_data() {
        let (_guard, dir) = make_temp_dir("monarr-music-preview-ok");
        let export_path = dir.join("lidarr-export.json");
        fs::write(&export_path, synthetic_export_json()).unwrap();

        let report = run(&export_path).expect("synthetic export should succeed");
        assert_eq!(
            report["schema"],
            monarr_transition::lidarr::LIDARR_SHADOW_SCHEMA
        );
        assert_eq!(report["read_only"], true);
        assert_eq!(report["offline"], true);
        assert_eq!(report["grants_issued"], 0);

        assert_eq!(report["counts"]["input_artists"], 2);
        assert_eq!(report["counts"]["input_albums"], 1);
        assert_eq!(report["counts"]["input_editions"], 1);
        assert_eq!(report["counts"]["input_tracks"], 1);
        assert_eq!(report["counts"]["projected_artists"], 1);
        assert_eq!(report["counts"]["projected_albums"], 1);
        assert_eq!(report["counts"]["projected_editions"], 1);
        assert_eq!(report["counts"]["projected_tracks"], 1);
        assert_eq!(report["counts"]["external_ids"], 1);
        assert_eq!(report["counts"]["occurrences"], 1);
        assert_eq!(report["counts"]["holds_total"], 1);

        let holds = report["hold_codes"].as_array().unwrap();
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0]["code"], "lidarr.artist.missing_identifier");
        assert_eq!(holds[0]["count"], 1);
        assert!(!holds[0]["action"].as_str().unwrap().is_empty());

        let rendered = serde_json::to_string(&report).unwrap();
        assert!(!rendered.contains(&export_path.display().to_string()));
        assert!(!rendered.contains("lidarr-home-export"));
        assert!(!rendered.contains("Synthetic Artist One"));
        assert!(!rendered.contains("Missing MBID Artist"));
        assert!(!rendered.contains("Synthetic Album Title"));
        assert!(!rendered.contains("Synthetic Track Title"));
        assert!(!rendered.contains("mb-artist-001"));
    }

    #[test]
    fn music_preview_rejects_missing_traversal_dir_oversized_and_symlink() {
        let (_guard, dir) = make_temp_dir("monarr-music-preview-files");
        let missing = dir.join("does-not-exist-secret-name.json");
        let err = run(&missing).unwrap_err().to_string();
        assert!(!err.contains("does-not-exist-secret-name.json"));

        let traversal = dir.join("..").join("export.json");
        assert!(run(&traversal).is_err());

        assert!(run(&dir).is_err());

        let real_file = dir.join("real.json");
        fs::write(&real_file, synthetic_export_json()).unwrap();
        assert!(run_with_limit(&real_file, 32).is_err());

        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&real_file, &link).unwrap();
            let err = run(&link).unwrap_err().to_string();
            assert!(err.contains("non-symlink"), "{err}");
        }
    }

    #[test]
    fn music_preview_rejects_malformed_json_and_secret_fields() {
        let (_guard, dir) = make_temp_dir("monarr-music-preview-malformed");
        let path = dir.join("bad.json");

        for bad in [
            "",
            "{not json",
            r#"{"source_instance":"x","artists":[],"albums":[],"tracks_by_release":{}} trailing"#,
            r#"[]"#,
            r#"{"source_instance":"   ","artists":[],"albums":[],"tracks_by_release":{}}"#,
            r#"{"source_instance":"x","artists":[],"albums":[],"tracks_by_release":{"-1":[]}}"#,
            r#"{"source_instance":"x","apiKey":"super-secret-value","artists":[],"albums":[],"tracks_by_release":{}}"#,
            r#"{"source_instance":"x","artists":[{"id":1,"artistName":"A","password":"secret-pw"}],"albums":[],"tracks_by_release":{}}"#,
        ] {
            fs::write(&path, bad).unwrap();
            let err = run(&path).unwrap_err().to_string();
            assert!(!err.contains("super-secret-value"), "{err}");
            assert!(!err.contains("secret-pw"), "{err}");
        }
    }

    #[test]
    fn music_preview_rejects_non_unique_mappings() {
        let (_guard, dir) = make_temp_dir("monarr-music-preview-nonunique");
        let path = dir.join("dup.json");

        // Duplicate JSON key in tracks_by_release.
        let dup_json_key = r#"{
            "source_instance": "lidarr-home",
            "artists": [],
            "albums": [],
            "tracks_by_release": { "101": [], "101": [] }
        }"#;
        fs::write(&path, dup_json_key).unwrap();
        let err = run(&path).unwrap_err().to_string();
        assert!(err.contains("duplicate JSON key"), "{err}");

        // Duplicate foreignArtistId -> AmbiguousRedirect -> refused.
        let dup_foreign_artist = r#"{
            "source_instance": "lidarr-home",
            "artists": [
                {"id": 1, "artistName": "A1", "foreignArtistId": "mb-same", "monitored": true},
                {"id": 2, "artistName": "A2", "foreignArtistId": "mb-same", "monitored": true}
            ],
            "albums": [],
            "tracks_by_release": {}
        }"#;
        fs::write(&path, dup_foreign_artist).unwrap();
        let err = run(&path).unwrap_err().to_string();
        assert!(err.contains("non-unique"), "{err}");

        // Duplicate track slot (mediumNumber, trackNumber) -> AmbiguousRedirect -> refused.
        let dup_track_slot = r#"{
            "source_instance": "lidarr-home",
            "artists": [
                {"id": 1, "artistName": "A1", "foreignArtistId": "mb-a1", "monitored": true}
            ],
            "albums": [
                {
                    "id": 10,
                    "artistId": 1,
                    "foreignAlbumId": "mb-alb-1",
                    "title": "Alb",
                    "monitored": true,
                    "releases": [
                        {
                            "id": 101,
                            "albumId": 10,
                            "foreignReleaseId": "mb-rel-1",
                            "title": "Rel",
                            "monitored": true,
                            "mediumCount": 1,
                            "trackCount": 2
                        }
                    ]
                }
            ],
            "tracks_by_release": {
                "101": [
                    {
                        "id": 1001,
                        "albumId": 10,
                        "artistId": 1,
                        "foreignRecordingId": "mb-rec-1",
                        "foreignTrackId": "mb-trk-1",
                        "mediumNumber": 1,
                        "trackNumber": "1",
                        "title": "T1"
                    },
                    {
                        "id": 1002,
                        "albumId": 10,
                        "artistId": 1,
                        "foreignRecordingId": "mb-rec-2",
                        "foreignTrackId": "mb-trk-2",
                        "mediumNumber": 1,
                        "trackNumber": "1",
                        "title": "T2"
                    }
                ]
            }
        }"#;
        fs::write(&path, dup_track_slot).unwrap();
        let err = run(&path).unwrap_err().to_string();
        assert!(err.contains("non-unique"), "{err}");
    }

    async fn import_monitored_projection_twice(
        db: &monarr_db::Database,
        projection: &monarr_transition::lidarr::LidarrShadowProjection,
    ) -> (
        Vec<monarr_core::CatalogItem>,
        Vec<monarr_core::CatalogNode>,
        Vec<monarr_core::ExternalIdRef>,
    ) {
        let monitored_items: Vec<monarr_core::CatalogItem> = projection
            .items
            .iter()
            .filter(|item| item.monitored)
            .cloned()
            .collect();
        let monitored_item_ids: BTreeSet<&str> =
            monitored_items.iter().map(|i| i.id.as_str()).collect();
        let monitored_nodes: Vec<monarr_core::CatalogNode> = projection
            .nodes
            .iter()
            .filter(|node| {
                node.monitored && monitored_item_ids.contains(node.catalog_item_id.as_str())
            })
            .cloned()
            .collect();
        let monitored_external_ids: Vec<monarr_core::ExternalIdRef> = projection
            .external_ids
            .iter()
            .filter(|ext| monitored_item_ids.contains(ext.catalog_item_id.as_str()))
            .cloned()
            .collect();

        for _ in 0..2 {
            db.upsert_catalog_items_batch(&monitored_items)
                .await
                .expect("transactional catalog_items import should succeed");
            db.upsert_catalog_nodes_batch(&monitored_nodes)
                .await
                .expect("transactional catalog_nodes import should succeed");
            db.upsert_external_ids_batch(&monitored_external_ids)
                .await
                .expect("transactional external_ids import should succeed");
        }

        (monitored_items, monitored_nodes, monitored_external_ids)
    }

    async fn assert_no_local_coverage_grabs_or_requests(db: &monarr_db::Database) {
        assert!(
            db.list_media_files(None).await.unwrap().is_empty(),
            "lidarr projection import must never create local media_files"
        );
        let (grabs, requests, transfers, bindings): (i64, i64, i64, i64) = db
            .with_conn(|conn| {
                let count = |table: &str| -> monarr_core::Result<i64> {
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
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
        assert_eq!(grabs, 0, "projection import must issue zero grabs");
        assert_eq!(requests, 0, "projection import must issue zero requests");
        assert_eq!(transfers, 0, "projection import must issue zero transfers");
        assert_eq!(
            bindings, 0,
            "projection import must issue zero transfer bindings"
        );
    }

    #[tokio::test]
    async fn music_preview_synthetic_export_db_roundtrip_has_file_never_confers_coverage() {
        let (_guard, dir) = make_temp_dir("monarr-lidarr-synth-roundtrip");
        let export_path = dir.join("lidarr-export.json");
        fs::write(&export_path, synthetic_export_json()).unwrap();

        let report = run(&export_path).expect("synthetic export preview should succeed");
        assert_eq!(report["grants_issued"], 0);

        let snapshot: LidarrLibrarySnapshot =
            serde_json::from_str(synthetic_export_json()).unwrap();
        let projection = project_lidarr_library(&snapshot, Utc::now()).unwrap();

        let db_path = dir.join("isolated.sqlite");
        let db = monarr_db::Database::open(&db_path).unwrap();
        let (monitored_items, monitored_nodes, _) =
            import_monitored_projection_twice(&db, &projection).await;
        assert_eq!(monitored_items.len(), 1);
        assert_eq!(monitored_nodes.len(), 3);
        drop(db);

        let restarted_db = monarr_db::Database::open(&db_path).unwrap();
        let module = monarr_arr::domains::music::MusicCatalogModule::new(restarted_db.clone());
        let inspection = module.inspect_artist(&monitored_items[0].id).await.unwrap();

        assert!(inspection.monitored);
        assert!(!inspection.complete);
        assert!(inspection.covered_node_ids.is_empty());
        assert_eq!(inspection.obligations.len(), 1);
        assert_eq!(inspection.missing_node_ids.len(), 1);
        assert!(!inspection.obligations[0].covered);
        assert_eq!(
            inspection.obligations[0].recording_id.as_deref(),
            Some("mb-rec-1001")
        );
        assert_no_local_coverage_grabs_or_requests(&restarted_db).await;
    }

    #[tokio::test]
    async fn music_preview_persists_lidarr_projection_roundtrip_through_music_module() {
        use monarr_core::ExternalIdScheme;
        use monarr_transition::lidarr::{
            LidarrAlbumReleaseResource, LidarrAlbumResource, LidarrArtistResource,
            LidarrTrackResource,
        };

        let (_guard, dir) = make_temp_dir("monarr-lidarr-db-roundtrip");
        let snapshot = LidarrLibrarySnapshot {
            source_instance: "lidarr-home-export".into(),
            artists: vec![
                LidarrArtistResource {
                    id: 1,
                    artist_name: "Synthetic Namesake".into(),
                    foreign_artist_id: Some("mb-artist-us".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 2,
                    artist_name: "Synthetic Namesake".into(),
                    foreign_artist_id: Some("mb-artist-uk".into()),
                    monitored: true,
                },
                LidarrArtistResource {
                    id: 3,
                    artist_name: "Unmonitored Artist".into(),
                    foreign_artist_id: Some("mb-artist-unmon".into()),
                    monitored: false,
                },
            ],
            albums: vec![
                LidarrAlbumResource {
                    id: 10,
                    artist_id: 1,
                    foreign_album_id: Some("mb-rg-us-01".into()),
                    title: "Namesake Album".into(),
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
                        LidarrAlbumReleaseResource {
                            id: 103,
                            album_id: 10,
                            foreign_release_id: Some("mb-rel-cass".into()),
                            title: "Unmonitored Cassette".into(),
                            monitored: false,
                            medium_count: 1,
                            track_count: 1,
                        },
                    ],
                },
                LidarrAlbumResource {
                    id: 20,
                    artist_id: 2,
                    foreign_album_id: Some("mb-rg-uk-01".into()),
                    title: "Namesake UK Album".into(),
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
            ],
            tracks_by_release: BTreeMap::from([
                (
                    101,
                    vec![LidarrTrackResource {
                        id: 1001,
                        album_id: 10,
                        artist_id: 1,
                        foreign_recording_id: Some("mb-rec-shared".into()),
                        foreign_track_id: Some("mb-trk-std-1".into()),
                        medium_number: 1,
                        track_number: "1".into(),
                        absolute_track_number: Some(1),
                        title: "Shared Opener".into(),
                        has_file: true,
                        track_file_id: Some(9001),
                    }],
                ),
                (
                    102,
                    vec![
                        LidarrTrackResource {
                            id: 1002,
                            album_id: 10,
                            artist_id: 1,
                            foreign_recording_id: Some("mb-rec-shared".into()),
                            foreign_track_id: Some("mb-trk-dlx-d1-1".into()),
                            medium_number: 1,
                            track_number: "1".into(),
                            absolute_track_number: Some(1),
                            title: "Shared Opener (Disc 1)".into(),
                            has_file: true,
                            track_file_id: Some(9002),
                        },
                        LidarrTrackResource {
                            id: 1003,
                            album_id: 10,
                            artist_id: 1,
                            foreign_recording_id: Some("mb-rec-shared".into()),
                            foreign_track_id: Some("mb-trk-dlx-d2-1".into()),
                            medium_number: 2,
                            track_number: "1".into(),
                            absolute_track_number: Some(2),
                            title: "Shared Opener (Disc 2)".into(),
                            has_file: false,
                            track_file_id: None,
                        },
                        LidarrTrackResource {
                            id: 1004,
                            album_id: 10,
                            artist_id: 1,
                            foreign_recording_id: Some("mb-rec-bonus".into()),
                            foreign_track_id: Some("mb-trk-dlx-d2-2".into()),
                            medium_number: 2,
                            track_number: "2".into(),
                            absolute_track_number: Some(3),
                            title: "Deluxe Bonus".into(),
                            has_file: true,
                            track_file_id: Some(9003),
                        },
                    ],
                ),
                (
                    103,
                    vec![LidarrTrackResource {
                        id: 1005,
                        album_id: 10,
                        artist_id: 1,
                        foreign_recording_id: Some("mb-rec-shared".into()),
                        foreign_track_id: Some("mb-trk-cass-1".into()),
                        medium_number: 1,
                        track_number: "1".into(),
                        absolute_track_number: Some(1),
                        title: "Unmonitored Cassette Track".into(),
                        has_file: true,
                        track_file_id: Some(9004),
                    }],
                ),
                (
                    201,
                    vec![LidarrTrackResource {
                        id: 2001,
                        album_id: 20,
                        artist_id: 2,
                        foreign_recording_id: Some("mb-rec-uk-1".into()),
                        foreign_track_id: Some("mb-trk-uk-1".into()),
                        medium_number: 1,
                        track_number: "1".into(),
                        absolute_track_number: Some(1),
                        title: "UK Track".into(),
                        has_file: true,
                        track_file_id: Some(9005),
                    }],
                ),
            ]),
        };

        let projection = project_lidarr_library(&snapshot, Utc::now()).unwrap();
        assert!(projection.holds.is_empty());
        assert!(projection.read_only);
        assert_eq!(projection.grants_issued, 0);

        let db_path = dir.join("lidarr-roundtrip.sqlite");
        let db = monarr_db::Database::open(&db_path).unwrap();
        let (monitored_items, monitored_nodes, monitored_external_ids) =
            import_monitored_projection_twice(&db, &projection).await;
        assert_eq!(monitored_items.len(), 2);
        assert_eq!(monitored_external_ids.len(), 2);
        drop(db);

        // Reopen DB to simulate a full restart before validating via MusicCatalogModule.
        let restarted_db = monarr_db::Database::open(&db_path).unwrap();
        let persisted_items = restarted_db
            .list_catalog_items(Some(monarr_core::MediaKind::Music))
            .await
            .unwrap();
        assert_eq!(persisted_items.len(), 2);

        let us_item = persisted_items
            .iter()
            .find(|i| i.external_id.as_deref() == Some("musicbrainz_artist:mb-artist-us"))
            .expect("US namesake artist should be persisted with provider-qualified ID");
        let uk_item = persisted_items
            .iter()
            .find(|i| i.external_id.as_deref() == Some("musicbrainz_artist:mb-artist-uk"))
            .expect("UK namesake artist should be persisted with provider-qualified ID");
        assert_ne!(us_item.id, uk_item.id);
        assert_eq!(us_item.title, "Synthetic Namesake");
        assert_eq!(uk_item.title, "Synthetic Namesake");

        let us_ext = restarted_db.list_external_ids(&us_item.id).await.unwrap();
        assert_eq!(us_ext.len(), 1);
        assert_eq!(us_ext[0].scheme, ExternalIdScheme::MusicBrainzArtist);
        assert_eq!(us_ext[0].value, "mb-artist-us");

        let uk_ext = restarted_db.list_external_ids(&uk_item.id).await.unwrap();
        assert_eq!(uk_ext.len(), 1);
        assert_eq!(uk_ext[0].scheme, ExternalIdScheme::MusicBrainzArtist);
        assert_eq!(uk_ext[0].value, "mb-artist-uk");

        let us_nodes = restarted_db.list_catalog_nodes(&us_item.id).await.unwrap();
        let uk_nodes = restarted_db.list_catalog_nodes(&uk_item.id).await.unwrap();
        assert_eq!(us_nodes.len() + uk_nodes.len(), monitored_nodes.len());

        let us_editions: Vec<&monarr_core::CatalogNode> = us_nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Edition)
            .collect();
        assert_eq!(us_editions.len(), 2);
        let std_edition = us_editions
            .iter()
            .find(|n| n.domain_meta["foreign_release_id"] == "mb-rel-std")
            .expect("Standard edition should be persisted");
        let dlx_edition = us_editions
            .iter()
            .find(|n| n.domain_meta["foreign_release_id"] == "mb-rel-dlx")
            .expect("Deluxe edition should be persisted");
        assert_ne!(std_edition.id, dlx_edition.id);
        assert_eq!(std_edition.domain_meta["provider"], "musicbrainz");
        assert_eq!(dlx_edition.domain_meta["provider"], "musicbrainz");

        let module = monarr_arr::domains::music::MusicCatalogModule::new(restarted_db.clone());
        module
            .run_shadow_scan_pass(&tokio_util::sync::CancellationToken::new())
            .await
            .unwrap();

        let us_inspection = module.inspect_artist(&us_item.id).await.unwrap();
        assert!(us_inspection.monitored);
        assert!(!us_inspection.complete);
        assert!(us_inspection.covered_node_ids.is_empty());
        assert_eq!(us_inspection.obligations.len(), 4);
        assert_eq!(
            us_inspection.missing_node_ids,
            us_inspection
                .obligations
                .iter()
                .map(|o| o.node_id.clone())
                .collect::<BTreeSet<_>>()
        );

        let shared_recording_obligations: Vec<_> = us_inspection
            .obligations
            .iter()
            .filter(|o| o.recording_id.as_deref() == Some("mb-rec-shared"))
            .collect();
        assert_eq!(shared_recording_obligations.len(), 3);
        let shared_node_ids: BTreeSet<&str> = shared_recording_obligations
            .iter()
            .map(|o| o.node_id.as_str())
            .collect();
        assert_eq!(shared_node_ids.len(), 3);
        assert!(shared_recording_obligations.iter().any(|o| {
            o.edition_id == std_edition.id && o.medium == 1 && o.position == 1 && !o.covered
        }));
        assert!(shared_recording_obligations.iter().any(|o| {
            o.edition_id == dlx_edition.id && o.medium == 1 && o.position == 1 && !o.covered
        }));
        assert!(shared_recording_obligations.iter().any(|o| {
            o.edition_id == dlx_edition.id && o.medium == 2 && o.position == 1 && !o.covered
        }));
        assert!(us_inspection.obligations.iter().any(|o| {
            o.edition_id == dlx_edition.id
                && o.medium == 2
                && o.position == 2
                && o.recording_id.as_deref() == Some("mb-rec-bonus")
                && !o.covered
        }));

        let uk_inspection = module.inspect_artist(&uk_item.id).await.unwrap();
        assert!(uk_inspection.monitored);
        assert!(!uk_inspection.complete);
        assert!(uk_inspection.covered_node_ids.is_empty());
        assert_eq!(uk_inspection.obligations.len(), 1);
        assert_eq!(uk_inspection.missing_node_ids.len(), 1);
        assert_eq!(
            uk_inspection.obligations[0].recording_id.as_deref(),
            Some("mb-rec-uk-1")
        );

        let summary = module.summary().await.unwrap().unwrap();
        assert_eq!(summary.items_scanned, 2);
        assert_eq!(summary.complete_items, 0);
        assert_eq!(summary.incomplete_items, 2);
        assert_eq!(summary.error_items, 0);
        assert_eq!(summary.covered_occurrences, 0);
        assert_eq!(summary.missing_occurrences, 5);
        assert!(summary.cycle_completed);

        assert_no_local_coverage_grabs_or_requests(&restarted_db).await;
    }
}
