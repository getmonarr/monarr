//! Match dated channel downloads without moving them into another series' ownership.
//! A dated alias is evidence for availability, never a file-management permission.

use crate::MediaManager;
use chrono::{NaiveDate, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, NodeStatus, Result,
};
use monarr_db::{
    rusqlite::{params, Error},
    MediaFileEntry, MediaRevision,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const KEY: &str = "dated_tv_file_id";

fn db_err(e: Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn words(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

// Require the date in the actual channel naming scheme, including the ordinal,
// source video ID and year directory. An ordinary SxxExx cannot enter this path.
fn dated_title(path: &Path, owner: &CatalogItem) -> Option<(NaiveDate, String)> {
    let parent = path.parent()?;
    if parent.parent()? != owner.root_path
        || !matches!(path.extension()?.to_str()?, "mp4" | "mkv" | "webm")
    {
        return None;
    }
    let (stamp, title) = path
        .file_stem()?
        .to_str()?
        .strip_prefix('s')?
        .split_once(" - ")?;
    let (year, day) = stamp.split_once(".e")?;
    let (title, video) = title.strip_suffix(']')?.rsplit_once(" [")?;
    if year.len() != 4
        || day.len() != 6
        || !day.bytes().all(|b| b.is_ascii_digit())
        || parent.file_name()?.to_str()? != format!("Season {year}")
        || video.len() != 11
        || !video
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return None;
    }
    let date = NaiveDate::parse_from_str(&format!("{year}{}", &day[..4]), "%Y%m%d").ok()?;
    let title = words(title);
    if title.split_whitespace().any(|w| {
        matches!(
            w,
            "trailer" | "preview" | "teaser" | "promo" | "shorts" | "трейлер" | "анонс" | "тизер"
        )
    }) {
        return None;
    }
    Some((date, title))
}

fn same_series(owner: &CatalogItem, target: &CatalogItem) -> bool {
    if owner.kind != MediaKind::Tv || target.kind != MediaKind::Tv {
        return false;
    }
    if owner.id == target.id {
        return true;
    }
    let mut shared = false;
    let mut identified = false;
    for key in ["tvdb_id", "tmdb_id", "tvmaze_id", "imdb_id"] {
        let a = &owner.metadata_json[key];
        let b = &target.metadata_json[key];
        if a.is_null() || a == 0 || a == "" {
            continue;
        }
        identified = true;
        if b.is_null() || b == 0 || b == "" {
            continue;
        }
        if a != b {
            return false;
        }
        shared = true;
    }
    if identified {
        return shared;
    }
    // Filesystem discovery can produce a language-specific sibling with no IDs
    // or episode tree. Only a direct sibling named "<same series> (LL)" qualifies.
    let Some((name, locale)) = owner
        .title
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
    else {
        return false;
    };
    owner.root_path.parent() == target.root_path.parent()
        && locale.len() == 2
        && locale.bytes().all(|b| b.is_ascii_uppercase())
        && name == target.title
        && owner.root_path.ends_with(&owner.title)
        && target.root_path.ends_with(&target.title)
}

fn title_matches(video: &str, node: &CatalogNode) -> bool {
    let title = words(&node.title);
    title.chars().count() >= 12
        && title.split_whitespace().count() >= 3
        && (video == title
            || (title.split_whitespace().count() >= 4
                && format!(" {video} ").contains(&format!(" {title} "))))
}

fn marker(n: &CatalogNode) -> Option<&str> {
    n.domain_meta.get(KEY)?.as_str()
}

impl MediaManager {
    /// Read-only resolution. A stale or manually forged marker alone is not proof.
    pub(crate) async fn dated_tv_aliases(
        &self,
        nodes: &[CatalogNode],
    ) -> Result<HashMap<String, MediaFileEntry>> {
        let ids: Vec<_> = nodes.iter().filter_map(marker).map(str::to_owned).collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let files = self.db.monarr_revision_badges(&ids).await?;
        let series: HashSet<_> = nodes
            .iter()
            .filter(|n| marker(n).is_some())
            .map(|n| n.catalog_item_id.clone())
            .chain(files.values().map(|f| f.catalog_item_id.clone()))
            .collect();
        let items: HashMap<_, _> = self
            .db
            .get_catalog_items_by_ids(&series.into_iter().collect::<Vec<_>>())
            .await?
            .into_iter()
            .map(|it| (it.id.clone(), it))
            .collect();
        Ok(nodes
            .iter()
            .filter_map(|n| {
                let f = files.get(marker(n)?)?;
                let owner = items.get(&f.catalog_item_id)?;
                let (date, title) = dated_title(&f.path, owner)?;
                (n.node_kind == CatalogNodeKind::Episode
                    && f.source_info_hash.is_none()
                    && date == n.air_or_release_at?.date_naive()
                    && same_series(owner, items.get(&n.catalog_item_id)?)
                    && title_matches(&title, n))
                .then(|| (n.id.clone(), f.clone()))
            })
            .collect())
    }

    pub(crate) async fn reconcile_dated_tv_files(&self) -> Result<usize> {
        let guard = self.automation_guard(MediaKind::Tv);
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled || cfg.tv_automation_dry_run {
            return Ok(0);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "match dated TV files")?;
        let Ok(mut last) = self.dated_tv_scan.try_lock() else {
            return Ok(0);
        };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(15 * 60)) {
            return Ok(0);
        }
        *last = Some(Instant::now());
        let canary = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
        let items: HashMap<_, _> = self
            .db
            .list_catalog_items(Some(MediaKind::Tv))
            .await?
            .into_iter()
            .filter(|i| i.monitored && !matches!(i.status.as_str(), "retired" | "unmonitored"))
            .map(|it| (it.id.clone(), it))
            .collect();
        let (videos, mut targets) = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT f.id, f.catalog_item_id, f.path FROM media_files f
                 JOIN catalog_items c ON c.id=f.catalog_item_id
                 JOIN media_file_revisions r ON r.media_file_id=f.id
                 LEFT JOIN media_file_details d ON d.media_file_id=f.id
                 WHERE c.kind='tv' AND f.superseded=0 AND f.source_info_hash IS NULL
                   AND f.path GLOB '*/Season ????/s????.e?????? - *'
                   AND (d.media_file_id IS NULL OR d.node_ids_json='[]')",
                    )
                    .map_err(db_err)?;
                let files = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(db_err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                // Include previously matched shows even when their videos disappeared.
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT DISTINCT catalog_item_id FROM catalog_nodes
                 WHERE node_kind='episode' AND instr(domain_meta_json,'\"dated_tv_file_id\"')>0",
                    )
                    .map_err(db_err)?;
                let stale = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_err)?
                    .collect::<std::result::Result<HashSet<_>, _>>()
                    .map_err(db_err)?;
                Ok((files, stale))
            })
            .await?;
        let mut by_date = HashMap::<NaiveDate, Vec<_>>::new();
        let mut owners = HashSet::new();
        for (fid, owner, path) in videos {
            let Some(source) = items.get(&owner) else {
                continue;
            };
            let Some((date, title)) = dated_title(Path::new(&path), source) else {
                continue;
            };
            if owners.insert(owner) {
                targets.extend(
                    items
                        .values()
                        .filter(|it| same_series(source, it))
                        .map(|i| i.id.clone()),
                );
            }
            by_date
                .entry(date)
                .or_default()
                .push((fid, source, title, path));
        }
        let mut proposals = Vec::new();
        let mut used = HashSet::new();
        let mut ambiguous = HashSet::new();
        let now = Utc::now();
        for target in targets {
            if !canary.is_empty() && !canary.contains(&target) {
                continue;
            }
            let Some(item) = items.get(&target) else {
                continue;
            };
            for node in self.db.list_catalog_nodes(&target).await? {
                if node.node_kind != CatalogNodeKind::Episode || !node.monitored {
                    continue;
                }
                let old = marker(&node);
                if old.is_none() && !matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                {
                    continue;
                }
                let mut matches = node
                    .air_or_release_at
                    .filter(|d| *d <= now)
                    .and_then(|d| by_date.get(&d.date_naive()))
                    .into_iter()
                    .flatten()
                    .filter(|(_, source, title, _)| {
                        same_series(source, item) && title_matches(title, &node)
                    });
                let matched = matches.next().filter(|_| matches.next().is_none());
                if let Some((id, _, _, _)) = matched {
                    let pair = (&item.id, id);
                    if !used.insert(pair) {
                        ambiguous.insert(pair);
                    }
                }
                if old.is_some() || matched.is_some() {
                    proposals.push((node, item, matched));
                }
            }
        }
        proposals.sort_by_key(|(n, _, _)| std::cmp::Reverse(n.air_or_release_at));
        let ids: HashSet<_> = proposals
            .iter()
            .filter_map(|(_, _, candidate)| candidate.map(|(id, ..)| id.clone()))
            .collect();
        // Cheap revision stamps filter missing/changed files before assigning the
        // bounded full-proof budget. One proof serves all aliases for that video.
        let valid = self
            .db
            .monarr_revision_badges(&ids.into_iter().collect::<Vec<_>>())
            .await?;
        let mut proofs = HashMap::new();
        let mut changed = 0;
        for (node, item, candidate) in proposals {
            let old = marker(&node);
            let candidate = candidate.filter(|(id, _, _, _)| {
                !ambiguous.contains(&(&item.id, id))
                    && node.domain_meta["episode_file_id"].is_null()
                    && matches!(
                        node.status,
                        NodeStatus::Wanted | NodeStatus::Missing | NodeStatus::Available
                    )
            });
            let mut proof = None;
            if let Some((id, src, _, path)) = candidate {
                let file = Path::new(path);
                if !valid.contains_key(id) {
                    // An offline mount is not a deletion. Release only a missing
                    // file whose parent directory remains accessible.
                    if old != Some(id)
                        || !matches!(tokio::fs::try_exists(file).await, Ok(false))
                        || !tokio::fs::metadata(file.parent().expect("dated path has parent"))
                            .await
                            .is_ok_and(|m| m.is_dir())
                    {
                        continue;
                    }
                } else {
                    if old == Some(id) && node.status == NodeStatus::Available {
                        continue;
                    }
                    if !proofs.contains_key(id) {
                        if proofs.len() >= 6 {
                            continue;
                        }
                        match self.db.verified_media_file_revision(id).await {
                            Ok(Some(pair))
                                if pair.0.catalog_item_id == src.id && pair.0.path == file =>
                            {
                                proofs.insert(id, pair);
                            }
                            Ok(_) | Err(MonarrError::Io(_)) => continue,
                            Err(err) => return Err(err),
                        }
                    }
                    proof = proofs.get(id).cloned();
                }
            }
            if proof.is_none() && old.is_none() {
                continue;
            }
            let _dispatch = self.lock_item_dispatch(&item.id).await;
            self.verify_automation_guard(guard, &item.id, std::slice::from_ref(&node.id))
                .await?;
            changed += self.publish_dated_match(node, proof).await?;
        }
        Ok(changed)
    }

    async fn publish_dated_match(
        &self,
        node: CatalogNode,
        proof: Option<(MediaFileEntry, MediaRevision)>,
    ) -> Result<usize> {
        self.db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let active:bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM media_files f
                 JOIN media_file_details d ON d.media_file_id=f.id, json_each(d.node_ids_json) j
                 WHERE f.catalog_item_id=?1 AND f.superseded=0 AND j.value=?2)",
                params![node.catalog_item_id, node.id], |r| r.get(0)
            ).map_err(db_err)?;
            let mut meta = node.domain_meta.clone();
            let Some(obj) = meta.as_object_mut() else {return Ok(0);};
            let status = if let Some((file, revision)) = proof.filter(|_| !active) {
                // Only the episode receives an availability link. No transfer or file
                // owner is created, reassigned, or made eligible for a delete.
                let admitted:bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM media_files f
                     JOIN catalog_items c ON c.id=f.catalog_item_id
                     JOIN media_file_revisions r ON r.media_file_id=f.id
                     LEFT JOIN media_file_details d ON d.media_file_id=f.id
                     WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3 AND f.superseded=0
                       AND f.source_info_hash IS NULL AND c.kind='tv' AND c.monitored=1
                       AND lower(hex(r.sha256))=?4 AND (d.media_file_id IS NULL OR d.node_ids_json='[]')
                       AND NOT EXISTS (SELECT 1 FROM external_ids a
                           JOIN external_ids b ON a.scheme=b.scheme
                           WHERE a.catalog_item_id=?2 AND b.catalog_item_id=?5
                             AND a.scheme IN ('tvdb','imdb','tmdb','tv_maze') AND a.value!=b.value))",
                    params![file.id, file.catalog_item_id, file.path.to_string_lossy(),
                            revision.sha256(), node.catalog_item_id],
                    |r| r.get(0)
                ).map_err(db_err)?;
                if !admitted || revision.check_current(&file).is_err() {return Ok(0);}
                obj.insert(KEY.into(), file.id.into());
                "available"
            } else {
                if obj.remove(KEY).is_none() {return Ok(0);}
                if !active && node.status == NodeStatus::Available && node.domain_meta["episode_file_id"].is_null() {
                    "wanted"
                } else {
                    node.status.as_str()
                }
            };
            let count = tx.execute(
                "UPDATE catalog_nodes SET domain_meta_json=?1,status=?2,updated_at=?3
                 WHERE id=?4 AND catalog_item_id=?5 AND status=?6 AND monitored=1
                   AND updated_at=?7 AND node_kind='episode'
                   AND EXISTS (SELECT 1 FROM catalog_items WHERE id=?5 AND monitored=1 AND kind='tv')",
                params![meta.to_string(), status, Utc::now().to_rfc3339(), node.id,
                        node.catalog_item_id, node.status.as_str(), node.updated_at.to_rfc3339()]
            ).map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok(count)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::{
        config::{ExternalClientsConfig, MediaConfig},
        EventBus, ImportMode,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use serde_json::json;

    #[tokio::test]
    async fn dated_tv_matches_verified_sibling_and_duplicates_without_changing_ownership(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let bus = EventBus::default();
        let cfg = MediaConfig {
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            tv_root: tmp.path().to_owned(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), bus.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            bus,
        );
        let now = Utc::now();
        let show = |title: &str, meta| CatalogItem {
            id: title.to_owned(),
            kind: MediaKind::Tv,
            title: title.to_owned(),
            root_path: tmp.path().join(title),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            status: "partial".into(),
            metadata_json: meta,
            created_at: now,
            updated_at: now,
        };
        let ru = show("Masha and the Bear (RU)", json!({}));
        let original = show("Masha and the Bear", json!({"tvdb_id":136401}));
        let ms = show("Ms Rachel", json!({"tvdb_id":433067,"tmdb_id":255552}));
        let duplicate = show("Ms Rachel - Songs for Littles", ms.metadata_json.clone());
        let conflict = show("Another show", json!({"tvdb_id":1,"tmdb_id":255552}));
        let owned = |item: &CatalogItem, title: &str| -> Result<MediaFileEntry> {
            let season = item.root_path.join("Season 2020");
            std::fs::create_dir_all(&season)?;
            let path = season.join(format!("s2020.e121701 - {title} [Z0Qu4mje6YE].mp4"));
            std::fs::write(&path, b"dated video")?;
            Ok(MediaFileEntry::discovered(
                &item.id,
                path.clone(),
                &path.metadata()?,
            ))
        };
        let a = owned(
            &ru,
            "Маша и Медведь 💥 Как снег на голову (Серия １９４) Masha and the Bear",
        )?;
        let b = owned(
            &ms,
            "Educational Videos for Toddlers - Farm Animals & Colors",
        )?;
        let teaser = owned(
            &ms,
            "Preview - Educational Videos for Toddlers - Farm Animals & Colors",
        )?;
        db.register_discovered_media(
            &[
                ru,
                original.clone(),
                ms.clone(),
                duplicate.clone(),
                conflict.clone(),
            ],
            vec![a.clone(), b.clone(), teaser],
        )
        .await?;
        let episode = |item: &CatalogItem, title: &str| CatalogNode {
            id: format!("{}-episode", item.id),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(7),
            secondary_index: Some(11),
            title: title.to_owned(),
            monitored: true,
            air_or_release_at: Some("2020-12-17T00:00:00Z".parse().unwrap()),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({"runtime":7}),
            created_at: now,
            updated_at: now,
        };
        let title = "Educational Videos for Toddlers - Farm Animals & Colors";
        let mut wrong_date = episode(&original, "Как снег на голову");
        wrong_date.id = "other-date".into();
        wrong_date.air_or_release_at = Some("2020-12-18T00:00:00Z".parse().unwrap());
        db.upsert_catalog_nodes_batch(&[
            episode(&original, "Как снег на голову"),
            wrong_date,
            episode(&ms, title),
            episode(&duplicate, title),
            episode(&conflict, title),
        ])
        .await?;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 3);
        let nodes = db.list_catalog_nodes_for_kind(MediaKind::Tv).await?;
        let aliases = mgr.dated_tv_aliases(&nodes).await?;
        assert_eq!(aliases.len(), 3);
        assert_eq!(aliases["Masha and the Bear-episode"].id, a.id);
        assert_eq!(aliases["Ms Rachel-episode"].id, b.id);
        assert_eq!(aliases["Ms Rachel - Songs for Littles-episode"].id, b.id);
        assert_eq!(db.list_wanted_missing_tv_nodes().await?.len(), 2);
        assert_eq!(
            mgr.series_detail(&duplicate.id).await?["seasons"][0]["episodes"][0]["file"]
                ["catalog_item_id"],
            ms.id
        );
        assert!(db
            .list_media_files(Some(duplicate.id.clone()))
            .await?
            .is_empty());
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 0);
        std::fs::remove_file(&a.path)?;
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert_eq!(db.list_wanted_missing_tv_nodes().await?.len(), 3);
        Ok(())
    }
}
