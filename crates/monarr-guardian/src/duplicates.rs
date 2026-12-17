//! Operator review only. No transfer controls, pruning or automatic winner.
use super::GuardianEngine;
use monarr_core::{MonarrError, Result};
use monarr_db::{
    rusqlite::{params, OptionalExtension},
    Database, MediaFileEntry,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

const MAX_ITEMS: usize = 25;
const MAX_FILES: usize = 128;
const PAGE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const ITEM_BYTES: u64 = 128 * 1024 * 1024 * 1024;

fn db_error(err: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(err.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Tier {
    digest: String,
    bytes: u64,
    label: String,
    score: i32,
    quality: String,
    edition: Option<String>,
    languages: String,
    formats: String,
    nodes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    id: String,
    path: PathBuf,
    dev: u64,
    ino: u64,
    imported_at: String,
    source: Option<String>,
    tier: Tier,
}

#[derive(Debug, PartialEq, Eq)]
struct Inventory {
    title: String,
    kind: String,
    root: PathBuf,
    updated_at: String,
    files: Vec<Candidate>,
}

// The database only proposes possible matches. Read the same evidence again
// after hashing and discard the whole item on a concurrent catalog edit.
async fn inventory(db: &Database, item: &str) -> Result<Option<Inventory>> {
    let item = item.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction().map_err(db_error)?;
        let mut prefix = format!("publication.import.v1.{}", json!([item]));
        prefix.pop();
        prefix.push(',');
        let end = format!("{prefix}\u{10ffff}");
        let Some(mut state) = tx.query_row(
            "SELECT title,kind,root_path,updated_at FROM catalog_items c
             WHERE id=?1 AND kind IN ('tv','movie') AND status='available'
               AND NOT EXISTS (SELECT 1 FROM media_files WHERE catalog_item_id=c.id AND superseded=2)
               AND NOT EXISTS (SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id
                               AND status IN ('staging','restoring'))
               AND NOT EXISTS (SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status='running')
               AND NOT EXISTS (SELECT 1 FROM transfer_bindings WHERE catalog_item_id=c.id
                               AND state IN ('held','ready_to_import','pending_unpack'))
               AND NOT EXISTS (SELECT 1 FROM kv_settings WHERE key>=?2 AND key<?3
                               AND coalesce(json_extract(value_json,'$.committed'),0)=0)",
            params![item,prefix,end],
            |r| Ok(Inventory {title:r.get(0)?,kind:r.get(1)?,root:PathBuf::from(r.get::<_,String>(2)?),
                              updated_at:r.get(3)?,files:Vec::new()}),
        ).optional().map_err(db_error)? else {return Ok(None)};
        let mut stmt = tx.prepare_cached(
            "SELECT f.id,f.path,f.dev,f.ino,f.imported_at,f.source_info_hash,
                    lower(hex(r.sha256)),f.size_bytes,f.quality_label,f.score,
                    d.quality_json,d.edition,d.languages_json,d.custom_formats_json,d.node_ids_json
             FROM media_files f JOIN media_file_revisions r ON r.media_file_id=f.id
             JOIN media_file_details d ON d.media_file_id=f.id
             WHERE f.catalog_item_id=?1 AND f.superseded=0 AND f.size_bytes>0
               AND f.dev<>0 AND f.ino<>0 AND lower(trim(f.quality_label)) NOT IN ('','unknown')
               AND NOT EXISTS (SELECT 1 FROM media_files a WHERE a.dev=f.dev AND a.ino=f.ino AND a.id<>f.id)
               AND NOT EXISTS (SELECT 1 FROM import_effects e WHERE e.media_file_id=f.id
                               AND (e.state IN ('held','reserved') OR e.revision<>r.sha256))
               AND NOT EXISTS (SELECT 1 FROM kv_settings WHERE key='publication.rename.v1.' || f.id
                               AND coalesce(json_extract(value_json,'$.committed'),0)=0)
               AND NOT EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(d.node_ids_json)
                                   THEN d.node_ids_json ELSE '[]' END) n
                    WHERE NOT EXISTS (SELECT 1 FROM catalog_nodes x WHERE x.id=n.value
                      AND x.catalog_item_id=f.catalog_item_id AND x.status IN ('available','upgradeable')
                      AND ((?3='tv' AND x.node_kind IN ('episode','special')) OR
                           (?3='movie' AND x.node_kind IN ('edition','root')))))
               AND r.sha256 IN (SELECT x.sha256 FROM media_files m
                     JOIN media_file_revisions x ON x.media_file_id=m.id
                     WHERE m.catalog_item_id=?1 AND m.superseded=0 GROUP BY x.sha256 HAVING count(*)>1)
             ORDER BY f.id LIMIT ?2"
        ).map_err(db_error)?;
        let mut rows = stmt.query(params![item, MAX_FILES+1,state.kind]).map_err(db_error)?;
        while let Some(r) = rows.next().map_err(db_error)? {
            let raw = |i:usize| r.get::<_,String>(i).map_err(db_error);
            let quality = raw(10)?;
            let model: Value = serde_json::from_str(&quality).unwrap_or_default();
            let Ok(mut nodes) = serde_json::from_str::<Vec<String>>(&raw(14)?) else {continue};
            nodes.sort();
            if !model["quality"].as_str().is_some_and(|q| !q.trim().is_empty() && !q.eq_ignore_ascii_case("unknown"))
                || !model["revision"].is_object()
                || (state.kind=="tv" && nodes.is_empty())
                || nodes.windows(2).any(|pair| pair[0]==pair[1]) {
                continue;
            }
            state.files.push(Candidate {
                id:raw(0)?,path:raw(1)?.into(),dev:r.get::<_,i64>(2).map_err(db_error)? as u64,
                ino:r.get::<_,i64>(3).map_err(db_error)? as u64,imported_at:raw(4)?,
                source:r.get(5).map_err(db_error)?,
                tier:Tier {digest:raw(6)?,bytes:r.get(7).map_err(db_error)?,label:raw(8)?,
                    score:r.get(9).map_err(db_error)?,quality,edition:r.get(11).map_err(db_error)?,
                    languages:raw(12)?,formats:raw(13)?,nodes},
            });
        }
        Ok(Some(state))
    }).await
}

