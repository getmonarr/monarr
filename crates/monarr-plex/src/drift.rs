use monarr_core::{MediaKind, Result};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_DRIFT_BUCKET_LEN: usize = 200;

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
    let catalog = db.list_catalog_items(None).await?;
    let files = db.list_media_files(None).await?;
    let plex_items = db.list_plex_items(None).await?;

    let mut files_by_cat: HashSet<String> = HashSet::new();
    let mut sample_dir_by_cat: HashMap<String, String> = HashMap::new();
    for f in &files {
        files_by_cat.insert(f.catalog_item_id.clone());
        sample_dir_by_cat
            .entry(f.catalog_item_id.clone())
            .or_insert_with(|| {
                f.path
                    .parent()
                    .unwrap_or(&f.path)
                    .to_string_lossy()
                    .to_string()
            });
    }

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
        let has_on_disk = item.status == "available" || files_by_cat.contains(&item.id);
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

    let stale_indices: HashSet<usize> = tokio::task::spawn_blocking(move || {
        let mut stale = HashSet::new();
        for (idx, p_str) in paths_to_check {
            let p = Path::new(&p_str);
            // Only flag stale if an ancestor volume/root exists on this host (avoids false positives
            // when Monarr and Plex mount paths differently or root isn't locally mounted).
            let parent_mounted = p
                .ancestors()
                .nth(2)
                .is_some_and(Path::exists);
            if parent_mounted && !p.exists() {
                stale.insert(idx);
            }
        }
        stale
    })
    .await
    .unwrap_or_default();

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
