use chrono::Utc;
use monarr_core::{ExternalIdScheme, MediaKind, MonarrError, Result};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::{CatalogDriftSummary, Database};
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_DRIFT_BUCKET_LEN: usize = 200;
const DRIFT_MOUNT_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const KV_ACTIVE_SERVER_SCOPE: &str = "plex.active_server_scope.v1";
const KV_DRIFT_IGNORES_PREFIX: &str = "plex.drift_ignores.v1.";
const KV_MANUAL_LINKS_PREFIX: &str = "plex.manual_links.v1.";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlexDriftIgnoreEntry {
    pub key: String,
    pub target_kind: String,
    pub rating_key: Option<String>,
    pub catalog_item_id: Option<String>,
    pub title: String,
    pub bucket: String,
    pub note: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlexManualLinkEntry {
    pub rating_key: String,
    pub catalog_item_id: String,
    pub accept_local_agent: bool,
    pub linked_at: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(sum.as_ref().len() * 2);
    for b in sum.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn scoped_kv_key_tx(conn: &monarr_db::rusqlite::Connection, prefix: &str) -> Result<String> {
    let scope = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![KV_ACTIVE_SERVER_SCOPE],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "default".to_string());
    Ok(format!("{prefix}{}", sha256_hex(scope.as_bytes())))
}

fn load_map_tx<T: for<'de> Deserialize<'de>>(
    conn: &monarr_db::rusqlite::Connection,
    key: &str,
) -> Result<BTreeMap<String, T>> {
    let raw = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(raw
        .and_then(|s| serde_json::from_str::<BTreeMap<String, T>>(&s).ok())
        .unwrap_or_default())
}

fn save_map_tx<T: Serialize>(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    key: &str,
    map: &BTreeMap<String, T>,
) -> Result<()> {
    let val = serde_json::to_value(map).map_err(|e| MonarrError::Internal(e.to_string()))?;
    Database::set_kv_tx(tx, key, &val)
}

fn is_local_agent(guids: &[String]) -> bool {
    guids.is_empty()
        || guids
            .iter()
            .all(|g| g.starts_with("local://") || g.starts_with("com.plexapp.agents.none"))
}

fn validate_ignore_key(raw: &str) -> Result<(&'static str, String)> {
    let trimmed = raw.trim();
    if let Some(rk) = trimmed.strip_prefix("plex:") {
        let valid = crate::client::validate_rating_key(rk)?;
        return Ok(("plex", valid.to_string()));
    }
    if let Some(cid) = trimmed.strip_prefix("missing:") {
        let cid_trim = cid.trim();
        if cid_trim.is_empty()
            || cid_trim.len() > 160
            || cid_trim
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(MonarrError::Parse("invalid missing catalog_item_id".into()));
        }
        return Ok(("missing", cid_trim.to_string()));
    }
    Err(MonarrError::Parse(
        "invalid drift ignore key (expected plex:<rating_key> or missing:<catalog_item_id>)".into(),
    ))
}

fn sanitize_note(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(200)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

const VISIBLE_PLEX_ITEM_SQL: &str = "NOT (
    (
        catalog_item_id IS NOT NULL
        AND TRIM(catalog_item_id) != ''
        AND EXISTS (
            SELECT 1 FROM catalog_items c
            WHERE TRIM(c.id) = TRIM(plex_items.catalog_item_id)
              AND monarr_restricted_kind(c.kind)
        )
    )
    OR (
        catalog_node_id IS NOT NULL
        AND TRIM(catalog_node_id) != ''
        AND EXISTS (
            SELECT 1 FROM catalog_nodes n
            JOIN catalog_items c ON TRIM(c.id) = TRIM(n.catalog_item_id)
            WHERE TRIM(n.id) = TRIM(plex_items.catalog_node_id)
              AND monarr_restricted_kind(c.kind)
        )
    )
)";

pub async fn load_manual_links(db: &Database) -> Result<BTreeMap<String, PlexManualLinkEntry>> {
    db.with_conn(|conn| {
        let key = scoped_kv_key_tx(conn, KV_MANUAL_LINKS_PREFIX)?;
        load_map_tx(conn, &key)
    })
    .await
}

