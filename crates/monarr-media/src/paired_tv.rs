//! Correct legacy four-episode links made by interpreting both numbers of a
//! two-story release as scene numbers. No file, transfer or revision is owned
//! or published by this repair.
use crate::MediaManager;
use chrono::Utc;
use monarr_arr::domains::sonarr::{SonarrDomain, SonarrEpisodeMeta, SonarrSeriesMeta};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, NodeStatus, Result,
};
use monarr_db::{
    rusqlite::{params, Error},
    video_reservations::VideoReservations,
    MediaFileDetailsRow, MediaFileEntry,
};
use monarr_scoring::{parse_episode_title, ParsedEpisodeInfo};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

fn db_err(e: Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

struct Pair {
    file: MediaFileEntry,
    details: MediaFileDetailsRow,
    targets: Vec<String>,
}

// A release sometimes abbreviates the second story. Accept one omitted
// interior word only when no other title in the season could supply the
// same words. The caller also requires two fully corroborated files.
fn abbreviated_pair(parsed: &ParsedEpisodeInfo, nodes: &[CatalogNode]) -> Option<Vec<String>> {
    let ([season], [first, second]) = (
        parsed.season_numbers.as_slice(),
        parsed.episode_numbers.as_slice(),
    ) else {
        return None;
    };
    let episodes: Vec<_> = nodes
        .iter()
        .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(*season))
        .collect();
    let unique = |number| {
        let mut matches = episodes
            .iter()
            .copied()
            .filter(|n| n.secondary_index == Some(number));
        let n = matches.next()?;
        matches.next().is_none().then_some(n)
    };
    let a = unique(*first)?;
    let b = unique(*second)?;
    let mut pair = [a.clone(), b.clone()];
    let mut result = None;
    for n in episodes {
        let title = SonarrDomain::episode_title_words(&n.title);
        let words: Vec<_> = title.split_whitespace().collect();
        if words.len() < 3 {
            continue;
        }
        // Try the literal title and (for four or more words) its interior omissions.
        for omit in std::iter::once(0).chain((1..words.len() - 1).filter(|_| words.len() >= 4)) {
            pair[1].title = if omit == 0 {
                title.clone()
            } else {
                let mut shortened = words.clone();
                shortened.remove(omit);
                shortened.join(" ")
            };
            if let Some(ids) = SonarrDomain::explicit_episode_ids_with_titles(parsed, &pair) {
                if n.id != b.id || omit == 0 || result.is_some() {
                    return None;
                }
                result = Some(ids);
            }
        }
    }
    result
}

// Reconstruct the old expansion independently of the new resolver. Matching
// only the number of links would also catch legitimate packs and manual edits.
fn plan(
    season_number: i32,
    nodes: &[CatalogNode],
    files: Vec<MediaFileEntry>,
    details: Vec<MediaFileDetailsRow>,
) -> Option<Vec<Pair>> {
    let mut active: HashMap<_, _> = files.into_iter().map(|f| (f.id.clone(), f)).collect();
    let mut pairs = Vec::new();
    let mut old = HashSet::new();
    let mut abbreviated = false;
    let mut new = HashSet::new();
    for row in details.into_iter().filter(|d| d.node_ids.len() == 4) {
        let Some(file) = active.remove(&row.media_file_id) else {
            continue;
        };
        let name = file.path.file_stem()?.to_str()?;
        let parsed = parse_episode_title(name);
        let ([season], [first, second]) = (
            parsed.season_numbers.as_slice(),
            parsed.episode_numbers.as_slice(),
        ) else {
            continue;
        };
        if *season != season_number || *first <= 0 || first.checked_add(1) != Some(*second) {
            continue;
        }
        let mut expanded = Vec::new();
        for number in [first, second] {
            let before = expanded.len();
            expanded.extend(nodes.iter().filter(|n| {
                if n.node_kind != CatalogNodeKind::Episode || n.index_number != Some(*season) {
                    return false;
                }
                let meta = SonarrEpisodeMeta::from_node(n);
                meta.scene_season_number == Some(*season)
                    && meta.scene_episode_number == Some(*number)
            }));
            if expanded.len() != before + 2 {
                expanded.clear();
                break;
            }
        }
        if expanded.len() != 4 || !expanded.iter().all(|n| row.node_ids.contains(&n.id)) {
            continue;
        }
        // The files can point into each other's former ranges. A single
        // ambiguous pair must not leave the rest of the chain half repaired.
        let targets = match SonarrDomain::explicit_episode_ids_with_titles(&parsed, nodes) {
            Some(ids) => ids,
            None if !abbreviated => {
                abbreviated = true;
                abbreviated_pair(&parsed, nodes)?
            }
            None => return None,
        };
        if targets.len() != 2
            || file.source_info_hash.is_some()
            || row
                .scene_name
                .as_ref()
                .is_some_and(|s| !s.eq_ignore_ascii_case(name))
            || expanded.iter().any(|n| {
                !n.monitored
                    || n.status != NodeStatus::Available
                    || !n.domain_meta[crate::dated_tv::KEY].is_null()
                    || n.domain_meta["episode_file_id"].as_str() != Some(file.id.as_str())
                    || !old.insert(n.id.clone())
            })
            || targets.iter().any(|id| !new.insert(id.clone()))
        {
            return None;
        }
        pairs.push(Pair {
            file,
            details: row,
            targets,
        });
    }
    // Never commandeer a node outside the already linked set.
    (!pairs.is_empty() && (!abbreviated || pairs.len() >= 3) && new.is_subset(&old))
        .then_some(pairs)
}

