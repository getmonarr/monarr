use crate::GlobeFlowDeltaRow;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const TELEMETRY_DB_FILENAME: &str = "telemetry.db";
const COALESCER_CAPACITY: usize = 256;
const COALESCER_BATCH_MAX: usize = 64;
const COALESCER_FLUSH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub enum TelemetryWriteOp {
    GlobeFlowDeltas(Vec<GlobeFlowDeltaRow>),
    IndexerSample {
        indexer_id: String,
        ok: bool,
        latency_ms: i64,
        result_count: i64,
        observed_at: DateTime<Utc>,
    },
    ReleaseTiming {
        catalog_item_id: String,
        source: String,
        delay_ms: i64,
        observed_at: DateTime<Utc>,
    },
}

enum CoalescerMsg {
    Write(TelemetryWriteOp),
    Flush(oneshot::Sender<Result<()>>),
}

struct TelemetryManagedConn {
    conn: Connection,
    is_file_backed: bool,
}

impl Drop for TelemetryManagedConn {
    fn drop(&mut self) {
        if self.is_file_backed {
            let _ = self
                .conn
                .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

/// Isolated append-only SQLite database for high-frequency telemetry (Globe flows,
/// indexer timings, release latency) with `EXCLUSIVE` locking, `WAL`, and a bounded
/// coalescing batch-write actor so telemetry never contends on `monarr.db`.
#[derive(Clone)]
pub struct TelemetryDb {
    conn: Arc<Mutex<TelemetryManagedConn>>,
    tx: Arc<Mutex<Option<mpsc::Sender<CoalescerMsg>>>>,
}

impl TelemetryDb {
    pub fn sibling_path(main_db_path: &Path) -> PathBuf {
        let parent = main_db_path.parent().unwrap_or_else(|| Path::new("."));
        if parent.as_os_str().is_empty() {
            PathBuf::from(TELEMETRY_DB_FILENAME)
        } else {
            parent.join(TELEMETRY_DB_FILENAME)
        }
    }

    pub fn open_sibling(main_db_path: &Path) -> Result<Self> {
        Self::open(&Self::sibling_path(main_db_path))
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure(conn, true)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::configure(conn, false)
    }

    fn configure(conn: Connection, is_file_backed: bool) -> Result<Self> {
        if is_file_backed {
            // Acquire EXCLUSIVE locking BEFORE entering WAL so QNAP's host sqlite3
            // never touches an exposed `-shm` file.
            conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
                .map_err(|e| {
                    MonarrError::Database(format!("telemetry exclusive lock failed: {e}"))
                })?;
        }
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -1000;
             PRAGMA mmap_size = 0;
             PRAGMA journal_size_limit = 4194304;",
        )
        .map_err(|e| MonarrError::Database(format!("telemetry pragma failed: {e}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS globe_flow_hourly (
                bucket_hour TEXT NOT NULL,
                info_hash TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT '',
                geo_key TEXT NOT NULL,
                area_label TEXT NOT NULL,
                country_code TEXT,
                lat REAL NOT NULL,
                lon REAL NOT NULL,
                bytes_in INTEGER NOT NULL DEFAULT 0,
                bytes_out INTEGER NOT NULL DEFAULT 0,
                peak_dl_bps INTEGER NOT NULL DEFAULT 0,
                peak_ul_bps INTEGER NOT NULL DEFAULT 0,
                peer_samples INTEGER NOT NULL DEFAULT 0,
                have_pulses INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (bucket_hour, info_hash, geo_key)
             );
             CREATE INDEX IF NOT EXISTS idx_tel_globe_hourly_bucket
                ON globe_flow_hourly(bucket_hour);
             CREATE TABLE IF NOT EXISTS globe_flow_daily (
                bucket_day TEXT NOT NULL,
                info_hash TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT '',
                geo_key TEXT NOT NULL,
                area_label TEXT NOT NULL,
                country_code TEXT,
                lat REAL NOT NULL,
                lon REAL NOT NULL,
                bytes_in INTEGER NOT NULL DEFAULT 0,
                bytes_out INTEGER NOT NULL DEFAULT 0,
                peak_dl_bps INTEGER NOT NULL DEFAULT 0,
                peak_ul_bps INTEGER NOT NULL DEFAULT 0,
                peer_samples INTEGER NOT NULL DEFAULT 0,
                have_pulses INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (bucket_day, info_hash, geo_key)
             );
             CREATE INDEX IF NOT EXISTS idx_tel_globe_daily_bucket
                ON globe_flow_daily(bucket_day);
             CREATE TABLE IF NOT EXISTS indexer_telemetry_samples (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                indexer_id TEXT NOT NULL,
                ok INTEGER NOT NULL,
                latency_ms INTEGER NOT NULL,
                result_count INTEGER NOT NULL,
                observed_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tel_indexer_observed
                ON indexer_telemetry_samples(observed_at);
             CREATE TABLE IF NOT EXISTS release_timing_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                catalog_item_id TEXT NOT NULL,
                source TEXT NOT NULL,
                delay_ms INTEGER NOT NULL,
                observed_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tel_release_observed
                ON release_timing_events(observed_at);",
        )
        .map_err(|e| MonarrError::Database(format!("telemetry schema init failed: {e}")))?;

        let db = Self {
            conn: Arc::new(Mutex::new(TelemetryManagedConn {
                conn,
                is_file_backed,
            })),
            tx: Arc::new(Mutex::new(None)),
        };
        db.ensure_coalescer_started();
        Ok(db)
    }

    fn ensure_coalescer_started(&self) -> Option<mpsc::Sender<CoalescerMsg>> {
        {
            let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref sender) = *guard {
                if !sender.is_closed() {
                    return Some(sender.clone());
                }
            }
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return None;
        };
        let (tx, mut rx) = mpsc::channel::<CoalescerMsg>(COALESCER_CAPACITY);
        let conn = Arc::clone(&self.conn);
        handle.spawn(async move {
            let mut batch: Vec<TelemetryWriteOp> = Vec::with_capacity(COALESCER_BATCH_MAX);
            let mut ticker = tokio::time::interval(COALESCER_FLUSH_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    maybe = rx.recv() => {
                        match maybe {
                            Some(CoalescerMsg::Write(op)) => {
                                batch.push(op);
                                while batch.len() < COALESCER_BATCH_MAX {
                                    match rx.try_recv() {
                                        Ok(CoalescerMsg::Write(next)) => batch.push(next),
                                        Ok(CoalescerMsg::Flush(ack)) => {
                                            let res = flush_ops_blocking(&conn, std::mem::take(&mut batch)).await;
                                            let _ = ack.send(res);
                                        }
                                        Err(_) => break,
                                    }
                                }
                                if batch.len() >= COALESCER_BATCH_MAX {
                                    let _ = flush_ops_blocking(&conn, std::mem::take(&mut batch)).await;
                                }
                            }
                            Some(CoalescerMsg::Flush(ack)) => {
                                let res = flush_ops_blocking(&conn, std::mem::take(&mut batch)).await;
                                let _ = ack.send(res);
                            }
                            None => {
                                if !batch.is_empty() {
                                    let _ = flush_ops_blocking(&conn, std::mem::take(&mut batch)).await;
                                }
                                break;
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        if !batch.is_empty() {
                            let _ = flush_ops_blocking(&conn, std::mem::take(&mut batch)).await;
                        }
                    }
                }
            }
        });
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(tx.clone());
        Some(tx)
    }

    pub fn enqueue(&self, op: TelemetryWriteOp) {
        let pending = if let Some(sender) = self.ensure_coalescer_started() {
            match sender.try_send(CoalescerMsg::Write(op)) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!("telemetry coalescer queue full; dropping sample batch");
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(CoalescerMsg::Write(returned))) => returned,
                Err(mpsc::error::TrySendError::Closed(CoalescerMsg::Flush(_))) => return,
            }
        } else {
            op
        };
        // Fallback outside Tokio runtime or after channel close: apply synchronously.
        let mut ops = vec![pending];
        if let Ok(mut guard) = self.conn.lock() {
            let _ = apply_batch(&mut guard.conn, &mut ops);
        }
    }

    pub fn enqueue_globe_deltas(&self, deltas: Vec<GlobeFlowDeltaRow>) {
        if !deltas.is_empty() {
            self.enqueue(TelemetryWriteOp::GlobeFlowDeltas(deltas));
        }
    }

    pub async fn flush(&self) -> Result<()> {
        if let Some(sender) = self.ensure_coalescer_started() {
            let (ack_tx, ack_rx) = oneshot::channel();
            if sender.send(CoalescerMsg::Flush(ack_tx)).await.is_ok() {
                return ack_rx.await.unwrap_or_else(|_| {
                    Err(MonarrError::Database("telemetry coalescer dropped".into()))
                });
            }
        }
        Ok(())
    }

    pub async fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| MonarrError::Database("telemetry db mutex poisoned".into()))?;
            f(&mut guard.conn)
        })
        .await
        .map_err(|e| MonarrError::Database(format!("blocking telemetry db task failed: {e}")))?
    }

    pub async fn prune_older_than(&self, retention_days: i64) -> Result<usize> {
        let cutoff = Utc::now() - ChronoDuration::days(retention_days.max(1));
        let cutoff_iso = cutoff.to_rfc3339();
        let cutoff_hour = cutoff.format("%Y-%m-%dT%H:00:00Z").to_string();
        let cutoff_day = cutoff.format("%Y-%m-%d").to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut deleted = 0usize;
            deleted += tx
                .execute(
                    "DELETE FROM globe_flow_hourly WHERE bucket_hour < ?1",
                    params![cutoff_hour],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            deleted += tx
                .execute(
                    "DELETE FROM globe_flow_daily WHERE bucket_day < ?1",
                    params![cutoff_day],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            deleted += tx
                .execute(
                    "DELETE FROM indexer_telemetry_samples WHERE observed_at < ?1",
                    params![cutoff_iso],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            deleted += tx
                .execute(
                    "DELETE FROM release_timing_events WHERE observed_at < ?1",
                    params![cutoff_iso],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let _ = conn
                .execute_batch("PRAGMA incremental_vacuum(64); PRAGMA wal_checkpoint(PASSIVE);");
            Ok(deleted)
        })
        .await
    }
}

async fn flush_ops_blocking(
    conn: &Arc<Mutex<TelemetryManagedConn>>,
    mut ops: Vec<TelemetryWriteOp>,
) -> Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let conn = Arc::clone(conn);
    tokio::task::spawn_blocking(move || {
        let wait_started = Instant::now();
        let mut guard = conn
            .lock()
            .map_err(|_| MonarrError::Database("telemetry db mutex poisoned".into()))?;
        let wait_ms = wait_started.elapsed().as_millis();
        if wait_ms >= 25 {
            tracing::warn!(wait_ms, "telemetry_db mutex wait exceeded threshold");
        }
        apply_batch(&mut guard.conn, &mut ops)
    })
    .await
    .map_err(|e| MonarrError::Database(format!("telemetry flush task failed: {e}")))?
}

