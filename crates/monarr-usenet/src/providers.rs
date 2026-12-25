//! Pick capacity from the current priority group before falling back to fill.
//! Only permit acquisition races. Each article has one BODY request at a time.
use super::*;
use std::future::{poll_fn, Future};
use std::task::Poll;
use tokio::sync::OwnedSemaphorePermit;

async fn available(peers: &[&ServerPool]) -> Result<(usize, OwnedSemaphorePermit)> {
    for (index, server) in peers.iter().enumerate() {
        if let Ok(permit) = server.semaphore.clone().try_acquire_owned() {
            return Ok((index, permit));
        }
    }
    // Keep each waiter's place in its semaphore queue. Dropping the losing
    // futures also returns any concurrently granted permits.
    let mut waiting: Vec<_> = peers
        .iter()
        .map(|s| Box::pin(s.semaphore.clone().acquire_owned()))
        .collect();
    poll_fn(|cx| {
        for (index, future) in waiting.iter_mut().enumerate() {
            if let Poll::Ready(permit) = future.as_mut().poll(cx) {
                return Poll::Ready(
                    permit
                        .map(|permit| (index, permit))
                        .map_err(|_| MonarrError::Policy("NNTP provider disabled".into())),
                );
            }
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
pub(super) async fn download_and_decode_segment(
    servers: &[Arc<ServerPool>],
    file_idx: usize,
    seg_idx: usize,
    message_id: &str,
    cancel: &CancellationToken,
) -> Result<Option<SegmentTaskResult>> {
    let mut last_err = MonarrError::NotFound("article unavailable on all eligible servers".into());
    let mut transport_err = None;
    let mut unauthorized = false;
    // The engine stably sorts this list by configured priority.
    for group in servers.chunk_by(|a, b| a.cfg.priority == b.cfg.priority) {
        let mut peers: Vec<_> = group.iter().map(Arc::as_ref).collect();
        let mut retries = Vec::new();
        let mut retrying = false;
        loop {
            peers.retain(|peer| {
                let rejected = peer.history().auth_rejected;
                unauthorized |= rejected;
                !rejected
            });
            if peers.is_empty() {
                if retries.is_empty() {
                    break;
                }
                // A transport outage should not delay a healthy peer at
                // this priority. Retry once before spending fill capacity.
                peers = std::mem::take(&mut retries);
                retrying = true;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                }
                continue;
            }
            let (index, permit) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                pick = available(&peers) => pick?,
            };
            let server = peers.remove(index);
            let result = server.fetch_body_with_cancel(message_id, cancel).await;
            drop(permit);
            match result {
                Err(NntpError::Io(_)) if !retrying => retries.push(server),
                Ok(None) => return Ok(None),
                Ok(Some(raw_body)) => match yenc::decode_yenc_segment_with_crc(&raw_body) {
                    Ok((decoded, segment_crc)) => {
                        return Ok(Some(SegmentTaskResult {
                            file_idx,
                            seg_idx,
                            segment_crc,
                            decoded,
                        }))
                    }
                    Err(e) => {
                        let mut history = server.history();
                        history.corrupt_articles = history.corrupt_articles.saturating_add(1);
                        last_err = e;
                    }
                },
                Err(NntpError::ArticleNotFound(_)) => {}
                Err(NntpError::AuthFailed(_) | NntpError::CredentialsUnavailable) => {
                    unauthorized = true
                }
                Err(NntpError::QuotaExhausted) => {
                    return Err(MonarrError::RateLimited {
                        retry_after_ms: 60_000,
                    })
                }
                Err(NntpError::QuotaUnavailable) => {
                    return Err(MonarrError::Policy("NNTP quota ledger unavailable".into()))
                }
                Err(_) => {
                    transport_err = Some(MonarrError::Transfer {
                        backend: "usenet".into(),
                        message: "NNTP transport or protocol failure, check connectivity and TLS"
                            .into(),
                    });
                }
            }
        }
    }
    if unauthorized {
        return Err(MonarrError::Policy(
            "NNTP credentials rejected, reload configuration".into(),
        ));
    }
    Err(transport_err.unwrap_or(last_err))
}

const PROVIDER_QUOTA_POLICIES_KEY: &str = "usenet.provider_quotas.v1";
const PROVIDER_QUOTAS_KEY: &str = "usenet.native.provider_quotas.v1";

/// Calendar UTC quota accounting window for an individual NNTP provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaWindow {
    /// Resets daily at `00:00:00 UTC`.
    Daily,
    /// Resets weekly on ISO Monday at `00:00:00 UTC`.
    Weekly,
    /// Resets monthly on the 1st day of each calendar month at `00:00:00 UTC`.
    Monthly,
}

/// Per-provider UTC byte quota policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaPolicy {
    pub provider_name: String,
    pub window: QuotaWindow,
    pub limit_bytes: u64,
}

