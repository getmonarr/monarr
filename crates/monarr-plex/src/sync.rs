use crate::client::{PlexClient, PlexMediaItem, PLEX_MAX_PAGES};
use crate::scanner::PathMapper;
use chrono::Utc;
use monarr_core::{CatalogItem, ExternalIdScheme, MediaKind, MonarrError, Result};
use monarr_db::horizon::normalize_title_key;
use monarr_db::plex::{PlexItemRow, PlexSectionRow};
use monarr_db::rusqlite::{params, TransactionBehavior};
use monarr_db::Database;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use url::Url;

mod verified;

const SYNC_PAGE_SIZE: usize = 200;
const KV_ACTIVE_SERVER_SCOPE: &str = "plex.active_server_scope.v1";
const KV_SERVER_SNAPSHOT_PREFIX: &str = "plex.sync_snapshot.v1.";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexSyncReport {
    pub sections_synced: usize,
    pub items_synced: usize,
    pub matched_exact_guid: usize,
    pub matched_path: usize,
    pub matched_fuzzy: usize,
    #[serde(default)]
    pub matched_manual: usize,
    pub unmatched_in_plex: usize,
    pub pruned_stale: usize,
    pub synced_at: String,
    #[serde(default)]
    pub truncated_sections: usize,
    #[serde(default)]
    pub complete: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SectionSnapshot {
    section_key: String,
    uuid: Option<String>,
    item_count: usize,
    rating_keys: Vec<String>,
    last_complete_sync_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ServerLibrarySnapshot {
    server_scope: String,
    origin: String,
    updated_at: String,
    #[serde(default)]
    sections: BTreeMap<String, SectionSnapshot>,
}

fn normalized_origin(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw.trim()) {
        let scheme = parsed.scheme();
        let host = parsed.host_str().unwrap_or("");
        let path = parsed.path().trim_end_matches('/');
        return match parsed.port_or_known_default() {
            Some(port) => format!("{scheme}://{host}:{port}{path}"),
            None => format!("{scheme}://{host}{path}"),
        };
    }
    raw.trim().trim_end_matches('/').to_string()
}

async fn resolve_server_scope(client: &PlexClient) -> Result<String> {
    match client.identity().await {
        Ok(id) if !id.machine_identifier.trim().is_empty() => {
            Ok(format!("machine:{}", id.machine_identifier.trim()))
        }
        Ok(_) | Err(MonarrError::NotFound(_) | MonarrError::Parse(_)) => {
            Ok(format!("origin:{}", normalized_origin(client.base_url())))
        }
        Err(e) => Err(e),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(sum.as_ref().len() * 2);
    for b in sum.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn snapshot_kv_key(server_fp: &str) -> String {
    format!("{KV_SERVER_SNAPSHOT_PREFIX}{server_fp}")
}

type TitleKindMap = HashMap<(String, String), Vec<(Option<u16>, String)>>;

struct MatchIndex {
    by_ext_id: HashMap<(String, String), String>,
    by_path: HashMap<String, String>,
    section_roots: HashSet<String>,
    by_title_kind: TitleKindMap,
    kind_by_cat: HashMap<String, MediaKind>,
}

impl MatchIndex {
    #[cfg(test)]
    async fn build(db: &Database, mapper: &PathMapper) -> Result<Self> {
        Self::build_with_section_roots(db, mapper, &[]).await
    }

    async fn build_with_section_roots(
        db: &Database,
        mapper: &PathMapper,
        section_roots_in: &[String],
    ) -> Result<Self> {
        let catalog = db.list_catalog_items(None).await?;
        let ext_ids = db.list_all_external_ids().await?;
        let files = db.list_media_files(None).await?;

        let mut section_roots: HashSet<String> = HashSet::new();
        for sr in section_roots_in {
            let norm = normalize_fs_path(sr);
            if !norm.is_empty() {
                section_roots.insert(norm.clone());
                let mapped = normalize_fs_path(&mapper.map_to_monarr(&norm));
                if !mapped.is_empty() {
                    section_roots.insert(mapped);
                }
            }
        }
        let mut excluded_roots: HashSet<String> = HashSet::new();
        let mut root_counts: HashMap<String, usize> = HashMap::new();
        for item in &catalog {
            if item.kind.is_restricted() {
                continue;
            }
            let root_str = item.root_path.to_string_lossy();
            if !root_str.is_empty() {
                let norm = normalize_fs_path(&root_str);
                if !norm.is_empty() {
                    *root_counts.entry(norm).or_insert(0) += 1;
                }
                let mapped = normalize_fs_path(&mapper.map_to_plex(&item.root_path));
                if !mapped.is_empty() {
                    *root_counts.entry(mapped).or_insert(0) += 1;
                }
            }
        }
        for (path, count) in root_counts {
            if count > 1 || path == "/" {
                excluded_roots.insert(path);
            }
        }

        let mut by_ext_id = HashMap::new();
        let mut by_path = HashMap::new();
        let mut by_title_kind: TitleKindMap = HashMap::new();
        let mut kind_by_cat = HashMap::new();

        for item in &catalog {
            if item.kind.is_restricted() {
                continue;
            }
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
                        "tvdb_id" => v
                            .as_u64()
                            .map(|n| ("tvdb".to_string(), n.to_string()))
                            .or_else(|| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(|s| ("tvdb".to_string(), s.to_string()))
                            }),
                        "tmdb_id" => v
                            .as_u64()
                            .map(|n| ("tmdb".to_string(), n.to_string()))
                            .or_else(|| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(|s| ("tmdb".to_string(), s.to_string()))
                            }),
                        "imdb_id" => v
                            .as_str()
                            .map(str::trim)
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
                if !norm.is_empty() && !excluded_roots.contains(&norm) {
                    by_path
                        .entry(norm.clone())
                        .or_insert_with(|| item.id.clone());
                }
                let mapped = normalize_fs_path(&mapper.map_to_plex(&item.root_path));
                if !mapped.is_empty() && !excluded_roots.contains(&mapped) {
                    by_path.entry(mapped).or_insert_with(|| item.id.clone());
                }
            }
            let norm_t = normalize_title_key(&item.title);
            if !norm_t.is_empty() {
                let k_str = match item.kind {
                    MediaKind::Movie => "movie",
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
            if !kind_by_cat.contains_key(&er.catalog_item_id) {
                continue;
            }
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
            if !kind_by_cat.contains_key(&f.catalog_item_id) {
                continue;
            }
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
            section_roots,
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
                if self.kind_compatible(cat_id, &item.item_type) {
                    return (Some(cat_id.clone()), Some("path".to_string()));
                }
            }
            let raw = normalize_fs_path(fp);
            if let Some(cat_id) = self.by_path.get(&raw) {
                if self.kind_compatible(cat_id, &item.item_type) {
                    return (Some(cat_id.clone()), Some("path".to_string()));
                }
            }
            // Check parent directory (useful for movie files inside `Movie (Year)/file.mkv`),
            // but never treat a Plex section root as a specific item's enclosing directory.
            if let Some(parent) = std::path::Path::new(&mapped).parent() {
                let p_norm = normalize_fs_path(&parent.to_string_lossy());
                if !self.section_roots.contains(&p_norm) {
                    if let Some(cat_id) = self.by_path.get(&p_norm) {
                        if self.kind_compatible(cat_id, &item.item_type) {
                            return (Some(cat_id.clone()), Some("path".to_string()));
                        }
                    }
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
                    if let Some((_, cat_id)) = candidates.iter().find(|(cy, cid)| {
                        cy.is_none_or(|y| y.abs_diff(py) <= 1)
                            && self.kind_compatible(cid, &item.item_type)
                    }) {
                        return (Some(cat_id.clone()), Some("fuzzy".to_string()));
                    }
                } else if candidates.len() == 1
                    && self.kind_compatible(&candidates[0].1, &item.item_type)
                {
                    return (Some(candidates[0].1.clone()), Some("fuzzy".to_string()));
                }
            }
        }

        (None, None)
    }

    fn kind_compatible(&self, cat_id: &str, plex_type: &str) -> bool {
        match self.kind_by_cat.get(cat_id) {
            Some(k) if k.is_restricted() => false,
            Some(MediaKind::Movie) => plex_type == "movie",
            Some(MediaKind::Tv) | Some(MediaKind::ChannelFeed) => {
                matches!(plex_type, "show" | "season" | "episode")
            }
            Some(_) => true,
            None => false,
        }
    }
}

pub fn parse_guid_pair(raw: &str) -> Option<(String, String)> {
    let lower = raw.trim().to_ascii_lowercase();
    for (prefix, scheme) in [
        ("tvdb://", "tvdb"),
        ("tmdb://", "tmdb"),
        ("imdb://", "imdb"),
        ("com.plexapp.agents.thetvdb://", "tvdb"),
        ("com.plexapp.agents.tvdb://", "tvdb"),
        ("com.plexapp.agents.themoviedb://", "tmdb"),
        ("com.plexapp.agents.tmdb://", "tmdb"),
        ("com.plexapp.agents.imdb://", "imdb"),
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let id = rest.split(['?', '/']).next()?.trim();
            if !id.is_empty() {
                return Some((scheme.to_string(), id.to_string()));
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("tvdb:") {
        let id = rest.trim();
        if !id.is_empty() {
            return Some(("tvdb".to_string(), id.to_string()));
        }
    }
    if let Some(rest) = lower.strip_prefix("tmdb:") {
        let id = rest.trim();
        if !id.is_empty() {
            return Some(("tmdb".to_string(), id.to_string()));
        }
    }
    if let Some(rest) = lower.strip_prefix("imdb:") {
        let id = rest.trim();
        if !id.is_empty() {
            return Some(("imdb".to_string(), id.to_string()));
        }
    }
    if lower.len() > 2 && lower.starts_with("tt") && lower[2..].chars().all(|c| c.is_ascii_digit())
    {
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

/// Atomically clear unscoped Plex library tables and server scope binding so an operator
/// can cleanly switch to a different Plex Media Server without cross-wiring rating keys.
pub async fn reset_server_binding(
    db: &Database,
    confirm_expected_old_scope: Option<&str>,
) -> Result<()> {
    let expected = confirm_expected_old_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let existing_scope: Option<String> = {
            use monarr_db::rusqlite::OptionalExtension;
            tx.query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                params![KV_ACTIVE_SERVER_SCOPE],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_err)?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
        };
        if let Some(ref exp) = expected {
            if existing_scope.as_deref() != Some(exp.as_str()) {
                return Err(MonarrError::Policy(
                    "Plex server binding changed; refusing reset".into(),
                ));
            }
        }
        tx.execute("DELETE FROM plex_items", []).map_err(db_err)?;
        tx.execute("DELETE FROM plex_sections", [])
            .map_err(db_err)?;
        tx.execute(
            "DELETE FROM kv_settings WHERE key = ?1",
            params![KV_ACTIVE_SERVER_SCOPE],
        )
        .map_err(db_err)?;
        if let Some(ref old_scope) = existing_scope {
            let snap_key = snapshot_kv_key(&sha256_hex(old_scope.as_bytes()));
            tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![snap_key])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    })
    .await
}

pub async fn sync_library(
    client: &PlexClient,
    db: &Database,
    mapper: &PathMapper,
    configured_sections: &[u32],
) -> Result<PlexSyncReport> {
    sync_library_for_machine(client, db, mapper, configured_sections, None).await
}

pub async fn sync_library_for_machine(
    client: &PlexClient,
    db: &Database,
    mapper: &PathMapper,
    configured_sections: &[u32],
    expected_machine_id: Option<&str>,
) -> Result<PlexSyncReport> {
    let server_scope = resolve_server_scope(client).await?;
    if let Some(pin) = expected_machine_id.map(str::trim).filter(|m| !m.is_empty()) {
        let expected_scope = format!("machine:{pin}");
        if server_scope != expected_scope {
            return Err(MonarrError::Policy(format!(
                "refusing Plex library sync for server '{server_scope}': config pins '{expected_scope}'"
            )));
        }
    }
    let server_fp = sha256_hex(server_scope.as_bytes());
    let origin = normalized_origin(client.base_url());

    if let Some(Value::String(existing_scope)) = db.get_kv(KV_ACTIVE_SERVER_SCOPE).await? {
        if existing_scope != server_scope {
            let has_items = !db.list_plex_items(None).await?.is_empty();
            let has_sections = !db.list_plex_sections().await?.is_empty();
            if has_items || has_sections {
                return Err(MonarrError::Policy(format!(
                    "refusing Plex library sync for server '{server_scope}': unscoped library tables are currently bound to '{existing_scope}'"
                )));
            }
        }
    }

    let snap_key = snapshot_kv_key(&server_fp);
    let mut snapshot = db
        .get_kv(&snap_key)
        .await?
        .and_then(|v| serde_json::from_value::<ServerLibrarySnapshot>(v).ok())
        .filter(|s| s.server_scope == server_scope)
        .unwrap_or_else(|| ServerLibrarySnapshot {
            server_scope: server_scope.clone(),
            origin: origin.clone(),
            updated_at: String::new(),
            sections: BTreeMap::new(),
        });
    snapshot.origin = origin;

    let sections = client.sections().await?;
    let section_roots: Vec<String> = sections
        .iter()
        .flat_map(|s| s.locations.iter().cloned())
        .collect();
    let now = Utc::now();
    let idx = MatchIndex::build_with_section_roots(db, mapper, &section_roots).await?;
    let manual_links = crate::drift::load_manual_links(db)
        .await
        .unwrap_or_default();

    let mut report = PlexSyncReport {
        synced_at: now.to_rfc3339(),
        complete: true,
        ..Default::default()
    };

    let mut sec_rows = Vec::new();
    let mut valid_section_keys: HashSet<String> = HashSet::new();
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
        valid_section_keys.insert(sec.key.clone());

        let mut start = 0usize;
        let mut keep_keys = HashSet::new();
        let mut section_total = 0usize;
        let mut section_complete = true;

        for page_idx in 0..PLEX_MAX_PAGES {
            let page = client
                .section_items_page(&sec.key, start, SYNC_PAGE_SIZE)
                .await?;
            if page.total_size > 0 {
                section_total = section_total.max(page.total_size);
            }
            let raw_page_len = page.raw_count;
            if raw_page_len == 0 {
                if section_total > start {
                    section_complete = false;
                }
                break;
            }
            let mut db_rows = Vec::with_capacity(page.items.len());
            for it in &page.items {
                if !keep_keys.insert(it.rating_key.clone()) {
                    continue;
                }
                let (cat_id, conf) = if let Some(link) = manual_links.get(&it.rating_key) {
                    if idx.kind_compatible(&link.catalog_item_id, &it.item_type) {
                        (
                            Some(link.catalog_item_id.clone()),
                            Some("manual".to_string()),
                        )
                    } else {
                        idx.match_item(it, mapper)
                    }
                } else {
                    idx.match_item(it, mapper)
                };
                match conf.as_deref() {
                    Some("exact_guid") => report.matched_exact_guid += 1,
                    Some("path") => report.matched_path += 1,
                    Some("fuzzy") => report.matched_fuzzy += 1,
                    Some("manual") => report.matched_manual += 1,
                    _ => report.unmatched_in_plex += 1,
                }
                let mapped_file_path = it.file_paths.first().map(|fp| mapper.map_to_monarr(fp));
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
            start = start.saturating_add(raw_page_len);
            if raw_page_len < SYNC_PAGE_SIZE {
                if section_total > start {
                    section_complete = false;
                }
                break;
            }
            if page.total_size > 0 && start >= page.total_size {
                break;
            }
            if page_idx + 1 == PLEX_MAX_PAGES {
                section_complete = false;
            }
        }

        let item_count = if section_complete {
            report.pruned_stale += db
                .prune_stale_plex_items_in_section(&sec.key, &keep_keys)
                .await?;
            // Always persist distinct synced key count so `item_count == rating_keys.len()`
            // holds even when Plex returns duplicate ratingKeys inside a section.
            let count = keep_keys.len();
            let mut sorted_keys: Vec<String> = keep_keys.into_iter().collect();
            sorted_keys.sort();
            snapshot.sections.insert(
                sec.key.clone(),
                SectionSnapshot {
                    section_key: sec.key.clone(),
                    uuid: sec.uuid.clone(),
                    item_count: count,
                    rating_keys: sorted_keys,
                    last_complete_sync_at: now.to_rfc3339(),
                },
            );
            count as i64
        } else {
            report.truncated_sections += 1;
            report.complete = false;
            snapshot
                .sections
                .get(&sec.key)
                .map(|prev| prev.item_count as i64)
                .unwrap_or_else(|| keep_keys.len() as i64)
        };

        sec_rows.push(PlexSectionRow {
            section_key: sec.key.clone(),
            title: sec.title.clone(),
            section_type: sec.section_type.clone(),
            uuid: sec.uuid.clone(),
            locations: sec.locations.clone(),
            item_count,
            last_synced_at: now,
        });
        report.sections_synced += 1;
    }

    let prune_removed_sections = configured_sections.is_empty() && report.truncated_sections == 0;
    if prune_removed_sections {
        snapshot
            .sections
            .retain(|k, _| valid_section_keys.contains(k));
    }
    snapshot.updated_at = now.to_rfc3339();
    let snap_val = serde_json::to_value(&snapshot)
        .map_err(|e| MonarrError::Parse(format!("failed to serialize plex sync snapshot: {e}")))?;

    let prepared_sections: Vec<_> = sec_rows
        .iter()
        .map(|sec| {
            (
                sec.section_key.clone(),
                sec.title.clone(),
                sec.section_type.clone(),
                sec.uuid.clone(),
                serde_json::to_string(&sec.locations).unwrap_or_else(|_| "[]".to_string()),
                sec.item_count,
                sec.last_synced_at.to_rfc3339(),
            )
        })
        .collect();
    let server_scope_val = Value::String(server_scope);
    let valid_keys_owned = valid_section_keys;
    let pruned_sections_items = db
        .with_conn(move |conn| {
            let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let mut pruned = 0usize;
            if prune_removed_sections {
                let existing_keys: Vec<String> = {
                    let mut stmt = tx
                        .prepare_cached("SELECT section_key FROM plex_sections")
                        .map_err(db_err)?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(db_err)?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(db_err)?
                };
                for old_key in existing_keys {
                    if !valid_keys_owned.contains(&old_key) {
                        pruned += tx
                            .execute(
                                "DELETE FROM plex_items WHERE section_key = ?1",
                                params![old_key],
                            )
                            .map_err(db_err)?;
                        tx.execute(
                            "DELETE FROM plex_sections WHERE section_key = ?1",
                            params![old_key],
                        )
                        .map_err(db_err)?;
                    }
                }
            }
            if !prepared_sections.is_empty() {
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO plex_sections (
                            section_key, title, section_type, uuid, locations_json, item_count, last_synced_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(section_key) DO UPDATE SET
                            title = excluded.title,
                            section_type = excluded.section_type,
                            uuid = excluded.uuid,
                            locations_json = excluded.locations_json,
                            item_count = excluded.item_count,
                            last_synced_at = excluded.last_synced_at",
                    )
                    .map_err(db_err)?;
                for sec in &prepared_sections {
                    stmt.execute(params![sec.0, sec.1, sec.2, sec.3, sec.4, sec.5, sec.6])
                        .map_err(db_err)?;
                }
            }
            Database::set_kv_tx(&tx, KV_ACTIVE_SERVER_SCOPE, &server_scope_val)?;
            Database::set_kv_tx(&tx, &snap_key, &snap_val)?;
            tx.commit().map_err(db_err)?;
            Ok(pruned)
        })
        .await?;
    report.pruned_stale += pruned_sections_items;
    Ok(report)
}

pub async fn sync_single_item(
    client: &PlexClient,
    db: &Database,
    mapper: &PathMapper,
    section_key: &str,
    rating_key: &str,
) -> Result<PlexItemRow> {
    let it = client.fetch_item(section_key, rating_key).await?;
    let sections = db.list_plex_sections().await.unwrap_or_default();
    let section_roots: Vec<String> = sections.into_iter().flat_map(|s| s.locations).collect();
    let idx = MatchIndex::build_with_section_roots(db, mapper, &section_roots).await?;
    let manual_links = crate::drift::load_manual_links(db)
        .await
        .unwrap_or_default();
    let (cat_id, conf) = if let Some(link) = manual_links.get(&it.rating_key) {
        if idx.kind_compatible(&link.catalog_item_id, &it.item_type) {
            (
                Some(link.catalog_item_id.clone()),
                Some("manual".to_string()),
            )
        } else {
            idx.match_item(&it, mapper)
        }
    } else {
        idx.match_item(&it, mapper)
    };
    let mapped_file_path = it.file_paths.first().map(|fp| mapper.map_to_monarr(fp));
    let row = PlexItemRow {
        rating_key: it.rating_key,
        section_key: if it.section_key.is_empty() {
            section_key.to_string()
        } else {
            it.section_key
        },
        item_type: it.item_type,
        parent_rating_key: it.parent_rating_key,
        title: it.title,
        year: it.year,
        catalog_item_id: cat_id,
        catalog_node_id: None,
        match_confidence: conf,
        file_path: mapped_file_path,
        guids: it.guids,
        thumb_path: it.thumb_path,
        art_path: it.art_path,
        view_count: it.view_count,
        last_viewed_at: it.last_viewed_at,
        added_at: it.added_at,
        updated_at: Utc::now(),
    };
    db.upsert_plex_items_batch(std::slice::from_ref(&row))
        .await?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Path as AxumPath, routing::get, Json, Router};
    use monarr_core::{CatalogItem, ExternalIdRef, ExternalIdScheme, MediaKind, SecretString};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    async fn seed_movie_catalog(db: &Database, cat_id: &str, title: &str, tmdb_id: &str) {
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.to_string(),
            kind: MediaKind::Movie,
            title: title.to_string(),
            year: Some(2024),
            external_id: Some(format!("tmdb:{tmdb_id}")),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: PathBuf::from(format!("/data/movies/{title} (2024)")),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": tmdb_id.parse::<u64>().unwrap_or(0) }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: cat_id.to_string(),
            scheme: ExternalIdScheme::Tmdb,
            value: tmdb_id.to_string(),
        })
        .await
        .unwrap();
    }

    async fn spawn_movie_server(
        machine_id: &'static str,
        section_uuid: &'static str,
        items: Vec<Value>,
    ) -> std::net::SocketAddr {
        let items = Arc::new(items);
        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(move || async move {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": machine_id,
                            "version": "1.41.0",
                            "friendlyName": machine_id
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(move || async move {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "1",
                                "title": "Movies",
                                "type": "movie",
                                "uuid": section_uuid,
                                "Location": [{ "path": "/media/movies" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(move |AxumPath(_key): AxumPath<String>| {
                    let items = Arc::clone(&items);
                    async move {
                        Json(json!({
                            "MediaContainer": {
                                "totalSize": items.len(),
                                "Metadata": items.as_ref()
                            }
                        }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    #[tokio::test]
    async fn two_loopback_servers_reused_rating_keys_never_cross_wire_and_survive_reboot() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("plex-shared.db");
        let db_b_path = dir.path().join("plex-server-b.db");

        let addr_a = spawn_movie_server(
            "srv-alpha",
            "uuid-alpha-1",
            vec![json!({
                "ratingKey": "100",
                "type": "movie",
                "title": "Movie Alpha",
                "year": 2024,
                "Guid": [{ "id": "tmdb://101" }],
                "Location": [{ "path": "/media/movies/Movie Alpha (2024)/alpha.mkv" }]
            })],
        )
        .await;

        let addr_b = spawn_movie_server(
            "srv-beta",
            "uuid-beta-1",
            vec![json!({
                "ratingKey": "100",
                "type": "movie",
                "title": "Movie Beta",
                "year": 2024,
                "Guid": [{ "id": "tmdb://202" }],
                "Location": [{ "path": "/media/movies/Movie Beta (2024)/beta.mkv" }]
            })],
        )
        .await;

        let mapper = PathMapper::new(vec![]);
        let client_a = PlexClient::new(
            &format!("http://{addr_a}"),
            SecretString::new("tok-alpha-synthetic"),
            "cid-a".into(),
        )
        .unwrap();
        let client_b = PlexClient::new(
            &format!("http://{addr_b}"),
            SecretString::new("tok-beta-synthetic"),
            "cid-b".into(),
        )
        .unwrap();

        {
            let db = Database::open(&db_path).unwrap();
            seed_movie_catalog(&db, "radarr:101", "Movie Alpha", "101").await;
            seed_movie_catalog(&db, "radarr:202", "Movie Beta", "202").await;

            let rep_a = sync_library(&client_a, &db, &mapper, &[]).await.unwrap();
            assert!(rep_a.complete);
            assert_eq!(rep_a.items_synced, 1);
            assert_eq!(rep_a.matched_exact_guid, 1);

            let row = db
                .get_plex_item_by_rating_key("100")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.catalog_item_id.as_deref(), Some("radarr:101"));

            // Second server reusing rating_key "100" must fail closed and never cross-wire local IDs.
            let err_b = sync_library(&client_b, &db, &mapper, &[])
                .await
                .unwrap_err();
            assert!(matches!(err_b, MonarrError::Policy(_)));
            let row_after = db
                .get_plex_item_by_rating_key("100")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row_after.catalog_item_id.as_deref(), Some("radarr:101"));
        }

        // Simulate reboot: reopen DB and restart Server A on a new loopback port.
        let addr_a_rebooted = spawn_movie_server(
            "srv-alpha",
            "uuid-alpha-1",
            vec![json!({
                "ratingKey": "100",
                "type": "movie",
                "title": "Movie Alpha",
                "year": 2024,
                "Guid": [{ "id": "tmdb://101" }],
                "Location": [{ "path": "/media/movies/Movie Alpha (2024)/alpha.mkv" }]
            })],
        )
        .await;
        let client_a_rebooted = PlexClient::new(
            &format!("http://{addr_a_rebooted}"),
            SecretString::new("tok-alpha-synthetic"),
            "cid-a".into(),
        )
        .unwrap();

        let db_reopened = Database::open(&db_path).unwrap();
        let err_b_reboot = sync_library(&client_b, &db_reopened, &mapper, &[])
            .await
            .unwrap_err();
        assert!(matches!(err_b_reboot, MonarrError::Policy(_)));

        let rep_a_reboot = sync_library(&client_a_rebooted, &db_reopened, &mapper, &[])
            .await
            .unwrap();
        assert!(rep_a_reboot.complete);
        let row_reopened = db_reopened
            .get_plex_item_by_rating_key("100")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_reopened.catalog_item_id.as_deref(), Some("radarr:101"));

        // Isolated DB for Server B maps its reused rating_key "100" to radarr:202 cleanly.
        let db_b = Database::open(&db_b_path).unwrap();
        seed_movie_catalog(&db_b, "radarr:101", "Movie Alpha", "101").await;
        seed_movie_catalog(&db_b, "radarr:202", "Movie Beta", "202").await;
        let rep_b_iso = sync_library(&client_b, &db_b, &mapper, &[]).await.unwrap();
        assert!(rep_b_iso.complete);
        let row_b = db_b
            .get_plex_item_by_rating_key("100")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_b.catalog_item_id.as_deref(), Some("radarr:202"));
    }

    #[tokio::test]
    async fn truncated_page_preserves_library_and_replay_deduplicates_items_across_reboot() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("plex-trunc.db");

        // mode 0: complete (3 items); mode 1: truncated (1 of 3); mode 2: empty truncated (0 of 3);
        // mode 3: duplicate replay (ratingKey "10" appears twice in 4 rows).
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_srv = Arc::clone(&mode);

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-trunc",
                            "version": "1.41.0",
                            "friendlyName": "TruncSrv"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "1",
                                "title": "Movies",
                                "type": "movie",
                                "uuid": "uuid-trunc-1",
                                "Location": [{ "path": "/media/movies" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(move || {
                    let cur = mode_srv.load(Ordering::SeqCst);
                    async move {
                        let item10 = json!({
                            "ratingKey": "10",
                            "type": "movie",
                            "title": "Film Ten",
                            "year": 2024,
                            "Guid": [{ "id": "tmdb://10" }]
                        });
                        let item11 = json!({
                            "ratingKey": "11",
                            "type": "movie",
                            "title": "Film Eleven",
                            "year": 2024,
                            "Guid": [{ "id": "tmdb://11" }]
                        });
                        let item12 = json!({
                            "ratingKey": "12",
                            "type": "movie",
                            "title": "Film Twelve",
                            "year": 2024,
                            "Guid": [{ "id": "tmdb://12" }]
                        });
                        match cur {
                            0 => Json(json!({
                                "MediaContainer": {
                                    "totalSize": 3,
                                    "Metadata": [item10, item11, item12]
                                }
                            })),
                            1 => Json(json!({
                                "MediaContainer": {
                                    "totalSize": 3,
                                    "Metadata": [item10]
                                }
                            })),
                            2 => Json(json!({
                                "MediaContainer": {
                                    "totalSize": 3,
                                    "Metadata": []
                                }
                            })),
                            _ => Json(json!({
                                "MediaContainer": {
                                    "totalSize": 4,
                                    "Metadata": [item10.clone(), item10, item11, item12]
                                }
                            })),
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mapper = PathMapper::new(vec![]);
        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok-trunc-synthetic"),
            "cid-trunc".into(),
        )
        .unwrap();

        {
            let db = Database::open(&db_path).unwrap();
            seed_movie_catalog(&db, "radarr:10", "Film Ten", "10").await;
            seed_movie_catalog(&db, "radarr:11", "Film Eleven", "11").await;
            seed_movie_catalog(&db, "radarr:12", "Film Twelve", "12").await;

            let rep0 = sync_library(&client, &db, &mapper, &[]).await.unwrap();
            assert!(rep0.complete);
            assert_eq!(rep0.truncated_sections, 0);
            assert_eq!(rep0.items_synced, 3);
            assert_eq!(rep0.pruned_stale, 0);
        }

        // Reboot: reopen DB, then hit truncated and empty-truncated pages.
        let db_reopened = Database::open(&db_path).unwrap();

        mode.store(1, Ordering::SeqCst);
        let rep1 = sync_library(&client, &db_reopened, &mapper, &[])
            .await
            .unwrap();
        assert!(!rep1.complete);
        assert_eq!(rep1.truncated_sections, 1);
        assert_eq!(rep1.pruned_stale, 0);
        assert_eq!(
            db_reopened.list_plex_items(Some("1")).await.unwrap().len(),
            3
        );

        mode.store(2, Ordering::SeqCst);
        let rep2 = sync_library(&client, &db_reopened, &mapper, &[])
            .await
            .unwrap();
        assert!(!rep2.complete);
        assert_eq!(rep2.truncated_sections, 1);
        assert_eq!(rep2.pruned_stale, 0);
        assert_eq!(
            db_reopened.list_plex_items(Some("1")).await.unwrap().len(),
            3
        );

        // Replay with duplicate ratingKey "10" deduplicates to 3 synced items and keeps library intact.
        mode.store(3, Ordering::SeqCst);
        let rep3 = sync_library(&client, &db_reopened, &mapper, &[])
            .await
            .unwrap();
        assert!(rep3.complete);
        assert_eq!(rep3.truncated_sections, 0);
        assert_eq!(rep3.items_synced, 3);
        assert_eq!(rep3.pruned_stale, 0);
        assert_eq!(
            db_reopened.list_plex_items(Some("1")).await.unwrap().len(),
            3
        );
    }

    #[tokio::test]
    async fn match_index_excludes_restricted_catalog_items_from_guid_path_and_title_matching() {
        let db = Database::open_in_memory().unwrap();
        let now_str = Utc::now().to_rfc3339();
        // Seed a legacy restricted item + external_id directly via SQL (API upserts fail closed on Adult)
        // to prove MatchIndex excludes restricted rows across GUID, path, and title matching.
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items
                 (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, 'adult', 'Restricted Collision', 2025, 'tmdb://999888', 0, 'hd',
                         '/media/restricted/Restricted Collision (2025)', 'available', '{\"tmdb_id\":999888}', ?2, ?2)",
                monarr_db::rusqlite::params!["restricted-plex-1", now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO external_ids (id, catalog_item_id, scheme, value)
                 VALUES ('ext-restricted-plex-1', 'restricted-plex-1', 'tmdb', '999888')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let mapper = PathMapper::new(vec![]);
        let idx = MatchIndex::build(&db, &mapper).await.unwrap();
        let plex_probe = PlexMediaItem {
            rating_key: "rk-999".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Restricted Collision".into(),
            year: Some(2025),
            guids: vec!["tmdb://999888".into()],
            file_paths: vec!["/media/restricted/Restricted Collision (2025)/movie.mkv".into()],
            thumb_path: None,
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: None,
        };
        let (matched_id, method) = idx.match_item(&plex_probe, &mapper);
        assert!(matched_id.is_none());
        assert!(method.is_none());
        assert!(!idx.kind_compatible("restricted-plex-1", "movie"));
    }

    #[tokio::test]
    async fn duplicate_keys_single_bad_item_max_pages_reset_and_shared_root_guards() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        // Seed 2 movies sharing `/media/movies` root_path and 1 TV show.
        for (id, title) in [("radarr:1", "A"), ("radarr:2", "B")] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "hd".into(),
                root_path: PathBuf::from("/media/movies"),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:3".into(),
            kind: MediaKind::Tv,
            title: "MyShow".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "hd".into(),
            root_path: PathBuf::from("/media/tv/MyShow"),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": "777" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let mapper = PathMapper::new(vec![]);
        let idx = MatchIndex::build_with_section_roots(&db, &mapper, &["/media/movies".into()])
            .await
            .unwrap();
        // Shared root_path must not match unrelated movie.
        let other = PlexMediaItem {
            rating_key: "x".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Other".into(),
            year: Some(2024),
            guids: vec![],
            file_paths: vec!["/media/movies/Other.mkv".into()],
            thumb_path: None,
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: None,
        };
        assert_eq!(idx.match_item(&other, &mapper), (None, None));
        // TV path must not match a Plex movie item (kind_compatible enforced on path matches).
        let wrong_kind = PlexMediaItem {
            file_paths: vec!["/media/tv/MyShow/Ep.mkv".into()],
            ..other
        };
        assert_eq!(idx.match_item(&wrong_kind, &mapper), (None, None));
        // Legacy agent GUIDs and string tvdb_id parse cleanly.
        assert_eq!(
            parse_guid_pair("com.plexapp.agents.thetvdb://777?lang=en"),
            Some(("tvdb".into(), "777".into()))
        );
        assert_eq!(
            parse_guid_pair("com.plexapp.agents.imdb://tt1234567?lang=en"),
            Some(("imdb".into(), "tt1234567".into()))
        );

        // Server 1: duplicate-key section (totalSize=4, 3 unique -> item_count == 3),
        // then 250-item section with 1 malformed item still fetches page 2.
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_srv = Arc::clone(&mode);
        let page2_hits = Arc::new(AtomicUsize::new(0));
        let page2_hits_srv = Arc::clone(&page2_hits);
        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({ "MediaContainer": { "machineIdentifier": "srv-plx07" } }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "1",
                                "title": "Movies",
                                "type": "movie",
                                "uuid": "uuid-plx07",
                                "Location": [{ "path": "/media/movies" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(move |headers: axum::http::HeaderMap| {
                    let m = mode_srv.load(Ordering::SeqCst);
                    let p2 = Arc::clone(&page2_hits_srv);
                    async move {
                        let start: usize = headers
                            .get("X-Plex-Container-Start")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        match m {
                            0 => {
                                let mk = |rk: &str| json!({ "ratingKey": rk, "type": "movie", "title": rk });
                                Json(json!({
                                    "MediaContainer": {
                                        "totalSize": 4,
                                        "Metadata": [mk("1"), mk("1"), mk("2"), mk("3")]
                                    }
                                }))
                            }
                            1 => {
                                if start >= 200 {
                                    p2.fetch_add(1, Ordering::SeqCst);
                                    let items: Vec<Value> = (200..250)
                                        .map(|i| json!({ "ratingKey": i, "type": "movie", "title": format!("M{i}") }))
                                        .collect();
                                    Json(json!({ "MediaContainer": { "totalSize": 250, "Metadata": items } }))
                                } else {
                                    // Item 0 lacks `title` so parser drops it, leaving 199 parsed / 200 raw.
                                    let mut items: Vec<Value> = (0..200)
                                        .map(|i| {
                                            if i == 0 {
                                                json!({ "ratingKey": "bad" })
                                            } else {
                                                json!({ "ratingKey": i, "type": "movie", "title": format!("M{i}") })
                                            }
                                        })
                                        .collect();
                                    let _ = &mut items;
                                    Json(json!({ "MediaContainer": { "totalSize": 250, "Metadata": items } }))
                                }
                            }
                            _ => {
                                // Infinite totalSize=0 full pages must terminate at PLEX_MAX_PAGES.
                                let items: Vec<Value> = (0..200)
                                    .map(|i| json!({ "ratingKey": format!("inf-{}", start + i), "type": "movie", "title": "Inf" }))
                                    .collect();
                                Json(json!({ "MediaContainer": { "totalSize": 0, "Metadata": items } }))
                            }
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        let rep_dup = sync_library(&client, &db, &mapper, &[]).await.unwrap();
        assert!(rep_dup.complete);
        let sec_rows = db.list_plex_sections().await.unwrap();
        assert_eq!(sec_rows[0].item_count, 3);
        let snap_key = snapshot_kv_key(&sha256_hex(b"machine:srv-plx07"));
        let snap: ServerLibrarySnapshot =
            serde_json::from_value(db.get_kv(&snap_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(snap.sections["1"].item_count, 3);
        assert_eq!(snap.sections["1"].rating_keys.len(), 3);

        // Mode 1: 1 dropped item on page 0 still fetches page 1 and completes.
        mode.store(1, Ordering::SeqCst);
        let rep_drop = sync_library(&client, &db, &mapper, &[]).await.unwrap();
        assert!(rep_drop.complete);
        assert_eq!(page2_hits.load(Ordering::SeqCst), 1);
        assert_eq!(rep_drop.items_synced, 249);

        // Reset server binding allows syncing a different machine_id cleanly.
        let addr_other = spawn_movie_server("srv-new", "uuid-new", vec![]).await;
        let client_new = PlexClient::new(
            &format!("http://{addr_other}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        assert!(sync_library(&client_new, &db, &mapper, &[]).await.is_err());
        assert!(reset_server_binding(&db, Some("machine:wrong"))
            .await
            .is_err());
        reset_server_binding(&db, Some("machine:srv-plx07"))
            .await
            .unwrap();
        let rep_new = sync_library(&client_new, &db, &mapper, &[]).await.unwrap();
        assert!(rep_new.complete);

        // Mode 2: infinite totalSize=0 mock terminates at PLEX_MAX_PAGES cleanly as truncated.
        let db_inf = Database::open_in_memory().unwrap();
        mode.store(2, Ordering::SeqCst);
        let rep_inf = sync_library(&client, &db_inf, &mapper, &[]).await.unwrap();
        assert!(!rep_inf.complete);
        assert_eq!(rep_inf.truncated_sections, 1);
    }

    #[tokio::test]
    async fn sync_preserves_manual_link_and_sync_single_item_updates_row() {
        let db = Database::open_in_memory().unwrap();
        let mapper = PathMapper::new(vec![]);
        seed_movie_catalog(&db, "radarr:7", "Alpha Film", "700").await;
        let addr = spawn_movie_server(
            "srv-manual",
            "uuid-manual",
            vec![json!({
                "ratingKey": "rk-local",
                "type": "movie",
                "title": "Alpha Film Unmatched",
                "year": 2024,
                "Guid": [{ "id": "local://rk-local" }],
                "Media": [{ "Part": [{ "file": "/other/path/alpha.mkv" }] }]
            })],
        )
        .await;
        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        let first = sync_library(&client, &db, &mapper, &[]).await.unwrap();
        assert_eq!(first.unmatched_in_plex, 1);

        crate::drift::set_manual_link(&db, "rk-local", Some("radarr:7"), true)
            .await
            .unwrap();
        let second = sync_library(&client, &db, &mapper, &[]).await.unwrap();
        assert_eq!(second.matched_manual, 1);
        assert_eq!(second.unmatched_in_plex, 0);

        let row = db
            .get_plex_item_by_rating_key("rk-local")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.catalog_item_id.as_deref(), Some("radarr:7"));
        assert_eq!(row.match_confidence.as_deref(), Some("manual"));

        let drift = crate::drift::audit_drift(&db).await.unwrap();
        assert_eq!(drift.counts.unmatched_in_plex, 0);
        assert_eq!(drift.counts.total_matched, 1);
    }
}
