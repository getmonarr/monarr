use crate::Database;
use chrono::Utc;
use monarr_core::{IndexerSearchIntent, Result};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const HOURLY_WINDOW_SECS: i64 = 3600;
const FUTURE_CLOCK_CLAMP_SECS: i64 = 60;
const QUOTA_KV_PREFIX: &str = "quota.hourly.";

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
        let scope_id = scope_id.into();
        let cap = max_per_hour.max(1);
        let reserve = interactive_reserve.min(cap.saturating_sub(1));
        let key = format!("{QUOTA_KV_PREFIX}{scope_id}");
        let loaded = db.get_kv(&key).await?;

        let mut timestamps = VecDeque::new();
        if let Some(val) = loaded {
            match val {
                Value::Array(items) => {
                    let mut parsed: Vec<i64> = items.iter().filter_map(Value::as_i64).collect();
                    let wall_now = Utc::now().timestamp();
                    let max_allowed = wall_now.saturating_add(FUTURE_CLOCK_CLAMP_SECS);
                    for ts in &mut parsed {
                        if *ts > max_allowed {
                            *ts = max_allowed;
                        }
                    }
                    parsed.sort_unstable();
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

        Ok(Self {
            scope_id,
            max_per_hour: cap,
            interactive_reserve: reserve,
            db: Some(db),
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
        let cap = max_per_hour.max(1);
        let reserve = interactive_reserve.min(cap.saturating_sub(1));
        Self {
            scope_id: scope_id.into(),
            max_per_hour: cap,
            interactive_reserve: reserve,
            db: None,
            timestamps_epoch: Arc::new(Mutex::new(VecDeque::new())),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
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

    /// Attempt to acquire one quota slot asynchronously and persist the updated window to SQLite.
    /// The synchronous state mutex is always dropped before awaiting SQLite I/O.
    pub async fn try_acquire(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<u32, String> {
        let Some(ref db) = self.db else {
            return self.try_acquire_in_memory(intent);
        };

        let _persist_guard = self.persist_lock.lock().await;
        let (remaining_after, pushed_ts, snapshot_vals) = {
            let mut guard = self
                .timestamps_epoch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let wall_now = Utc::now().timestamp();
            let (remaining_after, pushed_ts) =
                self.try_acquire_locked(&mut guard, intent, wall_now)?;
            let snapshot_vals: Vec<i64> = guard.iter().copied().collect();
            (remaining_after, pushed_ts, snapshot_vals)
        };

        let key = self.kv_key();
        let payload = Value::from(snapshot_vals);
        if let Err(err) = db.set_kv(&key, &payload).await {
            let mut guard = self
                .timestamps_epoch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.back().copied() == Some(pushed_ts) {
                guard.pop_back();
            }
            return Err(format!(
                "failed persisting hourly quota for '{}': {err}",
                self.scope_id
            ));
        }

        Ok(remaining_after)
    }

    /// Synchronous in-memory acquisition (for non-async unit tests or `in_memory` instances).
    pub fn try_acquire_in_memory(
        &self,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<u32, String> {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wall_now = Utc::now().timestamp();
        let (remaining_after, _) = self.try_acquire_locked(&mut guard, intent, wall_now)?;
        Ok(remaining_after)
    }

    pub fn remaining(&self) -> u32 {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wall_now = Utc::now().timestamp();
        let _ = Self::prune_and_clamp_at(&mut guard, wall_now);
        let used = u32::try_from(guard.len()).unwrap_or(u32::MAX);
        self.max_per_hour.saturating_sub(used)
    }

    /// Return `(used, cap, interactive_reserve, reset_in_secs)`.
    pub fn snapshot(&self) -> (u32, u32, u32, u64) {
        let mut guard = self
            .timestamps_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wall_now = Utc::now().timestamp();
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

    fn try_acquire_locked(
        &self,
        guard: &mut VecDeque<i64>,
        intent: IndexerSearchIntent,
        wall_now: i64,
    ) -> std::result::Result<(u32, i64), String> {
        let effective_now = Self::prune_and_clamp_at(guard, wall_now);
        let used = u32::try_from(guard.len()).unwrap_or(u32::MAX);
        let remaining = self.max_per_hour.saturating_sub(used);
        if remaining == 0 {
            return Err(format!(
                "hourly quota exhausted for '{}' ({used}/{})",
                self.scope_id, self.max_per_hour
            ));
        }
        if matches!(
            intent,
            IndexerSearchIntent::BacklogHunt | IndexerSearchIntent::CrossSeed
        ) && remaining <= self.interactive_reserve
        {
            return Err(format!(
                "{} yielded for '{}': remaining hourly quota ({remaining}/{}) <= interactive_reserve ({})",
                intent.as_str(),
                self.scope_id,
                self.max_per_hour,
                self.interactive_reserve
            ));
        }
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
}