/// Operator-facing quota visibility including exact UTC reset timestamp and countdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaStatus {
    pub provider_name: String,
    pub window: QuotaWindow,
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub remaining_bytes: u64,
    pub exhausted: bool,
    pub window_start_utc: chrono::DateTime<Utc>,
    pub next_reset_at_utc: chrono::DateTime<Utc>,
    pub reset_countdown_secs: u64,
    pub clock_rewound: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedProviderWindow {
    window: QuotaWindow,
    window_start_utc: chrono::DateTime<Utc>,
    used_bytes: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PersistedProviderQuotas {
    entries: BTreeMap<String, PersistedProviderWindow>,
}

/// Compute `[window_start_utc, next_reset_at_utc)` for `window` containing `now`.
pub fn window_bounds_utc(
    window: QuotaWindow,
    now: chrono::DateTime<Utc>,
) -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
    use chrono::{Datelike, NaiveDate, TimeDelta, TimeZone};
    let date = now.date_naive();
    let (start_date, next_date) = match window {
        QuotaWindow::Daily => (date, date + TimeDelta::days(1)),
        QuotaWindow::Weekly => {
            let offset = i64::from(date.weekday().num_days_from_monday());
            let monday = date - TimeDelta::days(offset);
            (monday, monday + TimeDelta::days(7))
        }
        QuotaWindow::Monthly => {
            let start = NaiveDate::from_ymd_opt(date.year(), date.month(), 1)
                .expect("first of month is always valid");
            let (ny, nm) = if date.month() == 12 {
                (date.year() + 1, 1)
            } else {
                (date.year(), date.month() + 1)
            };
            let next =
                NaiveDate::from_ymd_opt(ny, nm, 1).expect("first of next month is always valid");
            (start, next)
        }
    };
    let start_dt = Utc.from_utc_datetime(&start_date.and_hms_opt(0, 0, 0).expect("valid midnight"));
    let next_dt = Utc.from_utc_datetime(&next_date.and_hms_opt(0, 0, 0).expect("valid midnight"));
    (start_dt, next_dt)
}

/// Durable per-provider UTC quota tracker supporting daily, weekly, and monthly windows.
///
/// Mirrors [`crate::quota::DailyQuota`]: each NNTP `BODY` reserves `MAX_BODY_WIRE_BYTES`
/// (16 MiB) durably in SQLite before touching the wire, releases the ledger lock before
/// network I/O so concurrent connections execute in parallel, and settles the exact local
/// wire bytes afterward. Clock rewinds fail closed and never grant fresh credit.
#[derive(Default)]
pub struct ProviderQuotaLedger {
    policies: std::sync::RwLock<BTreeMap<String, ProviderQuotaPolicy>>,
    db: std::sync::RwLock<Option<Database>>,
    ledger_lock: tokio::sync::Mutex<()>,
    state: std::sync::Mutex<PersistedProviderQuotas>,
    pending: std::sync::Mutex<BTreeMap<String, usize>>,
    changed: tokio::sync::Notify,
}

impl std::fmt::Debug for ProviderQuotaLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.policies.read().map(|p| p.len()).unwrap_or(0);
        f.debug_struct("ProviderQuotaLedger")
            .field("policy_count", &count)
            .finish()
    }
}

pub(super) enum ProviderReserve<'a> {
    Unconstrained,
    Reserved(ProviderReservation<'a>),
    Cancelled,
}

pub(super) struct ProviderReservation<'a> {
    ledger: &'a ProviderQuotaLedger,
    provider_name: String,
    window: QuotaWindow,
    window_start_utc: chrono::DateTime<Utc>,
    settled: bool,
}

fn normalize_provider_key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn is_retryable_protocol(msg: &str) -> bool {
    ["(400)", "(480)", "(482)", "(483)", "(502)", "(503)"]
        .iter()
        .any(|code| msg.contains(code))
}

impl ProviderQuotaLedger {
    fn validate_policies(
        policies: Vec<ProviderQuotaPolicy>,
    ) -> Result<BTreeMap<String, ProviderQuotaPolicy>> {
        let mut map = BTreeMap::new();
        for mut policy in policies {
            let name = policy.provider_name.trim().to_owned();
            if name.is_empty() || policy.limit_bytes < nntp::MAX_BODY_WIRE_BYTES {
                return Err(MonarrError::Config(format!(
                    "provider quota requires non-empty name and limit_bytes >= {} (16 MiB)",
                    nntp::MAX_BODY_WIRE_BYTES
                )));
            }
            let key = normalize_provider_key(&name);
            policy.provider_name = name.clone();
            if map.insert(key, policy).is_some() {
                return Err(MonarrError::Config(format!(
                    "duplicate quota policy for NNTP provider '{name}'"
                )));
            }
        }
        Ok(map)
    }

    pub fn new(policies: Vec<ProviderQuotaPolicy>) -> Result<Self> {
        let map = Self::validate_policies(policies)?;
        Ok(Self {
            policies: std::sync::RwLock::new(map),
            db: std::sync::RwLock::new(None),
            ledger_lock: tokio::sync::Mutex::new(()),
            state: std::sync::Mutex::new(PersistedProviderQuotas::default()),
            pending: std::sync::Mutex::new(BTreeMap::new()),
            changed: tokio::sync::Notify::new(),
        })
    }

    /// Attach or detach the backing SQLite database used for durable BODY reservations.
    pub fn attach_db(&self, db: Option<Database>) {
        let mut guard = self.db.write().unwrap_or_else(|e| e.into_inner());
        *guard = db;
    }

    /// Dynamically replace configured per-provider UTC quota policies in memory.
    pub fn set_policies(&self, policies: Vec<ProviderQuotaPolicy>) -> Result<()> {
        self.replace_policies(policies, None)
    }

