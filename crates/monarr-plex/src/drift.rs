use monarr_core::{MediaKind, Result};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_DRIFT_BUCKET_LEN: usize = 200;
const DRIFT_MOUNT_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

fn mount_anchor(p: &Path, section_roots: &[PathBuf]) -> Option<PathBuf> {
    if !p.is_absolute() {
        return None;
    }
    if let Some(root) = section_roots.iter().find(|r| p.starts_with(r.as_path())) {
        return Some(root.clone());
    }
    let normal_parts: Vec<_> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if normal_parts.len() < 2 {
        return None;
    }
    let depth = match normal_parts[0].to_string_lossy().as_ref() {
        "mnt" | "media" | "volumes" | "Volumes" | "share" | "srv" if normal_parts.len() >= 3 => 2,
        "var"
            if normal_parts.len() >= 3
                && normal_parts[1]
                    .to_string_lossy()
                    .eq_ignore_ascii_case("folders") =>
        {
            2
        }
        _ => 1,
    };
    let mut anchor = PathBuf::from("/");
    for part in normal_parts.iter().take(depth) {
        anchor.push(part);
    }
    if anchor == Path::new("/") {
        return None;
    }
    Some(anchor)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftMissingInPlexItem {
    pub catalog_item_id: String,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub scan_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftPlexEntry {
    pub rating_key: String,
    pub section_key: String,
    pub item_type: String,
    pub title: String,
    pub year: Option<u16>,
    pub catalog_item_id: Option<String>,
    pub match_confidence: Option<String>,
    pub file_path: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexDriftCounts {
    pub missing_in_plex: usize,
    pub unmatched_in_plex: usize,
    pub plex_only: usize,
    pub stale_in_plex: usize,
    pub total_matched: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexDriftReport {
    pub counts: PlexDriftCounts,
    pub missing_in_plex: Vec<DriftMissingInPlexItem>,
    pub unmatched_in_plex: Vec<DriftPlexEntry>,
    pub plex_only: Vec<DriftPlexEntry>,
    pub stale_in_plex: Vec<DriftPlexEntry>,
}

pub async fn audit_drift(db: &Database) -> Result<PlexDriftReport> {
    let catalog = db.list_catalog_drift_summaries().await?;
    let sample_dir_by_cat = db.list_active_media_sample_dirs().await?;
    let plex_items = db.list_plex_items(None).await?;
    let sections = db.list_plex_sections().await.unwrap_or_default();
    let mut section_roots: Vec<PathBuf> = sections
        .into_iter()
        .flat_map(|s| s.locations)
        .filter_map(|loc| {
            let trimmed = loc.trim();
            if trimmed.is_empty() {
                return None;
            }
            let pb = PathBuf::from(trimmed);
            if !pb.is_absolute() || pb.components().count() < 2 {
                return None;
            }
            Some(pb)
        })
        .collect();
    section_roots.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    section_roots.dedup();

    let mut plex_by_cat: HashSet<String> = HashSet::new();
    for p in &plex_items {
        if let Some(ref cid) = p.catalog_item_id {
            plex_by_cat.insert(cid.clone());
        }
    }

    let mut report = PlexDriftReport::default();

    // 1. Available in Monarr (TV/Movie with files or status=available) but absent in Plex
    for item in &catalog {
        if !matches!(item.kind, MediaKind::Tv | MediaKind::Movie) {
            continue;
        }
        let has_on_disk = item.status == "available" || sample_dir_by_cat.contains_key(&item.id);
        if !has_on_disk {
            continue;
        }
        if plex_by_cat.contains(&item.id) {
            report.counts.total_matched += 1;
            continue;
        }
        report.counts.missing_in_plex += 1;
        if report.missing_in_plex.len() < MAX_DRIFT_BUCKET_LEN {
            let scan_path = sample_dir_by_cat
                .get(&item.id)
                .cloned()
                .unwrap_or_else(|| item.root_path.to_string_lossy().to_string());
            report.missing_in_plex.push(DriftMissingInPlexItem {
                catalog_item_id: item.id.clone(),
                kind: item.kind,
                title: item.title.clone(),
                year: item.year,
                scan_path,
            });
        }
    }

    // Collect non-empty file paths from Plex items for a single bounded blocking existence check.
    let paths_to_check: Vec<(usize, String)> = plex_items
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            p.file_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| (i, s.to_string()))
        })
        .collect();

    let stale_task = tokio::task::spawn_blocking(move || {
        let mut stale = HashSet::new();
        let mut mount_cache: HashMap<PathBuf, bool> = HashMap::new();
        for (idx, p_str) in paths_to_check {
            let p = Path::new(&p_str);
            // Check mapped non-root section roots (or volume mount anchor) instead of
            // `ancestors().nth(2)` so depth-2 remote paths never collapse to `/` and
            // deleted TV show folders under a mounted root are still detected.
            let Some(anchor) = mount_anchor(p, &section_roots) else {
                continue;
            };
            let parent_mounted = if let Some(&cached) = mount_cache.get(&anchor) {
                cached
            } else {
                let exists = anchor.exists();
                mount_cache.insert(anchor, exists);
                exists
            };
            if parent_mounted && !p.exists() {
                stale.insert(idx);
            }
        }
        stale
    });
    let stale_indices: HashSet<usize> = match tokio::time::timeout(
        DRIFT_MOUNT_CHECK_TIMEOUT,
        stale_task,
    )
    .await
    {
        Ok(Ok(set)) => set,
        Ok(Err(_)) => HashSet::new(),
        Err(_) => {
            tracing::warn!(
                    timeout_secs = DRIFT_MOUNT_CHECK_TIMEOUT.as_secs(),
                    "plex drift filesystem check timed out (possible hung mount); skipping stale_in_plex"
                );
            HashSet::new()
        }
    };

    for (idx, p) in plex_items.iter().enumerate() {
        let has_local_agent = p.guids.is_empty()
            || p.guids
                .iter()
                .all(|g| g.starts_with("local://") || g.starts_with("com.plexapp.agents.none"));
        if has_local_agent || p.match_confidence.as_deref() == Some("fuzzy") {
            report.counts.unmatched_in_plex += 1;
            if report.unmatched_in_plex.len() < MAX_DRIFT_BUCKET_LEN {
                report.unmatched_in_plex.push(DriftPlexEntry {
                    rating_key: p.rating_key.clone(),
                    section_key: p.section_key.clone(),
                    item_type: p.item_type.clone(),
                    title: p.title.clone(),
                    year: p.year,
                    catalog_item_id: p.catalog_item_id.clone(),
                    match_confidence: p.match_confidence.clone(),
                    file_path: p.file_path.clone(),
                    reason: if has_local_agent {
                        "Plex local/none agent (no external TVDB/TMDB/IMDB GUID)".to_string()
                    } else {
                        "Fuzzy title/year match only".to_string()
                    },
                });
            }
        }

        if p.catalog_item_id.is_none() {
            report.counts.plex_only += 1;
            if report.plex_only.len() < MAX_DRIFT_BUCKET_LEN {
                report.plex_only.push(DriftPlexEntry {
                    rating_key: p.rating_key.clone(),
                    section_key: p.section_key.clone(),
                    item_type: p.item_type.clone(),
                    title: p.title.clone(),
                    year: p.year,
                    catalog_item_id: None,
                    match_confidence: None,
                    file_path: p.file_path.clone(),
                    reason: "Present in Plex library, untracked in Monarr".to_string(),
                });
            }
        }

        if stale_indices.contains(&idx) {
            report.counts.stale_in_plex += 1;
            if report.stale_in_plex.len() < MAX_DRIFT_BUCKET_LEN {
                report.stale_in_plex.push(DriftPlexEntry {
                    rating_key: p.rating_key.clone(),
                    section_key: p.section_key.clone(),
                    item_type: p.item_type.clone(),
                    title: p.title.clone(),
                    year: p.year,
                    catalog_item_id: p.catalog_item_id.clone(),
                    match_confidence: p.match_confidence.clone(),
                    file_path: p.file_path.clone(),
                    reason: "File missing on disk at mapped path".to_string(),
                });
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{CatalogItem, CatalogNodeKind, MonarrError, NodeStatus};
    use monarr_db::plex::PlexItemRow;
    use monarr_db::rusqlite::params;
    use serde_json::json;
    use tempfile::tempdir;

    #[allow(clippy::too_many_arguments)]
    fn plex_row(
        rating_key: &str,
        item_type: &str,
        title: &str,
        catalog_item_id: Option<&str>,
        catalog_node_id: Option<&str>,
        match_confidence: Option<&str>,
        file_path: Option<String>,
        guids: Vec<&str>,
    ) -> PlexItemRow {
        PlexItemRow {
            rating_key: rating_key.to_string(),
            section_key: "1".to_string(),
            item_type: item_type.to_string(),
            parent_rating_key: None,
            title: title.to_string(),
            year: Some(2024),
            catalog_item_id: catalog_item_id.map(str::to_string),
            catalog_node_id: catalog_node_id.map(str::to_string),
            match_confidence: match_confidence.map(str::to_string),
            file_path,
            guids: guids.into_iter().map(str::to_string).collect(),
            thumb_path: None,
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: None,
            updated_at: Utc::now(),
        }
    }

    async fn seed_ordinary_baseline(db: &Database, media_dir: &Path) {
        let now = Utc::now();
        let present_file = media_dir.join("present.mkv");
        std::fs::write(&present_file, b"ok").unwrap();
        let missing_ctrl_file = media_dir.join("missing-ordinary.mkv");

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:100".to_string(),
            kind: MediaKind::Movie,
            title: "Ordinary Matched Movie".to_string(),
            year: Some(2024),
            external_id: Some("tmdb:100".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: media_dir.join("Ordinary Matched Movie (2024)"),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": 100 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:101".to_string(),
            kind: MediaKind::Tv,
            title: "Ordinary Missing Show".to_string(),
            year: Some(2024),
            external_id: Some("tvdb:101".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: media_dir.join("Ordinary Missing Show"),
            status: "available".to_string(),
            metadata_json: json!({ "tvdb_id": 101 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let present_str = present_file.to_string_lossy().to_string();
        let missing_ctrl_str = missing_ctrl_file.to_string_lossy().to_string();

        db.upsert_plex_items_batch(&[
            plex_row(
                "rk-match-1",
                "movie",
                "Ordinary Matched Movie",
                Some("radarr:100"),
                None,
                Some("exact_guid"),
                Some(present_str.clone()),
                vec!["tmdb://100"],
            ),
            plex_row(
                "rk-match-dup",
                "movie",
                "Ordinary Matched Movie",
                Some("radarr:100"),
                None,
                Some("exact_guid"),
                Some(present_str),
                vec!["tmdb://100"],
            ),
            plex_row(
                "rk-unlinked-ctrl",
                "movie",
                "Ordinary Unlinked Control",
                None,
                None,
                None,
                Some(missing_ctrl_str),
                vec![],
            ),
        ])
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn plex_drift_restricted_audit_drift_identical_with_padded_hidden_legacy_links_and_node_only(
    ) {
        let dir = tempdir().unwrap();
        let media_dir = dir.path().join("movies");
        std::fs::create_dir_all(&media_dir).unwrap();

        let db_absent = Database::open_in_memory().unwrap();
        seed_ordinary_baseline(&db_absent, &media_dir).await;

        let db_padded = Database::open_in_memory().unwrap();
        seed_ordinary_baseline(&db_padded, &media_dir).await;

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        db_padded
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "INSERT INTO catalog_items (
                            id, kind, title, year, external_id, monitored, quality_profile,
                            root_path, status, metadata_json, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (id, kind, title) in [
                    ("whisparr:200", "adult", "Hidden Legacy Adult"),
                    ("whisparr:201", "\t XxX \u{00A0}", "Hidden Legacy Padded"),
                ] {
                    stmt.execute(params![
                        id,
                        kind,
                        title,
                        2024i64,
                        None::<String>,
                        1i64,
                        "default",
                        format!("/data/{id}"),
                        "available",
                        "{}",
                        &now_str,
                        &now_str,
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                let node_inserted = conn
                    .execute(
                        "INSERT INTO catalog_nodes (
                            id, catalog_item_id, parent_node_id, node_kind, index_number,
                            secondary_index, title, monitored, air_or_release_at, status,
                            cutoff_met, domain_meta_json, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                        params![
                            "node-adult-1",
                            "whisparr:200",
                            None::<String>,
                            CatalogNodeKind::Episode.as_str(),
                            1i64,
                            1i64,
                            "Hidden Legacy Node",
                            1i64,
                            &now_str,
                            NodeStatus::Available.as_str(),
                            0i64,
                            "{}",
                            &now_str,
                            &now_str,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                assert_eq!(node_inserted, 1);
                Ok(())
            })
            .await
            .unwrap();

        db_padded
            .upsert_plex_items_batch(&[
                plex_row(
                    "rk-hidden-item-1",
                    "movie",
                    "Hidden Legacy Adult",
                    Some("whisparr:200"),
                    None,
                    Some("fuzzy"),
                    Some(
                        media_dir
                            .join("missing-hidden-1.mkv")
                            .to_string_lossy()
                            .to_string(),
                    ),
                    vec![],
                ),
                plex_row(
                    "rk-hidden-item-dup",
                    "movie",
                    "Hidden Legacy Adult Dup",
                    Some("whisparr:200"),
                    None,
                    None,
                    Some(
                        media_dir
                            .join("missing-hidden-2.mkv")
                            .to_string_lossy()
                            .to_string(),
                    ),
                    vec!["local://hidden"],
                ),
                plex_row(
                    "rk-hidden-padded-kind",
                    "movie",
                    "Hidden Legacy Padded",
                    Some("whisparr:201"),
                    None,
                    None,
                    Some(
                        media_dir
                            .join("missing-hidden-3.mkv")
                            .to_string_lossy()
                            .to_string(),
                    ),
                    vec![],
                ),
                plex_row(
                    "rk-hidden-node-only",
                    "episode",
                    "Hidden Legacy Node Only",
                    None,
                    Some("node-adult-1"),
                    None,
                    Some(
                        media_dir
                            .join("missing-hidden-node.mkv")
                            .to_string_lossy()
                            .to_string(),
                    ),
                    vec![],
                ),
            ])
            .await
            .unwrap();

        let report_absent = audit_drift(&db_absent).await.unwrap();
        let report_padded = audit_drift(&db_padded).await.unwrap();

        assert_eq!(report_absent.counts.total_matched, 1);
        assert_eq!(report_absent.counts.missing_in_plex, 1);
        assert_eq!(report_absent.counts.plex_only, 1);
        assert_eq!(report_absent.counts.unmatched_in_plex, 1);
        assert_eq!(report_absent.counts.stale_in_plex, 1);

        assert_eq!(report_absent.missing_in_plex.len(), 1);
        assert_eq!(
            report_absent.missing_in_plex[0].catalog_item_id,
            "sonarr:101"
        );
        assert_eq!(report_absent.plex_only.len(), 1);
        assert_eq!(report_absent.plex_only[0].rating_key, "rk-unlinked-ctrl");
        assert_eq!(report_absent.unmatched_in_plex.len(), 1);
        assert_eq!(
            report_absent.unmatched_in_plex[0].rating_key,
            "rk-unlinked-ctrl"
        );
        assert_eq!(report_absent.stale_in_plex.len(), 1);
        assert_eq!(
            report_absent.stale_in_plex[0].rating_key,
            "rk-unlinked-ctrl"
        );

        assert_eq!(
            serde_json::to_value(&report_padded).unwrap(),
            serde_json::to_value(&report_absent).unwrap()
        );
    }

    #[tokio::test]
    async fn drift_mount_anchor_handles_depth2_remote_and_deleted_tv_show_folder() {
        let dir = tempdir().unwrap();
        let mounted_tv = dir.path().join("mounted_tv");
        std::fs::create_dir_all(&mounted_tv).unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        db.upsert_plex_sections_batch(&[monarr_db::plex::PlexSectionRow {
            section_key: "2".into(),
            title: "TV".into(),
            section_type: "show".into(),
            uuid: Some("uuid-tv".into()),
            locations: vec![mounted_tv.to_string_lossy().into_owned()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();

        let deleted_ep = mounted_tv
            .join("DeletedShow")
            .join("Season 01")
            .join("Ep1.mkv");
        db.upsert_plex_items_batch(&[
            plex_row(
                "rk-remote-depth2",
                "movie",
                "Unmounted Film",
                None,
                None,
                None,
                Some("/definitely_unmounted_plx11/Film.mkv".into()),
                vec!["tmdb://1"],
            ),
            plex_row(
                "rk-deleted-show",
                "episode",
                "Deleted Episode",
                None,
                None,
                None,
                Some(deleted_ep.to_string_lossy().into_owned()),
                vec!["tvdb://2"],
            ),
        ])
        .await
        .unwrap();

        let report = audit_drift(&db).await.unwrap();
        assert_eq!(report.counts.stale_in_plex, 1);
        assert_eq!(report.stale_in_plex[0].rating_key, "rk-deleted-show");
    }
}