pub async fn load_drift_ignores(db: &Database) -> Result<BTreeMap<String, PlexDriftIgnoreEntry>> {
    db.with_conn(|conn| {
        let key = scoped_kv_key_tx(conn, KV_DRIFT_IGNORES_PREFIX)?;
        load_map_tx(conn, &key)
    })
    .await
}

pub async fn set_manual_link(
    db: &Database,
    rating_key: &str,
    catalog_item_id: Option<&str>,
    accept_local_agent: bool,
) -> Result<Value> {
    let rk = crate::client::validate_rating_key(rating_key)?.to_string();
    let cid_opt = match catalog_item_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => {
            if c.len() > 160
                || c.bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            {
                return Err(MonarrError::Parse("invalid catalog_item_id".into()));
            }
            Some(c.to_string())
        }
        None => None,
    };

    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let item_type: Option<String> = tx
            .query_row(
                &format!(
                    "SELECT item_type FROM plex_items WHERE rating_key = ?1 AND ({VISIBLE_PLEX_ITEM_SQL})"
                ),
                params![rk],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(plex_type) = item_type else {
            return Err(MonarrError::NotFound(format!(
                "plex item '{rk}' not found"
            )));
        };

        let key = scoped_kv_key_tx(&tx, KV_MANUAL_LINKS_PREFIX)?;
        let mut links: BTreeMap<String, PlexManualLinkEntry> = load_map_tx(&tx, &key)?;
        let now = Utc::now().to_rfc3339();

        let result = if let Some(cid) = cid_opt {
            let cat_kind: Option<String> = tx
                .query_row(
                    "SELECT kind FROM catalog_items
                     WHERE id = ?1 AND kind IN ('tv', 'movie') AND NOT monarr_restricted_kind(kind)",
                    params![cid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(kind_str) = cat_kind else {
                return Err(MonarrError::NotFound(format!(
                    "catalog item '{cid}' not found"
                )));
            };
            let compatible = match kind_str.as_str() {
                "movie" => plex_type == "movie",
                "tv" => matches!(plex_type.as_str(), "show" | "season" | "episode"),
                _ => false,
            };
            if !compatible {
                return Err(MonarrError::Parse(format!(
                    "cannot link plex {plex_type} to catalog {kind_str}"
                )));
            }
            let entry = PlexManualLinkEntry {
                rating_key: rk.clone(),
                catalog_item_id: cid.clone(),
                accept_local_agent,
                linked_at: now.clone(),
            };
            links.insert(rk.clone(), entry.clone());
            save_map_tx(&tx, &key, &links)?;
            tx.execute(
                "UPDATE plex_items
                 SET catalog_item_id = ?1, match_confidence = 'manual', updated_at = ?2
                 WHERE rating_key = ?3",
                params![cid, now, rk],
            )
            .map_err(db_err)?;
            json!({
                "ok": true,
                "linked": true,
                "rating_key": rk,
                "catalog_item_id": cid,
                "accept_local_agent": accept_local_agent,
                "linked_at": now,
            })
        } else {
            links.remove(&rk);
            save_map_tx(&tx, &key, &links)?;
            tx.execute(
                "UPDATE plex_items
                 SET catalog_item_id = NULL, match_confidence = NULL, updated_at = ?1
                 WHERE rating_key = ?2",
                params![now, rk],
            )
            .map_err(db_err)?;
            json!({
                "ok": true,
                "linked": false,
                "rating_key": rk,
                "catalog_item_id": Value::Null,
            })
        };

        tx.commit().map_err(db_err)?;
        Ok(result)
    })
    .await
}