    pub(super) fn replace_policies(
        &self,
        policies: Vec<ProviderQuotaPolicy>,
        expected: Option<Vec<ProviderQuotaPolicy>>,
    ) -> Result<()> {
        let map = Self::validate_policies(policies)?;
        let baseline = expected.map(Self::validate_policies).transpose()?;
        let mut guard = self.policies.write().unwrap_or_else(|e| e.into_inner());
        if baseline.is_some_and(|original| original != *guard) {
            return Err(MonarrError::Policy(
                "Quotas changed since review. Reload and try again.".into(),
            ));
        }
        *guard = map;
        drop(guard);
        self.changed.notify_waiters();
        Ok(())
    }

    /// Return all configured per-provider UTC quota policies in deterministic name order.
    pub fn policies(&self) -> Vec<ProviderQuotaPolicy> {
        let guard = self.policies.read().unwrap_or_else(|e| e.into_inner());
        guard.values().cloned().collect()
    }

    /// Persist configured per-provider UTC quota policies to SQLite `kv_settings`.
    pub async fn save_policies(&self, db: &Database) -> Result<()> {
        let policies = self.policies();
        let value = serde_json::to_value(policies).map_err(|e| {
            MonarrError::Database(format!("serialize provider quota policies: {e}"))
        })?;
        db.set_kv(PROVIDER_QUOTA_POLICIES_KEY, &value).await
    }

    /// Load both persisted per-provider quota policies and active window usage from SQLite.
    pub async fn load_all(&self, db: &Database) -> Result<()> {
        self.attach_db(Some(db.clone()));
        if let Some(value) = db.get_kv(PROVIDER_QUOTA_POLICIES_KEY).await? {
            let policies =
                serde_json::from_value::<Vec<ProviderQuotaPolicy>>(value).map_err(|_| {
                    MonarrError::Database("corrupt usenet.provider_quotas.v1 state".into())
                })?;
            self.set_policies(policies)?;
        }
        self.load(db).await
    }

    /// Load previously persisted per-provider usage from SQLite `kv_settings`.
    pub async fn load(&self, db: &Database) -> Result<()> {
        self.attach_db(Some(db.clone()));
        let _ledger_guard = self.ledger_lock.lock().await;
        if !self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return Err(MonarrError::Policy(
                "cannot reload provider quota during a BODY request".into(),
            ));
        }
        let persisted = match db.get_kv(PROVIDER_QUOTAS_KEY).await? {
            Some(value) => serde_json::from_value::<PersistedProviderQuotas>(value)
                .map_err(|_| MonarrError::Database("invalid NNTP provider quota ledger".into()))?,
            None => PersistedProviderQuotas::default(),
        };
        let mut normalized = PersistedProviderQuotas::default();
        for (raw_name, window) in persisted.entries {
            let key = normalize_provider_key(&raw_name);
            if key.is_empty() {
                continue;
            }
            normalized
                .entries
                .entry(key)
                .and_modify(|existing| {
                    if window.window_start_utc > existing.window_start_utc
                        || (window.window_start_utc == existing.window_start_utc
                            && window.used_bytes > existing.used_bytes)
                    {
                        *existing = window.clone();
                    }
                })
                .or_insert(window);
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = normalized;
        Ok(())
    }

    /// Persist current per-provider usage to SQLite `kv_settings`.
    pub async fn save(&self, db: &Database) -> Result<()> {
        let _ledger_guard = self.ledger_lock.lock().await;
        let snapshot = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let value = serde_json::to_value(snapshot)
            .map_err(|e| MonarrError::Database(format!("serialize provider quota ledger: {e}")))?;
        db.set_kv(PROVIDER_QUOTAS_KEY, &value).await
    }

    /// Returns `true` only when `provider_name` has a configured policy that cannot admit
    /// a `MAX_BODY_WIRE_BYTES` reservation AND has no in-flight pending reservations that
    /// could refund unused credit.
    pub fn is_exhausted_without_pending(
        &self,
        provider_name: &str,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        let key = normalize_provider_key(provider_name);
        let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
        let Some(policy) = policies.get(&key) else {
            return false;
        };
        let has_pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied()
            .unwrap_or(0)
            > 0;
        if has_pending {
            return false;
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::evaluate_entry(policy, state.entries.get(&key), now).exhausted
    }

    /// If every named server is currently quota-exhausted (with zero pending reservations
    /// that could refund credit), return the earliest duration until any of them resets in UTC.
    /// Returns `None` if at least one server can still admit traffic or has unsettled pending
    /// reservations, or if `server_names` is empty.
    pub fn earliest_reset_delay(
        &self,
        server_names: &[String],
        now: chrono::DateTime<Utc>,
    ) -> Option<std::time::Duration> {
        if server_names.is_empty() {
            return None;
        }
        let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut earliest: Option<std::time::Duration> = None;
        for name in server_names {
            let key = normalize_provider_key(name);
            let Some(policy) = policies.get(&key) else {
                // Unconstrained server can admit traffic immediately.
                return None;
            };
            if pending.get(&key).copied().unwrap_or(0) > 0 {
                // Another connection holds a reservation and may settle unused credit.
                return None;
            }
            let status = Self::evaluate_entry(policy, state.entries.get(&key), now);
            if !status.exhausted {
                return None;
            }
            let wait = (status.next_reset_at_utc - now)
                .to_std()
                .unwrap_or_else(|_| std::time::Duration::from_secs(1))
                .max(std::time::Duration::from_secs(1));
            earliest = Some(earliest.map_or(wait, |cur| cur.min(wait)));
        }
        earliest
    }

    pub(super) async fn reserve(
        &self,
        provider_name: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<ProviderReserve<'_>, NntpError> {
        self.reserve_at(provider_name, Utc::now, cancel).await
    }

    pub(super) async fn reserve_at(
        &self,
        provider_name: &str,
        now_fn: impl Fn() -> chrono::DateTime<Utc>,
        cancel: &CancellationToken,
    ) -> std::result::Result<ProviderReserve<'_>, NntpError> {
        let key = normalize_provider_key(provider_name);
        loop {
            let has_policy = self
                .policies
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&key);
            if !has_policy {
                return Ok(ProviderReserve::Unconstrained);
            }
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let ledger_guard = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(ProviderReserve::Cancelled),
                guard = self.ledger_lock.lock() => guard,
            };

