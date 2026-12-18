//! Coverage is computed from live occurrence mappings. File counts and a
//! release-group match cannot prove that an edition is complete.
use crate::Database;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind as Node, MediaKind, MonarrError, Result,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub struct CatalogCoverage {
    pub covered: BTreeSet<String>,
    pub missing: BTreeSet<String>,
}

impl CatalogCoverage {
    pub(crate) fn matches_disk(file: &crate::MediaFileEntry) -> bool {
        let Ok(meta) = file.path.symlink_metadata() else {
            return false;
        };
        if !meta.is_file() || file.size_bytes == 0 || meta.len() != file.size_bytes {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (meta.dev(), meta.ino()) != (file.dev, file.ino) {
                return false;
            }
        }
        true
    }

    pub fn complete(&self) -> bool {
        self.missing.is_empty() && !self.covered.is_empty()
    }

    pub fn supports(kind: MediaKind) -> bool {
        matches!(
            kind,
            MediaKind::Music
                | MediaKind::Book
                | MediaKind::Audiobook
                | MediaKind::Comic
                | MediaKind::Manga
        )
    }

    pub fn accepts(kind: MediaKind, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let audio = matches!(
            ext.as_str(),
            "flac"
                | "mp3"
                | "m4a"
                | "ogg"
                | "opus"
                | "wav"
                | "aac"
                | "wma"
                | "alac"
                | "aiff"
                | "dsf"
        );
        match kind {
            MediaKind::Music => audio,
            MediaKind::Audiobook => audio || ext == "m4b",
            MediaKind::Book => matches!(
                ext.as_str(),
                "epub" | "pdf" | "mobi" | "azw3" | "djvu" | "fb2"
            ),
            MediaKind::Comic | MediaKind::Manga => matches!(ext.as_str(), "cbz" | "cbr" | "pdf"),
            _ => monarr_core::is_media_path(path),
        }
    }

    /// Require explicit track, chapter, issue or edition occurrences. A
    /// recording shared by two editions still has two distinct node IDs.
    pub fn occurrence(kind: MediaKind, node: &CatalogNode) -> bool {
        matches!(
            (kind, node.node_kind),
            (MediaKind::Music, Node::Track)
                | (MediaKind::Book, Node::Edition)
                | (MediaKind::Audiobook | MediaKind::Manga, Node::Chapter)
                | (MediaKind::Comic, Node::Issue)
        )
    }