pub async fn set_drift_ignore(
    db: &Database,
    key: &str,
    ignore: bool,
    note: Option<&str>,
) -> Result<Value> {
    let (target_kind, target_id) = validate_ignore_key(key)?;
    let full_key = format!("{target_kind}:{target_id}");
    let clean_note = sanitize_note(note);

    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let kv_key = scoped_kv_key_tx(&tx, KV_DRIFT_IGNORES_PREFIX)?;
        let mut ignores: BTreeMap<String, PlexDriftIgnoreEntry> = load_map_tx(&tx, &kv_key)?;

        let result = if ignore {
            let now = Utc::now().to_rfc3339();
            let entry = if target_kind == "plex" {
                let row: Option<(String, Option<String>, String, Option<String>)> = tx
                    .query_row(
                        &format!(
                            "SELECT title, catalog_item_id, guid_json, match_confidence
                             FROM plex_items
                             WHERE rating_key = ?1 AND ({VISIBLE_PLEX_ITEM_SQL})"
                        ),
                        params![target_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some((title, cat_id, guid_json, conf)) = row else {
                    return Err(MonarrError::NotFound(format!(
                        "plex item '{target_id}' not found"
                    )));
                };
                let guids: Vec<String> = serde_json::from_str(&guid_json).unwrap_or_default();
                let bucket = if is_local_agent(&guids) || conf.as_deref() == Some("fuzzy") {
                    "unmatched_in_plex"
                } else if cat_id.is_none() {
                    "plex_only"
                } else {
                    "stale_in_plex"
                };
                PlexDriftIgnoreEntry {
                    key: full_key.clone(),
                    target_kind: "plex".to_string(),
                    rating_key: Some(target_id.clone()),
                    catalog_item_id: cat_id,
                    title,
                    bucket: bucket.to_string(),
                    note: clean_note,
                    created_at: now,
                }
            } else {
                let title: Option<String> = tx
                    .query_row(
                        "SELECT title FROM catalog_items
                         WHERE id = ?1 AND kind IN ('tv', 'movie') AND NOT monarr_restricted_kind(kind)",
                        params![target_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some(title) = title else {
                    return Err(MonarrError::NotFound(format!(
                        "catalog item '{target_id}' not found"
                    )));
                };
                PlexDriftIgnoreEntry {
                    key: full_key.clone(),
                    target_kind: "missing".to_string(),
                    rating_key: None,
                    catalog_item_id: Some(target_id.clone()),
                    title,
                    bucket: "missing_in_plex".to_string(),
                    note: clean_note,
                    created_at: now,
                }
            };
            ignores.insert(full_key.clone(), entry.clone());
            save_map_tx(&tx, &kv_key, &ignores)?;
            json!({
                "ok": true,
                "ignored": true,
                "key": full_key,
                "entry": entry,
            })
        } else {
            let removed = ignores.remove(&full_key).is_some();
            save_map_tx(&tx, &kv_key, &ignores)?;
            json!({
                "ok": true,
                "ignored": false,
                "removed": removed,
                "key": full_key,
            })
        };

        tx.commit().map_err(db_err)?;
        Ok(result)
    })
    .await
}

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
    #[serde(default)]
    pub guids: Vec<String>,
    #[serde(default)]
    pub catalog_title: Option<String>,
    #[serde(default)]
    pub catalog_year: Option<u16>,
    #[serde(default)]
    pub catalog_external_ids: Vec<String>,
    #[serde(default)]
    pub catalog_path: Option<String>,
    #[serde(default)]
    pub suggested_action: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexDriftCounts {
    pub missing_in_plex: usize,
    pub unmatched_in_plex: usize,
    pub plex_only: usize,
    pub stale_in_plex: usize,
    pub total_matched: usize,
    #[serde(default)]
    pub ignored: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexDriftReport {
    pub counts: PlexDriftCounts,
    pub missing_in_plex: Vec<DriftMissingInPlexItem>,
    pub unmatched_in_plex: Vec<DriftPlexEntry>,
    pub plex_only: Vec<DriftPlexEntry>,
    pub stale_in_plex: Vec<DriftPlexEntry>,
    #[serde(default)]
    pub ignored: Vec<PlexDriftIgnoreEntry>,
}

pub async fn audit_drift(db: &Database) -> Result<PlexDriftReport> {
    let catalog = db.list_catalog_drift_summaries().await?;
    let sample_dir_by_cat = db.list_active_media_sample_dirs().await?;
    let plex_items = db.list_plex_items(None).await?;
    let sections = db.list_plex_sections().await.unwrap_or_default();
    let ignores = load_drift_ignores(db).await.unwrap_or_default();
    let manual_links = load_manual_links(db).await.unwrap_or_default();

    let catalog_by_id: HashMap<&str, &CatalogDriftSummary> = catalog
        .iter()
        .filter(|item| matches!(item.kind, MediaKind::Tv | MediaKind::Movie))
        .map(|item| (item.id.as_str(), item))
        .collect();

    let mut ext_ids_by_cat: HashMap<String, Vec<String>> = HashMap::new();
    for er in db.list_all_external_ids().await.unwrap_or_default() {
        if !catalog_by_id.contains_key(er.catalog_item_id.as_str()) {
            continue;
        }
        let scheme = match er.scheme {
            ExternalIdScheme::Tvdb => "tvdb",
            ExternalIdScheme::Tmdb => "tmdb",
            ExternalIdScheme::Imdb => "imdb",
            ExternalIdScheme::TvMaze => "tvmaze",
            _ => continue,
        };
        let list = ext_ids_by_cat.entry(er.catalog_item_id).or_default();
        let pill = format!("{scheme}:{}", er.value);
        if list.len() < 4 && !list.contains(&pill) {
            list.push(pill);
        }
    }
    for list in ext_ids_by_cat.values_mut() {
        list.sort();
    }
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
    report.counts.ignored = ignores.len();
    report.ignored = ignores
        .values()
        .take(MAX_DRIFT_BUCKET_LEN)
        .cloned()
        .collect();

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
        if ignores.contains_key(&format!("missing:{}", item.id)) {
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
        if ignores.contains_key(&format!("plex:{}", p.rating_key)) {
            continue;
        }
        let cat = p
            .catalog_item_id
            .as_deref()
            .and_then(|cid| catalog_by_id.get(cid).copied());
        let catalog_external_ids = p
            .catalog_item_id
            .as_deref()
            .and_then(|cid| ext_ids_by_cat.get(cid))
            .cloned()
            .unwrap_or_default();
        let catalog_path = if p.file_path.as_deref().is_none_or(str::is_empty) {
            cat.map(|c| {
                sample_dir_by_cat
                    .get(&c.id)
                    .cloned()
                    .unwrap_or_else(|| c.root_path.to_string_lossy().to_string())
            })
        } else {
            None
        };
        let has_local_agent = is_local_agent(&p.guids);
        let manual_accepted = manual_links.get(&p.rating_key).is_some_and(|link| {
            link.accept_local_agent
                && p.catalog_item_id.as_deref() == Some(link.catalog_item_id.as_str())
        });
        if !manual_accepted && (has_local_agent || p.match_confidence.as_deref() == Some("fuzzy")) {
            report.counts.unmatched_in_plex += 1;
            if report.unmatched_in_plex.len() < MAX_DRIFT_BUCKET_LEN {
                let suggested_action = if p.catalog_item_id.is_some() && has_local_agent {
                    "fix_or_confirm"
                } else if p.catalog_item_id.is_some() {
                    "verify_or_rematch"
                } else {
                    "fix_or_ignore"
                };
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
                    guids: p.guids.clone(),
                    catalog_title: cat.map(|c| c.title.clone()),
                    catalog_year: cat.and_then(|c| c.year),
                    catalog_external_ids: catalog_external_ids.clone(),
                    catalog_path: catalog_path.clone(),
                    suggested_action: suggested_action.to_string(),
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
                    guids: p.guids.clone(),
                    catalog_title: None,
                    catalog_year: None,
                    catalog_external_ids: Vec::new(),
                    catalog_path: None,
                    suggested_action: "link_or_add".to_string(),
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
                    guids: p.guids.clone(),
                    catalog_title: cat.map(|c| c.title.clone()),
                    catalog_year: cat.and_then(|c| c.year),
                    catalog_external_ids,
                    catalog_path,
                    suggested_action: "scan_or_empty_trash".to_string(),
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

    #[tokio::test]
    async fn drift_ignore_restore_manual_link_and_restricted_isolation() {
        let dir = tempdir().unwrap();
        let media_dir = dir.path().join("kids");
        std::fs::create_dir_all(&media_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:50".into(),
            kind: MediaKind::Tv,
            title: "Blippi and Meekah".into(),
            year: Some(2022),
            external_id: Some("tvdb:421234".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: media_dir.join("Blippi and Meekah"),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 421234 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&monarr_core::ExternalIdRef {
            catalog_item_id: "sonarr:50".into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "421234".into(),
        })
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:99".into(),
            kind: MediaKind::Movie,
            title: "Missing Movie".into(),
            year: Some(2025),
            external_id: Some("tmdb:99".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: media_dir.join("Missing Movie (2025)"),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 99 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Restricted item must never be linkable or ignorable.
        db.with_conn(move |conn| {
            let now_s = now.to_rfc3339();
            conn.execute(
                "INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                 ) VALUES ('whisparr:77', 'adult', 'Hidden', 2024, NULL, 1, 'default', '/data/x', 'available', '{}', ?1, ?1)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        db.upsert_plex_items_batch(&[
            plex_row(
                "rk-blippi",
                "show",
                "Blippi and Meekah",
                Some("sonarr:50"),
                None,
                Some("fuzzy"),
                None,
                vec!["local://blippi"],
            ),
            plex_row(
                "rk-dvr",
                "show",
                "DVR",
                None,
                None,
                None,
                None,
                vec!["local://dvr"],
            ),
        ])
        .await
        .unwrap();

        let before = audit_drift(&db).await.unwrap();
        assert_eq!(before.counts.unmatched_in_plex, 2);
        assert_eq!(before.counts.missing_in_plex, 1);
        let blippi_entry = before
            .unmatched_in_plex
            .iter()
            .find(|e| e.rating_key == "rk-blippi")
            .unwrap();
        assert_eq!(
            blippi_entry.catalog_title.as_deref(),
            Some("Blippi and Meekah")
        );
        assert_eq!(blippi_entry.catalog_external_ids, vec!["tvdb:421234"]);
        assert!(blippi_entry
            .catalog_path
            .as_deref()
            .unwrap_or("")
            .ends_with("Blippi and Meekah"));
        assert_eq!(blippi_entry.suggested_action, "fix_or_confirm");

        // Confirm manual link with accept_local_agent=true clears Blippi from unmatched.
        set_manual_link(&db, "rk-blippi", Some("sonarr:50"), true)
            .await
            .unwrap();
        // Restricted link fails closed.
        assert!(set_manual_link(&db, "rk-dvr", Some("whisparr:77"), true)
            .await
            .is_err());
        // Incompatible kind fails closed.
        assert!(set_manual_link(&db, "rk-dvr", Some("radarr:99"), true)
            .await
            .is_err());

        // Ignore DVR & missing movie.
        set_drift_ignore(&db, "plex:rk-dvr", true, Some("DVR folder"))
            .await
            .unwrap();
        set_drift_ignore(&db, "missing:radarr:99", true, Some("Not in Plex"))
            .await
            .unwrap();
        assert!(set_drift_ignore(&db, "missing:whisparr:77", true, None)
            .await
            .is_err());
        assert!(set_drift_ignore(&db, "bad:key", true, None).await.is_err());

        let after = audit_drift(&db).await.unwrap();
        assert_eq!(after.counts.unmatched_in_plex, 0);
        assert_eq!(after.counts.plex_only, 0);
        assert_eq!(after.counts.missing_in_plex, 0);
        assert_eq!(after.counts.ignored, 2);

        // Restore DVR brings it back into unmatched_in_plex and plex_only.
        set_drift_ignore(&db, "plex:rk-dvr", false, None)
            .await
            .unwrap();
        let restored = audit_drift(&db).await.unwrap();
        assert_eq!(restored.counts.unmatched_in_plex, 1);
        assert_eq!(restored.counts.plex_only, 1);
        assert_eq!(restored.counts.ignored, 1);
    }
}