#[cfg(unix)]
fn current(file: &MediaFileEntry) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.path.symlink_metadata().is_ok_and(|m| {
        m.is_file()
            && m.dev() == file.dev
            && m.ino() == file.ino
            && m.len() == file.size_bytes
            && m.len() > 0
    })
}

#[cfg(not(unix))]
fn current(_: &MediaFileEntry) -> bool {
    false
}

impl MediaManager {
    pub(crate) async fn reconcile_paired_tv_files(&self) -> Result<usize> {
        let guard = self.automation_guard(MediaKind::Tv);
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled || cfg.tv_automation_dry_run {
            return Ok(0);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "correct paired episode links")?;
        let Ok(mut last) = self.paired_tv_scan.try_lock() else {
            return Ok(0);
        };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(15 * 60)) {
            return Ok(0);
        }
        *last = Some(Instant::now());
        let canary = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
        let ids = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT DISTINCT c.id,n.index_number FROM media_file_details d
                 JOIN media_files f ON f.id=d.media_file_id
                 JOIN catalog_items c ON c.id=f.catalog_item_id
                 JOIN catalog_nodes n ON n.catalog_item_id=c.id AND n.id=
                    CASE WHEN json_valid(d.node_ids_json) THEN json_extract(d.node_ids_json,'$[0]') END
                 WHERE n.node_kind='episode' AND n.index_number>0 AND c.kind='tv' AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
                   AND f.superseded=0 AND f.source_info_hash IS NULL
                   AND CASE WHEN json_valid(d.node_ids_json) THEN json_array_length(d.node_ids_json) END=4"
            ).map_err(db_err)?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?))
            }).map_err(db_err)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(db_err)
        }).await?;
        let mut count = 0;
        // A conflicting title, missing file or stale row vetoes that season
        // only. Refresh the item and nodes after any prior season committed.
        for (id, season) in ids {
            if !canary.is_empty() && !canary.contains(&id) {
                continue;
            }
            let Some(item) = self.db.get_catalog_item(&id).await? else {
                continue;
            };
            if !SonarrSeriesMeta::from_catalog_item(&item).use_scene_numbering {
                continue;
            }
            let nodes = self.db.list_catalog_nodes(&id).await?;
            let files = self.db.list_media_files(Some(id.clone())).await?;
            let details = self.db.list_media_file_details_for_item(&id).await?;
            let Some(pairs) = plan(season, &nodes, files, details) else {
                continue;
            };
            let file_ids: Vec<_> = pairs.iter().map(|p| p.file.id.clone()).collect();
            let node_ids: Vec<_> = pairs
                .iter()
                .flat_map(|p| p.details.node_ids.clone())
                .collect();
            let _dispatch = self.lock_item_dispatch(&id).await;
            self.verify_automation_guard(guard, &id, &node_ids).await?;
            // Require current verification even for local catalog labels. Never
            // turn a retained badge into a native revision or playback grant.
            let verified = self.db.monarr_verified_files(&file_ids).await?;
            if pairs.iter().any(|p| !p.file.is_monarr_verified(&verified)) {
                continue;
            }
            count += self.publish_pairs(item, nodes, pairs, node_ids).await?;
        }
        Ok(count)
    }

    async fn publish_pairs(
        &self,
        item: CatalogItem,
        mut nodes: Vec<CatalogNode>,
        pairs: Vec<Pair>,
        node_ids: Vec<String>,
    ) -> Result<usize> {
        self.db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let Some(reserved) = VideoReservations::read(&tx, &item.id)?.tv_nodes() else {
                return Ok(0);
            };
            if node_ids.iter().any(|id| reserved.contains(id)) {
                return Ok(0);
            }
            // Each original link must still be exclusive. The comparisons on
            // the original rows below guard against concurrent refresh/import.
            let links: usize = tx.query_row(
                "SELECT count(*) FROM media_files f
                 JOIN media_file_details d ON d.media_file_id=f.id, json_each(d.node_ids_json) j
                 WHERE f.catalog_item_id=?1 AND f.superseded=0 AND j.value IN (SELECT value FROM json_each(?2))",
                params![item.id, json!(node_ids).to_string()], |r| r.get(0)
            ).map_err(db_err)?;
            if links != node_ids.len() {
                return Ok(0);
            }
            let now = Utc::now();
            let mut assigned = HashMap::new();
            for pair in &pairs {
                let f = &pair.file;
                let d = &pair.details;
                if !current(f) || tx.execute(
                    "UPDATE media_file_details SET node_ids_json=?1,updated_at=?2
                     WHERE media_file_id=?3 AND json(node_ids_json)=?4 AND updated_at=?5
                       AND EXISTS (SELECT 1 FROM media_files f WHERE f.id=?3 AND f.catalog_item_id=?6
                         AND f.path=?7 AND f.dev=?8 AND f.ino=?9 AND f.size_bytes=?10
                         AND f.superseded=0 AND f.source_info_hash IS NULL)
                       AND NOT EXISTS (SELECT 1 FROM transfer_file_bindings WHERE media_file_id=?3)",
                    params![json!(pair.targets).to_string(), now.to_rfc3339(), f.id,
                        json!(d.node_ids).to_string(), d.updated_at.to_rfc3339(), item.id,
                        f.path.to_string_lossy(), f.dev as i64, f.ino as i64, f.size_bytes as i64]
                ).map_err(db_err)? != 1 {
                    return Ok(0);
                }
                let cutoff = nodes.iter().filter(|n| d.node_ids.contains(&n.id)).all(|n| n.cutoff_met);
                for id in &pair.targets {
                    assigned.insert(id, (&f.id, cutoff));
                }
            }
            for n in nodes.iter_mut().filter(|n| node_ids.contains(&n.id)) {
                let target = assigned.get(&n.id);
                n.status = if target.is_some() { NodeStatus::Available } else { NodeStatus::Wanted };
                n.cutoff_met = target.is_some_and(|(_, cutoff)| *cutoff);
                if tx.execute(
                    "UPDATE catalog_nodes SET status=?1,cutoff_met=?2,updated_at=?3,
                       domain_meta_json=CASE WHEN ?4 IS NULL THEN json_remove(domain_meta_json,'$.episode_file_id')
                         ELSE json_set(domain_meta_json,'$.episode_file_id',?4) END
                     WHERE id=?5 AND catalog_item_id=?6 AND node_kind='episode' AND monitored=1
                       AND status='available' AND updated_at=?7 AND json_extract(domain_meta_json,'$.episode_file_id')=?8",
                    params![n.status.as_str(), n.cutoff_met, now.to_rfc3339(), target.map(|(id,_)| *id),
                        n.id, item.id, n.updated_at.to_rfc3339(), n.domain_meta["episode_file_id"].as_str()]
                ).map_err(db_err)? != 1 {
                    return Ok(0);
                }
            }
            let status = SonarrDomain::compute_tv_item_status(&nodes, true, now);
            if tx.execute(
                "UPDATE catalog_items SET status=?1,updated_at=?2
                 WHERE id=?3 AND kind='tv' AND monitored=1 AND status=?4 AND updated_at=?5
                   AND NOT EXISTS (SELECT 1 FROM release_reservations
                      WHERE ended_at IS NULL AND attempt_job_id IS NULL AND state IN ('reserved','fetching')
                        AND instr(target_scope_key, ?3 || ':')=1)",
                params![status, now.to_rfc3339(), item.id, item.status, item.updated_at.to_rfc3339()]
            ).map_err(db_err)? != 1 {
                return Ok(0);
            }
            tx.commit().map_err(db_err)?;
            tracing::info!(item_id=%item.id, files=pairs.len(), "Corrected expanded scene episode links");
            Ok(pairs.len())
        }).await
    }
}