#[cfg(unix)]
fn stamp(root: &Path, file: &Candidate) -> Option<(i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let path = &file.path;
    if !root.is_absolute()
        || root.parent().is_none()
        || !path.starts_with(root)
        || path == root
        || path.components().any(|p| matches!(p, Component::ParentDir))
        || path.to_string_lossy().split(['/', '\\']).any(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "adult" | "xxx" | "whisparr"
            )
        })
    {
        return None;
    }
    // The macOS temp roots are system aliases. Refuse all application
    // aliases even if their targets are on the same volume.
    let expected = path.clone();
    #[cfg(target_vendor = "apple")]
    let expected = if expected.starts_with("/var") || expected.starts_with("/tmp") {
        Path::new("/private").join(expected.strip_prefix("/").ok()?)
    } else {
        expected
    };
    if path.canonicalize().ok()? != expected {
        return None;
    }
    let m = path.symlink_metadata().ok()?;
    (m.is_file()
        && m.nlink() == 1
        && m.dev() == file.dev
        && m.ino() == file.ino
        && m.len() == file.tier.bytes)
        .then(|| (m.ctime(), m.ctime_nsec()))
}

#[cfg(not(unix))]
fn stamp(_: &Path, _: &Candidate) -> Option<(i64, i64)> {
    None
}

async fn stamps(root: &Path, files: &[Candidate]) -> Option<Vec<(i64, i64)>> {
    let root = root.to_owned();
    let files = files.to_vec();
    tokio::task::spawn_blocking(move || files.iter().map(|file| stamp(&root, file)).collect())
        .await
        .ok()?
}