            let policy = {
                let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
                let Some(policy) = policies.get(&key) else {
                    return Ok(ProviderReserve::Unconstrained);
                };
                policy.clone()
            };
            let db = self
                .db
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or(NntpError::QuotaUnavailable)?;
            let now = now_fn();
            let (cur_start, _) = window_bounds_utc(policy.window, now);

            let mut next_state = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let used = match next_state.entries.get(&key) {
                Some(saved) if saved.window == policy.window => {
                    if now < saved.window_start_utc {
                        return Err(NntpError::ProviderQuotaExhausted);
                    }
                    if cur_start > saved.window_start_utc {
                        0
                    } else {
                        saved.used_bytes
                    }
                }
                _ => 0,
            };

            if policy.limit_bytes.saturating_sub(used) < nntp::MAX_BODY_WIRE_BYTES {
                let has_pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
                    > 0;
                if !has_pending {
                    return Err(NntpError::ProviderQuotaExhausted);
                }
                drop(ledger_guard);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(ProviderReserve::Cancelled),
                    _ = notified => continue,
                }
            }

            next_state.entries.insert(
                key.clone(),
                PersistedProviderWindow {
                    window: policy.window,
                    window_start_utc: cur_start,
                    used_bytes: used.saturating_add(nntp::MAX_BODY_WIRE_BYTES),
                },
            );
            let serialized =
                serde_json::to_value(&next_state).map_err(|_| NntpError::QuotaUnavailable)?;
            db.set_kv(PROVIDER_QUOTAS_KEY, &serialized)
                .await
                .map_err(|_| NntpError::QuotaUnavailable)?;
            *self.state.lock().unwrap_or_else(|e| e.into_inner()) = next_state;
            *self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key.clone())
                .or_insert(0) += 1;
            drop(ledger_guard);
            return Ok(ProviderReserve::Reserved(ProviderReservation {
                ledger: self,
                provider_name: key,
                window: policy.window,
                window_start_utc: cur_start,
                settled: false,
            }));
        }
    }

    fn evaluate_entry(
        policy: &ProviderQuotaPolicy,
        entry: Option<&PersistedProviderWindow>,
        now: chrono::DateTime<Utc>,
    ) -> ProviderQuotaStatus {
        let (cur_start, cur_next) = window_bounds_utc(policy.window, now);
        let (window_start_utc, next_reset_at_utc, used_bytes, clock_rewound) = match entry {
            Some(saved) if saved.window == policy.window => {
                if now < saved.window_start_utc {
                    let (_, saved_next) = window_bounds_utc(policy.window, saved.window_start_utc);
                    (saved.window_start_utc, saved_next, saved.used_bytes, true)
                } else if cur_start > saved.window_start_utc {
                    (cur_start, cur_next, 0, false)
                } else {
                    (cur_start, cur_next, saved.used_bytes, false)
                }
            }
            _ => (cur_start, cur_next, 0, false),
        };
        let remaining_bytes = if clock_rewound {
            0
        } else {
            policy.limit_bytes.saturating_sub(used_bytes)
        };
        let exhausted = clock_rewound || remaining_bytes < nntp::MAX_BODY_WIRE_BYTES;
        let reset_countdown_secs = (next_reset_at_utc - now)
            .num_seconds()
            .max(0)
            .try_into()
            .unwrap_or(0);
        ProviderQuotaStatus {
            provider_name: policy.provider_name.clone(),
            window: policy.window,
            limit_bytes: policy.limit_bytes,
            used_bytes,
            remaining_bytes,
            exhausted,
            window_start_utc,
            next_reset_at_utc,
            reset_countdown_secs,
            clock_rewound,
        }
    }

    /// Return current status for a single configured provider.
    pub fn status_for(
        &self,
        provider_name: &str,
        now: chrono::DateTime<Utc>,
    ) -> Option<ProviderQuotaStatus> {
        let key = normalize_provider_key(provider_name);
        let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
        let policy = policies.get(&key)?;
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Some(Self::evaluate_entry(policy, guard.entries.get(&key), now))
    }

    /// Return statuses for all configured providers in deterministic name order.
    pub fn statuses(&self, now: chrono::DateTime<Utc>) -> Vec<ProviderQuotaStatus> {
        let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        policies
            .iter()
            .map(|(key, policy)| Self::evaluate_entry(policy, guard.entries.get(key), now))
            .collect()
    }

    /// Check whether `provider_name` has at least `max(needed_bytes, MAX_BODY_WIRE_BYTES)`
    /// remaining in its active UTC window. Providers without a configured policy are
    /// unconstrained and always return `true`.
    pub fn can_admit(
        &self,
        provider_name: &str,
        needed_bytes: u64,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        let Some(status) = self.status_for(provider_name, now) else {
            return true;
        };
        !status.clock_rewound
            && !status.exhausted
            && status.remaining_bytes >= needed_bytes.max(nntp::MAX_BODY_WIRE_BYTES)
    }

    /// Atomically check and charge `bytes` against `provider_name`'s active UTC window.
    /// Returns `true` if admitted and charged, or `false` if quota would be exceeded
    /// or the system clock rewound.
    pub fn try_charge(&self, provider_name: &str, bytes: u64, now: chrono::DateTime<Utc>) -> bool {
        let key = normalize_provider_key(provider_name);
        let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
        let Some(policy) = policies.get(&key) else {
            return true;
        };
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let status = Self::evaluate_entry(policy, guard.entries.get(&key), now);
        if status.clock_rewound || status.remaining_bytes < bytes.max(nntp::MAX_BODY_WIRE_BYTES) {
            return false;
        }
        let next_used = status.used_bytes.saturating_add(bytes);
        guard.entries.insert(
            key,
            PersistedProviderWindow {
                window: policy.window,
                window_start_utc: status.window_start_utc,
                used_bytes: next_used,
            },
        );
        true
    }

    /// Select the first eligible provider in ascending priority order whose quota allows `needed_bytes`.
    pub fn select_eligible_provider<'a>(
        &self,
        candidates: &'a [ProviderCandidate],
        needed_bytes: u64,
        now: chrono::DateTime<Utc>,
    ) -> Option<&'a ProviderCandidate> {
        let mut ordered: Vec<&ProviderCandidate> = candidates
            .iter()
            .filter(|c| !c.auth_rejected && self.can_admit(&c.name, needed_bytes, now))
            .collect();
        ordered.sort_by_key(|c| c.priority);
        ordered.into_iter().next()
    }
}