#[cfg(all(test, unix))]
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

    #[tokio::test]
    async fn paired_tv_relinks_overlapping_ranges_atomically_and_only_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let bus = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                tv_root: tmp.path().to_owned(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), bus.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            bus,
        );
        let now = Utc::now();
        let show = CatalogItem {
            id: "show".into(),
            kind: MediaKind::Tv,
            title: "Stories".into(),
            root_path: tmp.path().to_owned(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            status: "available".into(),
            metadata_json: json!({"use_scene_numbering":true}),
            created_at: now,
            updated_at: now,
        };
        let mut files = Vec::new();
        let mut details = Vec::new();
        for (index, title) in [
            "S05E01E02.Lights.Sirens.Action.-.Symbies.Slimy.Scheme",
            "S05E03E04.One.Fantastic.Surprise.Party.-.Kitty.Cat.Chaos",
            "S05E05E06.Remote.Controlled.Zola.-.Super.Cat",
        ]
        .iter()
        .enumerate()
        {
            let name = format!("Stories.{title}.DSNP.WEB-DL.AAC2.0.H.264-LAZY");
            let path = tmp.path().join(format!("{name}.mkv"));
            std::fs::write(&path, name.as_bytes())?;
            let file = MediaFileEntry::discovered(&show.id, path.clone(), &path.metadata()?);
            details.push(MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: (1..=4).map(|n| format!("e{}", index * 4 + n)).collect(),
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: Some(name),
                edition: None,
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            });
            files.push(file);
        }
        db.register_discovered_media(std::slice::from_ref(&show), files.clone())
            .await?;
        let mut nodes: Vec<_> = [
            "Lights, Sirens, Action",
            "Symbies Slimy Scheme",
            "One Fantastic Surprise Party",
            "Kitty Cat Chaos",
            "Remote Controlled Zola",
            "Super Cat",
            "Seven",
            "Eight",
            "Nine",
            "Ten",
            "Eleven",
            "Twelve",
        ]
        .iter()
        .enumerate()
        .map(|(i, title)| CatalogNode {
            id: format!("e{}", i + 1),
            catalog_item_id: show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(5),
            secondary_index: Some(i as i32 + 1),
            title: title.to_string(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: i >= 4,
            domain_meta: json!({"scene_season_number":5, "scene_episode_number":i / 2 + 1,
                "episode_file_id":files[i / 4].id}),
            created_at: now,
            updated_at: now,
        })
        .collect();
        db.upsert_catalog_nodes_batch(&nodes).await?;
        db.upsert_media_file_details_batch(&details).await?;

        let targets: Vec<_> = nodes.iter().map(|n| n.id.clone()).collect();
        let pairs = plan(5, &nodes, files.clone(), details.clone()).expect("complete chain");
        let mut abbreviated = nodes.clone();
        abbreviated[1].title = "Symbies Extra Slimy Scheme".into();
        assert!(plan(5, &abbreviated, files.clone(), details.clone()).is_some());
        assert!(plan(5, &abbreviated, files[..2].to_vec(), details.clone()).is_none());
        abbreviated[6].title = "Symbies Slimy Scheme".into();
        assert!(plan(5, &abbreviated, files.clone(), details.clone()).is_none());
        abbreviated[1].title = "Unrelated".into();
        assert!(plan(5, &abbreviated, files.clone(), details.clone()).is_none());
        // A stale last node must roll back all earlier file and node edits.
        nodes[11].updated_at -= chrono::Duration::days(1);
        assert_eq!(
            mgr.publish_pairs(show.clone(), nodes, pairs, targets)
                .await?,
            0
        );
        assert_eq!(
            db.get_media_file_details(&files[0].id)
                .await?
                .unwrap()
                .node_ids
                .len(),
            4
        );
        // A pending reservation for any episode holds the entire chain.
        db.with_conn(|conn| {
            conn.execute(
                r#"INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,
                    release_title,state,created_at,updated_at)
                 VALUES('claim','digest','show','["e10"]','Stories','downloading','','')"#,
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        assert_eq!(mgr.reconcile_paired_tv_files().await?, 0);
        db.with_conn(|conn| {
            conn.execute("DELETE FROM transfer_bindings WHERE id='claim'", [])
                .map_err(db_err)?;
            Ok(())
        })
        .await?;
        *mgr.paired_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_paired_tv_files().await?, 3);
        for (i, f) in files.iter().enumerate() {
            let row = db.get_media_file_details(&f.id).await?.unwrap();
            assert_eq!(
                row.node_ids,
                [format!("e{}", 2 * i + 1), format!("e{}", 2 * i + 2)]
            );
            assert_eq!(row.scene_name, details[i].scene_name);
            assert!(current(f));
        }
        for n in db.list_catalog_nodes(&show.id).await? {
            let i = n.secondary_index.unwrap() as usize - 1;
            if i < 6 {
                assert_eq!(n.status, NodeStatus::Available);
                assert_eq!(n.domain_meta["episode_file_id"], files[i / 2].id);
                assert_eq!(n.cutoff_met, i >= 2);
            } else {
                assert_eq!(n.status, NodeStatus::Wanted);
                assert!(n.domain_meta["episode_file_id"].is_null());
                assert!(!n.cutoff_met);
            }
        }
        assert_eq!(
            db.get_catalog_item(&show.id).await?.unwrap().status,
            "partial"
        );
        *mgr.paired_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_paired_tv_files().await?, 0);
        Ok(())
    }
}
