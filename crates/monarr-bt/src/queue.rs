use crate::config::EncryptionMode;
use chrono::Utc;
use monarr_core::{MonarrError, Result, TransferContentLayout, TransferInfo};
use monarr_db::Database;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const KV_QUEUE_PREFS_KEY: &str = "bt_native:queue_prefs";
pub const KV_TRANSPORT_PREFS_KEY: &str = "bt_native:transport_prefs";
pub const KV_CAT_DOWNLOAD_PATHS_KEY: &str = "bt_native:category_download_paths";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuePriorityOp {
    Top,
    Bottom,
    Increase,
    Decrease,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BtQueueConfig {
    pub queueing_enabled: bool,
    pub max_active_downloads: usize,
    pub max_active_uploads: usize,
    pub max_active_seeds: usize,
    pub max_active_torrents: usize,
    pub dont_count_slow_torrents: bool,
    pub slow_torrent_dl_rate_threshold_kib: u64,
    pub slow_torrent_ul_rate_threshold_kib: u64,
    pub slow_torrent_inactive_timer_secs: u64,
    pub global_max_unchoked_peers: usize,
    pub default_share_limits_enabled: bool,
    pub max_ratio_enabled: bool,
    pub max_ratio: f64,
    pub max_seeding_time_enabled: bool,
    pub max_seeding_time: i64,
    pub max_inactive_seeding_time_enabled: bool,
    pub max_inactive_seeding_time: i64,
    pub auto_tmm_enabled: bool,
    pub torrent_content_layout: TransferContentLayout,
    pub alt_dl_limit_bps: u64,
    pub alt_up_limit_bps: u64,
}

impl Default for BtQueueConfig {
    fn default() -> Self {
        Self {
            queueing_enabled: true,
            max_active_downloads: 5,
            max_active_uploads: 20,
            max_active_seeds: 250,
            max_active_torrents: 250,
            dont_count_slow_torrents: true,
            slow_torrent_dl_rate_threshold_kib: 2,
            slow_torrent_ul_rate_threshold_kib: 2,
            slow_torrent_inactive_timer_secs: 60,
            global_max_unchoked_peers: 20,
            default_share_limits_enabled: false,
            max_ratio_enabled: false,
            max_ratio: -1.0,
            max_seeding_time_enabled: false,
            max_seeding_time: -1,
            max_inactive_seeding_time_enabled: false,
            max_inactive_seeding_time: -1,
            auto_tmm_enabled: false,
            torrent_content_layout: TransferContentLayout::Original,
            alt_dl_limit_bps: 0,
            alt_up_limit_bps: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BtTransportPrefs {
    pub enable_dht: bool,
    pub enable_pex: bool,
    pub enable_lsd: bool,
    pub enable_utp: bool,
    pub encryption_mode: EncryptionMode,
}

impl Default for BtTransportPrefs {
    fn default() -> Self {
        Self {
            enable_dht: true,
            enable_pex: true,
            enable_lsd: false,
            enable_utp: true,
            encryption_mode: EncryptionMode::Prefer,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BtCategoryRecord {
    pub name: String,
    pub save_path: String,
    #[serde(default)]
    pub download_path: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BtTagRecord {
    pub tag: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TransferOpsRow {
    pub info_hash: String,
    pub tags: Vec<String>,
    pub info_hash_v2: Option<String>,
    pub client_state: Option<String>,
    pub queue_position: Option<u32>,
    pub ratio_limit: Option<f64>,
    pub seeding_time_limit_mins: Option<i64>,
    pub inactive_seeding_time_limit_mins: Option<i64>,
    pub last_activity_at: Option<String>,
}

/// Persistent SQLite ops store for categories, tags, queue/transport prefs, and extended
/// `transfers` metadata columns.
///
/// Always targets the caller-supplied `Database` / `rusqlite::Connection`; this module never
/// hardcodes `monarr.db`. `MonarrSwarm` callers MUST pass their dedicated `swarm.db` connection
/// (see [`ensure_swarm_ops_tables`]).
pub struct BtOpsStore;

/// Ensure `bt_categories` and `bt_tags` tables exist on the caller-provided SQLite connection.
///
/// Never hardcodes a database filename; callers for `MonarrSwarm` should prefer
/// [`ensure_swarm_ops_tables`] to reject accidental `monarr.db` targeting.
pub fn ensure_ops_tables(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bt_categories (
            name TEXT PRIMARY KEY,
            save_path TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS bt_tags (
            tag TEXT PRIMARY KEY,
            created_at TEXT NOT NULL
        );",
    )
    .map_err(|e| MonarrError::Database(e.to_string()))
}

/// Ensure `bt_categories` and `bt_tags` tables exist on a dedicated `swarm.db` connection,
/// failing closed if the connection points at `monarr.db`.
pub fn ensure_swarm_ops_tables(conn: &rusqlite::Connection) -> Result<()> {
    if let Some(db_path) = conn.path() {
        let is_monarr_db = std::path::Path::new(db_path)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("monarr.db"));
        if is_monarr_db {
            return Err(MonarrError::Policy(
                "refusing to initialize MonarrSwarm ops tables inside monarr.db; pass dedicated swarm.db connection"
                    .into(),
            ));
        }
    }
    ensure_ops_tables(conn)
}

impl BtOpsStore {
    pub async fn list_categories(db: &Database) -> Result<Vec<BtCategoryRecord>> {
        db.with_conn(|conn| {
            ensure_ops_tables(conn)?;
            let dl_paths =
                load_kv_json::<BTreeMap<String, String>>(conn, KV_CAT_DOWNLOAD_PATHS_KEY)?
                    .unwrap_or_default();
            let mut stmt = conn
                .prepare("SELECT name, save_path, updated_at FROM bt_categories ORDER BY name ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let name: String = row.get(0)?;
                    let save_path: String = row.get(1)?;
                    let updated_at: String = row.get(2)?;
                    let download_path = dl_paths.get(&name).cloned();
                    Ok(BtCategoryRecord {
                        name,
                        save_path,
                        download_path,
                        updated_at,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_category(db: &Database, name: &str) -> Result<Option<BtCategoryRecord>> {
        let name_owned = name.trim().to_string();
        if name_owned.is_empty() {
            return Ok(None);
        }
        db.with_conn(move |conn| {
            ensure_ops_tables(conn)?;
            let dl_paths =
                load_kv_json::<BTreeMap<String, String>>(conn, KV_CAT_DOWNLOAD_PATHS_KEY)?
                    .unwrap_or_default();
            conn.query_row(
                "SELECT name, save_path, updated_at FROM bt_categories WHERE name = ?1",
                params![name_owned],
                |row| {
                    let cat_name: String = row.get(0)?;
                    Ok(BtCategoryRecord {
                        download_path: dl_paths.get(&cat_name).cloned(),
                        name: cat_name,
                        save_path: row.get(1)?,
                        updated_at: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_category(
        db: &Database,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<BtCategoryRecord> {
        let name_owned = name.trim().to_string();
        if name_owned.is_empty() {
            return Err(MonarrError::Config("category name cannot be empty".into()));
        }
        let save_owned = save_path.trim().to_string();
        let dl_owned = download_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        db.with_conn(move |conn| {
            ensure_ops_tables(conn)?;
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT INTO bt_categories (name, save_path, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                   save_path = excluded.save_path,
                   updated_at = excluded.updated_at",
                params![name_owned, save_owned, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut dl_paths =
                load_kv_json::<BTreeMap<String, String>>(&tx, KV_CAT_DOWNLOAD_PATHS_KEY)?
                    .unwrap_or_default();
            if let Some(ref dlp) = dl_owned {
                dl_paths.insert(name_owned.clone(), dlp.clone());
            } else {
                dl_paths.remove(&name_owned);
            }
            save_kv_json(&tx, KV_CAT_DOWNLOAD_PATHS_KEY, &dl_paths)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(BtCategoryRecord {
                name: name_owned,
                save_path: save_owned,
                download_path: dl_owned,
                updated_at: now,
            })
        })
        .await
    }

    pub async fn remove_categories(db: &Database, names: &[String]) -> Result<usize> {
        let names_owned: Vec<String> = names
            .iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        if names_owned.is_empty() {
            return Ok(0);
        }
        db.with_conn(move |conn| {
            ensure_ops_tables(conn)?;
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut removed = 0usize;
            let mut dl_paths =
                load_kv_json::<BTreeMap<String, String>>(&tx, KV_CAT_DOWNLOAD_PATHS_KEY)?
                    .unwrap_or_default();
            {
                let mut stmt = tx
                    .prepare("DELETE FROM bt_categories WHERE name = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for name in &names_owned {
                    removed += stmt
                        .execute(params![name])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    dl_paths.remove(name);
                }
            }
            save_kv_json(&tx, KV_CAT_DOWNLOAD_PATHS_KEY, &dl_paths)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(removed)
        })
        .await
    }

    pub async fn list_tags(db: &Database) -> Result<Vec<BtTagRecord>> {
        db.with_conn(|conn| {
            ensure_ops_tables(conn)?;
            let mut stmt = conn
                .prepare("SELECT tag, created_at FROM bt_tags ORDER BY tag ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(BtTagRecord {
                        tag: row.get(0)?,
                        created_at: row.get(1)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn create_tags(db: &Database, tags: &[String]) -> Result<()> {
        let cleaned: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if cleaned.is_empty() {
            return Ok(());
        }
        db.with_conn(move |conn| {
            ensure_ops_tables(conn)?;
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            {
                let mut stmt = tx
                    .prepare("INSERT OR IGNORE INTO bt_tags (tag, created_at) VALUES (?1, ?2)")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for tag in &cleaned {
                    stmt.execute(params![tag, now])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_tags(db: &Database, tags: &[String]) -> Result<usize> {
        let cleaned: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if cleaned.is_empty() {
            return Ok(0);
        }
        db.with_conn(move |conn| {
            ensure_ops_tables(conn)?;
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut deleted = 0usize;
            {
                let mut stmt = tx
                    .prepare("DELETE FROM bt_tags WHERE tag = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for tag in &cleaned {
                    deleted += stmt
                        .execute(params![tag])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    pub async fn load_queue_prefs(db: &Database) -> Result<BtQueueConfig> {
        db.with_conn(|conn| {
            Ok(load_kv_json::<BtQueueConfig>(conn, KV_QUEUE_PREFS_KEY)?.unwrap_or_default())
        })
        .await
    }

    pub async fn save_queue_prefs(db: &Database, prefs: &BtQueueConfig) -> Result<()> {
        let prefs_c = prefs.clone();
        db.with_conn(move |conn| save_kv_json(conn, KV_QUEUE_PREFS_KEY, &prefs_c))
            .await
    }

    pub async fn load_transport_prefs(db: &Database) -> Result<BtTransportPrefs> {
        db.with_conn(|conn| {
            Ok(load_kv_json::<BtTransportPrefs>(conn, KV_TRANSPORT_PREFS_KEY)?.unwrap_or_default())
        })
        .await
    }

    pub async fn save_transport_prefs(db: &Database, prefs: &BtTransportPrefs) -> Result<()> {
        let prefs_c = prefs.clone();
        db.with_conn(move |conn| save_kv_json(conn, KV_TRANSPORT_PREFS_KEY, &prefs_c))
            .await
    }

    pub async fn sync_transfer_ops_columns(
        db: &Database,
        info: &TransferInfo,
        queue_position: Option<u32>,
        info_hash_v2: Option<&str>,
    ) -> Result<()> {
        let info_hash = info.info_hash.to_ascii_lowercase();
        let tags_json =
            serde_json::to_string(&info.tags).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let v2_owned = info_hash_v2.map(str::to_string);
        let client_state = info.client_state.clone();
        let qpos = queue_position.map(i64::from);
        let ratio_limit = info.ratio_limit;
        let seed_limit = info.seeding_time_limit_mins;
        let inact_limit = info.inactive_seeding_time_limit_mins;
        let last_activity = info.last_activity_at.map(|dt| dt.to_rfc3339());
        let tags_for_registry = info.tags.clone();

        db.with_conn(move |conn| {
            ensure_ops_tables(conn)?;
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            if !tags_for_registry.is_empty() {
                let mut tag_stmt = tx
                    .prepare("INSERT OR IGNORE INTO bt_tags (tag, created_at) VALUES (?1, ?2)")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for tag in &tags_for_registry {
                    let t = tag.trim();
                    if !t.is_empty() {
                        let _ = tag_stmt.execute(params![t, now]);
                    }
                }
            }
            tx.execute(
                "UPDATE transfers
                 SET tags_json = ?2,
                     info_hash_v2 = ?3,
                     client_state = ?4,
                     queue_position = ?5,
                     ratio_limit = ?6,
                     seeding_time_limit_mins = ?7,
                     inactive_seeding_time_limit_mins = ?8,
                     last_activity_at = ?9
                 WHERE info_hash = ?1",
                params![
                    info_hash,
                    tags_json,
                    v2_owned,
                    client_state,
                    qpos,
                    ratio_limit,
                    seed_limit,
                    inact_limit,
                    last_activity
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Batch-update `queue_position` for many torrents inside a single SQLite transaction
    /// (1 `fsync` under `PRAGMA synchronous=FULL` instead of N autocommit fsyncs).
    pub async fn batch_sync_queue_positions(
        db: &Database,
        updates: &[(String, u32)],
    ) -> Result<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let rows: Vec<(String, i64)> = updates
            .iter()
            .map(|(h, pos)| (h.to_ascii_lowercase(), i64::from(*pos)))
            .collect();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut updated = 0usize;
            {
                let mut stmt = tx
                    .prepare("UPDATE transfers SET queue_position = ?2 WHERE info_hash = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (hash, pos) in &rows {
                    updated += stmt
                        .execute(params![hash, pos])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(updated)
        })
        .await
    }

    pub async fn load_transfer_ops_columns(
        db: &Database,
        info_hash: &str,
    ) -> Result<Option<TransferOpsRow>> {
        let key = info_hash.to_ascii_lowercase();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT info_hash, tags_json, info_hash_v2, client_state, queue_position,
                        ratio_limit, seeding_time_limit_mins, inactive_seeding_time_limit_mins,
                        last_activity_at
                 FROM transfers
                 WHERE info_hash = ?1",
                params![key],
                |row| {
                    let tags_raw: String = row.get(1)?;
                    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
                    let qpos: Option<i64> = row.get(4)?;
                    Ok(TransferOpsRow {
                        info_hash: row.get(0)?,
                        tags,
                        info_hash_v2: row.get(2)?,
                        client_state: row.get(3)?,
                        queue_position: qpos.and_then(|v| u32::try_from(v).ok()),
                        ratio_limit: row.get(5)?,
                        seeding_time_limit_mins: row.get(6)?,
                        inactive_seeding_time_limit_mins: row.get(7)?,
                        last_activity_at: row.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }
}

fn load_kv_json<T: serde::de::DeserializeOwned>(
    conn: &rusqlite::Connection,
    key: &str,
) -> Result<Option<T>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    match raw {
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| MonarrError::Parse(format!("corrupt kv_settings '{key}': {e}"))),
        None => Ok(None),
    }
}

fn save_kv_json<T: Serialize>(conn: &rusqlite::Connection, key: &str, val: &T) -> Result<()> {
    let json_str = serde_json::to_string(val).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        params![key, json_str, now],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

/// Snapshot item evaluated by `QueueManager::plan_rebalance`.
#[derive(Debug, Clone)]
pub struct QueueCandidate {
    pub info_hash: String,
    pub queue_position: u32,
    pub force_start: bool,
    pub is_completed: bool,
    pub is_queued_or_active: bool,
    pub dl_rate_bps: u64,
    pub ul_rate_bps: u64,
    pub inactive_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePlanDecision {
    pub to_queue: Vec<String>,
    pub to_activate: Vec<(String, bool /*is_completed*/)>,
}

/// Pure deterministic queue admission planner honoring `max_active_downloads`,
/// `max_active_uploads`, `max_active_seeds`, `max_active_torrents`, `force_start`,
/// and `dont_count_slow_torrents`.
///
/// Download slots are allocated FIRST up to `max_active_downloads.min(max_active_torrents)`
/// so active seeds can never starve newly queued downloads.
pub fn plan_queue_rebalance(
    cfg: &BtQueueConfig,
    candidates: &[QueueCandidate],
) -> QueuePlanDecision {
    if !cfg.queueing_enabled {
        let to_activate = candidates
            .iter()
            .filter(|c| c.is_queued_or_active)
            .map(|c| (c.info_hash.clone(), c.is_completed))
            .collect();
        return QueuePlanDecision {
            to_queue: Vec::new(),
            to_activate,
        };
    }

    let mut downloads: Vec<&QueueCandidate> = Vec::new();
    let mut seeds: Vec<&QueueCandidate> = Vec::new();
    for c in candidates.iter().filter(|c| c.is_queued_or_active) {
        if c.is_completed {
            seeds.push(c);
        } else {
            downloads.push(c);
        }
    }
    downloads.sort_by_key(|c| (c.queue_position, c.info_hash.as_str()));
    seeds.sort_by_key(|c| (c.queue_position, c.info_hash.as_str()));

    let dl_thresh_bps = cfg.slow_torrent_dl_rate_threshold_kib.saturating_mul(1024);
    let ul_thresh_bps = cfg.slow_torrent_ul_rate_threshold_kib.saturating_mul(1024);

    let max_dl = cfg.max_active_downloads.min(cfg.max_active_torrents);
    let mut active_dl = 0usize;
    let mut active_seed_total = 0usize;
    let mut active_uploads = 0usize;
    let mut active_total = 0usize;
    let mut to_queue = Vec::new();
    let mut to_activate = Vec::new();

    // Pass 1: Allocate download slots first so seeds can never starve downloads.
    for c in downloads {
        if c.force_start {
            to_activate.push((c.info_hash.clone(), false));
            continue;
        }
        let is_slow = cfg.dont_count_slow_torrents
            && c.inactive_secs >= cfg.slow_torrent_inactive_timer_secs
            && c.dl_rate_bps < dl_thresh_bps;
        if is_slow {
            to_activate.push((c.info_hash.clone(), false));
            continue;
        }
        if active_dl < max_dl && active_total < cfg.max_active_torrents {
            active_dl += 1;
            active_total += 1;
            to_activate.push((c.info_hash.clone(), false));
        } else {
            to_queue.push(c.info_hash.clone());
        }
    }

    // Pass 2: Fill remaining capacity with seeds, honoring max_active_seeds,
    // max_active_uploads (non-slow uploaders), and remaining max_active_torrents.
    for c in seeds {
        if c.force_start {
            to_activate.push((c.info_hash.clone(), true));
            continue;
        }
        let is_slow = cfg.dont_count_slow_torrents
            && c.inactive_secs >= cfg.slow_torrent_inactive_timer_secs
            && c.ul_rate_bps < ul_thresh_bps;
        if is_slow {
            if active_seed_total < cfg.max_active_seeds {
                active_seed_total += 1;
                to_activate.push((c.info_hash.clone(), true));
            } else {
                to_queue.push(c.info_hash.clone());
            }
            continue;
        }
        if active_total < cfg.max_active_torrents
            && active_seed_total < cfg.max_active_seeds
            && active_uploads < cfg.max_active_uploads
        {
            active_total += 1;
            active_seed_total += 1;
            active_uploads += 1;
            to_activate.push((c.info_hash.clone(), true));
        } else {
            to_queue.push(c.info_hash.clone());
        }
    }

    QueuePlanDecision {
        to_queue,
        to_activate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bt_ops_store_persists_0028_categories_tags_and_prefs() {
        let db = Database::open_in_memory().unwrap();
        let created = BtOpsStore::upsert_category(&db, "tv-sonarr", "/dl/tv", Some("/tmp/tv"))
            .await
            .unwrap();
        assert_eq!(created.name, "tv-sonarr");
        assert_eq!(created.save_path, "/dl/tv");
        assert_eq!(created.download_path.as_deref(), Some("/tmp/tv"));

        let cats = BtOpsStore::list_categories(&db).await.unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].download_path.as_deref(), Some("/tmp/tv"));

        BtOpsStore::create_tags(&db, &["noHL".into(), "4k".into()])
            .await
            .unwrap();
        assert_eq!(BtOpsStore::list_tags(&db).await.unwrap().len(), 2);
        BtOpsStore::delete_tags(&db, &["4k".into()]).await.unwrap();
        let tags = BtOpsStore::list_tags(&db).await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].tag, "noHL");

        let prefs = BtQueueConfig {
            max_active_downloads: 3,
            default_share_limits_enabled: false,
            ..Default::default()
        };
        BtOpsStore::save_queue_prefs(&db, &prefs).await.unwrap();
        let loaded = BtOpsStore::load_queue_prefs(&db).await.unwrap();
        assert_eq!(loaded.max_active_downloads, 3);
        assert!(!loaded.default_share_limits_enabled);

        BtOpsStore::remove_categories(&db, &["tv-sonarr".into()])
            .await
            .unwrap();
        assert!(BtOpsStore::list_categories(&db).await.unwrap().is_empty());
    }

    #[test]
    fn queue_planner_enforces_max_active_downloads_and_force_start_bypass() {
        let cfg = BtQueueConfig {
            max_active_downloads: 2,
            max_active_seeds: 2,
            max_active_torrents: 3,
            dont_count_slow_torrents: false,
            ..Default::default()
        };
        let cands = vec![
            QueueCandidate {
                info_hash: "a".into(),
                queue_position: 1,
                force_start: false,
                is_completed: false,
                is_queued_or_active: true,
                dl_rate_bps: 100_000,
                ul_rate_bps: 0,
                inactive_secs: 0,
            },
            QueueCandidate {
                info_hash: "b".into(),
                queue_position: 2,
                force_start: false,
                is_completed: false,
                is_queued_or_active: true,
                dl_rate_bps: 100_000,
                ul_rate_bps: 0,
                inactive_secs: 0,
            },
            QueueCandidate {
                info_hash: "c".into(),
                queue_position: 3,
                force_start: false,
                is_completed: false,
                is_queued_or_active: true,
                dl_rate_bps: 100_000,
                ul_rate_bps: 0,
                inactive_secs: 0,
            },
            QueueCandidate {
                info_hash: "d_forced".into(),
                queue_position: 4,
                force_start: true,
                is_completed: false,
                is_queued_or_active: true,
                dl_rate_bps: 100_000,
                ul_rate_bps: 0,
                inactive_secs: 0,
            },
        ];
        let plan = plan_queue_rebalance(&cfg, &cands);
        assert_eq!(plan.to_queue, vec!["c".to_string()]);
        assert_eq!(
            plan.to_activate,
            vec![
                ("a".into(), false),
                ("b".into(), false),
                ("d_forced".into(), false)
            ]
        );
    }

    #[test]
    fn queue_planner_allocates_downloads_before_250_active_seeds_and_honors_max_active_uploads() {
        // Scenario 1: 250 active seeds (qpos 1..=250) + 1 new download (qpos 251).
        // Download must NEVER be starved; seed #250 is queued to keep active_total <= 250.
        let cfg = BtQueueConfig {
            queueing_enabled: true,
            max_active_downloads: 5,
            max_active_uploads: 250,
            max_active_seeds: 250,
            max_active_torrents: 250,
            dont_count_slow_torrents: false,
            ..Default::default()
        };
        let mut cands: Vec<QueueCandidate> = (1..=250u32)
            .map(|i| QueueCandidate {
                info_hash: format!("seed_{i:03}"),
                queue_position: i,
                force_start: false,
                is_completed: true,
                is_queued_or_active: true,
                dl_rate_bps: 0,
                ul_rate_bps: 100_000,
                inactive_secs: 0,
            })
            .collect();
        cands.push(QueueCandidate {
            info_hash: "dl_new".into(),
            queue_position: 251,
            force_start: false,
            is_completed: false,
            is_queued_or_active: true,
            dl_rate_bps: 0,
            ul_rate_bps: 0,
            inactive_secs: 0,
        });

        let plan = plan_queue_rebalance(&cfg, &cands);
        assert!(
            plan.to_activate
                .iter()
                .any(|(h, is_done)| h == "dl_new" && !is_done),
            "new download must be activated ahead of seeds"
        );
        assert_eq!(plan.to_activate.len(), 250);
        assert_eq!(plan.to_queue, vec!["seed_250".to_string()]);

        // Scenario 2: max_active_uploads = 20 caps actively uploading seeds even when max_active_seeds = 250.
        let cfg_ul = BtQueueConfig {
            queueing_enabled: true,
            max_active_downloads: 5,
            max_active_uploads: 20,
            max_active_seeds: 250,
            max_active_torrents: 250,
            dont_count_slow_torrents: false,
            ..Default::default()
        };
        let plan_ul = plan_queue_rebalance(&cfg_ul, &cands);
        assert!(plan_ul
            .to_activate
            .iter()
            .any(|(h, is_done)| h == "dl_new" && !is_done));
        let active_seeds = plan_ul.to_activate.iter().filter(|(_, done)| *done).count();
        assert_eq!(active_seeds, 20, "must enforce max_active_uploads");
        assert_eq!(plan_ul.to_queue.len(), 230);
    }

    #[tokio::test]
    async fn batch_sync_queue_positions_1000_torrents_on_disk_full_sync_under_50ms() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("monarr-queue-bench.db");
        let db = Database::open(&db_path).unwrap();

        // Seed 1,000 transfer rows in one transaction.
        let hashes: Vec<String> = (0..1000u32).map(|i| format!("{i:040x}")).collect();
        let hashes_seed = hashes.clone();
        db.with_conn(move |conn| {
            // This benchmark explicitly measures FULL, independent of the
            // application database's default WAL synchronization setting.
            conn.pragma_update(None, "synchronous", "FULL")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sync_mode: i64 = conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(sync_mode, 2, "expected PRAGMA synchronous=FULL (2)");

            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO transfers (
                            info_hash, name, backend, state, total_bytes, downloaded_bytes,
                            uploaded_bytes, save_path, added_at, updated_at, queue_position
                         ) VALUES (?1, ?2, 'native_bt', 'seeding', 1024, 1024, 0, '/dl', ?3, ?3, ?4)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (idx, h) in hashes_seed.iter().enumerate() {
                    stmt.execute(params![h, format!("t-{idx}"), now, idx as i64])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // Reverse all 1,000 queue positions in a single batched transaction.
        let updates: Vec<(String, u32)> = hashes
            .iter()
            .enumerate()
            .map(|(i, h)| (h.clone(), (1000 - i) as u32))
            .collect();

        let started = std::time::Instant::now();
        let updated = BtOpsStore::batch_sync_queue_positions(&db, &updates)
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(updated, 1000);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "1,000-row single-tx batch_sync_queue_positions took {elapsed:?} (expected < 50ms)"
        );

        let first = BtOpsStore::load_transfer_ops_columns(&db, &hashes[0])
            .await
            .unwrap()
            .unwrap();
        let last = BtOpsStore::load_transfer_ops_columns(&db, &hashes[999])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.queue_position, Some(1000));
        assert_eq!(last.queue_position, Some(1));
    }

    #[test]
    fn ensure_swarm_ops_tables_refuses_monarr_db_and_accepts_swarm_db() {
        let dir = tempfile::tempdir().unwrap();
        let main_conn = rusqlite::Connection::open(dir.path().join("monarr.db")).unwrap();
        let err = ensure_swarm_ops_tables(&main_conn).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(err.to_string().contains("swarm.db"));

        let swarm_conn = rusqlite::Connection::open(dir.path().join("swarm.db")).unwrap();
        ensure_swarm_ops_tables(&swarm_conn).unwrap();
        let count: i64 = swarm_conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('bt_categories', 'bt_tags')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }
}