impl ProviderReservation<'_> {
    pub(super) async fn settle(mut self, wire: u64) -> std::result::Result<(), NntpError> {
        let _ledger_guard = self.ledger.ledger_lock.lock().await;
        let db = self
            .ledger
            .db
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(NntpError::QuotaUnavailable)?;
        let mut next_state = self
            .ledger
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let matching = next_state
            .entries
            .get_mut(&self.provider_name)
            .filter(|e| e.window == self.window && e.window_start_utc == self.window_start_utc);
        if let Some(entry) = matching {
            // Attribute the command to its admission window. A late reply from a
            // previous window must never refund the new window's allowance.
            let refund =
                nntp::MAX_BODY_WIRE_BYTES.saturating_sub(wire.min(nntp::MAX_BODY_WIRE_BYTES));
            entry.used_bytes = entry
                .used_bytes
                .checked_sub(refund)
                .ok_or(NntpError::QuotaUnavailable)?;
            let serialized =
                serde_json::to_value(&next_state).map_err(|_| NntpError::QuotaUnavailable)?;
            db.set_kv(PROVIDER_QUOTAS_KEY, &serialized)
                .await
                .map_err(|_| NntpError::QuotaUnavailable)?;
            *self.ledger.state.lock().unwrap_or_else(|e| e.into_inner()) = next_state;
        }
        self.settled = true;
        Ok(())
    }
}

impl Drop for ProviderReservation<'_> {
    fn drop(&mut self) {
        if !self.settled {
            debug!(
                provider = %self.provider_name,
                "unsettled NNTP provider quota reservation dropped; retaining conservative 16 MiB debit"
            );
        }
        let mut pending = self
            .ledger
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = pending.get_mut(&self.provider_name) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending.remove(&self.provider_name);
            }
        }
        drop(pending);
        self.ledger.changed.notify_waiters();
    }
}

/// Lightweight provider descriptor used for priority-ordered quota failover selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCandidate {
    pub name: String,
    pub priority: u8,
    pub auth_rejected: bool,
}