impl GuardianEngine {
    /// Verify candidate groups on demand, with no catalog repair or client calls.
    pub async fn review_duplicates(
        &self,
        catalog_item_id: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Value> {
        if limit == 0
            || (catalog_item_id.is_some() && after.is_some())
            || [catalog_item_id, after]
                .into_iter()
                .flatten()
                .any(|s| s.trim().is_empty() || s.len() > 512)
        {
            return Err(MonarrError::Policy(
                "use a positive limit and one catalog selector".into(),
            ));
        }
        let _guard = self
            .duplicate_review_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("duplicate review busy".into()))?;
        let limit = limit.min(MAX_ITEMS);
        let selected = catalog_item_id.map(str::to_owned);
        let cursor = after.unwrap_or_default().to_owned();
        let mut items =
            self.db
                .with_conn(move |conn| {
                    let mut stmt = conn.prepare_cached(
                "SELECT id FROM catalog_items c WHERE c.id>?1 AND (?2 IS NULL OR c.id=?2)
                 AND c.kind IN ('tv','movie') AND c.status='available'
                 AND EXISTS(SELECT 1 FROM media_files f WHERE f.catalog_item_id=c.id
                            AND f.superseded=0 LIMIT 1 OFFSET 1)
                 ORDER BY c.id LIMIT ?3"
            ).map_err(db_error)?;
                    let rows = stmt
                        .query_map(params![cursor, selected, limit + 1], |r| {
                            r.get::<_, String>(0)
                        })
                        .map_err(db_error)?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(db_error)
                })
                .await?;
        let truncated = items.len() > limit;
        items.truncate(limit);
        let mut budget = if catalog_item_id.is_some() {
            ITEM_BYTES
        } else {
            PAGE_BYTES
        };
        let mut groups = Vec::new();
        let mut held = Vec::new();
        for item in &items {
            let mut hold =
                |reason: &str| held.push(json!({"catalog_item_id":item,"reason":reason}));
            let Some(before) = inventory(&self.db, item).await? else {
                hold("busy_or_unavailable");
                continue;
            };
            if before.files.len() > MAX_FILES {
                hold("candidate_limit");
                continue;
            }
            let mut by_tier = BTreeMap::<Tier, Vec<Candidate>>::new();
            for file in &before.files {
                by_tier
                    .entry(file.tier.clone())
                    .or_default()
                    .push(file.clone());
            }
            by_tier.retain(|_, files| files.len() > 1);
            if by_tier.is_empty() {
                continue;
            }
            let files = by_tier.values().flatten().cloned().collect::<Vec<_>>();
            let needed = files
                .iter()
                .fold(0u64, |sum, f| sum.saturating_add(f.tier.bytes));
            if needed > budget {
                hold("verification_byte_limit");
                continue;
            }
            let Some(start) = stamps(&before.root, &files).await else {
                hold("linked_or_unverified");
                continue;
            };
            budget -= needed;
            let mut verified = true;
            for f in &files {
                let Ok(imported_at) = f.imported_at.parse() else {
                    verified = false;
                    break;
                };
                let media = MediaFileEntry {
                    id: f.id.clone(),
                    catalog_item_id: item.clone(),
                    path: f.path.clone(),
                    size_bytes: f.tier.bytes,
                    dev: f.dev,
                    ino: f.ino,
                    quality_label: f.tier.label.clone(),
                    score: f.tier.score,
                    source_info_hash: f.source.clone(),
                    imported_at,
                };
                // The ordinary verifier may write an identity hold. Review must
                // leave even a stale catalog untouched.
                if !Database::capture_media_revision(&media)
                    .await
                    .is_ok_and(|v| v.sha256() == f.tier.digest)
                {
                    verified = false;
                    break;
                }
            }
            if !verified
                || stamps(&before.root, &files).await.as_ref() != Some(&start)
                || inventory(&self.db, item).await?.as_ref() != Some(&before)
            {
                hold("evidence_changed");
                continue;
            }
            for (tier, copies) in by_tier {
                let copies = copies.iter().map(|f|json!({
                    "media_file_id":f.id,"relative_path":f.path.strip_prefix(&before.root).ok(),
                    "imported_at":f.imported_at,"transfer_linked":f.source.is_some()
                })).collect::<Vec<_>>();
                groups.push(
                    json!({"catalog_item_id":item,"kind":before.kind,"title":before.title,
                    "quality_label":tier.label,"edition":tier.edition,"node_ids":tier.nodes,
                    "size_bytes":tier.bytes,"sha256":tier.digest,"copies":copies,
                    "reason":"identical_verified_outputs","can_delete":false}),
                );
            }
        }
        Ok(
            json!({"review_only":true,"scanned_items":items.len(),"truncated":truncated,
            "next_after":if truncated {items.last()} else {None},"groups":groups,"held":held}),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_clients::TransferRouter;
    use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, EventBus, MediaKind, NodeStatus};
    use monarr_db::MediaFileDetailsRow;
    use monarr_storage::StorageEngine;
    use std::fs;

    fn engine(db: &Database) -> GuardianEngine {
        GuardianEngine::new(
            Default::default(),
            Vec::new(),
            db.clone(),
            TransferRouter::new(Default::default()),
            EventBus::default(),
        )
    }

    async fn item(db: &Database, root: &Path, id: &str, kind: MediaKind) -> Result<CatalogItem> {
        let item = CatalogItem {
            id: id.into(),
            kind,
            title: format!("Example {id}"),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.join(id),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        fs::create_dir(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        Ok(item)
    }

    async fn copy(
        db: &Database,
        item: &CatalogItem,
        id: &str,
        quality: &str,
        edition: Option<&str>,
        nodes: &[&str],
    ) -> Result<PathBuf> {
        let path = item.root_path.join(format!("{id}.mkv"));
        fs::write(&path, b"same video")?;
        let identity = StorageEngine::inspect_file(&path)?;
        db.insert_media_file(&MediaFileEntry {
            id: id.into(),
            catalog_item_id: item.id.clone(),
            path: path.clone(),
            size_bytes: identity.size_bytes,
            dev: identity.dev,
            ino: identity.ino,
            quality_label: quality.into(),
            score: 100,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id:id.into(),node_ids:nodes.iter().map(|id|id.to_string()).collect(),
            quality_json:json!({"quality":quality,"revision":{"version":1,"real":0,"is_repack":false}}),
            custom_formats_json:json!([]),release_group:None,scene_name:None,
            edition:edition.map(str::to_owned),languages_json:json!(["English"]),
            original_file_path:None,updated_at:Utc::now(),
        }).await?;
        Ok(path)
    }

    #[tokio::test]
    async fn decluttarr_duplicates_review_scopes_verified_quality_edition_and_episode_coverage(
    ) -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let movie = item(&db, root.path(), "movie", MediaKind::Movie).await?;
        let hd = copy(&db, &movie, "hd", "webdl1080p", None, &[]).await?;
        let duplicate = copy(&db, &movie, "hd2", "webdl1080p", None, &[]).await?;
        let uhd = copy(&db, &movie, "uhd", "webdl2160p", None, &[]).await?;
        let cut = copy(&db, &movie, "cut", "webdl1080p", Some("Directors Cut"), &[]).await?;
        let other = item(&db, root.path(), "other", MediaKind::Movie).await?;
        copy(&db, &other, "unrelated", "webdl1080p", None, &[]).await?;
        let tv = item(&db, root.path(), "series", MediaKind::Tv).await?;
        for (n, id) in ["ep1", "ep2"].into_iter().enumerate() {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: tv.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(n as i32 + 1),
                title: id.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await?;
        }
        copy(&db, &tv, "pack", "webdl1080p", None, &["ep1", "ep2"]).await?;
        copy(&db, &tv, "reversed", "webdl1080p", None, &["ep2", "ep1"]).await?;
        copy(&db, &tv, "single", "webdl1080p", None, &["ep1"]).await?;
        copy(&db, &tv, "unknown", "webdl1080p", None, &[]).await?;
        let g = engine(&db);
        let page = g.review_duplicates(None, 1, None).await?;
        assert_eq!(page["review_only"], true);
        assert_eq!(page["truncated"], true);
        assert_eq!(page["next_after"], movie.id);
        let group = &page["groups"][0];
        assert_eq!(group["catalog_item_id"], movie.id);
        assert_eq!(group["can_delete"], false);
        assert_eq!(group["quality_label"], "webdl1080p");
        assert_eq!(group["copies"].as_array().unwrap().len(), 2);
        assert_eq!(group["copies"][0]["media_file_id"], "hd");
        assert_eq!(group["copies"][1]["media_file_id"], "hd2");
        assert!(!page.to_string().contains(root.path().to_str().unwrap()));
        let next = g
            .review_duplicates(None, 1, page["next_after"].as_str())
            .await?;
        assert_eq!(next["truncated"], false);
        assert_eq!(next["groups"].as_array().unwrap().len(), 1);
        assert_eq!(next["groups"][0]["node_ids"], json!(["ep1", "ep2"]));
        assert_eq!(next["groups"][0]["copies"].as_array().unwrap().len(), 2);
        assert!(g
            .review_duplicates(Some("movie"), 1, Some("series"))
            .await
            .is_err());
        assert_eq!(
            g.review_duplicates(Some("other"), 1, None).await?["groups"],
            json!([])
        );
        for path in [hd, duplicate, uhd, cut] {
            assert_eq!(fs::read(path)?, b"same video");
        }
        Ok(())
    }

    #[tokio::test]
    async fn decluttarr_duplicates_hold_busy_shared_and_stale_outputs_across_restart() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("review.sqlite");
        let db = Database::open(&path)?;
        let movie = item(&db, root.path(), "movie", MediaKind::Movie).await?;
        let a = copy(&db, &movie, "a", "webdl1080p", None, &[]).await?;
        let b = copy(&db, &movie, "b", "webdl1080p", None, &[]).await?;
        let g = engine(&db);
        let receipt = format!(
            "publication.import.v1.{}",
            json!(["movie", "binding", null, "source"])
        );
        db.set_kv(&receipt, &json!({"committed":false})).await?;
        let busy = g.review_duplicates(Some("movie"), 1, None).await?;
        assert_eq!(busy["groups"], json!([]));
        assert_eq!(busy["held"][0]["reason"], "busy_or_unavailable");
        db.set_kv(&receipt, &json!({"committed":true})).await?;
        let link = root.path().join("seed");
        fs::hard_link(&a, &link)?;
        let linked = g.review_duplicates(None, 5, None).await?;
        assert_eq!(linked["groups"], json!([]));
        assert_eq!(linked["held"][0]["reason"], "linked_or_unverified");
        fs::remove_file(&link)?;
        assert_eq!(
            g.review_duplicates(None, 5, None).await?["groups"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let metadata = fs::metadata(&b)?;
        fs::write(&b, b"fake video")?;
        fs::OpenOptions::new()
            .write(true)
            .open(&b)?
            .set_modified(metadata.modified()?)?;
        drop(g);
        drop(db);
        let db = Database::open(&path)?;
        let stale = engine(&db).review_duplicates(None, 5, None).await?;
        assert_eq!(stale["groups"], json!([]));
        assert_eq!(stale["held"][0]["reason"], "evidence_changed");
        assert_eq!(
            db.list_media_files(None).await?.len(),
            2,
            "review changed the catalog"
        );
        assert_eq!(fs::read(a)?, b"same video");
        assert_eq!(fs::read(b)?, b"fake video");
        Ok(())
    }
}
