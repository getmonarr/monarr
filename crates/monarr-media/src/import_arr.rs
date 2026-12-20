use chrono::{NaiveDate, Utc};
use monarr_core::{CatalogItem, IpScopePolicy, MediaKind, MonarrError, Result};
use monarr_db::{Database, NativeIndexerRow};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub mod video_migration;
pub mod video_review;

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrSourceKind {
    Sonarr,
    Radarr,
    Prowlarr,
}

impl ArrSourceKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sonarr" => Some(Self::Sonarr),
            "radarr" => Some(Self::Radarr),
            "prowlarr" => Some(Self::Prowlarr),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sonarr => "sonarr",
            Self::Radarr => "radarr",
            Self::Prowlarr => "prowlarr",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ArrImportSummary {
    pub source: String,
    pub dry_run: bool,
    pub discovered: usize,
    pub imported: usize,
    pub indexers: Vec<Value>,
    pub items: Vec<CatalogItem>,
}

/// Non-destructively import catalog items (Sonarr v3 / Radarr v3) or redacted
/// indexer inventory stubs (Prowlarr v1) from a detached local JSON array snapshot.
/// Performs zero HTTP requests, ignores legacy URLs/keys, and never stores source secrets.
/// Defaults to `dry_run = true`; only persists new non-conflicting items to `db` when
/// `dry_run = false`.
pub async fn import_arr_snapshot(
    kind: ArrSourceKind,
    snapshot: &Path,
    db: &Database,
    dry_run: bool,
) -> Result<ArrImportSummary> {
    let rows = read_bounded_snapshot_array(snapshot).await?;

    let now = Utc::now();
    let mut items = Vec::new();
    let mut indexers = Vec::new();
    let mut prowlarr_rows: Vec<NativeIndexerRow> = Vec::new();

    match kind {
        ArrSourceKind::Sonarr => {
            for r in rows {
                if is_restricted_or_path_alias_row(&r) {
                    continue;
                }
                let Some(title) = r
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let imdb_id = extract_validated_imdb_id(&r);
                let tvdb_id = r.get("tvdbId").and_then(|v| v.as_u64()).filter(|&v| v > 0);
                let tmdb_id = r.get("tmdbId").and_then(|v| v.as_u64()).filter(|&v| v > 0);
                let external_id = imdb_id
                    .clone()
                    .or_else(|| tvdb_id.map(|id| format!("tvdb:{id}")))
                    .or_else(|| tmdb_id.map(|id| format!("tmdb:{id}")));
                let item_id = deterministic_arr_item_id(
                    "sonarr",
                    tvdb_id.map(|id| ("tvdb", id)),
                    tmdb_id.map(|id| ("tmdb", id)),
                    imdb_id.as_deref(),
                );
                let release_date = r
                    .get("nextAiring")
                    .or_else(|| r.get("firstAired"))
                    .and_then(|v| v.as_str())
                    .and_then(sanitize_safe_date);
                let source_monitored = r.get("monitored").and_then(|v| v.as_bool());
                let source_has_file = r
                    .pointer("/statistics/episodeFileCount")
                    .and_then(|v| v.as_u64())
                    .map(|count| count > 0);
                let (poster_url, fanart_url) = extract_safe_arr_artwork_urls(&r);
                let mut meta = json!({
                    "imported_from": "sonarr",
                    "tvdb_id": tvdb_id,
                    "tmdb_id": tmdb_id,
                    "imdb_id": imdb_id,
                    "release_date": release_date,
                    "poster_url": poster_url,
                    "fanart_url": fanart_url,
                });
                if let Some(m) = source_monitored {
                    meta["source_monitored"] = json!(m);
                }
                if let Some(hf) = source_has_file {
                    meta["source_has_file"] = json!(hf);
                }
                items.push(CatalogItem {
                    id: item_id,
                    kind: MediaKind::Tv,
                    title: title.to_string(),
                    year: r
                        .get("year")
                        .and_then(|v| v.as_u64())
                        .and_then(|y| u16::try_from(y).ok()),
                    external_id,
                    monitored: false,
                    quality_profile: "default".into(),
                    root_path: PathBuf::new(),
                    status: "unmonitored".into(),
                    metadata_json: meta,
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        ArrSourceKind::Radarr => {
            for r in rows {
                if is_restricted_or_path_alias_row(&r) {
                    continue;
                }
                let Some(title) = r
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let imdb_id = extract_validated_imdb_id(&r);
                let tmdb_id = r.get("tmdbId").and_then(|v| v.as_u64()).filter(|&v| v > 0);
                let external_id = imdb_id
                    .clone()
                    .or_else(|| tmdb_id.map(|id| format!("tmdb:{id}")));
                let item_id = deterministic_arr_item_id(
                    "radarr",
                    tmdb_id.map(|id| ("tmdb", id)),
                    None,
                    imdb_id.as_deref(),
                );
                let in_cinemas = r
                    .get("inCinemas")
                    .and_then(|v| v.as_str())
                    .and_then(sanitize_safe_date);
                let digital_release = r
                    .get("digitalRelease")
                    .and_then(|v| v.as_str())
                    .and_then(sanitize_safe_date);
                let physical_release = r
                    .get("physicalRelease")
                    .and_then(|v| v.as_str())
                    .and_then(sanitize_safe_date);
                let release_date = digital_release
                    .clone()
                    .or_else(|| in_cinemas.clone())
                    .or_else(|| physical_release.clone());
                let source_has_file = r.get("hasFile").and_then(|v| v.as_bool());
                let source_monitored = r.get("monitored").and_then(|v| v.as_bool());
                let (poster_url, fanart_url) = extract_safe_arr_artwork_urls(&r);
                let min_avail_raw = r
                    .get("minimumAvailability")
                    .and_then(|v| v.as_str())
                    .unwrap_or("released");
                let min_avail_norm = match min_avail_raw
                    .trim()
                    .to_ascii_lowercase()
                    .replace(['-', '_'], "")
                    .as_str()
                {
                    "tba" => "tba",
                    "announced" => "announced",
                    "incinemas" => "in_cinemas",
                    _ => "released",
                };
                let runtime = r.get("runtime").and_then(|v| v.as_u64()).unwrap_or(0);
                let studio = r
                    .get("studio")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let studios: Vec<String> = studio.iter().cloned().collect();
                let genres: Vec<String> = r
                    .get("genres")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|g| g.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let collection_tmdb_id = r
                    .pointer("/collection/tmdbId")
                    .and_then(|v| v.as_u64())
                    .filter(|&v| v > 0);
                let collection_title = r
                    .pointer("/collection/title")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let orig_lang = r
                    .pointer("/originalLanguage/name")
                    .or_else(|| r.get("originalLanguage"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let quality_profile = r
                    .get("qualityProfileName")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("default")
                    .to_string();

                let mut meta = json!({
                    "imported_from": "radarr",
                    "tmdb_id": tmdb_id,
                    "imdb_id": imdb_id,
                    "original_title": r.get("originalTitle").and_then(|v| v.as_str()),
                    "movie_status": r.get("status").and_then(|v| v.as_str()).unwrap_or("released"),
                    "minimum_availability": min_avail_norm,
                    "minimumAvailability": min_avail_raw,
                    "in_cinemas": in_cinemas,
                    "digital_release": digital_release,
                    "physical_release": physical_release,
                    "release_date": release_date,
                    "runtime": runtime,
                    "runtime_mins": runtime,
                    "certification": r.get("certification").and_then(|v| v.as_str()),
                    "studio": studio,
                    "studios": studios,
                    "overview": r.get("overview").and_then(|v| v.as_str()),
                    "genres": genres,
                    "collection_tmdb_id": collection_tmdb_id,
                    "collection_title": collection_title,
                    "original_language": orig_lang,
                    "poster_url": poster_url,
                    "fanart_url": fanart_url,
                });
                if let Some(m) = source_monitored {
                    meta["source_monitored"] = json!(m);
                }
                if let Some(hf) = source_has_file {
                    meta["source_has_file"] = json!(hf);
                }
                if let Some(alt) = r.get("alternateTitles").and_then(|v| v.as_array()) {
                    let alts: Vec<String> = alt
                        .iter()
                        .filter_map(|a| a.get("title").and_then(|t| t.as_str()))
                        .map(ToOwned::to_owned)
                        .take(12)
                        .collect();
                    if !alts.is_empty() {
                        meta["alternative_titles"] = json!(alts);
                    }
                }
                items.push(CatalogItem {
                    id: item_id,
                    kind: MediaKind::Movie,
                    title: title.to_string(),
                    year: r
                        .get("year")
                        .and_then(|v| v.as_u64())
                        .and_then(|y| u16::try_from(y).ok()),
                    external_id,
                    monitored: false,
                    quality_profile,
                    root_path: PathBuf::new(),
                    status: "unmonitored".into(),
                    metadata_json: meta,
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        ArrSourceKind::Prowlarr => {
            for r in rows {
                if crate::is_restricted_arr_row(&r) {
                    continue;
                }
                let name = r
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("indexer");
                let protocol = r
                    .get("protocol")
                    .and_then(|v| v.as_str())
                    .unwrap_or("torrent");
                let id_num = r.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let idx_id = if id_num > 0 {
                    format!("prowlarr-{id_num}")
                } else {
                    format!("prowlarr-{}", sanitize_prowlarr_slug(name))
                };
                let idx_kind = if protocol.eq_ignore_ascii_case("usenet") {
                    "newznab"
                } else {
                    "torznab"
                };
                let priority = r
                    .get("priority")
                    .and_then(|v| v.as_i64())
                    .and_then(|p| i32::try_from(p).ok())
                    .unwrap_or(25);
                let privacy = r
                    .get("privacy")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .filter(|s| matches!(s.as_str(), "private" | "semi-private" | "public"))
                    .unwrap_or_else(|| "private".to_string());
                let categories = extract_prowlarr_categories(&r);
                // Always stage imported Prowlarr definitions inactive/disabled with redacted
                // endpoints and zero credentials; operator review & secret entry is required.
                indexers.push(json!({
                    "id": idx_id,
                    "name": name,
                    "kind": idx_kind,
                    "url": "[REDACTED]",
                    "api_key": "[REDACTED]",
                    "enabled": false,
                    "needsCredentials": true,
                }));
                let mut extra_params = BTreeMap::new();
                extra_params.insert("imported_from".to_string(), "prowlarr".to_string());
                extra_params.insert("needsCredentials".to_string(), "true".to_string());
                prowlarr_rows.push(NativeIndexerRow {
                    id: idx_id,
                    name: name.to_string(),
                    preset_id: None,
                    kind: idx_kind.to_string(),
                    url: String::new(),
                    enabled: false,
                    priority,
                    categories,
                    requests_per_minute: 10,
                    burst: 3,
                    max_queries_per_hour: None,
                    interactive_reserve: None,
                    hunt_enabled: false,
                    privacy,
                    api_key_slot: None,
                    api_user_slot: None,
                    passkey_slot: None,
                    cookie_slot: None,
                    extra_params,
                    created_at: now,
                    updated_at: now,
                    seed_ratio: None,
                    seed_time_mins: None,
                    flaresolverr_enabled: false,
                });
            }
        }
    }

    let discovered = match kind {
        ArrSourceKind::Prowlarr => indexers.len(),
        _ => items.len(),
    };
    let mut imported = 0usize;
    if !dry_run && !items.is_empty() {
        for item in &items {
            item.kind.ensure_public_catalog()?;
            if crate::is_restricted_catalog_path(&item.root_path) {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
        }
        let existing = db.list_catalog_items(Some(items[0].kind)).await?;
        let mut to_insert: Vec<CatalogItem> = Vec::new();
        for item in &items {
            if existing
                .iter()
                .chain(to_insert.iter())
                .any(|cur| catalog_item_conflicts(cur, item))
            {
                continue;
            }
            to_insert.push(item.clone());
        }
        if !to_insert.is_empty() {
            db.upsert_catalog_items_batch(&to_insert).await?;
            imported = to_insert.len();
        }
    }
    if !dry_run && !prowlarr_rows.is_empty() {
        let existing = db.list_native_indexers().await?;
        let mut inserted: Vec<NativeIndexerRow> = Vec::new();
        for row in prowlarr_rows {
            if existing
                .iter()
                .chain(inserted.iter())
                .any(|cur| cur.id == row.id || cur.name.eq_ignore_ascii_case(&row.name))
            {
                continue;
            }
            db.upsert_native_indexer(&row).await?;
            inserted.push(row);
        }
        imported = imported.saturating_add(inserted.len());
    }

    Ok(ArrImportSummary {
        source: kind.as_str().to_string(),
        dry_run,
        discovered,
        imported,
        indexers,
        items,
    })
}

pub async fn validate_arr_snapshot_file(snapshot: &Path) -> Result<()> {
    read_bounded_snapshot_array(snapshot).await.map(|_| ())
}

async fn read_bounded_snapshot_bytes(snapshot: &Path) -> Result<Vec<u8>> {
    let path = snapshot.to_path_buf();
    tokio::task::spawn_blocking(move || read_bounded_snapshot_bytes_sync(&path))
        .await
        .map_err(|_| MonarrError::Internal("arr snapshot reader task failed".into()))?
}

async fn read_bounded_snapshot_array(snapshot: &Path) -> Result<Vec<Value>> {
    let buf = read_bounded_snapshot_bytes(snapshot).await?;
    let rows: Vec<Value> = serde_json::from_slice(&buf)
        .map_err(|_| MonarrError::Parse("arr snapshot must be a valid JSON array".into()))?;
    if rows.iter().any(|r| !r.is_object()) {
        return Err(MonarrError::Parse(
            "arr snapshot array elements must be JSON objects".into(),
        ));
    }
    Ok(rows)
}

pub(super) async fn read_bounded_snapshot_object(snapshot: &Path) -> Result<Value> {
    let buf = read_bounded_snapshot_bytes(snapshot).await?;
    let val: Value = serde_json::from_slice(&buf)
        .map_err(|_| MonarrError::Parse("arr snapshot must be a valid JSON object".into()))?;
    if !val.is_object() {
        return Err(MonarrError::Parse(
            "arr snapshot must be a valid JSON object".into(),
        ));
    }
    Ok(val)
}

fn read_bounded_snapshot_bytes_sync(snapshot: &Path) -> Result<Vec<u8>> {
    let meta_before = std::fs::symlink_metadata(snapshot)
        .map_err(|_| MonarrError::Policy("arr snapshot file unavailable".into()))?;
    if meta_before.file_type().is_symlink() {
        return Err(MonarrError::Policy("arr snapshot symlink rejected".into()));
    }
    if !meta_before.file_type().is_file() {
        return Err(MonarrError::Policy(
            "arr snapshot must be a regular file".into(),
        ));
    }
    if meta_before.len() > MAX_SNAPSHOT_BYTES as u64 {
        return Err(MonarrError::Policy(
            "arr snapshot exceeds 16 MiB limit".into(),
        ));
    }

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(unix_open_flags());
    }
    let file = open_opts
        .open(snapshot)
        .map_err(|_| MonarrError::Policy("arr snapshot file unavailable".into()))?;
    let meta_opened = file
        .metadata()
        .map_err(|_| MonarrError::Policy("arr snapshot file unavailable".into()))?;
    if !meta_opened.file_type().is_file() || !metadata_matches(&meta_before, &meta_opened) {
        return Err(MonarrError::Policy(
            "arr snapshot changed before read".into(),
        ));
    }

    let mut buf = Vec::with_capacity((meta_before.len() as usize).min(MAX_SNAPSHOT_BYTES));
    (&file)
        .take((MAX_SNAPSHOT_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| MonarrError::Policy("arr snapshot read failed".into()))?;
    if buf.len() > MAX_SNAPSHOT_BYTES {
        return Err(MonarrError::Policy(
            "arr snapshot exceeds 16 MiB limit".into(),
        ));
    }

    let meta_after = file
        .metadata()
        .map_err(|_| MonarrError::Policy("arr snapshot changed during read".into()))?;
    let path_after = std::fs::symlink_metadata(snapshot)
        .map_err(|_| MonarrError::Policy("arr snapshot changed during read".into()))?;
    if path_after.file_type().is_symlink()
        || !meta_after.file_type().is_file()
        || meta_after.len() != buf.len() as u64
        || !metadata_matches(&meta_before, &meta_after)
        || !metadata_matches(&meta_before, &path_after)
    {
        return Err(MonarrError::Policy(
            "arr snapshot changed during read".into(),
        ));
    }

    Ok(buf)
}

fn metadata_matches(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    if a.len() != b.len() || a.modified().ok() != b.modified().ok() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if a.dev() != b.dev() || a.ino() != b.ino() {
            return false;
        }
    }
    true
}

#[cfg(unix)]
const fn unix_open_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0x0004 | 0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o100000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

fn is_restricted_or_path_alias_row(row: &Value) -> bool {
    if crate::is_restricted_arr_row(row) {
        return true;
    }
    for alias_key in [
        "folder",
        "folderName",
        "folder_name",
        "rootPath",
        "root_path",
        "libraryPath",
        "library_path",
    ] {
        if let Some(p) = row
            .get(alias_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if crate::is_restricted_catalog_path(Path::new(p)) {
                return true;
            }
        }
    }
    false
}

fn extract_validated_imdb_id(row: &Value) -> Option<String> {
    let raw = row.get("imdbId").and_then(Value::as_str)?.trim();
    let rest = raw.strip_prefix("tt").or_else(|| raw.strip_prefix("TT"))?;
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("tt{rest}"))
    } else {
        None
    }
}

fn deterministic_arr_item_id(
    prefix: &str,
    primary_num: Option<(&str, u64)>,
    secondary_num: Option<(&str, u64)>,
    imdb_id: Option<&str>,
) -> String {
    if let Some((scheme, id)) = primary_num {
        format!("{prefix}:{scheme}:{id}")
    } else if let Some(imdb) = imdb_id {
        format!("{prefix}:imdb:{imdb}")
    } else if let Some((scheme, id)) = secondary_num {
        format!("{prefix}:{scheme}:{id}")
    } else {
        Uuid::new_v4().to_string()
    }
}

fn sanitize_prowlarr_slug(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "indexer".to_string()
    } else {
        trimmed.to_string()
    }
}

fn extract_prowlarr_categories(row: &Value) -> Vec<u32> {
    let mut cats = Vec::new();
    if let Some(arr) = row
        .pointer("/capabilities/categories")
        .and_then(Value::as_array)
    {
        for entry in arr {
            if let Some(id) = entry
                .as_u64()
                .or_else(|| entry.get("id").and_then(Value::as_u64))
                .and_then(|v| u32::try_from(v).ok())
            {
                cats.push(id);
            }
        }
    }
    if cats.is_empty() {
        if let Some(fields) = row.get("fields").and_then(Value::as_array) {
            for field in fields {
                if field
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case("categories"))
                {
                    if let Some(arr) = field.get("value").and_then(Value::as_array) {
                        for c in arr {
                            if let Some(id) = c.as_u64().and_then(|v| u32::try_from(v).ok()) {
                                cats.push(id);
                            }
                        }
                    }
                }
            }
        }
    }
    cats.sort_unstable();
    cats.dedup();
    cats
}

fn sanitize_safe_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let prefix = trimmed.get(..10)?;
    if !prefix.is_ascii() {
        return None;
    }
    NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok()?;
    Some(prefix.to_string())
}

fn sanitize_artwork_url(raw: &str) -> Option<String> {
    let mut parsed =
        monarr_kernel::validate_http_url_with_policy(raw.trim(), IpScopePolicy::PublicOnly).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    let clean_host = host.trim_matches(['[', ']']).trim_end_matches('.');
    if clean_host.parse::<std::net::IpAddr>().is_err() && !clean_host.contains('.') {
        return None;
    }
    for (k, _) in parsed.query_pairs() {
        let lower = k.to_ascii_lowercase();
        if lower.contains("apikey")
            || lower.contains("api_key")
            || lower.contains("token")
            || lower.contains("password")
            || lower.contains("passkey")
            || lower.contains("secret")
            || lower.contains("cookie")
        {
            return None;
        }
    }
    if parsed.scheme() == "http" && parsed.set_scheme("https").is_err() {
        return None;
    }
    Some(parsed.to_string())
}

fn extract_safe_arr_artwork_urls(row: &Value) -> (Option<String>, Option<String>) {
    let mut poster_url: Option<String> = None;
    let mut fanart_url: Option<String> = None;

    if let Some(images) = row.get("images").and_then(Value::as_array) {
        for img in images {
            let cover = img
                .get("coverType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let Some(url) = img
                .get("remoteUrl")
                .and_then(Value::as_str)
                .and_then(sanitize_artwork_url)
            else {
                continue;
            };
            if cover.eq_ignore_ascii_case("poster") && poster_url.is_none() {
                poster_url = Some(url);
            } else if (cover.eq_ignore_ascii_case("fanart") || cover.eq_ignore_ascii_case("banner"))
                && fanart_url.is_none()
            {
                fanart_url = Some(url);
            }
        }
    }
    if poster_url.is_none() {
        poster_url = row
            .get("poster_url")
            .and_then(Value::as_str)
            .and_then(sanitize_artwork_url);
    }
    (poster_url, fanart_url)
}

fn catalog_item_conflicts(existing: &CatalogItem, candidate: &CatalogItem) -> bool {
    if existing.kind != candidate.kind {
        return false;
    }
    if existing.id == candidate.id {
        return true;
    }
    let ext_a = existing
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ext_b = candidate
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(a), Some(b)) = (ext_a, ext_b) {
        if a.eq_ignore_ascii_case(b) {
            return true;
        }
    }
    for key in ["tvdb_id", "tmdb_id"] {
        if let (Some(a), Some(b)) = (
            existing
                .metadata_json
                .get(key)
                .and_then(Value::as_u64)
                .filter(|&v| v > 0),
            candidate
                .metadata_json
                .get(key)
                .and_then(Value::as_u64)
                .filter(|&v| v > 0),
        ) {
            if a == b {
                return true;
            }
        }
    }
    if let (Some(a), Some(b)) = (
        existing
            .metadata_json
            .get("imdb_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        candidate
            .metadata_json
            .get("imdb_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        if a.eq_ignore_ascii_case(b) {
            return true;
        }
    }
    let norm_path = |p: &Path| {
        p.to_string_lossy()
            .trim()
            .trim_end_matches(['/', '\\'])
            .to_string()
    };
    let a_path = norm_path(&existing.root_path);
    let b_path = norm_path(&candidate.root_path);
    if !a_path.is_empty() && !b_path.is_empty() && a_path == b_path {
        return true;
    }
    // Two items with valid distinct external IDs must not collide solely by title and year.
    if ext_a.is_some() && ext_b.is_some() {
        return false;
    }
    existing
        .title
        .trim()
        .eq_ignore_ascii_case(candidate.title.trim())
        && existing.year == candidate.year
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_snapshot(dir: &Path, name: &str, value: &Value) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        path
    }

    #[tokio::test]
    async fn imports_sonarr_radarr_and_prowlarr_non_destructively() {
        let dir = tempdir().unwrap();
        let sonarr_snap = write_snapshot(
            dir.path(),
            "sonarr.json",
            &json!([{
                "title": "Severance",
                "year": 2022,
                "imdbId": "tt11280740",
                "monitored": true,
                "path": "/data/tv/Severance",
                "nextAiring": "2026-01-17T00:00:00Z",
                "statistics": { "episodeFileCount": 9 }
            }]),
        );
        let radarr_snap = write_snapshot(
            dir.path(),
            "radarr.json",
            &json!([{
                "title": "Arrival",
                "year": 2016,
                "tmdbId": 329865,
                "imdbId": "tt2543164",
                "monitored": true,
                "path": "/data/movies/Arrival (2016)",
                "rootFolderPath": "/data/movies",
                "minimumAvailability": "inCinemas",
                "inCinemas": "2016-11-11T00:00:00Z",
                "hasFile": false,
                "digitalRelease": "2017-01-31T00:00:00Z",
                "runtime": 116,
                "certification": "PG-13",
                "studio": "Paramount Pictures",
                "originalLanguage": { "name": "English" },
                "collection": { "tmdbId": 422837, "title": "Sci-Fi Collection" },
                "images": [{ "coverType": "poster", "remoteUrl": "https://image.tmdb.org/t/p/original/arrival-poster.jpg" }]
            }]),
        );
        let prowlarr_snap = write_snapshot(
            dir.path(),
            "prowlarr.json",
            &json!([{
                "id": 7,
                "name": "ExampleTracker",
                "protocol": "torrent",
                "enable": true
            }]),
        );

        let db = Database::open_in_memory().unwrap();

        // Dry-run Sonarr does not persist.
        let dry = import_arr_snapshot(ArrSourceKind::Sonarr, &sonarr_snap, &db, true)
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.discovered, 1);
        assert_eq!(dry.imported, 0);
        assert!(!dry.items[0].monitored);
        assert_eq!(dry.items[0].status, "unmonitored");
        assert!(dry.items[0].root_path.as_os_str().is_empty());
        assert_eq!(dry.items[0].metadata_json["source_monitored"], true);
        assert_eq!(dry.items[0].metadata_json["source_has_file"], true);
        assert!(db.list_catalog_items(None).await.unwrap().is_empty());

        // Apply Radarr persists movie with release_date metadata.
        let applied = import_arr_snapshot(ArrSourceKind::Radarr, &radarr_snap, &db, false)
            .await
            .unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.imported, 1);
        let stored = db.list_catalog_items(Some(MediaKind::Movie)).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].title, "Arrival");
        assert!(!stored[0].monitored);
        assert_eq!(stored[0].status, "unmonitored");
        assert!(stored[0].root_path.as_os_str().is_empty());
        assert!(stored[0].metadata_json.get("root_folder_path").is_none());
        assert_eq!(stored[0].metadata_json["release_date"], "2017-01-31");
        assert_eq!(
            stored[0].metadata_json["minimum_availability"],
            "in_cinemas"
        );
        assert_eq!(stored[0].metadata_json["minimumAvailability"], "inCinemas");
        assert_eq!(stored[0].metadata_json["collection_tmdb_id"], 422837);
        assert_eq!(stored[0].metadata_json["certification"], "PG-13");
        assert_eq!(stored[0].metadata_json["runtime_mins"], 116);
        assert_eq!(
            stored[0].metadata_json["poster_url"],
            "https://image.tmdb.org/t/p/original/arrival-poster.jpg"
        );

        // Prowlarr returns redacted inactive Torznab config stub without persisting secrets.
        let prowl = import_arr_snapshot(ArrSourceKind::Prowlarr, &prowlarr_snap, &db, true)
            .await
            .unwrap();
        assert_eq!(prowl.discovered, 1);
        assert_eq!(prowl.imported, 0);
        assert_eq!(prowl.indexers[0]["kind"], "torznab");
        assert_eq!(prowl.indexers[0]["url"], "[REDACTED]");
        assert_eq!(prowl.indexers[0]["api_key"], "[REDACTED]");
        assert_eq!(prowl.indexers[0]["enabled"], false);
        assert_eq!(prowl.indexers[0]["needsCredentials"], true);
        assert!(db.list_native_indexers().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn import_arr_snapshot_rejects_unsafe_inputs_and_redacts_secrets() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();

        let valid = write_snapshot(dir.path(), "valid.json", &json!([]));

        #[cfg(unix)]
        {
            let link_path = dir.path().join("symlink.json");
            std::os::unix::fs::symlink(&valid, &link_path).unwrap();
            let err = import_arr_snapshot(ArrSourceKind::Sonarr, &link_path, &db, true)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert!(!err.to_string().contains("symlink.json"));
        }

        // Directory is rejected as non-regular file without leaking path.
        let dir_err = import_arr_snapshot(ArrSourceKind::Radarr, dir.path(), &db, true)
            .await
            .unwrap_err();
        assert!(matches!(dir_err, MonarrError::Policy(_)));
        assert!(!dir_err
            .to_string()
            .contains(&dir.path().display().to_string()));

        // Malformed JSON or non-array root is rejected without leaking content/secrets.
        let obj_path = dir.path().join("object.json");
        std::fs::write(
            &obj_path,
            br#"{"apiKey":"super-secret-key","url":"http://127.0.0.1:8989"}"#,
        )
        .unwrap();
        let parse_err = import_arr_snapshot(ArrSourceKind::Sonarr, &obj_path, &db, true)
            .await
            .unwrap_err();
        assert!(matches!(parse_err, MonarrError::Parse(_)));
        assert!(!parse_err.to_string().contains("super-secret-key"));
        assert!(!parse_err.to_string().contains("object.json"));

        // Over-limit (>16 MiB) snapshot is rejected.
        let overlimit_path = dir.path().join("overlimit.json");
        {
            let f = std::fs::File::create(&overlimit_path).unwrap();
            f.set_len((MAX_SNAPSHOT_BYTES as u64) + 1).unwrap();
        }
        let size_err = import_arr_snapshot(ArrSourceKind::Radarr, &overlimit_path, &db, true)
            .await
            .unwrap_err();
        assert!(matches!(size_err, MonarrError::Policy(_)));
        assert!(!size_err.to_string().contains("overlimit.json"));

        // Prowlarr snapshot with legacy URLs & API keys ignores them and redacts output.
        let prowlarr_secret_snap = write_snapshot(
            dir.path(),
            "prowlarr_secret.json",
            &json!([{
                "id": 9,
                "name": "PrivateTracker",
                "protocol": "usenet",
                "enable": true,
                "baseUrl": "https://prowlarr.internal.example/api",
                "apiKey": "secret-prowlarr-token"
            }]),
        );
        let summary =
            import_arr_snapshot(ArrSourceKind::Prowlarr, &prowlarr_secret_snap, &db, false)
                .await
                .unwrap();
        assert_eq!(summary.discovered, 1);
        assert_eq!(summary.imported, 1);
        assert_eq!(summary.indexers[0]["kind"], "newznab");
        assert_eq!(summary.indexers[0]["url"], "[REDACTED]");
        assert_eq!(summary.indexers[0]["api_key"], "[REDACTED]");
        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("secret-prowlarr-token"));
        assert!(!serialized.contains("prowlarr.internal.example"));
    }

    #[tokio::test]
    async fn p13a_import_from_arr_excludes_restricted_records_and_paths_preserving_normal() {
        let dir = tempdir().unwrap();
        let sonarr_snap = write_snapshot(
            dir.path(),
            "sonarr_p13a.json",
            &json!([
                {
                    "title": "Severance",
                    "year": 2022,
                    "imdbId": "tt11280740",
                    "monitored": true,
                    "path": "/data/tv/Severance",
                    "rootFolderPath": "/data/tv",
                    "seriesType": "standard"
                },
                {
                    "title": "Restricted Path Show",
                    "path": "/data/adult/Restricted Path Show",
                    "rootFolderPath": "/data/tv"
                },
                {
                    "title": "Restricted Root Show",
                    "path": "/data/tv/Restricted Root Show",
                    "rootFolderPath": " /data/XXX "
                },
                {
                    "title": "Restricted Kind Alias Show",
                    "kind": " Adult ",
                    "path": "/data/tv/Alias Show"
                },
                {
                    "title": "Restricted SeriesType Show",
                    "seriesType": "Whisparr",
                    "path": "/data/tv/Whisparr Show"
                }
            ]),
        );
        let radarr_snap = write_snapshot(
            dir.path(),
            "radarr_p13a.json",
            &json!([
                {
                    "title": "Arrival",
                    "year": 2016,
                    "tmdbId": 329865,
                    "imdbId": "tt2543164",
                    "monitored": true,
                    "path": "/data/movies/Arrival (2016)",
                    "rootFolderPath": "/data/movies",
                    "genres": ["Sci-Fi", "Young Adult"]
                },
                {
                    "title": "Restricted Adult Flag",
                    "adult": true,
                    "path": "/data/movies/Hidden"
                },
                {
                    "title": "Restricted Whisparr Path",
                    "path": "/data/Whisparr/Hidden"
                },
                {
                    "title": "Restricted Root Folder",
                    "path": "/data/movies/Hidden2",
                    "rootFolderPath": "/data/Adult"
                },
                {
                    "title": "Restricted Genre Movie",
                    "genres": ["Adult"],
                    "path": "/data/movies/Hidden3"
                },
                {
                    "title": "Restricted Kind Movie",
                    "kind": " xxx ",
                    "path": "/data/movies/Hidden4"
                }
            ]),
        );

        let db = Database::open_in_memory().unwrap();

        let dry_tv = import_arr_snapshot(ArrSourceKind::Sonarr, &sonarr_snap, &db, true)
            .await
            .unwrap();
        assert_eq!(dry_tv.discovered, 1);
        assert_eq!(dry_tv.imported, 0);
        assert_eq!(dry_tv.items[0].title, "Severance");

        let applied_tv = import_arr_snapshot(ArrSourceKind::Sonarr, &sonarr_snap, &db, false)
            .await
            .unwrap();
        assert_eq!(applied_tv.discovered, 1);
        assert_eq!(applied_tv.imported, 1);

        let applied_movie = import_arr_snapshot(ArrSourceKind::Radarr, &radarr_snap, &db, false)
            .await
            .unwrap();
        assert_eq!(applied_movie.discovered, 1);
        assert_eq!(applied_movie.imported, 1);
        assert_eq!(applied_movie.items[0].title, "Arrival");

        let stored = db.list_catalog_items(None).await.unwrap();
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().any(|i| i.title == "Severance"));
        assert!(stored.iter().any(|i| i.title == "Arrival"));
    }

    #[tokio::test]
    async fn import_arr_snapshot_is_idempotent_and_does_not_overwrite_existing_items() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let existing = CatalogItem {
            id: "existing-arrival-id".to_string(),
            kind: MediaKind::Movie,
            title: "Arrival".to_string(),
            year: Some(2016),
            external_id: Some("tt2543164".to_string()),
            monitored: false,
            quality_profile: "custom-uhd".to_string(),
            root_path: PathBuf::from("/data/movies/Arrival (2016)"),
            status: "available".to_string(),
            metadata_json: json!({"custom": true}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&existing).await.unwrap();

        // Conflicting snapshot (matches existing external_id/path/title+year) + intra-snapshot dupes.
        let snap = write_snapshot(
            dir.path(),
            "movies_repeat.json",
            &json!([
                {
                    "title": "Arrival",
                    "year": 2016,
                    "imdbId": "tt2543164",
                    "monitored": true,
                    "path": "/data/movies/Arrival (2016)",
                    "hasFile": false
                },
                {
                    "title": "Dune",
                    "year": 2021,
                    "imdbId": "tt1160419",
                    "monitored": true,
                    "path": "/data/movies/Dune (2021)",
                    "hasFile": true
                },
                {
                    "title": "Dune",
                    "year": 2021,
                    "imdbId": "tt1160419",
                    "monitored": false,
                    "path": "/data/movies/Dune (2021)",
                    "hasFile": false
                }
            ]),
        );

        let first = import_arr_snapshot(ArrSourceKind::Radarr, &snap, &db, false)
            .await
            .unwrap();
        assert_eq!(first.discovered, 3);
        assert_eq!(first.imported, 1);

        let repeat = import_arr_snapshot(ArrSourceKind::Radarr, &snap, &db, false)
            .await
            .unwrap();
        assert_eq!(repeat.discovered, 3);
        assert_eq!(repeat.imported, 0);

        let stored = db.list_catalog_items(Some(MediaKind::Movie)).await.unwrap();
        assert_eq!(stored.len(), 2);

        let arrival = stored.iter().find(|i| i.title == "Arrival").unwrap();
        assert_eq!(arrival.id, "existing-arrival-id");
        assert!(!arrival.monitored);
        assert_eq!(arrival.quality_profile, "custom-uhd");
        assert_eq!(arrival.status, "available");
        assert_eq!(arrival.metadata_json, json!({"custom": true}));
    }

    #[tokio::test]
    async fn import_arr_snapshot_stages_unmonitored_without_root_or_unsafe_urls() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();

        let sonarr_snap = write_snapshot(
            dir.path(),
            "sonarr_untrusted.json",
            &json!([{
                "title": "Andor",
                "year": 2022,
                "tvdbId": 391060,
                "imdbId": "tt9253284",
                "monitored": true,
                "path": "/data/tv/Andor",
                "rootFolderPath": "/data/tv",
                "firstAired": "2022-09-21T00:00:00Z",
                "statistics": { "episodeFileCount": 12 },
                "images": [
                    { "coverType": "poster", "url": "/MediaCover/1/poster.jpg" },
                    { "coverType": "poster", "remoteUrl": "http://127.0.0.1:8989/MediaCover/1/poster.jpg" },
                    { "coverType": "fanart", "remoteUrl": "https://user:pass@image.tmdb.org/t/p/original/bad.jpg" }
                ]
            }]),
        );
        let radarr_snap = write_snapshot(
            dir.path(),
            "radarr_untrusted.json",
            &json!([{
                "title": "Dune",
                "year": 2021,
                "tmdbId": 438631,
                "imdbId": "tt1160419",
                "monitored": true,
                "hasFile": true,
                "path": "/data/movies/Dune (2021)",
                "rootFolderPath": "/data/movies",
                "digitalRelease": "2021-10-22T00:00:00Z",
                "images": [
                    { "coverType": "poster", "remoteUrl": "https://image.tmdb.org/t/p/original/dune.jpg?apikey=secret" },
                    { "coverType": "fanart", "remoteUrl": "https://image.tmdb.org/t/p/original/dune-fanart.jpg" }
                ]
            }]),
        );

        import_arr_snapshot(ArrSourceKind::Sonarr, &sonarr_snap, &db, false)
            .await
            .unwrap();
        import_arr_snapshot(ArrSourceKind::Radarr, &radarr_snap, &db, false)
            .await
            .unwrap();

        let tv = db.list_catalog_items(Some(MediaKind::Tv)).await.unwrap();
        assert_eq!(tv.len(), 1);
        assert_eq!(tv[0].id, "sonarr:tvdb:391060");
        assert!(!tv[0].monitored);
        assert_eq!(tv[0].status, "unmonitored");
        assert!(tv[0].root_path.as_os_str().is_empty());
        assert!(tv[0].metadata_json["poster_url"].is_null());
        assert!(tv[0].metadata_json["fanart_url"].is_null());
        assert_eq!(tv[0].metadata_json["source_monitored"], true);
        assert_eq!(tv[0].metadata_json["source_has_file"], true);
        assert_eq!(tv[0].metadata_json["release_date"], "2022-09-21");

        let movies = db.list_catalog_items(Some(MediaKind::Movie)).await.unwrap();
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].id, "radarr:tmdb:438631");
        assert!(!movies[0].monitored);
        assert_eq!(movies[0].status, "unmonitored");
        assert!(movies[0].root_path.as_os_str().is_empty());
        assert!(movies[0].metadata_json.get("root_folder_path").is_none());
        assert!(movies[0].metadata_json["poster_url"].is_null());
        assert_eq!(
            movies[0].metadata_json["fanart_url"],
            "https://image.tmdb.org/t/p/original/dune-fanart.jpg"
        );
        assert_eq!(movies[0].metadata_json["source_monitored"], true);
        assert_eq!(movies[0].metadata_json["source_has_file"], true);
    }

    #[tokio::test]
    async fn import_arr_snapshot_preserves_distinct_namesakes_without_false_collision() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();

        let snap = write_snapshot(
            dir.path(),
            "namesakes.json",
            &json!([
                {
                    "title": "Beauty and the Beast",
                    "year": 2014,
                    "tmdbId": 197796,
                    "imdbId": "tt2316801"
                },
                {
                    "title": "Beauty and the Beast",
                    "year": 2014,
                    "tmdbId": 999999,
                    "imdbId": "tt9999999"
                }
            ]),
        );

        let first = import_arr_snapshot(ArrSourceKind::Radarr, &snap, &db, false)
            .await
            .unwrap();
        assert_eq!(first.discovered, 2);
        assert_eq!(first.imported, 2);

        let repeat = import_arr_snapshot(ArrSourceKind::Radarr, &snap, &db, false)
            .await
            .unwrap();
        assert_eq!(repeat.discovered, 2);
        assert_eq!(repeat.imported, 0);

        let stored = db.list_catalog_items(Some(MediaKind::Movie)).await.unwrap();
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().any(|i| i.id == "radarr:tmdb:197796"));
        assert!(stored.iter().any(|i| i.id == "radarr:tmdb:999999"));
    }

    #[tokio::test]
    async fn import_arr_snapshot_does_not_overwrite_active_existing_item() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let existing = CatalogItem {
            id: "existing-andor-id".to_string(),
            kind: MediaKind::Tv,
            title: "Andor".to_string(),
            year: Some(2022),
            external_id: Some("tt9253284".to_string()),
            monitored: true,
            quality_profile: "uhd-bluray".to_string(),
            root_path: PathBuf::from("/library/tv/Andor"),
            status: "available".to_string(),
            metadata_json: json!({"verified": true}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&existing).await.unwrap();

        let snap = write_snapshot(
            dir.path(),
            "sonarr_existing.json",
            &json!([{
                "title": "Andor",
                "year": 2022,
                "tvdbId": 391060,
                "imdbId": "tt9253284",
                "monitored": false,
                "path": "/old/tv/Andor"
            }]),
        );

        let summary = import_arr_snapshot(ArrSourceKind::Sonarr, &snap, &db, false)
            .await
            .unwrap();
        assert_eq!(summary.discovered, 1);
        assert_eq!(summary.imported, 0);

        let stored = db.list_catalog_items(Some(MediaKind::Tv)).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, "existing-andor-id");
        assert!(stored[0].monitored);
        assert_eq!(stored[0].status, "available");
        assert_eq!(stored[0].quality_profile, "uhd-bluray");
        assert_eq!(stored[0].root_path, PathBuf::from("/library/tv/Andor"));
        assert_eq!(stored[0].metadata_json, json!({"verified": true}));
    }

    #[tokio::test]
    async fn import_arr_snapshot_prowlarr_dry_run_and_apply_are_inactive_redacted_and_idempotent() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();

        let snap = write_snapshot(
            dir.path(),
            "prowlarr_inactive.json",
            &json!([
                {
                    "id": 11,
                    "name": "AlphaTracker",
                    "protocol": "torrent",
                    "privacy": "private",
                    "priority": 15,
                    "enable": true,
                    "baseUrl": "https://prowlarr.internal.example/11/api",
                    "apiKey": "secret-prowlarr-key-11",
                    "fields": [
                        { "name": "baseUrl", "value": "https://alpha.tracker.example" },
                        { "name": "apiKey", "value": "alpha-secret-token" },
                        { "name": "proxyUrl", "value": "http://proxy.internal.example:8118" },
                        { "name": "categories", "value": [5000, 5040] }
                    ]
                },
                {
                    "id": 12,
                    "name": "BetaUsenet",
                    "protocol": "usenet",
                    "privacy": "semi-private",
                    "enable": true,
                    "baseUrl": "https://prowlarr.internal.example/12/api",
                    "apiKey": "secret-prowlarr-key-12"
                }
            ]),
        );

        // dry_run = true writes 0 DB rows.
        let dry = import_arr_snapshot(ArrSourceKind::Prowlarr, &snap, &db, true)
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.discovered, 2);
        assert_eq!(dry.imported, 0);
        assert_eq!(dry.indexers.len(), 2);
        assert_eq!(dry.indexers[0]["enabled"], false);
        assert_eq!(dry.indexers[0]["needsCredentials"], true);
        assert_eq!(dry.indexers[0]["url"], "[REDACTED]");
        assert_eq!(dry.indexers[0]["api_key"], "[REDACTED]");
        assert!(db.list_native_indexers().await.unwrap().is_empty());

        // dry_run = false (--apply) persists disabled rows with zero plaintext secrets or legacy URLs.
        let apply1 = import_arr_snapshot(ArrSourceKind::Prowlarr, &snap, &db, false)
            .await
            .unwrap();
        assert!(!apply1.dry_run);
        assert_eq!(apply1.discovered, 2);
        assert_eq!(apply1.imported, 2);

        let rows_after_1 = db.list_native_indexers().await.unwrap();
        assert_eq!(rows_after_1.len(), 2);
        for row in &rows_after_1 {
            assert!(!row.enabled, "imported Prowlarr indexer must stay disabled");
            assert!(!row.hunt_enabled);
            assert!(row.url.is_empty(), "legacy proxy/base URL must not persist");
            assert!(row.api_key_slot.is_none());
            assert!(row.api_user_slot.is_none());
            assert!(row.passkey_slot.is_none());
            assert!(row.cookie_slot.is_none());
            assert_eq!(
                row.extra_params.get("needsCredentials").map(String::as_str),
                Some("true")
            );
            assert_eq!(
                row.extra_params.get("imported_from").map(String::as_str),
                Some("prowlarr")
            );
        }
        let alpha = rows_after_1
            .iter()
            .find(|r| r.id == "prowlarr-11")
            .expect("prowlarr-11 persisted");
        assert_eq!(alpha.kind, "torznab");
        assert_eq!(alpha.priority, 15);
        assert_eq!(alpha.categories, vec![5000, 5040]);

        let serialized_rows = serde_json::to_string(&rows_after_1).unwrap();
        for forbidden in [
            "secret-prowlarr-key-11",
            "secret-prowlarr-key-12",
            "alpha-secret-token",
            "prowlarr.internal.example",
            "alpha.tracker.example",
            "proxy.internal.example",
        ] {
            assert!(
                !serialized_rows.contains(forbidden),
                "persisted row leaked {forbidden}"
            );
        }

        // Simulate operator enabling/customizing one row; 2x replay must be idempotent and non-destructive.
        let mut reviewed = alpha.clone();
        reviewed.enabled = true;
        reviewed.url = "https://reviewed.direct.example".to_string();
        db.upsert_native_indexer(&reviewed).await.unwrap();

        let apply2 = import_arr_snapshot(ArrSourceKind::Prowlarr, &snap, &db, false)
            .await
            .unwrap();
        assert_eq!(apply2.discovered, 2);
        assert_eq!(apply2.imported, 0);

        let rows_after_2 = db.list_native_indexers().await.unwrap();
        assert_eq!(rows_after_2.len(), 2);
        let alpha_after_2 = rows_after_2.iter().find(|r| r.id == "prowlarr-11").unwrap();
        assert!(alpha_after_2.enabled);
        assert_eq!(alpha_after_2.url, "https://reviewed.direct.example");
    }
}