/// Quota-aware segment downloader that skips quota-exhausted providers and fails over
/// automatically to the next eligible equal-priority peer or fill server.
pub(super) async fn download_and_decode_segment_with_quotas(
    servers: &[Arc<ServerPool>],
    quotas: &ProviderQuotaLedger,
    file_idx: usize,
    seg_idx: usize,
    message_id: &str,
    now_override: Option<chrono::DateTime<Utc>>,
    cancel: &CancellationToken,
) -> Result<Option<SegmentTaskResult>> {
    let mut last_err = MonarrError::NotFound("article unavailable on all eligible servers".into());
    let mut transport_err = None;
    let mut unauthorized = false;
    let mut any_quota_skipped = false;
    let initial_now = now_override.unwrap_or_else(Utc::now);
    let any_warm_eligible_server = servers.iter().any(|s| {
        !s.history().auth_rejected
            && !quotas.is_exhausted_without_pending(&s.cfg.name, initial_now)
            && !s.is_in_transport_cooldown()
    });

    for group in servers.chunk_by(|a, b| a.cfg.priority == b.cfg.priority) {
        let mut peers: Vec<_> = group.iter().map(Arc::as_ref).collect();
        let mut retries = Vec::new();
        let mut retrying = false;
        loop {
            let now = now_override.unwrap_or_else(Utc::now);
            peers.retain(|peer| {
                let rejected = peer.history().auth_rejected;
                unauthorized |= rejected;
                if rejected {
                    return false;
                }
                if quotas.is_exhausted_without_pending(&peer.cfg.name, now) {
                    any_quota_skipped = true;
                    return false;
                }
                if any_warm_eligible_server && peer.is_in_transport_cooldown() {
                    return false;
                }
                true
            });
            if peers.is_empty() {
                if retries.is_empty() {
                    break;
                }
                peers = std::mem::take(&mut retries);
                retrying = true;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                }
                continue;
            }
            let (index, permit) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                pick = available(&peers) => pick?,
            };
            let server = peers.remove(index);
            let now = now_override.unwrap_or_else(Utc::now);
            if quotas.is_exhausted_without_pending(&server.cfg.name, now) {
                drop(permit);
                any_quota_skipped = true;
                continue;
            }
            let result = server
                .fetch_body_with_cancel_at(message_id, cancel, now_override)
                .await;
            drop(permit);
            match result {
                Err(NntpError::Io(_)) if !retrying => retries.push(server),
                Err(NntpError::Protocol(ref msg)) if !retrying && is_retryable_protocol(msg) => {
                    retries.push(server)
                }
                Ok(None) => return Ok(None),
                Ok(Some(raw_body)) => match yenc::decode_yenc_segment_with_crc(&raw_body) {
                    Ok((decoded, segment_crc)) => {
                        return Ok(Some(SegmentTaskResult {
                            file_idx,
                            seg_idx,
                            segment_crc,
                            decoded,
                        }))
                    }
                    Err(e) => {
                        let mut history = server.history();
                        history.corrupt_articles = history.corrupt_articles.saturating_add(1);
                        last_err = e;
                    }
                },
                Err(NntpError::ArticleNotFound(_)) => {}
                Err(NntpError::AuthFailed(_) | NntpError::CredentialsUnavailable) => {
                    unauthorized = true
                }
                Err(NntpError::ProviderQuotaExhausted) => {
                    any_quota_skipped = true;
                }
                Err(NntpError::QuotaExhausted) => {
                    return Err(MonarrError::RateLimited {
                        retry_after_ms: 60_000,
                    })
                }
                Err(NntpError::QuotaUnavailable) => {
                    return Err(MonarrError::Policy("NNTP quota ledger unavailable".into()))
                }
                Err(NntpError::SegmentTooLarge { max_bytes }) => {
                    transport_err = Some(MonarrError::Transfer {
                        backend: "usenet".into(),
                        message: format!("NNTP article exceeded {max_bytes} byte segment limit"),
                    });
                }
                Err(NntpError::Tls) => {
                    transport_err = Some(MonarrError::Transfer {
                        backend: "usenet".into(),
                        message: "NNTP TLS handshake failed, check server certificate and port"
                            .into(),
                    });
                }
                Err(NntpError::Protocol(_)) => {
                    transport_err = Some(MonarrError::Transfer {
                        backend: "usenet".into(),
                        message: "NNTP protocol failure or transient server rejection".into(),
                    });
                }
                Err(NntpError::Io(_)) => {
                    transport_err = Some(MonarrError::Transfer {
                        backend: "usenet".into(),
                        message: "NNTP transport or timeout failure, check connectivity".into(),
                    });
                }
            }
        }
    }
    if unauthorized {
        return Err(MonarrError::Policy(
            "NNTP credentials rejected, reload configuration".into(),
        ));
    }
    if any_quota_skipped && transport_err.is_none() {
        return Err(MonarrError::RateLimited {
            retry_after_ms: 60_000,
        });
    }
    Err(transport_err.unwrap_or(last_err))
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, ss).unwrap()
    }

    #[test]
    fn provider_quota_utc_daily_weekly_monthly_bounds_and_countdowns() {
        // Sunday 2026-12-13 23:00:00Z -> ISO week started Monday 2026-12-07 00:00:00Z,
        // resets Monday 2026-12-14 00:00:00Z (3600s countdown).
        let sun = utc(2026, 12, 13, 23, 0, 0);
        let (d_start, d_next) = window_bounds_utc(QuotaWindow::Daily, sun);
        assert_eq!(d_start, utc(2026, 12, 13, 0, 0, 0));
        assert_eq!(d_next, utc(2026, 12, 14, 0, 0, 0));

        let (w_start, w_next) = window_bounds_utc(QuotaWindow::Weekly, sun);
        assert_eq!(w_start, utc(2026, 12, 7, 0, 0, 0));
        assert_eq!(w_next, utc(2026, 12, 14, 0, 0, 0));

        // December -> January year boundary rollover.
        let (m_start, m_next) = window_bounds_utc(QuotaWindow::Monthly, sun);
        assert_eq!(m_start, utc(2026, 12, 1, 0, 0, 0));
        assert_eq!(m_next, utc(2027, 1, 1, 0, 0, 0));

        // Leap year February 2028 -> March 1.
        let feb = utc(2028, 2, 29, 12, 0, 0);
        let (f_start, f_next) = window_bounds_utc(QuotaWindow::Monthly, feb);
        assert_eq!(f_start, utc(2028, 2, 1, 0, 0, 0));
        assert_eq!(f_next, utc(2028, 3, 1, 0, 0, 0));

        // Policies smaller than one 16 MiB BODY reservation must be rejected fail-closed.
        assert!(ProviderQuotaLedger::new(vec![ProviderQuotaPolicy {
            provider_name: "too-small".into(),
            window: QuotaWindow::Daily,
            limit_bytes: nntp::MAX_BODY_WIRE_BYTES - 1,
        }])
        .is_err());

        let limit = nntp::MAX_BODY_WIRE_BYTES * 2;
        let ledger = ProviderQuotaLedger::new(vec![ProviderQuotaPolicy {
            provider_name: "primary".into(),
            window: QuotaWindow::Weekly,
            limit_bytes: limit,
        }])
        .unwrap();
        assert!(ledger.try_charge("primary", 650, sun));
        let st = ledger.status_for("primary", sun).unwrap();
        assert_eq!(st.used_bytes, 650);
        assert_eq!(st.remaining_bytes, limit - 650);
        assert!(!st.exhausted);
        assert_eq!(st.next_reset_at_utc, utc(2026, 12, 14, 0, 0, 0));
        assert_eq!(st.reset_countdown_secs, 3600);
        assert!(!st.clock_rewound);
    }

    #[tokio::test]
    async fn provider_quota_persists_across_restart_rolls_over_and_fails_closed_on_rewind() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("provider-quotas.db");
        let unit = nntp::MAX_BODY_WIRE_BYTES;
        let policies = vec![
            ProviderQuotaPolicy {
                provider_name: "daily-p".into(),
                window: QuotaWindow::Daily,
                limit_bytes: unit,
            },
            ProviderQuotaPolicy {
                provider_name: "weekly-p".into(),
                window: QuotaWindow::Weekly,
                limit_bytes: unit * 2,
            },
            ProviderQuotaPolicy {
                provider_name: "monthly-p".into(),
                window: QuotaWindow::Monthly,
                limit_bytes: unit * 2,
            },
        ];
        let t0 = utc(2026, 12, 31, 22, 0, 0);
        {
            let db = Database::open(&db_path).unwrap();
            let ledger = ProviderQuotaLedger::new(policies.clone()).unwrap();
            assert!(ledger.try_charge("daily-p", 500, t0));
            assert!(!ledger.try_charge("daily-p", 1, t0));
            assert!(ledger.try_charge("weekly-p", 400, t0));
            assert!(ledger.try_charge("monthly-p", 1_900, t0));
            ledger.save(&db).await.unwrap();
        }

        // Reopen mid-window -> usage must survive restart without resetting.
        let t_same = utc(2026, 12, 31, 23, 30, 0);
        let db = Database::open(&db_path).unwrap();
        let reopened = ProviderQuotaLedger::new(policies.clone()).unwrap();
        reopened.load(&db).await.unwrap();

        let d_st = reopened.status_for("daily-p", t_same).unwrap();
        assert!(d_st.exhausted);
        assert_eq!(d_st.used_bytes, 500);
        assert_eq!(d_st.remaining_bytes, unit - 500);
        assert_eq!(d_st.reset_countdown_secs, 1800);

        // Priority failover skips exhausted daily-p (prio 0) and picks weekly-p (prio 1).
        let candidates = vec![
            ProviderCandidate {
                name: "daily-p".into(),
                priority: 0,
                auth_rejected: false,
            },
            ProviderCandidate {
                name: "weekly-p".into(),
                priority: 1,
                auth_rejected: false,
            },
            ProviderCandidate {
                name: "monthly-p".into(),
                priority: 2,
                auth_rejected: false,
            },
        ];
        assert_eq!(
            reopened
                .select_eligible_provider(&candidates, 200, t_same)
                .map(|c| c.name.as_str()),
            Some("weekly-p")
        );

        // Clock rewind before persisted window_start_utc fails closed.
        let rewound = utc(2026, 12, 30, 12, 0, 0);
        assert!(!reopened.can_admit("daily-p", 1, rewound));
        assert!(
            reopened
                .status_for("daily-p", rewound)
                .unwrap()
                .clock_rewound
        );

        // Rollover into 2027-01-01 (Friday): Daily & Monthly reset, Weekly (Mon Dec 28..Jan 4) keeps 400 bytes!
        let jan1 = utc(2027, 1, 1, 0, 0, 1);
        assert_eq!(reopened.status_for("daily-p", jan1).unwrap().used_bytes, 0);
        assert_eq!(
            reopened.status_for("monthly-p", jan1).unwrap().used_bytes,
            0
        );
        assert_eq!(
            reopened.status_for("weekly-p", jan1).unwrap().used_bytes,
            400
        );
        assert_eq!(
            reopened
                .select_eligible_provider(&candidates, 200, jan1)
                .map(|c| c.name.as_str()),
            Some("daily-p")
        );

        // Next ISO Monday (2027-01-04 00:00:00Z): Weekly resets to 0.
        let jan4 = utc(2027, 1, 4, 0, 0, 0);
        assert_eq!(reopened.status_for("weekly-p", jan4).unwrap().used_bytes, 0);
    }

    #[tokio::test]
    async fn usn05_and_usn24_normalizes_provider_names_and_rejects_reload_while_pending() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("norm.db")).unwrap();
        let ledger = ProviderQuotaLedger::new(vec![ProviderQuotaPolicy {
            provider_name: "primary-eu".into(),
            window: QuotaWindow::Daily,
            limit_bytes: nntp::MAX_BODY_WIRE_BYTES * 2,
        }])
        .unwrap();
        ledger.attach_db(Some(db.clone()));
        assert!(ledger.try_charge(" Primary-EU ", 500, utc(2026, 12, 20, 1, 0, 0)));
        assert_eq!(
            ledger
                .status_for("PRIMARY-EU", utc(2026, 12, 20, 1, 0, 0))
                .unwrap()
                .used_bytes,
            500
        );
        // Reject case-folded duplicate policy names.
        assert!(ProviderQuotaLedger::new(vec![
            ProviderQuotaPolicy {
                provider_name: "Primary".into(),
                window: QuotaWindow::Daily,
                limit_bytes: nntp::MAX_BODY_WIRE_BYTES,
            },
            ProviderQuotaPolicy {
                provider_name: " primary ".into(),
                window: QuotaWindow::Daily,
                limit_bytes: nntp::MAX_BODY_WIRE_BYTES,
            },
        ])
        .is_err());

        // Reject load() while a reservation is pending.
        let cancel = CancellationToken::new();
        let _res = ledger.reserve("Primary-EU", &cancel).await.unwrap();
        assert!(ledger.load(&db).await.is_err());
    }

    #[tokio::test]
    async fn p1_15_transport_cooldown_skips_dead_primary_for_fast_failover() {
        use tokio::io::AsyncWriteExt;

        // Dead priority-0 server closes TCP connections immediately on accept; track hit count.
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        let dead_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dead_hits_task = Arc::clone(&dead_hits);
        let dead_srv = tokio::spawn(async move {
            while let Ok((sock, _)) = dead_listener.accept().await {
                dead_hits_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(sock);
            }
        });

        // Healthy priority-1 fill server serves valid yEnc bodies for 8 segments.
        let payload = b"hello-fast-failover-segment";
        let crc = crc32fast::hash(payload);
        let mut yenc_body = format!(
            "222 0 <seg@test>\r\n=ybegin line=128 size={} name=f.bin\r\n",
            payload.len()
        )
        .into_bytes();
        for &b in payload {
            let shifted = b.wrapping_add(42);
            if matches!(shifted, 0 | b'\n' | b'\r' | b'=' | b'.') {
                yenc_body.push(b'=');
                yenc_body.push(shifted.wrapping_add(64));
            } else {
                yenc_body.push(shifted);
            }
        }
        yenc_body.extend_from_slice(
            format!("\r\n=yend size={} crc32={crc:08x}\r\n.\r\n", payload.len()).as_bytes(),
        );
        let fill_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fill_port = fill_listener.local_addr().unwrap().port();
        let fill_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = fill_listener.accept().await {
                let body = yenc_body.clone();
                tokio::spawn(async move {
                    let _ = sock.write_all(b"200 Ready\r\n").await;
                    let mut buf = [0u8; 512];
                    while let Ok(n) = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if req.contains("BODY") {
                            let _ = sock.write_all(&body).await;
                        } else if req.contains("QUIT") {
                            let _ = sock.write_all(b"205 Bye\r\n").await;
                            break;
                        }
                    }
                });
            }
        });

        let dead_pool = Arc::new(ServerPool::new(monarr_core::config::NntpServerConfig {
            name: "dead-p0".into(),
            host: "127.0.0.1".into(),
            port: dead_port,
            use_tls: false,
            username: None,
            password: None,
            connections: 2,
            priority: 0,
        }));
        let fill_pool = Arc::new(ServerPool::new(monarr_core::config::NntpServerConfig {
            name: "fill-p1".into(),
            host: "127.0.0.1".into(),
            port: fill_port,
            use_tls: false,
            username: None,
            password: None,
            connections: 2,
            priority: 1,
        }));
        let servers = vec![Arc::clone(&dead_pool), Arc::clone(&fill_pool)];
        let quotas = ProviderQuotaLedger::new(Vec::new()).unwrap();
        let cancel = CancellationToken::new();

        let started = std::time::Instant::now();
        for seg_idx in 0..8 {
            let got = download_and_decode_segment_with_quotas(
                &servers,
                &quotas,
                0,
                seg_idx,
                "<seg@test>",
                None,
                &cancel,
            )
            .await
            .unwrap()
            .expect("segment decoded from fill server");
            assert_eq!(got.decoded.data, payload);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(dead_pool.is_in_transport_cooldown());
        assert!(
            dead_hits.load(std::sync::atomic::Ordering::SeqCst) <= 2,
            "dead primary must enter transport cooldown after initial failure instead of retrying every segment"
        );

        dead_srv.abort();
        fill_srv.abort();
    }
}
