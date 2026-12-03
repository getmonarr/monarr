use crate::client::{PlexClient, PlexMediaItem};
use crate::scanner::PathMapper;
use chrono::Utc;
use monarr_core::{CatalogItem, ExternalIdScheme, MediaKind, Result};
use monarr_db::horizon::normalize_title_key;
use monarr_db::plex::{PlexItemRow, PlexSectionRow};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const SYNC_PAGE_SIZE: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexSyncReport {
    pub sections_synced: usize,
    pub items_synced: usize,
    pub matched_exact_guid: usize,
    pub matched_path: usize,
    pub matched_fuzzy: usize,
    pub unmatched_in_plex: usize,
    pub pruned_stale: usize,
    pub synced_at: String,
}

type TitleKindMap = HashMap<(String, String), Vec<(Option<u16>, String)>>;

struct MatchIndex {
    by_ext_id: HashMap<(String, String), String>,
    by_path: HashMap<String, String>,
    by_title_kind: TitleKindMap,
    kind_by_cat: HashMap<String, MediaKind>,
}

impl MatchIndex {
    async fn build(db: &Database, mapper: &PathMapper) -> Result<Self> {
        let catalog = db.list_catalog_items(None).await?;
        let ext_ids = db.list_all_external_ids().await?;
        let files = db.list_media_files(None).await?;

        let mut by_ext_id = HashMap::new();
        let mut by_path = HashMap::new();
        let mut by_title_kind: TitleKindMap = HashMap::new();
        let mut kind_by_cat = HashMap::new();

        for item in &catalog {
            kind_by_cat.insert(item.id.clone(), item.kind);
            if let Some(ref ext) = item.external_id {
                if let Some((scheme, val)) = parse_guid_pair(ext) {
                    by_ext_id
                        .entry((scheme, val))
                        .or_insert_with(|| item.id.clone());
                } else if ext.starts_with("tt") {
                    by_ext_id
                        .entry(("imdb".to_string(), ext.to_ascii_lowercase()))
                        .or_insert_with(|| item.id.clone());
                }
            }
            for key in ["tvdb_id", "tmdb_id", "imdb_id"] {
                if let Some(v) = item.metadata_json.get(key) {
                    let s = match key {
                        "tvdb_id" => v.as_u64().map(|n| ("tvdb".to_string(), n.to_string())),
                        "tmdb_id" => v.as_u64().map(|n| ("tmdb".to_string(), n.to_string())),
                        "imdb_id" => v
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(|s| ("imdb".to_string(), s.to_ascii_lowercase())),
                        _ => None,
                    };
                    if let Some(pair) = s {
                        by_ext_id.entry(pair).or_insert_with(|| item.id.clone());
                    }
                }
            }
            let root_str = item.root_path.to_string_lossy();
            if !root_str.is_empty() {
                let norm = normalize_fs_path(&root_str);
                if !norm.is_empty() {
                    by_path.entry(norm.clone()).or_insert_with(|| item.id.clone());
                }
                let mapped = normalize_fs_path(&mapper.map_to_plex(&item.root_path));
                if !mapped.is_empty() {
                    by_path.entry(mapped).or_insert_with(|| item.id.clone());
                }
            }
            let norm_t = normalize_title_key(&item.title);
            if !norm_t.is_empty() {
                let k_str = match item.kind {
                    MediaKind::Movie | MediaKind::Adult => "movie",
                    MediaKind::Tv | MediaKind::ChannelFeed => "show",
                    _ => item.kind.as_str(),
                };
                by_title_kind
                    .entry((norm_t, k_str.to_string()))
                    .or_default()
                    .push((item.year, item.id.clone()));
            }
        }

        for er in ext_ids {
            let scheme = match er.scheme {
                ExternalIdScheme::Imdb => "imdb",
                ExternalIdScheme::Tmdb => "tmdb",
                ExternalIdScheme::Tvdb => "tvdb",
                ExternalIdScheme::TvMaze => "tvmaze",
                _ => continue,
            };
            by_ext_id
                .entry((scheme.to_string(), er.value.to_ascii_lowercase()))
                .or_insert(er.catalog_item_id);
        }

        for f in files {
            let p_str = f.path.to_string_lossy();
            if !p_str.is_empty() {
                by_path
                    .entry(normalize_fs_path(&p_str))
                    .or_insert_with(|| f.catalog_item_id.clone());
                let mapped = normalize_fs_path(&mapper.map_to_plex(&f.path));
                if !mapped.is_empty() {
                    by_path
                        .entry(mapped)
                        .or_insert_with(|| f.catalog_item_id.clone());
                }
            }
        }

        Ok(Self {
            by_ext_id,
            by_path,
            by_title_kind,
            kind_by_cat,
        })
    }

