use crate::{Database, MediaFileEntry};
use monarr_core::types::is_restricted_catalog_path;
use monarr_core::{CatalogItem, CatalogNode, MediaKind, MonarrError, MonarrEvent, Result};
use ring::digest::{digest, SHA256};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use uuid::Uuid;

const YOUTUBE_PUBLICATION_KEY_PREFIX: &str = "publication.youtube.v1.";

fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let sum = digest(&SHA256, bytes);
    sum.as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

fn is_lower_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn required_nonempty_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str> {
    obj.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Policy(format!("youtube publication missing '{field}'")))
}

struct ParsedPending<'a> {
    video_source: &'a str,
    video_destination: &'a str,
    video_sha256: &'a str,
    owner: &'a str,
    node_id: Option<&'a str>,
    file_id: &'a str,
}

fn parse_pending_receipt<'a>(key: &str, pending: &'a Value) -> Result<ParsedPending<'a>> {
    let obj = pending.as_object().ok_or_else(|| {
        MonarrError::Policy("youtube publication receipt must be an object".into())
    })?;

    if obj.get("committed") != Some(&Value::Bool(false)) {
        return Err(MonarrError::Policy(
            "youtube publication receipt must have committed=false".into(),
        ));
    }
    if obj.get("retire") != Some(&Value::Bool(false)) {
        return Err(MonarrError::Policy(
            "youtube publication receipt must have retire=false".into(),
        ));
    }

    let _video_id = required_nonempty_str(obj, "video_id")?;
    let owner = required_nonempty_str(obj, "owner")?;
    let file_id = required_nonempty_str(obj, "file_id")?;
    if Uuid::parse_str(file_id).is_err() {
        return Err(MonarrError::Policy(
            "youtube publication file_id must be a valid UUID".into(),
        ));
    }

    let node_id = match obj.get("node_id") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
        _ => {
            return Err(MonarrError::Policy(
                "youtube publication node_id must be null or non-empty string".into(),
            ));
        }
    };

    let video = obj
        .get("video")
        .and_then(Value::as_object)
        .ok_or_else(|| MonarrError::Policy("youtube publication missing 'video' object".into()))?;
    let video_source = required_nonempty_str(video, "source")?;
    let video_destination = required_nonempty_str(video, "destination")?;
    let video_sha256 = required_nonempty_str(video, "sha256")?;
    if !is_lower_sha256_hex(video_sha256) {
        return Err(MonarrError::Policy(
            "youtube publication video.sha256 must be 64 lowercase hex chars".into(),
        ));
    }

    let expected_key = format!(
        "{YOUTUBE_PUBLICATION_KEY_PREFIX}{}",
        sha256_hex(video_destination.as_bytes())
    );
    if key != expected_key {
        return Err(MonarrError::Policy(
            "youtube publication key does not match destination".into(),
        ));
    }

    Ok(ParsedPending {
        video_source,
        video_destination,
        video_sha256,
        owner,
        node_id,
        file_id,
    })
}