fn apply_batch(conn: &mut Connection, ops: &mut Vec<TelemetryWriteOp>) -> Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    for op in ops.drain(..) {
        match op {
            TelemetryWriteOp::GlobeFlowDeltas(deltas) => {
                let mut stmt_h = tx
                    .prepare_cached(
                        "INSERT INTO globe_flow_hourly (
                            bucket_hour, info_hash, backend, geo_key, area_label, country_code,
                            lat, lon, bytes_in, bytes_out, peak_dl_bps, peak_ul_bps,
                            peer_samples, have_pulses
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(bucket_hour, info_hash, geo_key) DO UPDATE SET
                            backend = CASE WHEN excluded.backend != '' THEN excluded.backend ELSE globe_flow_hourly.backend END,
                            bytes_in = globe_flow_hourly.bytes_in + excluded.bytes_in,
                            bytes_out = globe_flow_hourly.bytes_out + excluded.bytes_out,
                            peak_dl_bps = MAX(globe_flow_hourly.peak_dl_bps, excluded.peak_dl_bps),
                            peak_ul_bps = MAX(globe_flow_hourly.peak_ul_bps, excluded.peak_ul_bps),
                            peer_samples = globe_flow_hourly.peer_samples + excluded.peer_samples,
                            have_pulses = globe_flow_hourly.have_pulses + excluded.have_pulses",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt_d = tx
                    .prepare_cached(
                        "INSERT INTO globe_flow_daily (
                            bucket_day, info_hash, backend, geo_key, area_label, country_code,
                            lat, lon, bytes_in, bytes_out, peak_dl_bps, peak_ul_bps,
                            peer_samples, have_pulses
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(bucket_day, info_hash, geo_key) DO UPDATE SET
                            backend = CASE WHEN excluded.backend != '' THEN excluded.backend ELSE globe_flow_daily.backend END,
                            bytes_in = globe_flow_daily.bytes_in + excluded.bytes_in,
                            bytes_out = globe_flow_daily.bytes_out + excluded.bytes_out,
                            peak_dl_bps = MAX(globe_flow_daily.peak_dl_bps, excluded.peak_dl_bps),
                            peak_ul_bps = MAX(globe_flow_daily.peak_ul_bps, excluded.peak_ul_bps),
                            peer_samples = globe_flow_daily.peer_samples + excluded.peer_samples,
                            have_pulses = globe_flow_daily.have_pulses + excluded.have_pulses",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for row in &deltas {
                    let hour = row.observed_at.format("%Y-%m-%dT%H:00:00Z").to_string();
                    let day = row.observed_at.format("%Y-%m-%d").to_string();
                    let hash = row.info_hash.trim().to_ascii_lowercase();
                    let backend = row.backend.trim().to_ascii_lowercase();
                    stmt_h
                        .execute(params![
                            hour,
                            hash,
                            backend,
                            row.geo_key,
                            row.area_label,
                            row.country_code,
                            row.lat as f64,
                            row.lon as f64,
                            row.bytes_in as i64,
                            row.bytes_out as i64,
                            row.peak_dl_bps as i64,
                            row.peak_ul_bps as i64,
                            row.peer_samples as i64,
                            row.have_pulses as i64,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    stmt_d
                        .execute(params![
                            day,
                            hash,
                            backend,
                            row.geo_key,
                            row.area_label,
                            row.country_code,
                            row.lat as f64,
                            row.lon as f64,
                            row.bytes_in as i64,
                            row.bytes_out as i64,
                            row.peak_dl_bps as i64,
                            row.peak_ul_bps as i64,
                            row.peer_samples as i64,
                            row.have_pulses as i64,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            TelemetryWriteOp::IndexerSample {
                indexer_id,
                ok,
                latency_ms,
                result_count,
                observed_at,
            } => {
                tx.execute(
                    "INSERT INTO indexer_telemetry_samples (indexer_id, ok, latency_ms, result_count, observed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        indexer_id,
                        if ok { 1i64 } else { 0i64 },
                        latency_ms,
                        result_count,
                        observed_at.to_rfc3339()
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            TelemetryWriteOp::ReleaseTiming {
                catalog_item_id,
                source,
                delay_ms,
                observed_at,
            } => {
                tx.execute(
                    "INSERT INTO release_timing_events (catalog_item_id, source, delay_ms, observed_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![catalog_item_id, source, delay_ms, observed_at.to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
        }
    }
    tx.commit()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn telemetry_db_uses_exclusive_wal_without_shm_batches_and_prunes() {
        let dir = tempdir().unwrap();
        let main_db = dir.path().join("monarr.db");
        let tdb = TelemetryDb::open_sibling(&main_db).unwrap();
        let sibling_path = TelemetryDb::sibling_path(&main_db);
        assert!(sibling_path.exists());
        assert!(
            !dir.path().join("telemetry.db-shm").exists(),
            "EXCLUSIVE locking mode must not expose telemetry.db-shm"
        );

        let now = Utc::now();
        let old = now - ChronoDuration::days(15);
        tdb.enqueue(TelemetryWriteOp::IndexerSample {
            indexer_id: "btn".into(),
            ok: true,
            latency_ms: 42,
            result_count: 10,
            observed_at: old,
        });
        tdb.enqueue(TelemetryWriteOp::IndexerSample {
            indexer_id: "ptp".into(),
            ok: true,
            latency_ms: 55,
            result_count: 5,
            observed_at: now,
        });
        tdb.enqueue_globe_deltas(vec![GlobeFlowDeltaRow {
            observed_at: now,
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            backend: "qbittorrent".into(),
            geo_key: "US:NYC".into(),
            area_label: "New York, US".into(),
            country_code: Some("US".into()),
            lat: 40.71,
            lon: -74.00,
            bytes_in: 1024,
            bytes_out: 2048,
            peak_dl_bps: 512,
            peak_ul_bps: 1024,
            peer_samples: 1,
            have_pulses: 0,
        }]);
        tdb.flush().await.unwrap();

        let count: i64 = tdb
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM indexer_telemetry_samples", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(count, 2);

        let deleted = tdb.prune_older_than(7).await.unwrap();
        assert_eq!(deleted, 1);

        let remaining: i64 = tdb
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM indexer_telemetry_samples", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(remaining, 1);
    }
}
