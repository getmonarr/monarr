//! Durable SQLite-backed sports calendar store for `LiveTvEngine`.
//!
//! Persists validated [`SportsCalendarSnapshot`] state in `kv_settings` and
//! applies [`IncomingSportsEvent`] revisions transactionally via
//! [`SportsCalendar::plan_apply`], rejecting stale revisions and fabricated
//! incoming replay references.

use crate::LiveTvEngine;
use chrono::Utc;
use monarr_core::sports::{ApplyOutcome, IncomingSportsEvent, SportsCalendar};
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::TransactionBehavior;
#[cfg(test)]
pub(crate) use monarr_db::sports::SPORTS_CALENDAR_KV_KEY;
use monarr_db::sports::{load_calendar_opt, save_calendar_tx};
use tracing::warn;

impl LiveTvEngine {
    /// Load and validate the durable [`SportsCalendar`] snapshot from `kv_settings`.
    /// Returns an empty calendar when no snapshot has been persisted yet.
    pub async fn livetv_sports_calendar(&self) -> Result<SportsCalendar> {
        self.db
            .with_conn(|conn| Ok(load_calendar_opt(conn)?.unwrap_or_default()))
            .await
    }

    /// Transactionally evaluate and apply an [`IncomingSportsEvent`] against the
    /// persisted [`SportsCalendar`], rejecting stale revisions and fabricated
    /// incoming replay/recording references.
    pub async fn livetv_sports_apply_event(&self, incoming: IncomingSportsEvent) -> Result<()> {
        if !incoming.recording_refs.is_empty() {
            return Err(MonarrError::Policy(
                "incoming sports event cannot introduce recording_refs".into(),
            ));
        }
        incoming.validate()?;

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("begin sports calendar tx: {e}")))?;
                let mut calendar = load_calendar_opt(&tx)?.unwrap_or_default();
                let plan = calendar.plan_apply(&incoming, Utc::now())?;
                match plan.outcome {
                    ApplyOutcome::IgnoredStale {
                        incoming_revision,
                        active_revision,
                    } => {
                        return Err(MonarrError::Policy(format!(
                            "stale sports event '{}' revision {} < active revision {}",
                            incoming.canonical_id, incoming_revision, active_revision
                        )));
                    }
                    ApplyOutcome::Created
                    | ApplyOutcome::Updated { .. }
                    | ApplyOutcome::IdempotentReplay { .. }
                    | ApplyOutcome::Held { .. } => {
                        let changed = plan.resulting_record.is_some();
                        calendar.apply_planned(plan)?;
                        if changed {
                            save_calendar_tx(&tx, &calendar)?;
                            tx.commit().map_err(|e| {
                                MonarrError::Database(format!("commit sports calendar tx: {e}"))
                            })?;
                        }
                    }
                }
                Ok(())
            })
            .await
    }

    /// Transactionally mutate the persisted [`SportsCalendar`] via a typed closure
    /// (for verified replay recording and other internal calendar transitions).
    pub(crate) async fn mutate_sports_calendar<F>(&self, f: F) -> Result<()>
    where
        F: FnOnce(&mut SportsCalendar) -> Result<()> + Send + 'static,
    {
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("begin sports calendar tx: {e}")))?;
                let mut calendar = load_calendar_opt(&tx)?.unwrap_or_default();
                f(&mut calendar)?;
                save_calendar_tx(&tx, &calendar)?;
                tx.commit().map_err(|e| {
                    MonarrError::Database(format!("commit sports calendar tx: {e}"))
                })?;
                Ok(())
            })
            .await
    }

    /// Load the persisted [`SportsCalendar`] for daemon DVR launch admission.
    /// Missing or corrupt snapshots yield `None` so sports-marker timers are held
    /// safely without blocking ordinary timers.
    pub(in crate::dvr) async fn load_persisted_sports_calendar_for_launch(
        &self,
    ) -> Option<SportsCalendar> {
        match self.db.with_conn(|conn| load_calendar_opt(conn)).await {
            Ok(cal) => cal,
            Err(e) => {
                warn!(
                    error = %e,
                    "failed to load persisted sports calendar; holding sports-marker DVR timers"
                );
                None
            }
        }
    }
}