    fn match_item(
        &self,
        item: &PlexMediaItem,
        mapper: &PathMapper,
    ) -> (Option<String>, Option<String>) {
        // 1. Exact External ID match (tvdb://, tmdb://, imdb://)
        for g in &item.guids {
            if let Some((scheme, val)) = parse_guid_pair(g) {
                if let Some(cat_id) = self.by_ext_id.get(&(scheme, val)) {
                    if self.kind_compatible(cat_id, &item.item_type) {
                        return (Some(cat_id.clone()), Some("exact_guid".to_string()));
                    }
                }
            }
        }

        // 2. Canonical mapped path match (exact file or enclosing show/movie directory)
        for fp in &item.file_paths {
            let mapped = normalize_fs_path(&mapper.map_to_monarr(fp));
            if let Some(cat_id) = self.by_path.get(&mapped) {
                return (Some(cat_id.clone()), Some("path".to_string()));
            }
            let raw = normalize_fs_path(fp);
            if let Some(cat_id) = self.by_path.get(&raw) {
                return (Some(cat_id.clone()), Some("path".to_string()));
            }
            // Check parent directory (useful for movie files inside `Movie (Year)/file.mkv`)
            if let Some(parent) = std::path::Path::new(&mapped).parent() {
                let p_norm = normalize_fs_path(&parent.to_string_lossy());
                if let Some(cat_id) = self.by_path.get(&p_norm) {
                    return (Some(cat_id.clone()), Some("path".to_string()));
                }
            }
        }

        // 3. Normalized title + year fallback (±1 yr tolerance)
        let norm_t = normalize_title_key(&item.title);
        if !norm_t.is_empty() {
            let k_str = if item.item_type == "movie" {
                "movie"
            } else {
                "show"
            };
            if let Some(candidates) = self.by_title_kind.get(&(norm_t, k_str.to_string())) {
                if let Some(py) = item.year {
                    if let Some((_, cat_id)) = candidates
                        .iter()
                        .find(|(cy, _)| cy.is_none_or(|y| y.abs_diff(py) <= 1))
                    {
                        return (Some(cat_id.clone()), Some("fuzzy".to_string()));
                    }
                } else if candidates.len() == 1 {
                    return (Some(candidates[0].1.clone()), Some("fuzzy".to_string()));
                }
            }
        }

        (None, None)
    }

    fn kind_compatible(&self, cat_id: &str, plex_type: &str) -> bool {
        match self.kind_by_cat.get(cat_id) {
            Some(MediaKind::Movie) | Some(MediaKind::Adult) => plex_type == "movie",
            Some(MediaKind::Tv) | Some(MediaKind::ChannelFeed) => {
                matches!(plex_type, "show" | "season" | "episode")
            }
            _ => true,
        }
    }
}

pub fn parse_guid_pair(raw: &str) -> Option<(String, String)> {
    let lower = raw.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("tvdb://") {
        let id = rest.split(['?', '/']).next()?.trim();
        if !id.is_empty() {
            return Some(("tvdb".to_string(), id.to_string()));
        }
    }
    if let Some(rest) = lower.strip_prefix("tmdb://") {
        let id = rest.split(['?', '/']).next()?.trim();
        if !id.is_empty() {
            return Some(("tmdb".to_string(), id.to_string()));
        }
    }
    if let Some(rest) = lower.strip_prefix("imdb://") {
        let id = rest.split(['?', '/']).next()?.trim();
        if !id.is_empty() {
            return Some(("imdb".to_string(), id.to_string()));
        }
    }
    if let Some(rest) = lower.strip_prefix("tvdb:") {
        return Some(("tvdb".to_string(), rest.trim().to_string()));
    }
    if let Some(rest) = lower.strip_prefix("tmdb:") {
        return Some(("tmdb".to_string(), rest.trim().to_string()));
    }
    if lower.starts_with("tt") && lower[2..].chars().all(|c| c.is_ascii_digit()) {
        return Some(("imdb".to_string(), lower));
    }
    None
}

