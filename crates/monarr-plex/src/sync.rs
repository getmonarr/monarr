use crate::client::{PlexClient, PlexMediaItem};
use crate::scanner::PathMapper;
use chrono::Utc;
use monarr_core::{CatalogItem, ExternalIdScheme, MediaKind, MonarrError, Result};
use monarr_db::horizon::normalize_title_key;
use monarr_db::plex::{PlexItemRow, PlexSectionRow};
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
                    by_path
                        .entry(norm.clone())
                        .or_insert_with(|| item.id.clone());
                }
                let mapped = normalize_fs_path(&mapper.map_to_plex(&item.root_path));
                if !mapped.is_empty() {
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
    let server_scope = resolve_server_scope(client).await?;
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
    let now = Utc::now();
    let idx = MatchIndex::build(db, mapper).await?;

    let mut report = PlexSyncReport {
        synced_at: now.to_rfc3339(),
        complete: true,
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
        let mut section_total = 0usize;
        let mut section_complete = true;

        loop {
            let page = client
                .section_items_page(&sec.key, start, SYNC_PAGE_SIZE)
                .await?;
            if page.total_size > 0 {
                section_total = section_total.max(page.total_size);
            }
            let page_len = page.items.len();
            if page_len == 0 {
                if section_total > start {
                    section_complete = false;
                }
                break;
            }
            let mut db_rows = Vec::with_capacity(page_len);
            for it in &page.items {
                if !keep_keys.insert(it.rating_key.clone()) {
                    continue;
                }
                let (cat_id, conf) = idx.match_item(it, mapper);
                match conf.as_deref() {
                    Some("exact_guid") => report.matched_exact_guid += 1,
                    Some("path") => report.matched_path += 1,
                    Some("fuzzy") => report.matched_fuzzy += 1,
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
            start += page_len;
            if page_len < SYNC_PAGE_SIZE {
                if section_total > start {
                    section_complete = false;
                }
                break;
            }
            if page.total_size > 0 && start >= page.total_size {
                break;
            }
        }

        let item_count = if section_complete {
            report.pruned_stale += db
                .prune_stale_plex_items_in_section(&sec.key, &keep_keys)
                .await?;
            let count = if section_total == 0 {
                keep_keys.len()
            } else {
                section_total
            };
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
                .unwrap_or_else(|| section_total.max(keep_keys.len()) as i64)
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

    db.upsert_plex_sections_batch(&sec_rows).await?;
    snapshot.updated_at = now.to_rfc3339();
    db.set_kv(KV_ACTIVE_SERVER_SCOPE, &Value::String(server_scope))
        .await?;
    if let Ok(snap_val) = serde_json::to_value(&snapshot) {
        let _ = db.set_kv(&snap_key, &snap_val).await;
    }
    Ok(report)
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
}
