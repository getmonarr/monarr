//! Indexer telemetry (`0029_indexer_telemetry`), rolling latency windows,
//! adaptive backoff calculation, and BTN repeat-snatch ledger guards.

use chrono::{DateTime, Utc};
use monarr_core::{IndexerSearchIntent, MonarrError, Result};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use monarr_kernel::CircuitBreaker;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Fixed `[u32; 32]` rolling latency ring buffer (128 bytes per indexer).
#[derive(Clone, Debug)]
pub struct LatencyWindow {
    inner: Arc<Mutex<LatencyWindowState>>,
}

#[derive(Debug)]
struct LatencyWindowState {
    samples: [u32; 32],
    cursor: usize,
    count: usize,
}

impl Default for LatencyWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyWindow {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LatencyWindowState {
                samples: [0; 32],
                cursor: 0,
                count: 0,
            })),
        }
    }

    pub fn record(&self, ms: u32) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = st.cursor;
        st.samples[idx] = ms;
        st.cursor = (idx + 1) % 32;
        if st.count < 32 {
            st.count += 1;
        }
    }

    pub fn avg_ms(&self) -> Option<u32> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.count == 0 {
            return None;
        }
        let sum: u64 = st.samples[..st.count].iter().map(|&v| u64::from(v)).sum();
        Some((sum / st.count as u64) as u32)
    }

    pub fn p50_ms(&self) -> Option<u32> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.count == 0 {
            return None;
        }
        let mut vals = st.samples[..st.count].to_vec();
        vals.sort_unstable();
        Some(vals[vals.len() / 2])
    }

    pub fn last_ms(&self) -> Option<u32> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.count == 0 {
            return None;
        }
        let prev = (st.cursor + 31) % 32;
        Some(st.samples[prev])
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HourlyQuotaView {
    pub used: u32,
    pub cap: u32,
    pub interactive_reserve: u32,
    pub reset_in_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerHealthTelemetry {
    pub indexer_id: String,
    pub consecutive_failures: u32,
    pub total_requests: u64,
    pub total_errors: u64,
    pub total_grabs: u64,
    pub total_downloads: u64,
    pub avg_response_ms: u32,
    pub last_response_ms: Option<u32>,
    pub backoff_until: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_grab_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeIndexerTelemetry {
    pub id: String,
    pub seed_ratio: Option<f64>,
    pub seed_time_mins: Option<u64>,
    pub flaresolverr_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySummary {
    pub total_indexers: usize,
    pub enabled_indexers: usize,
    pub unhealthy_indexers: usize,
    pub total_queries: u64,
    pub total_grabs: u64,
    pub total_downloads: u64,
    pub total_errors: u64,
    pub failure_rate: f64,
    pub avg_response_ms: u32,
    pub max_quota_pressure_pct: f64,
}

/// Dynamic adaptive cooldown/backoff calculation (seconds) for transient, rate-limit,
/// and permanent-auth failures.
pub fn compute_adaptive_backoff_secs(
    consecutive_failures: u32,
    is_permanent_auth: bool,
    is_rate_limited: bool,
) -> Option<i64> {
    if is_permanent_auth {
        return Some(6 * 3600);
    }
    if is_rate_limited {
        let exp = consecutive_failures.min(5);
        return Some((120i64.saturating_mul(1i64 << exp)).min(3600));
    }
    if consecutive_failures >= 3 {
        let exp = consecutive_failures.saturating_sub(3).min(8);
        return Some((30i64.saturating_mul(1i64 << exp)).min(3600));
    }
    None
}

/// Hydrate an in-memory `CircuitBreaker` from persisted SQLite `indexer_health` state.
pub fn hydrate_circuit_breaker(breaker: &CircuitBreaker, row: &IndexerHealthTelemetry) {
    let Some(until) = row.backoff_until else {
        return;
    };
    let now = Utc::now();
    if until <= now {
        return;
    }
    let remaining_secs = (until - now).num_seconds().max(60);
    let err = row
        .last_error
        .clone()
        .unwrap_or_else(|| "persisted circuit backoff active".to_string());
    let _ = breaker.record_permanent_failure_transition(err, remaining_secs);
}

/// Hydrate a clock-aware `ClockCircuitBreaker` from persisted SQLite `indexer_health` state.
pub(crate) fn hydrate_clock_circuit_breaker(
    breaker: &crate::gate::ClockCircuitBreaker,
    row: &IndexerHealthTelemetry,
) {
    let Some(until) = row.backoff_until else {
        return;
    };
    let err = row
        .last_error
        .clone()
        .unwrap_or_else(|| "persisted circuit backoff active".to_string());
    breaker.hydrate_from_until(row.consecutive_failures, until, err);
}

fn parse_rfc3339(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .map(|d| d.with_timezone(&Utc))
            .ok()
    })
}

/// Record search outcome + EWMA latency (`(old * 7 + new * 3) / 10`) into `indexer_health`.
pub async fn record_indexer_search_telemetry(
    db: &Database,
    indexer_id: &str,
    ok: bool,
    latency_ms: Option<u32>,
    err_msg: Option<String>,
    backoff_until: Option<DateTime<Utc>>,
) -> Result<()> {
    record_activity(
        db,
        indexer_id,
        ok,
        latency_ms,
        err_msg,
        backoff_until,
        Activity::Search {
            intent: IndexerSearchIntent::Interactive,
            results: None,
        },
    )
    .await
}

pub(crate) enum Activity {
    Probe,
    Search {
        intent: IndexerSearchIntent,
        results: Option<usize>,
    },
}

/// Update the health counters and append a redacted observation atomically.
pub(crate) async fn record_activity(
    db: &Database,
    indexer_id: &str,
    ok: bool,
    latency_ms: Option<u32>,
    err_msg: Option<String>,
    backoff_until: Option<DateTime<Utc>>,
    activity: Activity,
) -> Result<()> {
    let (event_type, result_count) = match activity {
        _ if !ok
            && err_msg
                .as_deref()
                .is_some_and(crate::is_permanent_auth_error) =>
        {
            (4, None)
        }
        Activity::Probe => (5, None),
        Activity::Search {
            intent: IndexerSearchIntent::RssSync,
            results,
        } => (3, results),
        Activity::Search { results, .. } => (2, results),
    };
    let id = indexer_id.to_string();
    let lat = latency_ms.map(i64::from);
    db.with_conn(move |conn| {
        let tx = conn
            .transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let now = Utc::now().to_rfc3339();
        if ok {
            tx.execute(
                "INSERT INTO indexer_health (
                    indexer_id, consecutive_failures, total_requests, total_errors,
                    backoff_until, last_error, last_success_at, updated_at,
                    avg_response_ms, last_response_ms
                 ) VALUES (
                    ?1, 0, 1, 0,
                    NULL, NULL, ?2, ?2,
                    COALESCE(?3, 0), ?3
                 )
                 ON CONFLICT(indexer_id) DO UPDATE SET
                   consecutive_failures = 0,
                   total_requests = indexer_health.total_requests + 1,
                   backoff_until = NULL,
                   last_error = NULL,
                   last_success_at = excluded.last_success_at,
                   updated_at = excluded.updated_at,
                   last_response_ms = COALESCE(?3, indexer_health.last_response_ms),
                   avg_response_ms = CASE
                     WHEN ?3 IS NULL THEN indexer_health.avg_response_ms
                     WHEN indexer_health.avg_response_ms <= 0 THEN ?3
                     ELSE (indexer_health.avg_response_ms * 7 + ?3 * 3) / 10
                   END",
                params![id, now, lat],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        } else {
            tx.execute(
                "INSERT INTO indexer_health (
                    indexer_id, consecutive_failures, total_requests, total_errors,
                    backoff_until, last_error, last_success_at, updated_at,
                    avg_response_ms, last_response_ms
                 ) VALUES (
                    ?1, 1, 1, 1,
                    ?2, ?3, NULL, ?4,
                    COALESCE(?5, 0), ?5
                 )
                 ON CONFLICT(indexer_id) DO UPDATE SET
                   consecutive_failures = indexer_health.consecutive_failures + 1,
                   total_requests = indexer_health.total_requests + 1,
                   total_errors = indexer_health.total_errors + 1,
                   backoff_until = excluded.backoff_until,
                   last_error = excluded.last_error,
                   updated_at = excluded.updated_at,
                   last_response_ms = COALESCE(?5, indexer_health.last_response_ms),
                   avg_response_ms = CASE
                     WHEN ?5 IS NULL THEN indexer_health.avg_response_ms
                     WHEN indexer_health.avg_response_ms <= 0 THEN ?5
                     ELSE (indexer_health.avg_response_ms * 7 + ?5 * 3) / 10
                   END",
                params![id, backoff_until.map(|d| d.to_rfc3339()), err_msg, now, lat],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Database::record_indexer_event(&tx, &id, event_type, ok, latency_ms, result_count)?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

/// Record `.torrent` / `.nzb` download outcome and latency in `indexer_health` (`0029`).
pub async fn record_indexer_download_telemetry(
    db: &Database,
    indexer_id: &str,
    ok: bool,
    latency_ms: u32,
    err_msg: Option<&str>,
) -> Result<()> {
    let id = indexer_id.to_string();
    let lat = i64::from(latency_ms);
    let err_owned = err_msg.map(ToString::to_string);
    db.with_conn(move |conn| {
        let now = Utc::now().to_rfc3339();
        if ok {
            conn.execute(
                "INSERT INTO indexer_health (
                    indexer_id, consecutive_failures, total_requests, total_errors,
                    total_downloads, avg_response_ms, last_response_ms, last_success_at, updated_at
                 ) VALUES (?1, 0, 0, 0, 1, ?2, ?2, ?3, ?3)
                 ON CONFLICT(indexer_id) DO UPDATE SET
                   total_downloads = indexer_health.total_downloads + 1,
                   last_response_ms = ?2,
                   avg_response_ms = CASE
                     WHEN indexer_health.avg_response_ms <= 0 THEN ?2
                     ELSE (indexer_health.avg_response_ms * 7 + ?2 * 3) / 10
                   END,
                   last_success_at = excluded.last_success_at,
                   updated_at = excluded.updated_at",
                params![id, lat, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        } else {
            conn.execute(
                "INSERT INTO indexer_health (
                    indexer_id, consecutive_failures, total_requests, total_errors,
                    total_downloads, avg_response_ms, last_response_ms, last_error, updated_at
                 ) VALUES (?1, 1, 0, 1, 1, ?2, ?2, ?3, ?4)
                 ON CONFLICT(indexer_id) DO UPDATE SET
                   total_downloads = indexer_health.total_downloads + 1,
                   total_errors = indexer_health.total_errors + 1,
                   last_error = COALESCE(?3, indexer_health.last_error),
                   last_response_ms = ?2,
                   avg_response_ms = CASE
                     WHEN indexer_health.avg_response_ms <= 0 THEN ?2
                     ELSE (indexer_health.avg_response_ms * 7 + ?2 * 3) / 10
                   END,
                   updated_at = excluded.updated_at",
                params![id, lat, err_owned, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    })
    .await
}

const RECORD_GRAB: &str = "INSERT INTO indexer_health (
                indexer_id, consecutive_failures, total_requests, total_errors,
                total_grabs, last_grab_at, updated_at
             ) VALUES (?1, 0, 0, 0, 1, ?2, ?2)
             ON CONFLICT(indexer_id) DO UPDATE SET
               total_grabs = indexer_health.total_grabs + 1,
               last_grab_at = excluded.last_grab_at,
               updated_at = excluded.updated_at";

/// Increment `total_grabs` and set `last_grab_at` in `indexer_health` (0029).
pub async fn record_indexer_grab_telemetry(db: &Database, indexer_id: &str) -> Result<()> {
    let id = indexer_id.to_string();
    db.with_conn(move |conn| {
        conn.execute(RECORD_GRAB, params![id, Utc::now().to_rfc3339()])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

/// Record the accepted instance and generation exactly once even if an NZB
/// retry returns the original job. The empty item has no catalog owner.
pub async fn record_standalone_grab(
    db: &Database,
    indexer: &str,
    title: &str,
    info: &monarr_core::TransferInfo,
) -> Result<()> {
    let id = format!(
        "prowlarr:{}:{}:{}:{}",
        info.backend,
        info.instance_id,
        info.info_hash,
        info.added_at.to_rfc3339()
    );
    let indexer = indexer.to_owned();
    let title = monarr_core::redact_embedded_urls(title);
    let hash = info.info_hash.to_ascii_lowercase();
    db.with_conn(move |conn| {
        let error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn.unchecked_transaction().map_err(error)?;
        let now = Utc::now().to_rfc3339();
        if tx
            .execute(
                "INSERT INTO grab_history
                (id, indexer_id, catalog_item_id, info_hash, release_title, outcome, created_at)
             VALUES (?1, ?2, '', ?3, ?4, 'standalone', ?5)
             ON CONFLICT(id) DO NOTHING",
                params![id, indexer, hash, title, now],
            )
            .map_err(error)?
            == 1
        {
            tx.execute(RECORD_GRAB, params![indexer, now])
                .map_err(error)?;
        }
        tx.commit().map_err(error)
    })
    .await
}

/// Transition persisted `indexer_health` row out of permanent auth backoff into
/// half-open `awaiting_verification` on credential rotation without reporting verified recovery.
pub async fn clear_indexer_auth_backoff_db(db: &Database, indexer_id: &str) -> Result<()> {
    let id = indexer_id.to_string();
    db.with_conn(move |conn| {
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE indexer_health
             SET consecutive_failures = 0,
                 backoff_until = NULL,
                 last_error = 'awaiting verification after credential rotation',
                 updated_at = ?2
             WHERE indexer_id = ?1",
            params![id, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

/// Clear circuit-breaker persistence columns (`consecutive_failures`, `backoff_until`, `last_error`).
pub async fn reset_indexer_circuit_db(db: &Database, indexer_id: &str) -> Result<()> {
    let id = indexer_id.to_string();
    db.with_conn(move |conn| {
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE indexer_health
             SET consecutive_failures = 0,
                 backoff_until = NULL,
                 last_error = NULL,
                 updated_at = ?2
             WHERE indexer_id = ?1",
            params![id, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

/// List all `indexer_health` rows including `0029` telemetry columns.
pub async fn list_indexer_health_telemetry(db: &Database) -> Result<Vec<IndexerHealthTelemetry>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT indexer_id, consecutive_failures, total_requests, total_errors,
                        total_grabs, total_downloads, avg_response_ms, last_response_ms,
                        backoff_until, last_error, last_success_at, last_grab_at, updated_at
                 FROM indexer_health
                 ORDER BY indexer_id ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let backoff: Option<String> = row.get(8)?;
                let last_ok: Option<String> = row.get(10)?;
                let last_grab: Option<String> = row.get(11)?;
                let updated: String = row.get(12)?;
                Ok(IndexerHealthTelemetry {
                    indexer_id: row.get(0)?,
                    consecutive_failures: row.get::<_, i64>(1)?.max(0) as u32,
                    total_requests: row.get::<_, i64>(2)?.max(0) as u64,
                    total_errors: row.get::<_, i64>(3)?.max(0) as u64,
                    total_grabs: row.get::<_, i64>(4)?.max(0) as u64,
                    total_downloads: row.get::<_, i64>(5)?.max(0) as u64,
                    avg_response_ms: row.get::<_, i64>(6)?.max(0) as u32,
                    last_response_ms: row.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u32),
                    backoff_until: parse_rfc3339(backoff),
                    last_error: row.get(9)?,
                    last_success_at: parse_rfc3339(last_ok),
                    last_grab_at: parse_rfc3339(last_grab),
                    updated_at: parse_rfc3339(Some(updated)).unwrap_or_else(Utc::now),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

/// Read `0029` seeding-goal and FlareSolverr columns from `native_indexers`.
pub async fn list_native_indexer_telemetry(
    db: &Database,
) -> Result<HashMap<String, NativeIndexerTelemetry>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, seed_ratio, seed_time_mins, flaresolverr_enabled
                 FROM native_indexers",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let seed_ratio: Option<f64> = row.get(1)?;
                let seed_time_mins: Option<i64> = row.get(2)?;
                let flaresolverr: i64 = row.get(3)?;
                Ok((
                    id.clone(),
                    NativeIndexerTelemetry {
                        id,
                        seed_ratio,
                        seed_time_mins: seed_time_mins.and_then(|v| u64::try_from(v).ok()),
                        flaresolverr_enabled: flaresolverr != 0,
                    },
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = HashMap::new();
        for r in rows {
            let (id, val) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            out.insert(id, val);
        }
        Ok(out)
    })
    .await
}

/// Update `0029` columns (`seed_ratio`, `seed_time_mins`, `flaresolverr_enabled`) on `native_indexers`.
pub async fn upsert_native_indexer_telemetry(
    db: &Database,
    indexer_id: &str,
    seed_ratio: Option<f64>,
    seed_time_mins: Option<u64>,
    flaresolverr_enabled: bool,
) -> Result<()> {
    let id = indexer_id.to_string();
    let st_i64 = seed_time_mins.and_then(|v| i64::try_from(v).ok());
    let fs_i64 = if flaresolverr_enabled { 1i64 } else { 0i64 };
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE native_indexers
             SET seed_ratio = ?2,
                 seed_time_mins = ?3,
                 flaresolverr_enabled = ?4,
                 updated_at = ?5
             WHERE id = ?1",
            params![id, seed_ratio, st_i64, fs_i64, Utc::now().to_rfc3339()],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

/// Check BTN `tracker_snatches` ledger (`rules.php 1.11`) before fetching a BTN `.torrent` file.
pub async fn is_btn_torrent_already_snatched(db: &Database, torrent_id: u64) -> Result<bool> {
    if torrent_id == 0 {
        return Ok(false);
    }
    let tid = torrent_id.to_string();
    db.with_conn(move |conn| {
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM tracker_snatches
                 WHERE tracker_domain IN ('broadcasthe.net', 'landof.tv', 'btn')
                   AND torrent_id = ?1
                 LIMIT 1",
                params![tid],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(found.is_some())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use monarr_db::TrackerSnatchRecord;

    #[test]
    fn latency_window_tracks_rolling_avg_p50_and_last() {
        let w = LatencyWindow::new();
        assert_eq!(w.avg_ms(), None);
        for v in [100, 200, 300, 400, 500] {
            w.record(v);
        }
        assert_eq!(w.avg_ms(), Some(300));
        assert_eq!(w.p50_ms(), Some(300));
        assert_eq!(w.last_ms(), Some(500));

        // Wrap around 32 slots cleanly.
        for _ in 0..40 {
            w.record(42);
        }
        assert_eq!(w.avg_ms(), Some(42));
        assert_eq!(w.last_ms(), Some(42));
    }

    #[tokio::test]
    async fn telemetry_0029_persistence_roundtrip_and_btn_snatch_guard() {
        let db = Database::open_in_memory().unwrap();
        record_indexer_search_telemetry(&db, "btn-native", true, Some(100), None, None)
            .await
            .unwrap();
        record_indexer_search_telemetry(&db, "btn-native", true, Some(200), None, None)
            .await
            .unwrap();
        record_indexer_download_telemetry(&db, "btn-native", true, 50, None)
            .await
            .unwrap();
        record_indexer_grab_telemetry(&db, "btn-native")
            .await
            .unwrap();

        let rows = list_indexer_health_telemetry(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.total_requests, 2);
        assert_eq!(r.total_downloads, 1);
        assert_eq!(r.total_grabs, 1);
        assert_eq!(r.last_response_ms, Some(50));
        // EWMA: 100 -> (100*7 + 200*3)/10 = 130 -> (130*7 + 50*3)/10 = 106
        assert_eq!(r.avg_response_ms, 106);
        assert!(r.last_grab_at.is_some());

        // Hydrate circuit breaker from persisted backoff_until.
        let future = Utc::now() + ChronoDuration::minutes(15);
        record_indexer_search_telemetry(
            &db,
            "btn-native",
            false,
            Some(500),
            Some("HTTP 401".into()),
            Some(future),
        )
        .await
        .unwrap();
        let rows2 = list_indexer_health_telemetry(&db).await.unwrap();
        let cb = CircuitBreaker::new(3, 30, 3600);
        hydrate_circuit_breaker(&cb, &rows2[0]);
        assert!(cb.check_ready().is_err());

        reset_indexer_circuit_db(&db, "btn-native").await.unwrap();
        let rows3 = list_indexer_health_telemetry(&db).await.unwrap();
        assert_eq!(rows3[0].consecutive_failures, 0);
        assert!(rows3[0].backoff_until.is_none());

        // BTN snatch check
        assert!(!is_btn_torrent_already_snatched(&db, 99123).await.unwrap());
        db.upsert_tracker_snatch(&TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("99123".into()),
            info_hash: "aabbccddeeff00112233445566778899aabbccdd".into(),
            release_title: "Show.S01E01.1080p".into(),
            size_bytes: 1_000_000,
            release_kind: "episode".into(),
            origin: "P2P".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: false,
            satisfied: false,
        })
        .await
        .unwrap();
        assert!(is_btn_torrent_already_snatched(&db, 99123).await.unwrap());
    }
}
