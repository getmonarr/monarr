use crate::Database;
use chrono::Utc;
use monarr_core::{IndexerSearchIntent, MonarrError, Result};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

const HOURLY_WINDOW_SECS: i64 = 3600;
const FUTURE_CLOCK_CLAMP_SECS: i64 = 60;
const QUOTA_KV_PREFIX: &str = "quota.hourly.";

/// Epoch-second clock source for `PersistentHourlyQuotaBudget`, allowing production
/// wall-clock execution and deterministic controllable-clock tests.
pub trait QuotaClock: Send + Sync {
    fn now_epoch(&self) -> i64;
}

/// Default wall-clock implementation backed by `Utc::now().timestamp()`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemQuotaClock;

impl QuotaClock for SystemQuotaClock {
    fn now_epoch(&self) -> i64 {
        Utc::now().timestamp()
    }
}

/// Deterministic controllable clock (epoch seconds) for testing sliding-window recovery,
/// NTP clamping, and multi-handle quota coordination.
#[derive(Debug, Clone)]
pub struct ControllableQuotaClock {
    now_epoch: Arc<AtomicI64>,
}

impl ControllableQuotaClock {
    pub fn new(initial_epoch_secs: i64) -> Self {
        Self {
            now_epoch: Arc::new(AtomicI64::new(initial_epoch_secs)),
        }
    }

    pub fn advance_secs(&self, delta_secs: i64) -> i64 {
        self.now_epoch
            .fetch_add(delta_secs, Ordering::SeqCst)
            .saturating_add(delta_secs)
    }

    pub fn set_epoch(&self, epoch_secs: i64) {
        self.now_epoch.store(epoch_secs, Ordering::SeqCst);
    }
}

impl QuotaClock for ControllableQuotaClock {
    fn now_epoch(&self) -> i64 {
        self.now_epoch.load(Ordering::SeqCst)
    }
}