impl Database {
    /// Atomically commit a staged YouTube publication into the catalog, media ledger,
    /// import effects, and durable publication receipt.
    pub async fn commit_youtube_publication<F>(
        &self,
        key: &str,
        pending: &Value,
        file: &MediaFileEntry,
        event: &MonarrEvent,
        wanted: Option<(&CatalogItem, Option<&CatalogNode>)>,
        finalize: F,
    ) -> Result<()>
    where
        F: FnOnce(&Connection) -> Result<()> + Send + 'static,
    {
        if file.source_info_hash.is_some() {
            return Err(MonarrError::Policy(
                "youtube publication cannot carry source_info_hash".into(),
            ));
        }
        if file.id.trim().is_empty() || Uuid::parse_str(&file.id).is_err() {
            return Err(MonarrError::Policy(
                "youtube publication requires valid UUID file_id".into(),
            ));
        }
        if file.catalog_item_id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "youtube publication requires catalog_item_id".into(),
            ));
        }
        if is_restricted_catalog_path(&file.path) {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }

        let parsed = parse_pending_receipt(key, pending)?;
        if parsed.file_id != file.id {
            return Err(MonarrError::Policy(
                "youtube publication file_id mismatch".into(),
            ));
        }
        if parsed.owner != file.catalog_item_id {
            return Err(MonarrError::Policy(
                "youtube publication owner mismatch".into(),
            ));
        }
        if parsed.video_destination != file.path.to_string_lossy().as_ref() {
            return Err(MonarrError::Policy(
                "youtube publication destination path mismatch".into(),
            ));
        }

        let MonarrEvent::FileImported {
            catalog_item_id: event_owner,
            kind: event_kind,
            source_path: event_source,
            dest_path: event_dest,
            media_file_id: Some(event_file_id),
            ..
        } = event
        else {
            return Err(MonarrError::Policy(
                "youtube publication requires FileImported event with media_file_id".into(),
            ));
        };
        event_kind.ensure_public_catalog()?;
        if event_file_id != &file.id
            || event_owner != &file.catalog_item_id
            || event_dest != &file.path
            || event_source.to_string_lossy().as_ref() != parsed.video_source
        {
            return Err(MonarrError::Policy(
                "youtube publication event does not match pending receipt".into(),
            ));
        }

        let prepared_wanted = match wanted {
            Some((item, node_opt)) => {
                item.kind.ensure_public_catalog()?;
                if item.id != parsed.owner {
                    return Err(MonarrError::Policy(
                        "youtube publication wanted item owner mismatch".into(),
                    ));
                }
                if item.kind != *event_kind {
                    return Err(MonarrError::Policy(
                        "youtube publication wanted item kind mismatch".into(),
                    ));
                }
                let prep_item = Self::prepare_catalog_item_write(item)?;
                let prep_node = match node_opt {
                    Some(node) => {
                        if node.catalog_item_id != parsed.owner {
                            return Err(MonarrError::Policy(
                                "youtube publication wanted node owner mismatch".into(),
                            ));
                        }
                        if parsed.node_id != Some(node.id.as_str()) {
                            return Err(MonarrError::Policy(
                                "youtube publication wanted node_id mismatch".into(),
                            ));
                        }
                        Some(Self::prepare_catalog_node_write(node)?)
                    }
                    None => None,
                };
                Some((prep_item, prep_node))
            }
            None => None,
        };

        let captured = self
            .capture_revisions(vec![file.clone()], false)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| MonarrError::Policy("media revision unavailable".into()))?;
        let Some(ref revision) = captured.revision else {
            return Err(MonarrError::Policy("media revision unavailable".into()));
        };
        if revision.sha256() != parsed.video_sha256 {
            return Err(MonarrError::Policy(
                "youtube publication sha256 mismatch".into(),
            ));
        }

        let mut committed_receipt = pending.clone();
        if let Some(obj) = committed_receipt.as_object_mut() {
            obj.insert("committed".to_string(), Value::Bool(true));
            obj.insert("retire".to_string(), Value::Bool(true));
        }

        let key_owned = key.to_string();
        let pending_owned = pending.clone();
        let owner_owned = parsed.owner.to_string();
        let event_kind_val = *event_kind;
        let event_owned = event.clone();

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;

            let stored_raw: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key_owned],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(stored_raw) = stored_raw else {
                return Err(MonarrError::Policy(
                    "youtube publication receipt missing".into(),
                ));
            };
            let stored_val: Value = serde_json::from_str(&stored_raw).map_err(|e| {
                MonarrError::Database(format!("corrupt youtube publication receipt: {e}"))
            })?;
            if stored_val != pending_owned {
                return Err(MonarrError::Policy(
                    "youtube publication receipt stale or already committed".into(),
                ));
            }

            let existing_item = tx
                .query_row(
                    "SELECT kind, root_path FROM catalog_items WHERE id = ?1",
                    params![owner_owned],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((existing_kind_s, existing_root)) = existing_item else {
                return Err(MonarrError::NotFound(format!(
                    "catalog item '{owner_owned}'"
                )));
            };
            let Some(existing_kind) = MediaKind::parse(&existing_kind_s) else {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            };
            existing_kind.ensure_public_catalog()?;
            if existing_kind != event_kind_val {
                return Err(MonarrError::Policy(
                    "youtube publication catalog kind mismatch".into(),
                ));
            }

            if let Some((ref prep_item, ref prep_node_opt)) = prepared_wanted {
                if existing_root != prep_item.root_path {
                    return Err(MonarrError::Policy(
                        "youtube publication catalog root mismatch".into(),
                    ));
                }
                let item_updated = tx
                    .execute(
                        "UPDATE catalog_items
                         SET status = ?2,
                             metadata_json = json_set(
                                 CASE WHEN json_valid(metadata_json) AND json_type(metadata_json) = 'object'
                                      THEN metadata_json ELSE '{}' END,
                                 '$.is_youtube',
                                 json('true')
                             ),
                             updated_at = ?3
                         WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                        params![owner_owned, prep_item.status, prep_item.updated_at],
                    )
                    .map_err(db_err)?;
                if item_updated != 1 {
                    return Err(MonarrError::Policy("catalog scope unavailable".into()));
                }

                if let Some(prep_node) = prep_node_opt {
                    let existing_node = tx
                        .query_row(
                            "SELECT catalog_item_id, node_kind FROM catalog_nodes WHERE id = ?1",
                            params![prep_node.id],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                        )
                        .optional()
                        .map_err(db_err)?;
                    let Some((node_owner, node_kind)) = existing_node else {
                        return Err(MonarrError::NotFound(format!(
                            "catalog node '{}'",
                            prep_node.id
                        )));
                    };
                    if node_owner != owner_owned {
                        return Err(MonarrError::Policy(
                            "youtube publication node belongs to another catalog item".into(),
                        ));
                    }
                    if node_kind != prep_node.node_kind {
                        return Err(MonarrError::Policy(
                            "youtube publication node kind mismatch".into(),
                        ));
                    }
                    let node_updated = tx
                        .execute(
                            "UPDATE catalog_nodes
                             SET status = ?2, updated_at = ?3
                             WHERE id = ?1 AND catalog_item_id = ?4",
                            params![
                                prep_node.id,
                                prep_node.status,
                                prep_node.updated_at,
                                owner_owned
                            ],
                        )
                        .map_err(db_err)?;
                    if node_updated != 1 {
                        return Err(MonarrError::Policy("catalog node update failed".into()));
                    }
                }
            }

            let dest_path_s = captured.file.path.to_string_lossy().into_owned();
            let preexisting: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, catalog_item_id FROM media_files WHERE path = ?1 OR id = ?2 LIMIT 1",
                    params![dest_path_s, captured.file.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            if preexisting.is_some() {
                return Err(MonarrError::Policy(
                    "preexisting or foreign media file at destination".into(),
                ));
            }

            let persisted_id = Self::exec_insert_media_file(&tx, &captured)?;
            if persisted_id != captured.file.id {
                return Err(MonarrError::Policy(
                    "media file id mismatch during youtube publication".into(),
                ));
            }

            finalize(&tx)?;
            Self::record_import_event_tx(&tx, &event_owned)?;
            Self::set_kv_tx(&tx, &key_owned, &committed_receipt)?;

            tx.commit().map_err(db_err)?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{CatalogNodeKind, NodeStatus};
    use std::path::{Path, PathBuf};

    fn make_item(id: &str, kind: MediaKind, root: &Path, status: &str) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind,
            title: "YT Channel".into(),
            year: Some(2026),
            external_id: None,
            monitored: false,
            quality_profile: "default".into(),
            root_path: root.to_path_buf(),
            status: status.into(),
            metadata_json: serde_json::json!({ "custom_note": "keep-me" }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_node(id: &str, owner: &str, status: NodeStatus) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.into(),
            catalog_item_id: owner.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Video 1".into(),
            monitored: false,
            air_or_release_at: None,
            status,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "keep_node_meta": 42 }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_pending(
        source: &Path,
        destination: &Path,
        sha256: &str,
        owner: &str,
        node_id: Option<&str>,
        file_id: &str,
    ) -> (String, Value) {
        let dest_str = destination.to_string_lossy().into_owned();
        let key = format!(
            "{YOUTUBE_PUBLICATION_KEY_PREFIX}{}",
            sha256_hex(dest_str.as_bytes())
        );
        let val = serde_json::json!({
            "video": {
                "source": source.to_string_lossy().into_owned(),
                "destination": dest_str,
                "sha256": sha256,
                "size": 12,
            },
            "video_id": "dQw4w9WgXcQ",
            "owner": owner,
            "node_id": node_id,
            "file_id": file_id,
            "committed": false,
            "retire": false,
        });
        (key, val)
    }

    fn write_media(
        path: &Path,
        owner: &str,
        file_id: &str,
        bytes: &[u8],
    ) -> (MediaFileEntry, String) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        let meta = std::fs::metadata(path).unwrap();
        let mut entry = MediaFileEntry::discovered(owner, path.to_path_buf(), &meta);
        entry.id = file_id.to_string();
        (entry, sha256_hex(bytes))
    }

    #[tokio::test]
    async fn commit_youtube_publication_commits_atomically_and_preserves_unrelated_fields() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        let root = dir.path().join("yt");
        let source = dir.path().join("staging/video.mp4");
        let dest = root.join("Channel/video.mp4");
        let file_id = Uuid::new_v4().to_string();

        let owner_item = make_item("yt-owner", MediaKind::ChannelFeed, &root, "wanted");
        let node = make_node("yt-node-1", "yt-owner", NodeStatus::Wanted);
        db.upsert_catalog_item(&owner_item).await.unwrap();
        db.upsert_catalog_node(&node).await.unwrap();

        let (file, sha) = write_media(&dest, "yt-owner", &file_id, b"youtube-bytes");
        let (key, pending) = make_pending(
            &source,
            &dest,
            &sha,
            "yt-owner",
            Some("yt-node-1"),
            &file_id,
        );
        db.set_kv(&key, &pending).await.unwrap();

        // Pending receipt advertises destination in discovery_publication_paths.
        let paths_before = db.discovery_publication_paths().await.unwrap();
        assert!(paths_before.contains(&dest));
        assert!(!paths_before.contains(&source));

        let event = MonarrEvent::FileImported {
            catalog_item_id: "yt-owner".into(),
            kind: MediaKind::ChannelFeed,
            source_path: source.clone(),
            dest_path: dest.clone(),
            hardlinked: false,
            media_file_id: Some(file_id.clone()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: file.imported_at,
        };

        let mut wanted_item = owner_item.clone();
        wanted_item.status = "available".into();
        wanted_item.monitored = true; // must NOT overwrite existing monitored=false
        wanted_item.metadata_json = serde_json::json!({ "other": "ignored" });

        let mut wanted_node = node.clone();
        wanted_node.status = NodeStatus::Available;
        wanted_node.monitored = true; // must NOT overwrite existing monitored=false
        wanted_node.domain_meta = serde_json::json!({ "other": "ignored" });

        db.commit_youtube_publication(
            &key,
            &pending,
            &file,
            &event,
            Some((&wanted_item, Some(&wanted_node))),
            |_conn| Ok(()),
        )
        .await
        .unwrap();

        let updated_item = db.get_catalog_item("yt-owner").await.unwrap().unwrap();
        assert_eq!(updated_item.status, "available");
        assert!(!updated_item.monitored);
        assert_eq!(
            updated_item
                .metadata_json
                .get("custom_note")
                .and_then(Value::as_str),
            Some("keep-me")
        );
        assert_eq!(
            updated_item
                .metadata_json
                .get("is_youtube")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert!(updated_item.metadata_json.get("other").is_none());

        let nodes = db.list_catalog_nodes("yt-owner").await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].status, NodeStatus::Available);
        assert!(!nodes[0].monitored);
        assert_eq!(
            nodes[0]
                .domain_meta
                .get("keep_node_meta")
                .and_then(Value::as_i64),
            Some(42)
        );

        let committed = db.get_kv(&key).await.unwrap().unwrap();
        assert_eq!(committed.get("committed"), Some(&Value::Bool(true)));
        assert_eq!(committed.get("retire"), Some(&Value::Bool(true)));
        assert_eq!(committed.get("video"), pending.get("video"));

        let paths_after = db.discovery_publication_paths().await.unwrap();
        assert!(paths_after.contains(&source));
        assert!(!paths_after.contains(&dest));

        // Replay of already-committed receipt must be rejected.
        let replay_err = db
            .commit_youtube_publication(&key, &pending, &file, &event, None, |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(replay_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn commit_youtube_publication_rolls_back_on_finalize_error_and_rejects_conflicts() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        let root = dir.path().join("yt");
        let source = dir.path().join("staging/v2.mp4");
        let dest = root.join("Channel/v2.mp4");
        let file_id = Uuid::new_v4().to_string();

        let owner_item = make_item("yt-owner", MediaKind::ChannelFeed, &root, "wanted");
        db.upsert_catalog_item(&owner_item).await.unwrap();
        let (file, sha) = write_media(&dest, "yt-owner", &file_id, b"youtube-v2");
        let (key, pending) = make_pending(&source, &dest, &sha, "yt-owner", None, &file_id);
        db.set_kv(&key, &pending).await.unwrap();

        let event = MonarrEvent::FileImported {
            catalog_item_id: "yt-owner".into(),
            kind: MediaKind::ChannelFeed,
            source_path: source.clone(),
            dest_path: dest.clone(),
            hardlinked: false,
            media_file_id: Some(file_id.clone()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: file.imported_at,
        };

        let mut wanted_item = owner_item.clone();
        wanted_item.status = "available".into();

        let err = db
            .commit_youtube_publication(
                &key,
                &pending,
                &file,
                &event,
                Some((&wanted_item, None)),
                |_conn| Err(MonarrError::Database("finalize aborted".into())),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("finalize aborted"));

        assert!(db
            .list_media_files(Some("yt-owner".into()))
            .await
            .unwrap()
            .is_empty());
        assert!(db.due_import_effects().await.unwrap().is_empty());
        assert_eq!(
            db.get_catalog_item("yt-owner")
                .await
                .unwrap()
                .unwrap()
                .status,
            "wanted"
        );
        assert_eq!(db.get_kv(&key).await.unwrap(), Some(pending.clone()));

        // Changed root_path in wanted must be rejected.
        let mut bad_root = wanted_item.clone();
        bad_root.root_path = PathBuf::from("/wrong/root");
        let root_err = db
            .commit_youtube_publication(
                &key,
                &pending,
                &file,
                &event,
                Some((&bad_root, None)),
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(matches!(root_err, MonarrError::Policy(_)));
    }
}