    pub fn detail_matches_node(detail: &crate::MediaFileDetailsRow, node: &CatalogNode) -> bool {
        if let Some(expected_lang) = node
            .domain_meta
            .get("language")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let has_lang = detail.languages_json.as_array().is_some_and(|langs| {
                langs.iter().any(|l| {
                    l.as_str()
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case(expected_lang))
                })
            });
            if !has_lang {
                return false;
            }
        }
        if let Some(detail_edition) = detail
            .edition
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let parent_id = node
                .parent_node_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let edition_id = node
                .domain_meta
                .get("edition_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let matches_parent = parent_id.is_some_and(|p| p == detail_edition);
            let matches_edition_id = edition_id.is_some_and(|e| e == detail_edition);
            if (parent_id.is_some() || edition_id.is_some())
                && !matches_parent
                && !matches_edition_id
            {
                return false;
            }
        }
        true
    }

    fn meta_scalar(node: &CatalogNode, key: &str, case_insensitive: bool) -> Option<String> {
        let val = node.domain_meta.get(key)?;
        match val {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else if case_insensitive {
                    Some(trimmed.to_ascii_lowercase())
                } else {
                    Some(trimmed.to_string())
                }
            }
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            other => Some(other.to_string()),
        }
    }

    /// Validate occurrence target IDs for catalog acquisition and import.
    pub fn validate_targets(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        ids: &[String],
    ) -> Result<()> {
        if !Self::supports(item.kind) {
            return Err(MonarrError::Policy("unsupported occurrence kind".into()));
        }
        if !item.monitored {
            return Err(MonarrError::Policy("catalog item is unmonitored".into()));
        }
        if ids.is_empty() {
            return Err(MonarrError::Policy("target IDs cannot be empty".into()));
        }
        if ids.len() > 1 && !matches!(item.kind, MediaKind::Comic | MediaKind::Manga) {
            return Err(MonarrError::Policy(
                "multi-target collection is only supported for comic or manga".into(),
            ));
        }

        let mut seen = HashSet::with_capacity(ids.len());
        for id in ids {
            if id.trim().is_empty() {
                return Err(MonarrError::Policy("target ID cannot be empty".into()));
            }
            if !seen.insert(id.as_str()) {
                return Err(MonarrError::Policy(format!("repeated target ID: {id}")));
            }
        }

        type CoverageGroup<'a> = (
            Option<&'a str>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let by_id: HashMap<&str, &CatalogNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let mut first_group: Option<CoverageGroup<'_>> = None;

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
            if !Self::occurrence(item.kind, node) {
                return Err(MonarrError::Policy(format!(
                    "target node '{id}' is not an occurrence kind"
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

            if ids.len() > 1 {
                let key = (
                    node.parent_node_id.as_deref(),
                    Self::meta_scalar(node, "edition_id", false),
                    Self::meta_scalar(node, "language", true),
                    Self::meta_scalar(node, "revision", false),
                );
                match &first_group {
                    None => first_group = Some(key),
                    Some(expected) if *expected != key => {
                        return Err(MonarrError::Policy(
                            "multi-target collection cannot cross parent, edition_id, language, or revision"
                                .into(),
                        ));
                    }
                    Some(_) => {}
                }
            }
        }

        Ok(())
    }

    pub fn from_verified(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        details: &[crate::MediaFileDetailsRow],
        verified: &HashMap<String, crate::MediaFileEntry>,
    ) -> Result<CatalogCoverage> {
        let kind = item.kind;
        if !Self::supports(kind) {
            return Err(MonarrError::Policy("unsupported occurrence kind".into()));
        }
        let required_nodes: HashMap<&str, &CatalogNode> = nodes
            .iter()
            .filter(|n| n.catalog_item_id == item.id && n.monitored && Self::occurrence(kind, n))
            .map(|n| (n.id.as_str(), n))
            .collect();
        let required: BTreeSet<String> =
            required_nodes.keys().map(|id| (*id).to_string()).collect();
        let covered: BTreeSet<String> = details
            .iter()
            .filter(|detail| {
                verified.get(&detail.media_file_id).is_some_and(|file| {
                    file.id == detail.media_file_id
                        && file.catalog_item_id == item.id
                        && Self::accepts(kind, &file.path)
                })
            })
            .flat_map(|detail| {
                detail
                    .node_ids
                    .iter()
                    .filter(|id| {
                        required_nodes
                            .get(id.as_str())
                            .is_some_and(|node| Self::detail_matches_node(detail, node))
                    })
                    .cloned()
            })
            .collect();
        let missing = required.difference(&covered).cloned().collect();
        Ok(CatalogCoverage { covered, missing })
    }

    /// Return true when any active binding or pending unaccepted reservation on a
    /// supported native catalog item already claims at least one exact node ID.
    pub fn pending_overlap(
        conn: &rusqlite::Connection,
        item_id: &str,
        node_ids: &[String],
    ) -> Result<bool> {
        use rusqlite::OptionalExtension;

        if node_ids.is_empty() {
            return Ok(false);
        }

        let db_err = |err: rusqlite::Error| MonarrError::Database(err.to_string());
        let kind_raw: Option<String> = conn
            .query_row(
                "SELECT kind FROM catalog_items WHERE id = ?1",
                [item_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(kind) = kind_raw.as_deref().and_then(MediaKind::parse) else {
            return Ok(false);
        };
        if !Self::supports(kind) {
            return Ok(false);
        }

        let target_nodes: HashSet<&str> = node_ids.iter().map(String::as_str).collect();

        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT b.node_ids_json
                     FROM transfer_bindings b
                     WHERE b.catalog_item_id = ?1
                       AND b.blocklisted = 0
                       AND b.state IN ('snatched', 'downloading', 'pending_unpack', 'ready_to_import', 'stalled', 'held')
                       AND (
                           (b.attempt_id <> '' AND EXISTS (
                               SELECT 1 FROM torrent_attempts a
                               WHERE a.job_id = b.attempt_id AND a.ended_at IS NULL
                           ))
                           OR
                           (b.attempt_id = '' AND NOT EXISTS (
                               SELECT 1 FROM usenet_jobs u
                               WHERE u.info_hash = b.info_hash AND u.removed = 1
                           ))
                       )",
                )
                .map_err(db_err)?;
            let mut rows = stmt.query([item_id]).map_err(db_err)?;
            while let Some(row) = rows.next().map_err(db_err)? {
                let raw_nodes: String = row.get(0).map_err(db_err)?;
                let existing: Vec<String> = serde_json::from_str(&raw_nodes)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if existing.iter().any(|id| target_nodes.contains(id.as_str())) {
                    return Ok(true);
                }
            }
        }

        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT json_extract(target_json, '$.node_ids')
                     FROM torrent_attempts
                     WHERE ended_at IS NULL
                       AND remote_id IS NULL
                       AND json_valid(target_json)
                       AND json_extract(target_json, '$.catalog_item_id') = ?1",
                )
                .map_err(db_err)?;
            let mut rows = stmt.query([item_id]).map_err(db_err)?;
            while let Some(row) = rows.next().map_err(db_err)? {
                let Some(raw_nodes): Option<String> = row.get(0).map_err(db_err)? else {
                    continue;
                };
                let existing: Vec<String> = serde_json::from_str(&raw_nodes)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if existing.iter().any(|id| target_nodes.contains(id.as_str())) {
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }
}

impl Database {
    pub async fn catalog_coverage(&self, item_id: &str) -> Result<CatalogCoverage> {
        let item = self
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("catalog item".into()))?;
        if !CatalogCoverage::supports(item.kind) {
            return Err(MonarrError::Policy("unsupported occurrence kind".into()));
        }
        let nodes = self.list_catalog_nodes(item_id).await?;
        let details = self.list_media_file_details_for_item(item_id).await?;
        let ids: Vec<_> = details.iter().map(|d| d.media_file_id.clone()).collect();
        let verified = self.verified_media_files(&ids).await?;
        CatalogCoverage::from_verified(&item, &nodes, &details, &verified)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{MediaFileDetailsRow, MediaFileEntry};
    use chrono::Utc;
    use monarr_core::{CatalogItem, NodeStatus};
    use serde_json::json;
    use std::fs;

    fn owner(root: &Path) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: "owner".into(),
            kind: MediaKind::Music,
            title: "Rescan".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_owned(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn observed(owner: &CatalogItem, path: &Path) -> Result<MediaFileEntry> {
        Ok(MediaFileEntry::discovered(
            &owner.id,
            path.into(),
            &fs::metadata(path)?,
        ))
    }

    #[tokio::test]
    async fn rescan_holds_replaced_identity_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("rescan.sqlite");
        let db = Database::open(&database)?;
        let item = owner(dir.path());
        db.upsert_catalog_item(&item).await?;
        let path = dir.path().join("original.flac");
        let backup = dir.path().join("seed.flac");
        fs::write(&path, b"original")?;
        fs::hard_link(&path, &backup)?;
        let mut file = observed(&item, &path)?;
        file.quality_label = "Lossless".into();
        file.score = 77;
        file.source_info_hash = Some("old-source".into());
        db.insert_media_file(&file).await?;
        let now = Utc::now();
        let node = CatalogNode {
            id: "song".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: Node::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Track".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&node).await?;
        let details = MediaFileDetailsRow {
            media_file_id: file.id.clone(),
            node_ids: vec![node.id.clone()],
            quality_json: json!({"quality":"lossless"}),
            custom_formats_json: json!(["Verified"]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        };
        db.upsert_media_file_details(&details).await?;
        let progress = crate::WatchProgressRow {
            media_file_id: file.id.clone(),
            profile_name: "viewer".into(),
            position_secs: 5.0,
            duration_secs: 50.0,
            completed: false,
            updated_at: now,
        };
        let event = monarr_core::WatchTelemetryEvent {
            id: "local-watch".into(),
            catalog_item_id: item.id.clone(),
            media_file_id: file.id.clone(),
            profile_name: progress.profile_name.clone(),
            position_secs: progress.position_secs,
            duration_secs: progress.duration_secs,
            completed: false,
            watched_at: now,
        };
        db.upsert_watch_progress(&progress).await?;
        db.insert_watch_event(&event).await?;
        let job = crate::PostprocessJobRow {
            id: "pending-effects".into(),
            module_id: "integrity".into(),
            catalog_item_id: item.id.clone(),
            media_file_id: Some(file.id.clone()),
            job_kind: "integrity_check".into(),
            status: "queued".into(),
            inode_lock_checked: true,
            dry_run: true,
            detail_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job(&job).await?;
        db.with_conn(|conn| {
            conn.execute("UPDATE media_file_details SET mediainfo_fingerprint = 'old', mediainfo_json = '{}', mediainfo_probed_at = updated_at", [])
                .map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
        db.register_discovered_media(&[], vec![observed(&item, &path)?])
            .await?;
        assert!(db.catalog_coverage(&item.id).await?.complete());
        assert_eq!(db.get_media_file(&file.id).await?.unwrap().score, 77);
        assert!(!db.catalog_item_has_identity_hold(&item.id).await?);
        assert!(db.get_watch_progress(&file.id, "viewer").await?.is_some());

        // The seed keeps the original inode live, ruling out inode reuse.
        let incoming = dir.path().join("other.flac");
        fs::write(&incoming, b"replaced")?;
        fs::rename(incoming, &path)?;
        let changed = observed(&item, &path)?;
        assert_ne!(file.ino, changed.ino);
        assert_eq!(file.size_bytes, changed.size_bytes);
        assert!(!db.catalog_coverage(&item.id).await?.complete());
        db.register_discovered_media(&[], vec![changed.clone()])
            .await?;
        drop(db);

        let db = Database::open(&database)?;
        db.register_discovered_media(&[], vec![changed.clone()])
            .await?;
        assert!(!db.catalog_coverage(&item.id).await?.complete());
        assert!(db.get_media_file(&file.id).await?.is_none());
        assert!(db.catalog_item_has_identity_hold(&item.id).await?);
        assert_eq!(
            db.list_postprocess_jobs(Some(item.id.clone())).await?[0].status,
            "blocked"
        );
        assert!(db.insert_postprocess_job(&job).await.is_err());
        assert!(db.get_watch_progress(&file.id, "viewer").await?.is_none());
        assert!(db
            .list_watch_progress_for_profile("viewer")
            .await?
            .is_empty());
        assert!(db.upsert_watch_progress(&progress).await.is_err());
        assert!(db.list_watch_events(&item.id).await?.is_empty());
        assert!(db.list_latest_watch_events_map().await?.is_empty());
        assert!(db
            .insert_watch_event(&monarr_core::WatchTelemetryEvent {
                id: "replay".into(),
                ..event.clone()
            })
            .await
            .is_err());
        let remote = monarr_core::WatchTelemetryEvent {
            id: "remote-watch".into(),
            media_file_id: "foreign-id".into(),
            ..event
        };
        db.insert_watch_event(&remote).await?;
        let summary = db.watch_telemetry_summary(10).await?;
        assert_eq!(summary.total_events, 1);
        assert_eq!(summary.recent_events[0].id, remote.id);
        assert_eq!(db.list_latest_watch_events_map().await?.len(), 1);
        assert!(db
            .list_media_files_including_superseded(None)
            .await?
            .is_empty());
        assert!(db
            .list_media_files_including_superseded(Some(item.id.clone()))
            .await?
            .is_empty());
        assert!(db.get_media_file_details(&file.id).await?.is_none());
        assert!(db.list_all_media_file_details().await?.is_empty());
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());
        assert_ne!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );
        let lost = db.list_catalog_nodes(&item.id).await?.remove(0);
        assert_eq!(lost.status, NodeStatus::Missing);
        assert!(!lost.cutoff_met);
        assert!(db.insert_media_file(&changed).await.is_err());
        assert!(db.upsert_media_file_details(&details).await.is_err());
        assert_eq!(db.mark_media_file_superseded(&file.id).await?, 0);
        assert_eq!(db.update_media_file_path(&file.id, &backup).await?, 0);
        assert_eq!(db.delete_media_file(&file.id).await?, 0);
        db.delete_media_file_by_id(&file.id).await?;
        assert_eq!(db.delete_catalog_item(&item.id).await?, 0);
        let saved = db
            .with_conn(|conn| {
                conn.query_row(
                "SELECT f.id, f.catalog_item_id, f.path, f.ino, f.score, d.mediainfo_fingerprint
                 FROM media_files f JOIN media_file_details d ON f.id = d.media_file_id",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                         r.get::<_, i64>(3)?, r.get::<_, i32>(4)?, r.get::<_, Option<String>>(5)?)),
            ).map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(
            saved,
            (
                file.id,
                item.id,
                path.to_string_lossy().into_owned(),
                file.ino as i64,
                77,
                None
            )
        );
        assert_eq!(fs::read(path)?, b"replaced");
        assert_eq!(fs::read(backup)?, b"original");
        Ok(())
    }

    #[tokio::test]
    async fn revision_holds_same_inode_rewrite_after_restart_and_preserves_hardlink() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("revisions.sqlite");
        let db = Database::open(&database)?;
        let item = owner(dir.path());
        let path = dir.path().join("original.flac");
        let seed = dir.path().join("seed.flac");
        fs::write(&path, b"original")?;
        let file = observed(&item, &path)?;
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await?;
        fs::hard_link(&path, &seed)?;
        db.register_discovered_media(&[], vec![observed(&item, &path)?])
            .await?;
        assert!(db.verified_media_file(&file.id).await?.is_some());
        fs::remove_file(&path)?;
        db.register_discovered_media(&[], vec![file.clone()])
            .await?;
        assert!(db.verified_media_file(&file.id).await?.is_none());
        assert!(!db.catalog_item_has_identity_hold(&item.id).await?);
        fs::hard_link(&seed, &path)?;
        assert!(db.verified_media_file(&file.id).await?.is_some());
        drop(db);

        let modified = fs::metadata(&path)?.modified()?;
        fs::write(&seed, b"newbytes")?;
        fs::File::options()
            .write(true)
            .open(&seed)?
            .set_modified(modified)?;
        let changed = observed(&item, &path)?;
        assert_eq!(
            (file.ino, file.dev, file.size_bytes),
            (changed.ino, changed.dev, changed.size_bytes)
        );
        assert_eq!(fs::metadata(&path)?.modified()?, modified);
        let db = Database::open(&database)?;
        assert!(db
            .register_verified_media(std::slice::from_ref(&item), vec![changed.clone()])
            .await
            .is_err());
        assert!(db.insert_media_file(&changed).await.is_err());
        db.register_discovered_media(&[], vec![changed]).await?;
        assert!(db.catalog_item_has_identity_hold(&item.id).await?);
        assert!(db.verified_media_file(&file.id).await?.is_none());
        drop(db);
        let db = Database::open(&database)?;
        assert!(db.catalog_item_has_identity_hold(&item.id).await?);
        assert_eq!(fs::read(&path)?, b"newbytes");
        assert_eq!(fs::read(&seed)?, b"newbytes");
        Ok(())
    }

    #[tokio::test]
    async fn legacy_revision_needs_independent_digest_after_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("legacy.sqlite");
        let db = Database::open(&database)?;
        let item = owner(dir.path());
        let path = dir.path().join("legacy.flac");
        fs::write(&path, b"verified")?;
        let file = observed(&item, &path)?;
        db.register_discovered_media(std::slice::from_ref(&item), vec![file.clone()])
            .await?;
        // Model a pre-0042 mapping lacking a stored digest.
        db.with_conn(|conn| {
            conn.execute("DELETE FROM media_file_revisions", [])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        drop(db);
        let db = Database::open(&database)?;
        db.register_discovered_media(&[], vec![observed(&item, &path)?])
            .await?;
        assert!(db.verified_media_file(&file.id).await?.is_none());
        assert!(!db.verify_legacy_media_file(&file.id, &[0; 32]).await?);
        let trusted = ring::digest::digest(&ring::digest::SHA256, b"verified");
        assert!(
            db.verify_legacy_media_file(&file.id, trusted.as_ref())
                .await?
        );
        drop(db);
        let db = Database::open(&database)?;
        assert!(db.verified_media_file(&file.id).await?.is_some());
        fs::write(&path, b"tampered")?;
        assert!(db.verified_media_file(&file.id).await?.is_none());
        assert!(db.catalog_item_has_identity_hold(&item.id).await?);
        assert!(
            !db.verify_legacy_media_file(&file.id, trusted.as_ref())
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn verified_registration_rejects_path_or_owner_conflicts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let root = dir.path().join("music");
        fs::create_dir(&root)?;
        let item = owner(&root);
        let path = root.join("song.flac");
        fs::write(&path, b"test")?;
        let file = observed(&item, &path)?;
        let add = |i: CatalogItem, f: MediaFileEntry| {
            let db = db.clone();
            async move { db.register_verified_media(&[i], vec![f]).await }
        };
        add(item.clone(), file.clone()).await?;
        add(item.clone(), observed(&item, &path)?).await?;
        let other = CatalogItem {
            id: "different".into(),
            ..item.clone()
        };
        assert!(add(other.clone(), observed(&other, &path)?).await.is_err());
        assert!(db.get_catalog_item(&other.id).await?.is_none());
        let wrong = dir.path().join("outside.flac");
        fs::write(&wrong, b"test")?;
        assert!(add(other.clone(), observed(&other, &wrong)?).await.is_err());
        let link = root.join("alias.flac");
        std::os::unix::fs::symlink(&wrong, &link)?;
        assert!(add(other.clone(), observed(&other, &link)?).await.is_err());
        let hidden = root.join("adult");
        fs::create_dir(&hidden)?;
        let hidden_file = hidden.join("hidden.flac");
        fs::write(&hidden_file, b"test")?;
        assert!(add(other.clone(), observed(&other, &hidden_file)?)
            .await
            .is_err());
        assert_eq!(db.list_media_files(None).await?.len(), 1);
        assert_eq!(
            db.get_media_file(&file.id).await?.unwrap().catalog_item_id,
            item.id
        );
        fs::rename(&wrong, &path)?;
        assert!(add(item.clone(), file.clone()).await.is_err());
        assert!(add(item.clone(), observed(&item, &path)?).await.is_err());
        assert_eq!(db.get_media_file(&file.id).await?.unwrap().ino, file.ino);
        db.register_discovered_media(&[], vec![observed(&item, &path)?])
            .await?;
        assert!(add(item.clone(), observed(&item, &path)?).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn comic_runs_versions_and_annual_keep_distinct_coverage() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let root_1986 = dir.path().join("comics-1986");
        let root_2024 = dir.path().join("comics-2024");
        fs::create_dir_all(&root_1986)?;
        fs::create_dir_all(&root_2024)?;

        let run_1986 = CatalogItem {
            id: "comic-run-1986".into(),
            kind: MediaKind::Comic,
            title: "Example Series".into(),
            year: Some(1986),
            external_id: Some("kapowarr:100".into()),
            root_path: root_1986.clone(),
            ..owner(&root_1986)
        };
        let run_2024 = CatalogItem {
            id: "comic-run-2024".into(),
            kind: MediaKind::Comic,
            title: "Example Series".into(),
            year: Some(2024),
            external_id: Some("kapowarr:200".into()),
            root_path: root_2024.clone(),
            ..owner(&root_2024)
        };
        db.upsert_catalog_item(&run_1986).await?;
        db.upsert_catalog_item(&run_2024).await?;

        let make_issue = |id: &str,
                          item_id: &str,
                          parent: Option<&str>,
                          idx: i32,
                          sec: Option<i32>,
                          title: &str,
                          raw_label: &str| CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: parent.map(str::to_owned),
            node_kind: Node::Issue,
            index_number: Some(idx),
            secondary_index: sec,
            title: title.into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "raw_label": raw_label,
                "source": "kapowarr",
                "alias": format!("{item_id}:{raw_label}")
            }),
            created_at: now,
            updated_at: now,
        };

        let r1_i1 = make_issue("r1-i1", &run_1986.id, None, 1, None, "Issue #1", "1");
        let r1_annual = make_issue(
            "r1-annual-1",
            &run_1986.id,
            None,
            1,
            Some(1),
            "Annual #1",
            "Annual 1",
        );
        let r2_i1 = make_issue(
            "r2-i1",
            &run_2024.id,
            Some("vol-2024"),
            1,
            None,
            "Issue #1",
            "1",
        );
        let r2_i1a = make_issue(
            "r2-i1a",
            &run_2024.id,
            Some("vol-2024"),
            1,
            Some(1),
            "Issue #1A",
            "1A",
        );
        for node in [&r1_i1, &r1_annual, &r2_i1, &r2_i1a] {
            db.upsert_catalog_node(node).await?;
        }

        let r1_i1_path = root_1986.join("issue-1.cbz");
        let r1_annual_path = root_1986.join("annual-1.cbz");
        fs::write(&r1_i1_path, b"run1-issue1")?;
        fs::write(&r1_annual_path, b"run1-annual1")?;
        let r1_i1_file = observed(&run_1986, &r1_i1_path)?;
        let r1_annual_file = observed(&run_1986, &r1_annual_path)?;
        db.register_verified_media(
            std::slice::from_ref(&run_1986),
            vec![r1_i1_file.clone(), r1_annual_file.clone()],
        )
        .await?;
        for (file, node_id) in [(&r1_i1_file, &r1_i1.id), (&r1_annual_file, &r1_annual.id)] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: vec![node_id.clone()],
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: None,
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        db.upsert_catalog_item(&run_2024).await?;
        assert!(db.catalog_coverage(&run_1986.id).await?.complete());
        let r2_before = db.catalog_coverage(&run_2024.id).await?;
        assert!(r2_before.covered.is_empty());
        assert_eq!(
            r2_before.missing,
            [r2_i1.id.clone(), r2_i1a.id.clone()].into_iter().collect()
        );

        let r2_i1_path = root_2024.join("issue-1.cbz");
        fs::write(&r2_i1_path, b"run2-issue1")?;
        let r2_i1_file = observed(&run_2024, &r2_i1_path)?;
        db.register_verified_media(std::slice::from_ref(&run_2024), vec![r2_i1_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: r2_i1_file.id.clone(),
            node_ids: vec![r2_i1.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("vol-2024".into()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        let r2_partial = db.catalog_coverage(&run_2024.id).await?;
        assert_eq!(r2_partial.covered, [r2_i1.id.clone()].into_iter().collect());
        assert_eq!(
            r2_partial.missing,
            [r2_i1a.id.clone()].into_iter().collect()
        );

        let r2_i1a_path = root_2024.join("issue-1a.cbr");
        fs::write(&r2_i1a_path, b"run2-issue1a")?;
        let r2_i1a_file = observed(&run_2024, &r2_i1a_path)?;
        db.register_verified_media(std::slice::from_ref(&run_2024), vec![r2_i1a_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: r2_i1a_file.id.clone(),
            node_ids: vec![r2_i1a.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("vol-2024".into()),
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        assert!(db.catalog_coverage(&run_2024.id).await?.complete());
        Ok(())
    }

    #[tokio::test]
    async fn manga_decimal_chapters_and_translation_or_edition_leakage_are_isolated() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let root = dir.path().join("manga");
        fs::create_dir_all(&root)?;

        let manga = CatalogItem {
            id: "manga-series".into(),
            kind: MediaKind::Manga,
            title: "Example Manga".into(),
            year: Some(2020),
            external_id: Some("mangadex:42".into()),
            root_path: root.clone(),
            ..owner(&root)
        };
        db.upsert_catalog_item(&manga).await?;

        let make_chapter =
            |id: &str, edition: &str, idx: i32, sec: Option<i32>, raw_label: &str, lang: &str| {
                CatalogNode {
                    id: id.into(),
                    catalog_item_id: manga.id.clone(),
                    parent_node_id: Some(edition.into()),
                    node_kind: Node::Chapter,
                    index_number: Some(idx),
                    secondary_index: sec,
                    title: format!("Chapter {raw_label} ({lang})"),
                    monitored: true,
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({
                        "raw_label": raw_label,
                        "language": lang,
                        "source": "mangadex",
                        "alias": format!("md:{raw_label}:{lang}")
                    }),
                    created_at: now,
                    updated_at: now,
                }
            };

        let ch10_en = make_chapter("ch-10-en", "ed-en", 10, None, "10", "en");
        let ch10_5_en = make_chapter("ch-10_5-en", "ed-en", 10, Some(5), "10.5", "en");
        let ch10_es = make_chapter("ch-10-es", "ed-es", 10, None, "10", "es");
        for node in [&ch10_en, &ch10_5_en, &ch10_es] {
            db.upsert_catalog_node(node).await?;
        }

        // Concrete alias/translation leakage fixture: an English file mapped to both
        // English and Spanish chapter 10 nodes must not cover the Spanish node.
        let ch10_en_path = root.join("ch10-en.cbz");
        fs::write(&ch10_en_path, b"ch10-en")?;
        let ch10_en_file = observed(&manga, &ch10_en_path)?;
        db.register_verified_media(std::slice::from_ref(&manga), vec![ch10_en_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: ch10_en_file.id.clone(),
            node_ids: vec![ch10_en.id.clone(), ch10_es.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-en".into()),
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        // Cross-edition leakage: even with matching language, an "ed-en" edition
        // mapping must not cover an "ed-es" node.
        let leaked_path = root.join("leaked-es.cbz");
        fs::write(&leaked_path, b"leaked-es")?;
        let leaked_file = observed(&manga, &leaked_path)?;
        db.register_verified_media(std::slice::from_ref(&manga), vec![leaked_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: leaked_file.id.clone(),
            node_ids: vec![ch10_es.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-en".into()),
            languages_json: json!(["es"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let after_leak = db.catalog_coverage(&manga.id).await?;
        assert_eq!(
            after_leak.covered,
            [ch10_en.id.clone()].into_iter().collect()
        );
        assert_eq!(
            after_leak.missing,
            [ch10_5_en.id.clone(), ch10_es.id.clone()]
                .into_iter()
                .collect()
        );

        let ch10_5_path = root.join("ch10.5-en.cbr");
        fs::write(&ch10_5_path, b"ch10.5-en")?;
        let ch10_5_file = observed(&manga, &ch10_5_path)?;
        db.register_verified_media(std::slice::from_ref(&manga), vec![ch10_5_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: ch10_5_file.id.clone(),
            node_ids: vec![ch10_5_en.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-en".into()),
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let after_decimal = db.catalog_coverage(&manga.id).await?;
        assert_eq!(
            after_decimal.covered,
            [ch10_en.id.clone(), ch10_5_en.id.clone()]
                .into_iter()
                .collect()
        );
        assert_eq!(
            after_decimal.missing,
            [ch10_es.id.clone()].into_iter().collect()
        );

        let ch10_es_path = root.join("ch10-es.cbz");
        fs::write(&ch10_es_path, b"ch10-es")?;
        let ch10_es_file = observed(&manga, &ch10_es_path)?;
        db.register_verified_media(std::slice::from_ref(&manga), vec![ch10_es_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: ch10_es_file.id.clone(),
            node_ids: vec![ch10_es.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-es".into()),
            languages_json: json!(["es"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        assert!(db.catalog_coverage(&manga.id).await?.complete());
        Ok(())
    }

    #[tokio::test]
    async fn comic_six_issue_collection_partial_replacement_reopen_and_conflict_rollback(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("comics_collection.sqlite");
        let root_1986 = dir.path().join("comics-1986");
        let root_2024 = dir.path().join("comics-2024");
        fs::create_dir_all(&root_1986)?;
        fs::create_dir_all(&root_2024)?;

        let run_1986 = CatalogItem {
            id: "comic-run-1986".into(),
            kind: MediaKind::Comic,
            title: "Example Series".into(),
            year: Some(1986),
            external_id: Some("kapowarr:100".into()),
            root_path: root_1986.clone(),
            ..owner(&root_1986)
        };
        let run_2024 = CatalogItem {
            id: "comic-run-2024".into(),
            kind: MediaKind::Comic,
            title: "Example Series".into(),
            year: Some(2024),
            external_id: Some("kapowarr:200".into()),
            root_path: root_2024.clone(),
            ..owner(&root_2024)
        };

        let now = Utc::now();
        let make_issue = |id: &str,
                          item_id: &str,
                          parent: Option<&str>,
                          idx: i32,
                          sec: Option<i32>,
                          title: &str,
                          raw_label: &str| CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: parent.map(str::to_owned),
            node_kind: Node::Issue,
            index_number: Some(idx),
            secondary_index: sec,
            title: title.into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "raw_label": raw_label,
                "source": "kapowarr",
                "alias": format!("{item_id}:{raw_label}")
            }),
            created_at: now,
            updated_at: now,
        };

        let mut r1_issues = Vec::with_capacity(6);
        for i in 1..=6 {
            r1_issues.push(make_issue(
                &format!("r1-i{i}"),
                &run_1986.id,
                None,
                i,
                None,
                &format!("Issue #{i}"),
                &i.to_string(),
            ));
        }
        let r1_annual = make_issue(
            "r1-annual-1",
            &run_1986.id,
            None,
            1,
            Some(1),
            "Annual #1",
            "Annual 1",
        );
        let r2_i1 = make_issue(
            "r2-i1",
            &run_2024.id,
            Some("vol-2024"),
            1,
            None,
            "Issue #1",
            "1",
        );
        let r2_i1a = make_issue(
            "r2-i1a",
            &run_2024.id,
            Some("vol-2024"),
            1,
            Some(1),
            "Issue #1A",
            "1A",
        );

        let db = Database::open(&database)?;
        db.upsert_catalog_item(&run_1986).await?;
        db.upsert_catalog_item(&run_2024).await?;
        for node in r1_issues.iter().chain([&r1_annual, &r2_i1, &r2_i1a]) {
            db.upsert_catalog_node(node).await?;
        }

        // Bind all six issues of run_1986 to one real trade file, plus its annual.
        let trade_path = root_1986.join("trade-1-6.cbz");
        let annual_path = root_1986.join("annual-1.cbz");
        fs::write(&trade_path, b"trade-issues-1-to-6")?;
        fs::write(&annual_path, b"run1-annual-1")?;
        let trade_file = observed(&run_1986, &trade_path)?;
        let annual_file = observed(&run_1986, &annual_path)?;
        db.register_verified_media(
            std::slice::from_ref(&run_1986),
            vec![trade_file.clone(), annual_file.clone()],
        )
        .await?;

        let r1_issue_ids: Vec<String> = r1_issues.iter().map(|n| n.id.clone()).collect();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: trade_file.id.clone(),
            node_ids: r1_issue_ids.clone(),
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: annual_file.id.clone(),
            node_ids: vec![r1_annual.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        // Second edition run (1 vs 1A).
        let r2_i1_path = root_2024.join("issue-1.cbz");
        let r2_i1a_path = root_2024.join("issue-1a.cbr");
        fs::write(&r2_i1_path, b"run2-issue-1")?;
        fs::write(&r2_i1a_path, b"run2-issue-1a")?;
        let r2_i1_file = observed(&run_2024, &r2_i1_path)?;
        let r2_i1a_file = observed(&run_2024, &r2_i1a_path)?;
        db.register_verified_media(
            std::slice::from_ref(&run_2024),
            vec![r2_i1_file.clone(), r2_i1a_file.clone()],
        )
        .await?;
        for (file, node_id) in [(&r2_i1_file, &r2_i1.id), (&r2_i1a_file, &r2_i1a.id)] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: vec![node_id.clone()],
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: Some("vol-2024".into()),
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        // Revise single issue 3 to its own verified file alongside the six-issue trade.
        let r1_i3_v2_path = root_1986.join("issue-3-revised.cbz");
        fs::write(&r1_i3_v2_path, b"run1-issue-3-revised")?;
        let r1_i3_v2_file = observed(&run_1986, &r1_i3_v2_path)?;
        db.register_verified_media(std::slice::from_ref(&run_1986), vec![r1_i3_v2_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: r1_i3_v2_file.id.clone(),
            node_ids: vec!["r1-i3".into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        // Reopen DB and verify both runs are complete.
        drop(db);
        let db = Database::open(&database)?;
        assert!(db.catalog_coverage(&run_1986.id).await?.complete());
        assert!(db.catalog_coverage(&run_2024.id).await?.complete());

        // Rollback on conflict: a batch with a new item and a colliding path must roll back.
        let conflict_item = CatalogItem {
            id: "comic-conflict".into(),
            kind: MediaKind::Comic,
            title: "Conflict Series".into(),
            year: Some(2025),
            external_id: Some("kapowarr:999".into()),
            root_path: root_1986.clone(),
            ..owner(&root_1986)
        };
        let conflict_good_path = root_1986.join("conflict-good.cbz");
        fs::write(&conflict_good_path, b"conflict-good")?;
        assert!(db
            .register_verified_media(
                std::slice::from_ref(&conflict_item),
                vec![
                    observed(&conflict_item, &conflict_good_path)?,
                    observed(&conflict_item, &annual_path)?,
                ],
            )
            .await
            .is_err());
        assert!(db.get_catalog_item(&conflict_item.id).await?.is_none());

        // Partial replacement of the six-issue collection: supersede the original trade.
        // Revised issue 3, annual 1, and the second edition run must stay covered.
        assert_eq!(db.mark_media_file_superseded(&trade_file.id).await?, 1);
        let after_supersede = db.catalog_coverage(&run_1986.id).await?;
        assert_eq!(
            after_supersede.covered,
            ["r1-i3".to_string(), "r1-annual-1".to_string()]
                .into_iter()
                .collect()
        );
        assert_eq!(
            after_supersede.missing,
            ["r1-i1", "r1-i2", "r1-i4", "r1-i5", "r1-i6"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
        assert!(db.catalog_coverage(&run_2024.id).await?.complete());

        // Replace the remaining five issues with a partial collection file.
        let partial_bytes = b"trade-issues-1-2-4-5-6";
        let partial_path = root_1986.join("trade-1-2-4-6.cbz");
        fs::write(&partial_path, partial_bytes)?;
        let partial_file = observed(&run_1986, &partial_path)?;
        db.register_verified_media(std::slice::from_ref(&run_1986), vec![partial_file.clone()])
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: partial_file.id.clone(),
            node_ids: vec![
                "r1-i1".into(),
                "r1-i2".into(),
                "r1-i4".into(),
                "r1-i5".into(),
                "r1-i6".into(),
            ],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        drop(db);
        let db = Database::open(&database)?;
        assert!(db.catalog_coverage(&run_1986.id).await?.complete());
        assert!(db.verified_media_file(&r1_i3_v2_file.id).await?.is_some());
        assert!(db.catalog_coverage(&run_2024.id).await?.complete());

        // Same digest without a valid receipt is never trusted: trigger an identity hold
        // on partial_path, restore the exact original bytes, reopen and rescan.
        fs::write(&partial_path, b"tampered-partial-trade")?;
        let after_tamper = db.catalog_coverage(&run_1986.id).await?;
        assert_eq!(
            after_tamper.covered,
            ["r1-i3".to_string(), "r1-annual-1".to_string()]
                .into_iter()
                .collect()
        );
        assert!(db.catalog_item_has_identity_hold(&run_1986.id).await?);

        fs::write(&partial_path, partial_bytes)?;
        drop(db);
        let db = Database::open(&database)?;
        db.register_discovered_media(&[], vec![observed(&run_1986, &partial_path)?])
            .await?;
        assert!(db.verified_media_file(&partial_file.id).await?.is_none());
        let after_same_digest_rescan = db.catalog_coverage(&run_1986.id).await?;
        assert_eq!(
            after_same_digest_rescan.covered,
            ["r1-i3".to_string(), "r1-annual-1".to_string()]
                .into_iter()
                .collect()
        );
        assert!(db.verified_media_file(&r1_i3_v2_file.id).await?.is_some());
        assert!(db.catalog_coverage(&run_2024.id).await?.complete());
        Ok(())
    }

    #[tokio::test]
    async fn manga_translations_partial_replacement_reopen_and_unreceipted_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("manga_translations.sqlite");
        let root = dir.path().join("manga");
        fs::create_dir_all(&root)?;

        let manga = CatalogItem {
            id: "manga-series".into(),
            kind: MediaKind::Manga,
            title: "Example Manga".into(),
            year: Some(2020),
            external_id: Some("mangadex:42".into()),
            root_path: root.clone(),
            ..owner(&root)
        };

        let now = Utc::now();
        let make_chapter =
            |id: &str, edition: &str, idx: i32, sec: Option<i32>, raw_label: &str, lang: &str| {
                CatalogNode {
                    id: id.into(),
                    catalog_item_id: manga.id.clone(),
                    parent_node_id: Some(edition.into()),
                    node_kind: Node::Chapter,
                    index_number: Some(idx),
                    secondary_index: sec,
                    title: format!("Chapter {raw_label} ({lang})"),
                    monitored: true,
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({
                        "raw_label": raw_label,
                        "language": lang,
                        "source": "mangadex",
                        "alias": format!("md:{raw_label}:{lang}")
                    }),
                    created_at: now,
                    updated_at: now,
                }
            };

        let ch10_en = make_chapter("ch-10-en", "ed-en", 10, None, "10", "en");
        let ch10_5_en = make_chapter("ch-10_5-en", "ed-en", 10, Some(5), "10.5", "en");
        let ch10_es = make_chapter("ch-10-es", "ed-es", 10, None, "10", "es");
        let ch10_5_es = make_chapter("ch-10_5-es", "ed-es", 10, Some(5), "10.5", "es");

        let db = Database::open(&database)?;
        db.upsert_catalog_item(&manga).await?;
        for node in [&ch10_en, &ch10_5_en, &ch10_es, &ch10_5_es] {
            db.upsert_catalog_node(node).await?;
        }

        let register_chapter = |db: Database,
                                node: &CatalogNode,
                                filename: &str,
                                bytes: &[u8],
                                edition: &str,
                                lang: &str| {
            let path = root.join(filename);
            let manga = manga.clone();
            let node_id = node.id.clone();
            let edition = edition.to_string();
            let lang = lang.to_string();
            let bytes = bytes.to_vec();
            async move {
                fs::write(&path, &bytes)?;
                let file = observed(&manga, &path)?;
                db.register_verified_media(std::slice::from_ref(&manga), vec![file.clone()])
                    .await?;
                db.upsert_media_file_details(&MediaFileDetailsRow {
                    media_file_id: file.id.clone(),
                    node_ids: vec![node_id],
                    quality_json: json!({}),
                    custom_formats_json: json!([]),
                    release_group: None,
                    scene_name: None,
                    edition: Some(edition),
                    languages_json: json!([lang]),
                    original_file_path: None,
                    updated_at: now,
                })
                .await?;
                Ok::<_, MonarrError>(file)
            }
        };

        let ch10_en_v1 = register_chapter(
            db.clone(),
            &ch10_en,
            "ch10-en.cbz",
            b"ch10-en-v1",
            "ed-en",
            "en",
        )
        .await?;
        let ch10_5_en_file = register_chapter(
            db.clone(),
            &ch10_5_en,
            "ch10.5-en.cbr",
            b"ch10.5-en",
            "ed-en",
            "en",
        )
        .await?;
        let ch10_es_file = register_chapter(
            db.clone(),
            &ch10_es,
            "ch10-es.cbz",
            b"ch10-es",
            "ed-es",
            "es",
        )
        .await?;
        let ch10_5_es_file = register_chapter(
            db.clone(),
            &ch10_5_es,
            "ch10.5-es.cbz",
            b"ch10.5-es",
            "ed-es",
            "es",
        )
        .await?;
        assert!(db.catalog_coverage(&manga.id).await?.complete());

        // Revise only English chapter 10; 10.5 and Spanish translation stay untouched.
        let ch10_en_v2 = register_chapter(
            db.clone(),
            &ch10_en,
            "ch10-en-v2.cbz",
            b"ch10-en-v2",
            "ed-en",
            "en",
        )
        .await?;
        assert_eq!(db.mark_media_file_superseded(&ch10_en_v1.id).await?, 1);

        drop(db);
        let db = Database::open(&database)?;
        assert!(db.catalog_coverage(&manga.id).await?.complete());
        assert_eq!(
            db.verified_media_file(&ch10_5_en_file.id)
                .await?
                .unwrap()
                .id,
            ch10_5_en_file.id
        );
        assert_eq!(
            db.verified_media_file(&ch10_es_file.id).await?.unwrap().id,
            ch10_es_file.id
        );
        assert_eq!(
            db.verified_media_file(&ch10_5_es_file.id)
                .await?
                .unwrap()
                .id,
            ch10_5_es_file.id
        );

        // Rollback on conflict: colliding path for another catalog item must roll back.
        let conflict_item = CatalogItem {
            id: "manga-conflict".into(),
            kind: MediaKind::Manga,
            title: "Conflict Manga".into(),
            year: Some(2025),
            external_id: Some("mangadex:999".into()),
            root_path: root.clone(),
            ..owner(&root)
        };
        assert!(db
            .register_verified_media(
                std::slice::from_ref(&conflict_item),
                vec![observed(&conflict_item, &ch10_es_file.path)?],
            )
            .await
            .is_err());
        assert!(db.get_catalog_item(&conflict_item.id).await?.is_none());

        // Same digest without a stored receipt is never trusted after reopen.
        let unreceipted_id = ch10_en_v2.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id = ?1",
                crate::rusqlite::params![unreceipted_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;

        drop(db);
        let db = Database::open(&database)?;
        db.register_discovered_media(&[], vec![observed(&manga, &ch10_en_v2.path)?])
            .await?;
        assert!(db.verified_media_file(&ch10_en_v2.id).await?.is_none());
        let coverage = db.catalog_coverage(&manga.id).await?;
        assert_eq!(
            coverage.covered,
            [
                ch10_5_en.id.clone(),
                ch10_es.id.clone(),
                ch10_5_es.id.clone(),
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(coverage.missing, [ch10_en.id.clone()].into_iter().collect());
        Ok(())
    }

    #[test]
    fn validate_targets_accepts_six_issues_and_rejects_invalid_hierarchies() {
        let now = Utc::now();
        let comic = CatalogItem {
            id: "comic-run".into(),
            kind: MediaKind::Comic,
            title: "Example Run".into(),
            ..owner(Path::new("/tmp/comics"))
        };
        let make_node = |id: &str,
                         parent: Option<&str>,
                         kind: Node,
                         monitored: bool,
                         meta: serde_json::Value| {
            CatalogNode {
                id: id.into(),
                catalog_item_id: comic.id.clone(),
                parent_node_id: parent.map(str::to_owned),
                node_kind: kind,
                index_number: Some(1),
                secondary_index: None,
                title: id.into(),
                monitored,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: meta,
                created_at: now,
                updated_at: now,
            }
        };

        let vol = make_node("vol-1", None, Node::Collection, true, json!({}));
        let mut nodes = vec![vol];
        let mut six_ids = Vec::with_capacity(6);
        for i in 1..=6 {
            let id = format!("issue-{i}");
            six_ids.push(id.clone());
            nodes.push(make_node(
                &id,
                Some("vol-1"),
                Node::Issue,
                true,
                json!({
                    "edition_id": "ed-1",
                    "language": "en",
                    "revision": "v1"
                }),
            ));
        }

        assert!(CatalogCoverage::validate_targets(&comic, &nodes, &six_ids).is_ok());

        // Unsupported type, unmonitored item, empty/repeated IDs, nonoccurrence kind.
        let tv = CatalogItem {
            kind: MediaKind::Tv,
            ..comic.clone()
        };
        assert!(CatalogCoverage::validate_targets(&tv, &nodes, &six_ids[..1]).is_err());

        let unmonitored_item = CatalogItem {
            monitored: false,
            ..comic.clone()
        };
        assert!(
            CatalogCoverage::validate_targets(&unmonitored_item, &nodes, &six_ids[..1]).is_err()
        );
        assert!(CatalogCoverage::validate_targets(&comic, &nodes, &[]).is_err());
        assert!(CatalogCoverage::validate_targets(
            &comic,
            &nodes,
            &["issue-1".into(), "issue-1".into()]
        )
        .is_err());
        assert!(CatalogCoverage::validate_targets(&comic, &nodes, &["vol-1".into()]).is_err());

        // Multi-target collection only allowed for comic or manga.
        let music = CatalogItem {
            kind: MediaKind::Music,
            ..comic.clone()
        };
        let t1 = make_node("t1", None, Node::Track, true, json!({}));
        let t2 = make_node("t2", None, Node::Track, true, json!({}));
        assert!(
            CatalogCoverage::validate_targets(&music, &[t1, t2], &["t1".into(), "t2".into()])
                .is_err()
        );

        // Wrong edition_id, language, revision, or crossing parent in multi-target collection.
        let mut wrong_edition = nodes.clone();
        wrong_edition[6].domain_meta = json!({
            "edition_id": "ed-2",
            "language": "en",
            "revision": "v1"
        });
        assert!(CatalogCoverage::validate_targets(&comic, &wrong_edition, &six_ids).is_err());

        let mut wrong_lang = nodes.clone();
        wrong_lang[6].domain_meta = json!({
            "edition_id": "ed-1",
            "language": "es",
            "revision": "v1"
        });
        assert!(CatalogCoverage::validate_targets(&comic, &wrong_lang, &six_ids).is_err());

        let mut wrong_rev = nodes.clone();
        wrong_rev[6].domain_meta = json!({
            "edition_id": "ed-1",
            "language": "en",
            "revision": "v2"
        });
        assert!(CatalogCoverage::validate_targets(&comic, &wrong_rev, &six_ids).is_err());

        let mut cross_parent = nodes.clone();
        cross_parent.push(make_node("vol-2", None, Node::Collection, true, json!({})));
        cross_parent[6].parent_node_id = Some("vol-2".into());
        assert!(CatalogCoverage::validate_targets(&comic, &cross_parent, &six_ids).is_err());

        // Unmonitored target node and unmonitored ancestor.
        let mut unmonitored_node = nodes.clone();
        unmonitored_node[1].monitored = false;
        assert!(CatalogCoverage::validate_targets(&comic, &unmonitored_node, &six_ids).is_err());

        let mut unmonitored_ancestor = nodes.clone();
        unmonitored_ancestor[0].monitored = false;
        assert!(
            CatalogCoverage::validate_targets(&comic, &unmonitored_ancestor, &six_ids).is_err()
        );

        // Wrong item on target node.
        let mut wrong_item = nodes.clone();
        wrong_item[1].catalog_item_id = "other-item".into();
        assert!(CatalogCoverage::validate_targets(&comic, &wrong_item, &six_ids[..1]).is_err());

        // Orphan (missing parent).
        let mut orphan = nodes.clone();
        orphan[1].parent_node_id = Some("missing-vol".into());
        assert!(CatalogCoverage::validate_targets(&comic, &orphan, &six_ids[..1]).is_err());

        // Cycle in parent chain.
        let mut cycle = nodes.clone();
        let mut vol_a = make_node("vol-a", Some("vol-b"), Node::Collection, true, json!({}));
        let vol_b = make_node("vol-b", Some("vol-a"), Node::Collection, true, json!({}));
        vol_a.parent_node_id = Some("vol-b".into());
        cycle.push(vol_a);
        cycle.push(vol_b);
        cycle[1].parent_node_id = Some("vol-a".into());
        assert!(CatalogCoverage::validate_targets(&comic, &cycle, &six_ids[..1]).is_err());
    }

    #[test]
    fn from_verified_rejects_foreign_nodes_files_and_mismatched_details() -> Result<()> {
        let now = Utc::now();
        let item = CatalogItem {
            id: "comic-1".into(),
            kind: MediaKind::Comic,
            title: "Series".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: Path::new("/library/comics").to_owned(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let tv = CatalogItem {
            kind: MediaKind::Tv,
            ..item.clone()
        };
        assert!(CatalogCoverage::from_verified(&tv, &[], &[], &HashMap::new()).is_err());

        let make_node =
            |id: &str, item_id: &str, parent: Option<&str>, kind: Node, monitored: bool| {
                CatalogNode {
                    id: id.into(),
                    catalog_item_id: item_id.into(),
                    parent_node_id: parent.map(str::to_owned),
                    node_kind: kind,
                    index_number: Some(1),
                    secondary_index: None,
                    title: id.into(),
                    monitored,
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({ "language": "en", "edition_id": "ed-1" }),
                    created_at: now,
                    updated_at: now,
                }
            };

        let nodes = vec![
            make_node("n1", &item.id, Some("vol-1"), Node::Issue, true),
            make_node("n2", &item.id, Some("vol-1"), Node::Issue, true),
            make_node("n_foreign", "other-item", Some("vol-1"), Node::Issue, true),
            make_node("n_unmonitored", &item.id, Some("vol-1"), Node::Issue, false),
            make_node("n_collection", &item.id, None, Node::Collection, true),
        ];

        let make_file = |id: &str, item_id: &str, path: &str| MediaFileEntry {
            id: id.into(),
            catalog_item_id: item_id.into(),
            path: Path::new(path).to_owned(),
            size_bytes: 128,
            dev: 1,
            ino: 1,
            quality_label: "CBZ".into(),
            score: 10,
            source_info_hash: None,
            imported_at: now,
        };

        let mut verified = HashMap::new();
        verified.insert(
            "f_valid".into(),
            make_file("f_valid", &item.id, "/library/comics/1.cbz"),
        );
        verified.insert(
            "f_foreign".into(),
            make_file("f_foreign", "other-item", "/library/comics/2.cbz"),
        );
        verified.insert(
            "f_wrong_ext".into(),
            make_file("f_wrong_ext", &item.id, "/library/comics/2.epub"),
        );

        let make_detail =
            |file_id: &str, node_ids: Vec<&str>, edition: Option<&str>, lang: &str| {
                MediaFileDetailsRow {
                    media_file_id: file_id.into(),
                    node_ids: node_ids.into_iter().map(str::to_owned).collect(),
                    quality_json: json!({}),
                    custom_formats_json: json!([]),
                    release_group: None,
                    scene_name: None,
                    edition: edition.map(str::to_owned),
                    languages_json: json!([lang]),
                    original_file_path: None,
                    updated_at: now,
                }
            };

        let details = vec![
            make_detail(
                "f_valid",
                vec!["n1", "n_foreign", "n_unmonitored", "n_collection"],
                Some("vol-1"),
                "en",
            ),
            make_detail("f_foreign", vec!["n2"], Some("vol-1"), "en"),
            make_detail("f_wrong_ext", vec!["n2"], Some("vol-1"), "en"),
            make_detail("unverified-id", vec!["n2"], Some("vol-1"), "en"),
            make_detail("f_valid", vec!["n2"], Some("vol-2"), "en"),
            make_detail("f_valid", vec!["n2"], Some("vol-1"), "es"),
        ];

        let coverage = CatalogCoverage::from_verified(&item, &nodes, &details, &verified)?;
        assert_eq!(coverage.covered, BTreeSet::from(["n1".to_string()]));
        assert_eq!(coverage.missing, BTreeSet::from(["n2".to_string()]));
        assert!(!coverage.complete());
        Ok(())
    }
}

#[cfg(test)]
mod pending_overlap_tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{
        CatalogItem, MediaKind, MonarrError, TransferBackendKind, TransferBinding,
        TransferBindingState, TransferInfo,
    };
    use serde_json::json;

    fn make_item(id: &str, kind: MediaKind) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind,
            title: id.into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: Path::new("/library").to_owned(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_binding(id: &str, hash: &str, item_id: &str, node_ids: Vec<&str>) -> TransferBinding {
        let now = Utc::now();
        TransferBinding {
            id: id.into(),
            info_hash: hash.into(),
            catalog_item_id: item_id.into(),
            node_ids: node_ids.into_iter().map(str::to_owned).collect(),
            indexer_id: Some("idx-1".into()),
            release_title: format!("Release {id}"),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn pending_overlap_fences_cross_protocol_and_hash_races_without_blocking_terminal_or_disjoint(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        db.upsert_catalog_item(&make_item("album-1", MediaKind::Music))
            .await?;
        db.upsert_catalog_item(&make_item("tv-1", MediaKind::Tv))
            .await?;
        db.upsert_catalog_item(&make_item("movie-1", MediaKind::Movie))
            .await?;

        let driver = TransferBackendKind::Qbittorrent;

        // Empty node_ids and missing items never overlap.
        assert!(
            !db.with_conn(|c| CatalogCoverage::pending_overlap(c, "album-1", &[]))
                .await?
        );
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "missing-item", &["track-1".into()])
            })
            .await?
        );

        // 1. Different-hash torrent vs torrent (pending unaccepted attempt before transfer_bindings exists).
        let t1_binding = make_binding("job-t1", &"aa".repeat(20), "album-1", vec!["track-1"]);
        let t1 = db
            .reserve_torrent(driver, "qbit-1", None, &t1_binding)
            .await?;
        assert!(
            db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-1".into()])
            })
            .await?
        );
        // Exact IDs only: "track-10" must not collide with "track-1".
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-10".into()])
            })
            .await?
        );

        let t2_conflict = make_binding("job-t2", &"bb".repeat(20), "album-1", vec!["track-1"]);
        let err = db
            .reserve_torrent(driver, "qbit-1", None, &t2_conflict)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .torrent_attempts_for_hash(&t2_conflict.info_hash)
            .await?
            .is_empty());

        // 2. Torrent vs Usenet conflict before usenet_jobs/transfer_bindings side effects.
        let nzb_conflict =
            make_binding("nzb-conflict", &"cc".repeat(20), "album-1", vec!["track-1"]);
        let err = db
            .bind_usenet_intent("usenet", &nzb_conflict)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .usenet_job_instance(&nzb_conflict.info_hash)
            .await?
            .is_none());

        // 3. Disjoint occurrence is allowed.
        let t_disjoint = make_binding("job-t3", &"dd".repeat(20), "album-1", vec!["track-2"]);
        let _t3 = db
            .reserve_torrent(driver, "qbit-1", None, &t_disjoint)
            .await?;

        // 4. Rejected torrent releases the occurrence for another hash.
        assert!(db.reject_torrent(&t1.reference()?).await?);
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-1".into()])
            })
            .await?
        );
        let t1_retry = make_binding("job-t1b", &"ee".repeat(20), "album-1", vec!["track-1"]);
        let t1b = db
            .reserve_torrent(driver, "qbit-1", None, &t1_retry)
            .await?;

        // 5. Accepted torrent -> active transfer_bindings blocks, terminal seeding/imported allows.
        let info = TransferInfo {
            id: "remote-t1b".into(),
            info_hash: t1_retry.info_hash.clone(),
            instance_id: "qbit-1".into(),
            backend: driver,
            tags: vec![t1b.marker()],
            ..Default::default()
        };
        db.accept_torrent(&t1b.job_id, &info).await?;
        assert!(
            db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-1".into()])
            })
            .await?
        );

        // Unresolved/active stalled state still blocks.
        db.update_transfer_import_state(&t1_retry, TransferBindingState::Stalled)
            .await?;
        assert!(
            db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-1".into()])
            })
            .await?
        );

        // Terminal binding while seed remains (seeding) does not block.
        let mut stalled_binding = t1_retry.clone();
        stalled_binding.state = TransferBindingState::Stalled;
        db.update_transfer_import_state(&stalled_binding, TransferBindingState::Seeding)
            .await?;
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-1".into()])
            })
            .await?
        );

        // 6. Removed torrent tombstone (state='held' with ended_at IS NOT NULL) does not block.
        let t_removed_b = make_binding("job-t4", &"ff".repeat(20), "album-1", vec!["track-4"]);
        let t4 = db
            .reserve_torrent(driver, "qbit-1", None, &t_removed_b)
            .await?;
        let info_t4 = TransferInfo {
            id: "remote-t4".into(),
            info_hash: t_removed_b.info_hash.clone(),
            instance_id: "qbit-1".into(),
            backend: driver,
            tags: vec![t4.marker()],
            ..Default::default()
        };
        db.accept_torrent(&t4.job_id, &info_t4).await?;
        db.confirm_torrent_removal(&t4.reference()?).await?;
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-4".into()])
            })
            .await?
        );

        // 7. Usenet vs Torrent conflict, failure, same-job retry, and removal.
        let nzb_ok = make_binding("nzb-ok", &"11".repeat(20), "album-1", vec!["track-5"]);
        db.bind_usenet_intent("usenet", &nzb_ok).await?;
        assert!(
            db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-5".into()])
            })
            .await?
        );
        let t_vs_nzb = make_binding("job-t5", &"22".repeat(20), "album-1", vec!["track-5"]);
        assert!(matches!(
            db.reserve_torrent(driver, "qbit-1", None, &t_vs_nzb).await,
            Err(MonarrError::Policy(_))
        ));

        // Fail unsubmitted Usenet binding -> same-job retry succeeds.
        db.fail_unsubmitted_usenet_binding(&nzb_ok.id).await?;
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-5".into()])
            })
            .await?
        );
        db.bind_usenet_intent("usenet", &nzb_ok).await?;
        assert!(
            db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-5".into()])
            })
            .await?
        );
        db.remove_usenet_job(&nzb_ok.info_hash).await?;
        assert!(
            !db.with_conn(|c| {
                CatalogCoverage::pending_overlap(c, "album-1", &["track-5".into()])
            })
            .await?
        );

        // 8. TV and Movie items always return false and retain existing policies.
        let tv_b = make_binding("job-tv", &"33".repeat(20), "tv-1", vec!["ep-1"]);
        db.reserve_torrent(driver, "qbit-1", None, &tv_b).await?;
        assert!(
            !db.with_conn(|c| CatalogCoverage::pending_overlap(c, "tv-1", &["ep-1".into()]))
                .await?
        );

        let movie_b = make_binding("nzb-movie", &"44".repeat(20), "movie-1", vec!["ed-1"]);
        db.bind_usenet_intent("usenet", &movie_b).await?;
        assert!(
            !db.with_conn(|c| { CatalogCoverage::pending_overlap(c, "movie-1", &["ed-1".into()]) })
                .await?
        );

        Ok(())
    }
}