/// SQLite-backed sliding-window hourly quota ledger shared across all subsystems
/// for a scope (e.g., `"btn"`). Survives restarts via `kv_settings["quota.hourly.<scope_id>"]`,
/// enforces a monotonic timestamp floor across NTP backward jumps, and clamps future timestamps
/// to `now + 60s`.
#[derive(Clone)]
pub struct PersistentHourlyQuotaBudget {
    scope_id: String,
    max_per_hour: u32,
    interactive_reserve: u32,
    db: Option<Database>,
    clock: Arc<dyn QuotaClock>,
    timestamps_epoch: Arc<Mutex<VecDeque<i64>>>,
    persist_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PersistentHourlyQuotaBudget {
    /// Load persisted timestamps for `scope_id` from `kv_settings` and construct a durable ledger.
    pub async fn load_from_db(
        db: Database,
        scope_id: impl Into<String>,
        max_per_hour: u32,
        interactive_reserve: u32,
    ) -> Result<Self> {
        Self::load_from_db_with_clock(
            db,
            scope_id,
            max_per_hour,
            interactive_reserve,
            Arc::new(SystemQuotaClock),
        )
        .await
    }

    /// Load persisted timestamps for `scope_id` from `kv_settings` using an explicit `QuotaClock`.
    pub async fn load_from_db_with_clock(
        db: Database,
        scope_id: impl Into<String>,
        max_per_hour: u32,
        interactive_reserve: u32,
        clock: Arc<dyn QuotaClock>,
    ) -> Result<Self> {
        let scope_id = scope_id.into();
        let cap = max_per_hour.max(1);
        let reserve = interactive_reserve.min(cap.saturating_sub(1));
        let key = format!("{QUOTA_KV_PREFIX}{scope_id}");
        let loaded = db.get_kv(&key).await?;
        let wall_now = clock.now_epoch();
        let timestamps = Self::decode_and_prune(loaded, &scope_id, wall_now);

        Ok(Self {
            scope_id,
            max_per_hour: cap,
            interactive_reserve: reserve,
            db: Some(db),
            clock,
            timestamps_epoch: Arc::new(Mutex::new(timestamps)),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Construct a volatile in-memory quota budget (for tests or standalone callers without a DB).
    pub fn in_memory(
        scope_id: impl Into<String>,
        max_per_hour: u32,
        interactive_reserve: u32,
    ) -> Self {
        Self::in_memory_with_clock(
            scope_id,
            max_per_hour,
            interactive_reserve,
            Arc::new(SystemQuotaClock),
        )
    }

    /// Construct a volatile in-memory quota budget using an explicit `QuotaClock`.
    pub fn in_memory_with_clock(
        scope_id: impl Into<String>,
        max_per_hour: u32,
        interactive_reserve: u32,
        clock: Arc<dyn QuotaClock>,
    ) -> Self {
        let cap = max_per_hour.max(1);
        let reserve = interactive_reserve.min(cap.saturating_sub(1));
        Self {
            scope_id: scope_id.into(),
            max_per_hour: cap,
            interactive_reserve: reserve,
            db: None,
            clock,
            timestamps_epoch: Arc::new(Mutex::new(VecDeque::new())),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Return a clone wired to an alternate `QuotaClock` while keeping DB and in-memory state.
    pub fn with_clock(mut self, clock: Arc<dyn QuotaClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    pub fn max_per_hour(&self) -> u32 {
        self.max_per_hour
    }

    pub fn interactive_reserve(&self) -> u32 {
        self.interactive_reserve
    }

    pub fn kv_key(&self) -> String {
        format!("{QUOTA_KV_PREFIX}{}", self.scope_id)
    }

    /// Attempt to acquire one quota slot asynchronously and atomically persist the updated window
    /// to SQLite so separate handles sharing the same `scope_id` see consistent counts.
    pub async fn try_acquire(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<u32, String> {
        let wall_now = self.clock.now_epoch();
        self.try_acquire_at(intent, wall_now).await
    }

    /// Attempt to acquire one quota slot at an explicit epoch second `wall_now`.
    pub async fn try_acquire_at(
        &self,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<u32, String> {
        let Some(ref db) = self.db else {
            return self.try_acquire_in_memory_at(intent, wall_now);
        };

        let _persist_guard = self.persist_lock.lock().await;
        let key = self.kv_key();
        let scope_id = self.scope_id.clone();
        let max_per_hour = self.max_per_hour;
        let interactive_reserve = self.interactive_reserve;
        let (timestamps, outcome): (VecDeque<i64>, std::result::Result<u32, String>) = db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw: Option<String> = {
                    let mut stmt = tx
                        .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    stmt.query_row(params![&key], |r| r.get::<_, String>(0))
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                };
                let loaded = raw.and_then(|s| match serde_json::from_str::<Value>(&s) {
                    Ok(v) => Some(v),
                    Err(err) => {
                        tracing::warn!(
                            scope = %scope_id,
                            error = %err,
                            "ignoring invalid JSON in persisted hourly quota payload"
                        );
                        None
                    }
                });
                let mut timestamps = Self::decode_and_prune(loaded, &scope_id, wall_now);
                match Self::try_acquire_deque(
                    &mut timestamps,
                    &scope_id,
                    max_per_hour,
                    interactive_reserve,
                    intent,
                    wall_now,
                ) {
                    Ok((remaining_after, _pushed_ts)) => {
                        let snapshot_vals: Vec<i64> = timestamps.iter().copied().collect();
                        let payload = Value::from(snapshot_vals);
                        Database::set_kv_tx(&tx, &key, &payload)?;
                        tx.commit()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok((timestamps, Ok(remaining_after)))
                    }
                    Err(reason) => {
                        let _ = tx.rollback();
                        Ok((timestamps, Err(reason)))
                    }
                }
            })
            .await
            .map_err(|err| {
                format!(
                    "failed persisting hourly quota for '{}': {err}",
                    self.scope_id
                )
            })?;

        {
            let mut guard = self
                .timestamps_epoch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = timestamps;
        }
        outcome
    }

    /// Non-mutating check whether `intent` can currently be admitted under hourly quota and
    /// `interactive_reserve`, refreshing from SQLite when DB-backed.
    pub async fn can_acquire(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<u32, String> {
        let wall_now = self.clock.now_epoch();
        self.can_acquire_at(intent, wall_now).await
    }

    /// Non-mutating check at explicit `wall_now`, refreshing from SQLite when DB-backed.
    pub async fn can_acquire_at(
        &self,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<u32, String> {
        if let Some(ref db) = self.db {
            let _persist_guard = self.persist_lock.lock().await;
            let loaded = db.get_kv(&self.kv_key()).await.map_err(|err| {
                format!("failed reading hourly quota for '{}': {err}", self.scope_id)
            })?;
            let mut timestamps = Self::decode_and_prune(loaded, &self.scope_id, wall_now);
            let res = Self::check_acquire_deque(
                &mut timestamps,
                &self.scope_id,
                self.max_per_hour,
                self.interactive_reserve,
                intent,
                wall_now,
            )
            .map(|(remaining, _)| remaining);
            let mut guard = self
                .timestamps_epoch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = timestamps;
            return res;
        }
        self.can_acquire_in_memory_at(intent, wall_now)
    }

    /// Non-mutating in-memory admission check using `self.clock`.
    pub fn can_acquire_in_memory(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<u32, String> {
        self.can_acquire_in_memory_at(intent, self.clock.now_epoch())
    }

    /// Non-mutating in-memory admission check at explicit `wall_now`.
    pub fn can_acquire_in_memory_at(
        &self,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<u32, String> {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Self::check_acquire_deque(
            &mut guard,
            &self.scope_id,
            self.max_per_hour,
            self.interactive_reserve,
            intent,
            wall_now,
        )
        .map(|(remaining, _)| remaining)
    }

    /// Synchronous in-memory acquisition (for non-async unit tests or `in_memory` instances).
    pub fn try_acquire_in_memory(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<u32, String> {
        self.try_acquire_in_memory_at(intent, self.clock.now_epoch())
    }

    /// Synchronous in-memory acquisition at explicit `wall_now`.
    pub fn try_acquire_in_memory_at(
        &self,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<u32, String> {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (remaining_after, _) = Self::try_acquire_deque(
            &mut guard,
            &self.scope_id,
            self.max_per_hour,
            self.interactive_reserve,
            intent,
            wall_now,
        )?;
        Ok(remaining_after)
    }

    /// Synchronize the in-memory view from persisted SQLite timestamps.
    pub async fn sync_from_db(&self) -> Result<()> {
        let Some(ref db) = self.db else {
            return Ok(());
        };
        let loaded = db.get_kv(&self.kv_key()).await?;
        let timestamps = Self::decode_and_prune(loaded, &self.scope_id, self.clock.now_epoch());
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = timestamps;
        Ok(())
    }

    pub fn remaining(&self) -> u32 {
        self.remaining_at(self.clock.now_epoch())
    }

    pub fn remaining_at(&self, wall_now: i64) -> u32 {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = Self::prune_and_clamp_at(&mut guard, wall_now);
        let used = u32::try_from(guard.len()).unwrap_or(u32::MAX);
        self.max_per_hour.saturating_sub(used)
    }

    /// Return `(used, cap, interactive_reserve, reset_in_secs)`.
    pub fn snapshot(&self) -> (u32, u32, u32, u64) {
        self.snapshot_at(self.clock.now_epoch())
    }

    /// Return `(used, cap, interactive_reserve, reset_in_secs)` at explicit `wall_now`.
    pub fn snapshot_at(&self, wall_now: i64) -> (u32, u32, u32, u64) {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let effective_now = Self::prune_and_clamp_at(&mut guard, wall_now);
        let used = u32::try_from(guard.len()).unwrap_or(u32::MAX);
        let reset_in_secs = guard
            .front()
            .map(|&oldest| {
                let age = u64::try_from(effective_now.saturating_sub(oldest).max(0)).unwrap_or(0);
                u64::try_from(HOURLY_WINDOW_SECS)
                    .unwrap_or(3600)
                    .saturating_sub(age)
            })
            .unwrap_or(0);
        (
            used,
            self.max_per_hour,
            self.interactive_reserve,
            reset_in_secs,
        )
    }

    /// Refresh from SQLite (if DB-backed) and return `(used, cap, interactive_reserve, reset_in_secs)`.
    pub async fn snapshot_shared(&self) -> Result<(u32, u32, u32, u64)> {
        self.sync_from_db().await?;
        Ok(self.snapshot())
    }

    fn decode_and_prune(loaded: Option<Value>, scope_id: &str, wall_now: i64) -> VecDeque<i64> {
        let mut timestamps = VecDeque::new();
        if let Some(val) = loaded {
            match val {
                Value::Array(items) => {
                    let parsed: Vec<i64> = items.iter().filter_map(Value::as_i64).collect();
                    timestamps = VecDeque::from(parsed);
                    let _ = Self::prune_and_clamp_at(&mut timestamps, wall_now);
                }
                other => {
                    tracing::warn!(
                        scope = %scope_id,
                        kind = ?other,
                        "ignoring malformed persisted hourly quota payload"
                    );
                }
            }
        }
        timestamps
    }

    fn check_acquire_deque(
        guard: &mut VecDeque<i64>,
        scope_id: &str,
        max_per_hour: u32,
        interactive_reserve: u32,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<(u32, i64), String> {
        let effective_now = Self::prune_and_clamp_at(guard, wall_now);
        let used = u32::try_from(guard.len()).unwrap_or(u32::MAX);
        let remaining = max_per_hour.saturating_sub(used);
        if remaining == 0 {
            return Err(format!(
                "hourly quota exhausted for '{scope_id}' ({used}/{max_per_hour})"
            ));
        }
        if matches!(
            intent,
            IndexerSearchIntent::BacklogHunt | IndexerSearchIntent::CrossSeed
        ) && remaining <= interactive_reserve
        {
            return Err(format!(
                "{} yielded for '{scope_id}': remaining hourly quota ({remaining}/{max_per_hour}) <= interactive_reserve ({interactive_reserve})",
                intent.as_str(),
            ));
        }
        Ok((remaining, effective_now))
    }

    fn try_acquire_deque(
        guard: &mut VecDeque<i64>,
        scope_id: &str,
        max_per_hour: u32,
        interactive_reserve: u32,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<(u32, i64), String> {
        let (remaining, effective_now) = Self::check_acquire_deque(
            guard,
            scope_id,
            max_per_hour,
            interactive_reserve,
            intent,
            wall_now,
        )?;
        guard.push_back(effective_now);
        Ok((remaining.saturating_sub(1), effective_now))
    }

    /// Clamp any future timestamps `> wall_now + 60s` down to `wall_now + 60s`, enforce
    /// monotonic floor `effective_now = max(last_ts, wall_now)`, and evict expired entries
    /// older than `HOURLY_WINDOW_SECS`.
    fn prune_and_clamp_at(guard: &mut VecDeque<i64>, wall_now: i64) -> i64 {
        let max_allowed = wall_now.saturating_add(FUTURE_CLOCK_CLAMP_SECS);
        let mut needs_sort = false;
        let mut prev = i64::MIN;
        for ts in guard.iter_mut() {
            if *ts > max_allowed {
                *ts = max_allowed;
            }
            if *ts < prev {
                needs_sort = true;
            }
            prev = *ts;
        }
        if needs_sort {
            let mut vec: Vec<i64> = guard.drain(..).collect();
            vec.sort_unstable();
            guard.extend(vec);
        }

        let last_ts = guard.back().copied().unwrap_or(wall_now);
        let effective_now = wall_now.max(last_ts);
        let cutoff = effective_now.saturating_sub(HOURLY_WINDOW_SECS);
        while let Some(&front) = guard.front() {
            if front <= cutoff {
                guard.pop_front();
            } else {
                break;
            }
        }
        effective_now
    }
}

impl Database {
    /// Remove a key-value entry from `kv_settings` if present.
    pub async fn delete_kv(&self, key: &str) -> Result<()> {
        let key = key.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn persistent_hourly_quota_survives_db_reopen_and_clamps_ntp_jump() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("quota.db");

        {
            let db = Database::open(&db_path).unwrap();
            let budget = PersistentHourlyQuotaBudget::load_from_db(db, "btn", 10, 3)
                .await
                .unwrap();
            assert_eq!(budget.remaining(), 10);

            for expected_rem in (3..10).rev() {
                let rem = budget
                    .try_acquire(IndexerSearchIntent::Interactive)
                    .await
                    .unwrap();
                assert_eq!(rem, expected_rem);
            }
            assert_eq!(budget.remaining(), 3);
            assert!(budget
                .try_acquire(IndexerSearchIntent::BacklogHunt)
                .await
                .is_err());
            assert!(budget
                .try_acquire(IndexerSearchIntent::CrossSeed)
                .await
                .is_err());
            let rem = budget
                .try_acquire(IndexerSearchIntent::RacerAnnounce)
                .await
                .unwrap();
            assert_eq!(rem, 2);
        }

        // Reopen database: acquired count must survive restart.
        {
            let db = Database::open(&db_path).unwrap();
            let budget = PersistentHourlyQuotaBudget::load_from_db(db.clone(), "btn", 10, 3)
                .await
                .unwrap();
            assert_eq!(budget.remaining(), 2);
            let (used, cap, reserve, reset_in_secs) = budget.snapshot();
            assert_eq!((used, cap, reserve), (8, 10, 3));
            assert!(reset_in_secs > 0 && reset_in_secs <= 3600);

            // Inject expired timestamp and a +2h NTP forward jump into kv_settings.
            let now = Utc::now().timestamp();
            db.set_kv(
                "quota.hourly.btn",
                &serde_json::json!([now - 4000, now - 30, now + 7200]),
            )
            .await
            .unwrap();
            let clamped = PersistentHourlyQuotaBudget::load_from_db(db, "btn", 10, 3)
                .await
                .unwrap();
            assert_eq!(clamped.remaining(), 8);
            let (c_used, _, _, c_reset) = clamped.snapshot();
            assert_eq!(c_used, 2);
            assert!(c_reset <= 3600);
            let persisted = clamped.timestamps_epoch.lock().unwrap();
            assert_eq!(persisted.len(), 2);
            assert!(persisted
                .iter()
                .all(|&ts| ts <= Utc::now().timestamp() + 60));
        }
    }

    #[test]
    fn in_memory_quota_sync_try_acquire_respects_reserve() {
        let budget = PersistentHourlyQuotaBudget::in_memory("test", 4, 2);
        assert_eq!(
            budget
                .try_acquire_in_memory(IndexerSearchIntent::Interactive)
                .unwrap(),
            3
        );
        assert_eq!(
            budget
                .try_acquire_in_memory(IndexerSearchIntent::Interactive)
                .unwrap(),
            2
        );
        assert!(budget
            .try_acquire_in_memory(IndexerSearchIntent::BacklogHunt)
            .is_err());
        assert_eq!(
            budget
                .try_acquire_in_memory(IndexerSearchIntent::Interactive)
                .unwrap(),
            1
        );
        assert_eq!(
            budget
                .try_acquire_in_memory(IndexerSearchIntent::RssSync)
                .unwrap(),
            0
        );
        assert!(budget
            .try_acquire_in_memory(IndexerSearchIntent::Interactive)
            .is_err());
    }

    #[tokio::test]
    async fn shared_scope_across_handles_clock_expiry_and_non_mutating_can_acquire() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("shared_quota.db");
        let clock = Arc::new(ControllableQuotaClock::new(1_700_000_000));

        let db_a = Database::open(&db_path).unwrap();
        let handle_a = PersistentHourlyQuotaBudget::load_from_db_with_clock(
            db_a.clone(),
            "tracker:broadcasthe.net",
            4,
            2,
            clock.clone(),
        )
        .await
        .unwrap();
        let handle_b = PersistentHourlyQuotaBudget::load_from_db_with_clock(
            db_a.clone(),
            "tracker:broadcasthe.net",
            4,
            2,
            clock.clone(),
        )
        .await
        .unwrap();

        // Handle A takes 1 Interactive slot; Handle B sees only 3 remaining without mutating.
        assert_eq!(
            handle_a
                .try_acquire(IndexerSearchIntent::Interactive)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            handle_b
                .can_acquire(IndexerSearchIntent::BacklogHunt)
                .await
                .unwrap(),
            3
        );
        assert_eq!(handle_b.remaining(), 3);

        // Handle B takes 1 RssSync slot -> remaining hits reserve (2), so BacklogHunt yields on both handles.
        assert_eq!(
            handle_b
                .try_acquire(IndexerSearchIntent::RssSync)
                .await
                .unwrap(),
            2
        );
        assert!(handle_a
            .can_acquire(IndexerSearchIntent::BacklogHunt)
            .await
            .is_err());
        assert!(handle_a
            .try_acquire(IndexerSearchIntent::BacklogHunt)
            .await
            .is_err());
        // Rejected check did NOT consume reserved Interactive capacity.
        assert_eq!(
            handle_a
                .try_acquire(IndexerSearchIntent::Interactive)
                .await
                .unwrap(),
            1
        );

        drop(handle_a);
        drop(handle_b);
        drop(db_a);

        // Advance controllable clock +3601s: old entries expire cleanly across reopened handle.
        clock.advance_secs(3601);
        let db_c = Database::open(&db_path).unwrap();
        let reopened = PersistentHourlyQuotaBudget::load_from_db_with_clock(
            db_c,
            "tracker:broadcasthe.net",
            4,
            2,
            clock.clone(),
        )
        .await
        .unwrap();
        assert_eq!(reopened.remaining(), 4);
        assert_eq!(
            reopened
                .can_acquire(IndexerSearchIntent::BacklogHunt)
                .await
                .unwrap(),
            4
        );
    }
}
