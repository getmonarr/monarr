use chrono::Utc;
use monarr_core::config::EncryptionMode;
use monarr_core::{MonarrError, Result, TransferContentLayout, TransferInfo};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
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

/// Persistent SQLite (`0028_bt_native_ops`) store for categories, tags, queue/transport prefs,
/// and extended `transfers` metadata columns.
pub struct BtOpsStore;

impl BtOpsStore {
    pub async fn list_categories(db: &Database) -> Result<Vec<BtCategoryRecord>> {
        db.with_conn(|conn| {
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
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO bt_categories (name, save_path, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                   save_path = excluded.save_path,
                   updated_at = excluded.updated_at",
                params![name_owned, save_owned, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut dl_paths =
                load_kv_json::<BTreeMap<String, String>>(conn, KV_CAT_DOWNLOAD_PATHS_KEY)?
                    .unwrap_or_default();
            if let Some(ref dlp) = dl_owned {
                dl_paths.insert(name_owned.clone(), dlp.clone());
            } else {
                dl_paths.remove(&name_owned);
            }
            save_kv_json(conn, KV_CAT_DOWNLOAD_PATHS_KEY, &dl_paths)?;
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
            let mut removed = 0usize;
            let mut dl_paths =
                load_kv_json::<BTreeMap<String, String>>(conn, KV_CAT_DOWNLOAD_PATHS_KEY)?
                    .unwrap_or_default();
            for name in &names_owned {
                removed += conn
                    .execute("DELETE FROM bt_categories WHERE name = ?1", params![name])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                dl_paths.remove(name);
            }
            save_kv_json(conn, KV_CAT_DOWNLOAD_PATHS_KEY, &dl_paths)?;
            Ok(removed)
        })
        .await
    }

    pub async fn list_tags(db: &Database) -> Result<Vec<BtTagRecord>> {
        db.with_conn(|conn| {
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
            let now = Utc::now().to_rfc3339();
            for tag in &cleaned {
                conn.execute(
                    "INSERT OR IGNORE INTO bt_tags (tag, created_at) VALUES (?1, ?2)",
                    params![tag, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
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
            let mut deleted = 0usize;
            for tag in &cleaned {
                deleted += conn
                    .execute("DELETE FROM bt_tags WHERE tag = ?1", params![tag])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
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
            let now = Utc::now().to_rfc3339();
            for tag in &tags_for_registry {
                let t = tag.trim();
                if !t.is_empty() {
                    let _ = conn.execute(
                        "INSERT OR IGNORE INTO bt_tags (tag, created_at) VALUES (?1, ?2)",
                        params![t, now],
                    );
                }
            }
            conn.execute(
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
            Ok(())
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
    conn: &monarr_db::rusqlite::Connection,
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

fn save_kv_json<T: Serialize>(
    conn: &monarr_db::rusqlite::Connection,
    key: &str,
    val: &T,
) -> Result<()> {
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
/// `max_active_seeds`, `max_active_torrents`, `force_start`, and `dont_count_slow_torrents`.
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

    let mut ordered: Vec<&QueueCandidate> = candidates
        .iter()
        .filter(|c| c.is_queued_or_active)
        .collect();
    ordered.sort_by_key(|c| (c.queue_position, c.info_hash.as_str()));

    let dl_thresh_bps = cfg.slow_torrent_dl_rate_threshold_kib.saturating_mul(1024);
    let ul_thresh_bps = cfg.slow_torrent_ul_rate_threshold_kib.saturating_mul(1024);

    let mut active_dl = 0usize;
    let mut active_seed = 0usize;
    let mut active_total = 0usize;
    let mut to_queue = Vec::new();
    let mut to_activate = Vec::new();

    for c in ordered {
        if c.force_start {
            to_activate.push((c.info_hash.clone(), c.is_completed));
            continue;
        }
        let is_slow = cfg.dont_count_slow_torrents
            && c.inactive_secs >= cfg.slow_torrent_inactive_timer_secs
            && ((!c.is_completed && c.dl_rate_bps < dl_thresh_bps)
                || (c.is_completed && c.ul_rate_bps < ul_thresh_bps));

        if is_slow {
            to_activate.push((c.info_hash.clone(), c.is_completed));
            continue;
        }

        let fits_total = active_total < cfg.max_active_torrents;
        let fits_kind = if c.is_completed {
            active_seed < cfg.max_active_seeds
        } else {
            active_dl < cfg.max_active_downloads
        };

        if fits_total && fits_kind {
            active_total += 1;
            if c.is_completed {
                active_seed += 1;
            } else {
                active_dl += 1;
            }
            to_activate.push((c.info_hash.clone(), c.is_completed));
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
}
