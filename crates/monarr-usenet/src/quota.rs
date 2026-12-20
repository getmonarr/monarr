//! Optional daily BODY accounting for the native queue. The engine is the
//! sole writer. A reservation is durable before the command goes on the wire.
//! An interrupted write or abandoned task can cost the reservation, but it
//! cannot silently restore allowance that might have been spent.
use super::*;
use chrono::NaiveDate;
use nntp::MAX_BODY_WIRE_BYTES;

const KEY: &str = "usenet.native.daily_body.v1";

#[derive(Serialize, Deserialize, Clone, Copy)]
struct Ledger {
    day: NaiveDate,
    charged: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DailyQuotaStatus {
    pub day_utc: NaiveDate,
    pub limit_bytes: u64,
    pub charged_bytes: u64,
    pub reservation_bytes: u64,
    pub blocked: bool,
}

struct Budget {
    db: Database,
    ledger: Ledger,
}

pub(super) struct DailyQuota {
    limit: u64,
    budget: Mutex<Option<Budget>>,
    pending: AtomicUsize,
    changed: Notify,
}

pub(super) struct Reservation<'a> {
    quota: &'a DailyQuota,
    day: NaiveDate,
}

impl DailyQuota {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            budget: Mutex::new(None),
            pending: AtomicUsize::new(0),
            changed: Notify::new(),
        }
    }

    pub(super) async fn load(&self, db: Option<&Database>) -> Result<()> {
        if self.limit < MAX_BODY_WIRE_BYTES {
            return Err(MonarrError::Policy(
                "daily_quota_bytes must allow at least one 16 MiB BODY reservation".into(),
            ));
        }
        let db = db.ok_or_else(|| {
            MonarrError::Policy("daily NNTP quota requires durable storage".into())
        })?;
        let mut budget = self.budget.lock().await;
        if self.pending.load(AtomicOrdering::Acquire) != 0 {
            return Err(MonarrError::Policy(
                "cannot reload quota during a BODY request".into(),
            ));
        }
        let ledger = match db.get_kv(KEY).await? {
            Some(data) => serde_json::from_value(data)
                .map_err(|_| MonarrError::Database("invalid NNTP quota ledger".into()))?,
            None => Ledger {
                day: Utc::now().date_naive(),
                charged: 0,
            },
        };
        *budget = Some(Budget {
            db: db.clone(),
            ledger,
        });
        Ok(())
    }

    pub(super) async fn status(&self, today: NaiveDate) -> Option<DailyQuotaStatus> {
        let budget = self.budget.lock().await;
        let ledger = budget.as_ref()?.ledger;
        let charged = if today > ledger.day {
            0
        } else {
            ledger.charged
        };
        Some(DailyQuotaStatus {
            day_utc: today.max(ledger.day),
            limit_bytes: self.limit,
            charged_bytes: charged,
            reservation_bytes: MAX_BODY_WIRE_BYTES,
            blocked: today < ledger.day || self.limit.saturating_sub(charged) < MAX_BODY_WIRE_BYTES,
        })
    }

    #[cfg(test)]
    pub(super) async fn reserve(&self) -> std::result::Result<Reservation<'_>, NntpError> {
        self.reserve_at(|| Utc::now().date_naive(), None).await
    }

    /// Cancel-safe variant: checks `cancel` while waiting for the budget lock
    /// or released credit, and never aborts mid-SQLite `persist()`.
    pub(super) async fn reserve_with_cancel(
        &self,
        cancel: &CancellationToken,
    ) -> std::result::Result<Option<Reservation<'_>>, NntpError> {
        match self
            .reserve_at(|| Utc::now().date_naive(), Some(cancel))
            .await
        {
            Ok(res) => Ok(Some(res)),
            Err(NntpError::Protocol(msg)) if msg == "cancelled" => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn reserve_at(
        &self,
        today: impl Fn() -> NaiveDate,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<Reservation<'_>, NntpError> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut lock = match cancel {
                Some(token) => tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(NntpError::Protocol("cancelled".into())),
                    guard = self.budget.lock() => guard,
                },
                None => self.budget.lock().await,
            };
            let budget = lock.as_mut().ok_or(NntpError::QuotaUnavailable)?;
            let day = today();
            if day < budget.ledger.day {
                return Err(NntpError::QuotaExhausted);
            }
            let used = if day > budget.ledger.day {
                0
            } else {
                budget.ledger.charged
            };
            if self.limit.saturating_sub(used) < MAX_BODY_WIRE_BYTES {
                // Another article can return unused credit. Do not cancel it
                // by yielding the entire job before that debit settles.
                if self.pending.load(AtomicOrdering::Acquire) == 0 {
                    return Err(NntpError::QuotaExhausted);
                }
                drop(lock);
                match cancel {
                    Some(token) => tokio::select! {
                        biased;
                        _ = token.cancelled() => return Err(NntpError::Protocol("cancelled".into())),
                        _ = notified => {}
                    },
                    None => notified.await,
                }
                continue;
            }
            let next = Ledger {
                day,
                charged: used + MAX_BODY_WIRE_BYTES,
            };
            persist(budget, next).await?;
            self.pending.fetch_add(1, AtomicOrdering::AcqRel);
            return Ok(Reservation { quota: self, day });
        }
    }
}