fn normalize_fs_path(p: &str) -> String {
    p.trim().trim_end_matches(['/', '\\']).to_string()
}

pub fn extract_item_year_map(items: &[CatalogItem]) -> HashMap<String, Option<u16>> {
    items.iter().map(|c| (c.id.clone(), c.year)).collect()
}

pub async fn sync_library(
    client: &PlexClient,
    db: &Database,
    mapper: &PathMapper,
    configured_sections: &[u32],
) -> Result<PlexSyncReport> {
    let sections = client.sections().await?;
    let now = Utc::now();
    let idx = MatchIndex::build(db, mapper).await?;

    let mut report = PlexSyncReport {
        synced_at: now.to_rfc3339(),
        ..Default::default()
    };

    let mut sec_rows = Vec::new();
    for sec in &sections {
        if !matches!(sec.section_type.as_str(), "movie" | "show") {
            continue;
        }
        if !configured_sections.is_empty()
            && !sec
                .key
                .parse::<u32>()
                .is_ok_and(|k| configured_sections.contains(&k))
        {
            continue;
        }

        let mut start = 0usize;
        let mut keep_keys = HashSet::new();
        let mut section_total = 0i64;

        loop {
            let page = client
                .section_items_page(&sec.key, start, SYNC_PAGE_SIZE)
                .await?;
            if page.total_size > 0 {
                section_total = page.total_size as i64;
            }
            if page.items.is_empty() {
                break;
            }
            let page_len = page.items.len();
            let mut db_rows = Vec::with_capacity(page_len);
            for it in &page.items {
                keep_keys.insert(it.rating_key.clone());
                let (cat_id, conf) = idx.match_item(it, mapper);
                match conf.as_deref() {
                    Some("exact_guid") => report.matched_exact_guid += 1,
                    Some("path") => report.matched_path += 1,
                    Some("fuzzy") => report.matched_fuzzy += 1,
                    _ => report.unmatched_in_plex += 1,
                }
                let mapped_file_path = it
                    .file_paths
                    .first()
                    .map(|fp| mapper.map_to_monarr(fp));
                db_rows.push(PlexItemRow {
                    rating_key: it.rating_key.clone(),
                    section_key: sec.key.clone(),
                    item_type: it.item_type.clone(),
                    parent_rating_key: it.parent_rating_key.clone(),
                    title: it.title.clone(),
                    year: it.year,
                    catalog_item_id: cat_id,
                    catalog_node_id: None,
                    match_confidence: conf,
                    file_path: mapped_file_path,
                    guids: it.guids.clone(),
                    thumb_path: it.thumb_path.clone(),
                    art_path: it.art_path.clone(),
                    view_count: it.view_count,
                    last_viewed_at: it.last_viewed_at,
                    added_at: it.added_at,
                    updated_at: now,
                });
                report.items_synced += 1;
            }

            db.upsert_plex_items_batch(&db_rows).await?;
            start += page_len;
            if page_len < SYNC_PAGE_SIZE || (page.total_size > 0 && start >= page.total_size) {
                break;
            }
        }

        report.pruned_stale += db
            .prune_stale_plex_items_in_section(&sec.key, &keep_keys)
            .await?;

        if section_total == 0 {
            section_total = keep_keys.len() as i64;
        }
        sec_rows.push(PlexSectionRow {
            section_key: sec.key.clone(),
            title: sec.title.clone(),
            section_type: sec.section_type.clone(),
            uuid: sec.uuid.clone(),
            locations: sec.locations.clone(),
            item_count: section_total,
            last_synced_at: now,
        });
        report.sections_synced += 1;
    }

    db.upsert_plex_sections_batch(&sec_rows).await?;
    Ok(report)
}