async fn persist(budget: &mut Budget, ledger: Ledger) -> std::result::Result<(), NntpError> {
    let value = serde_json::to_value(ledger).map_err(|_| NntpError::QuotaUnavailable)?;
    budget
        .db
        .set_kv(KEY, &value)
        .await
        .map_err(|_| NntpError::QuotaUnavailable)?;
    budget.ledger = ledger;
    Ok(())
}

impl Reservation<'_> {
    pub(super) async fn settle(self, wire: u64) -> std::result::Result<(), NntpError> {
        let mut lock = self.quota.budget.lock().await;
        let budget = lock.as_mut().ok_or(NntpError::QuotaUnavailable)?;
        // Attribute an entire command to its admission day. A late reply
        // from yesterday must never refund today's requests.
        if budget.ledger.day == self.day {
            let mut ledger = budget.ledger;
            ledger.charged = ledger
                .charged
                .checked_sub(MAX_BODY_WIRE_BYTES.saturating_sub(wire))
                .ok_or(NntpError::QuotaUnavailable)?;
            persist(budget, ledger).await?;
        }
        Ok(())
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.quota.pending.fetch_sub(1, AtomicOrdering::AcqRel);
        self.quota.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn provider_quota_rolls_forward_once_refuses_clock_rewind_and_keeps_abandoned_debit() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("quota.db")).unwrap();
        let quota = DailyQuota::new(MAX_BODY_WIRE_BYTES * 2);
        quota.load(Some(&db)).await.unwrap();
        let day = Utc::now().date_naive();
        let tomorrow = day.succ_opt().unwrap();
        let slow = quota.reserve_at(|| day, None).await.unwrap();
        drop(quota.reserve_at(|| day, None).await.unwrap());
        assert!(quota.status(day).await.unwrap().blocked);

        let next = quota.reserve_at(|| tomorrow, None).await.unwrap();
        slow.settle(12).await.unwrap();
        next.settle(24).await.unwrap();
        assert_eq!(quota.status(tomorrow).await.unwrap().charged_bytes, 24);
        assert!(matches!(
            quota.reserve_at(|| day, None).await,
            Err(NntpError::QuotaExhausted)
        ));
        drop(quota.reserve_at(|| tomorrow, None).await.unwrap());
        drop(quota);

        let reopened = DailyQuota::new(MAX_BODY_WIRE_BYTES * 2);
        reopened.load(Some(&db)).await.unwrap();
        assert_eq!(
            reopened.status(tomorrow).await.unwrap().charged_bytes,
            MAX_BODY_WIRE_BYTES + 24
        );
        assert!(matches!(
            reopened.reserve_at(|| tomorrow, None).await,
            Err(NntpError::QuotaExhausted)
        ));
        assert_eq!(
            reopened
                .status(tomorrow.succ_opt().unwrap())
                .await
                .unwrap()
                .charged_bytes,
            0
        );

        db.set_kv(KEY, &serde_json::json!({"charged": "invalid"}))
            .await
            .unwrap();
        let invalid = DailyQuota::new(MAX_BODY_WIRE_BYTES * 2);
        assert!(invalid.load(Some(&db)).await.is_err());
        assert!(matches!(
            invalid.reserve().await,
            Err(NntpError::QuotaUnavailable)
        ));
    }

    #[tokio::test]
    async fn provider_quota_waits_for_unused_credit_and_never_oversubscribes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("quota.db")).unwrap();
        let quota = DailyQuota::new(MAX_BODY_WIRE_BYTES + 100);
        quota.load(Some(&db)).await.unwrap();
        let first = quota.reserve().await.unwrap();
        let second = quota.reserve();
        tokio::pin!(second);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), second.as_mut())
                .await
                .is_err()
        );
        first.settle(100).await.unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap();
        second.settle(1).await.unwrap();
        assert!(matches!(
            quota.reserve().await,
            Err(NntpError::QuotaExhausted)
        ));
        assert_eq!(
            quota
                .status(Utc::now().date_naive())
                .await
                .unwrap()
                .charged_bytes,
            101
        );
    }
}
