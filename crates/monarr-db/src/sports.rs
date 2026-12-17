//! Durable SQLite-backed sports calendar store primitives.
//!
//! Persists validated [`SportsCalendarSnapshot`] state in `kv_settings` under
//! [`SPORTS_CALENDAR_KV_KEY`] for shared atomic access across crates.

use chrono::Utc;
use monarr_core::sports::{SportsCalendar, SportsCalendarSnapshot};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

/// `kv_settings` key storing the serialized [`SportsCalendarSnapshot`].
pub const SPORTS_CALENDAR_KV_KEY: &str = "livetv.sports_calendar_v1";

/// Load and validate the persisted [`SportsCalendar`] snapshot from `kv_settings`,
/// returning `Ok(None)` when no snapshot has been stored yet.
pub fn load_calendar_opt(conn: &Connection) -> Result<Option<SportsCalendar>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![SPORTS_CALENDAR_KV_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(format!("load sports calendar: {e}")))?;
    let Some(json_str) = raw else {
        return Ok(None);
    };
    let snapshot: SportsCalendarSnapshot = serde_json::from_str(&json_str)
        .map_err(|e| MonarrError::Database(format!("corrupt sports calendar snapshot: {e}")))?;
    let calendar = SportsCalendar::from_snapshot(snapshot)?;
    Ok(Some(calendar))
}

/// Validate and upsert a [`SportsCalendar`] snapshot into `kv_settings` within an
/// existing SQLite transaction.
pub fn save_calendar_tx(tx: &Transaction<'_>, calendar: &SportsCalendar) -> Result<()> {
    let validated = SportsCalendar::from_snapshot(calendar.snapshot())?;
    let value_json = serde_json::to_string(&validated.snapshot())
        .map_err(|e| MonarrError::Database(format!("serialize sports calendar: {e}")))?;
    let now = Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        params![SPORTS_CALENDAR_KV_KEY, value_json, now],
    )
    .map_err(|e| MonarrError::Database(format!("persist sports calendar: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use chrono::Duration;
    use monarr_core::sports::{
        EventScheduleWindow, IncomingSportsEvent, ProviderId, SportsEventRevision,
        SportsEventStatus,
    };
    use rusqlite::TransactionBehavior;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    fn sample_event(canonical_id: &ProviderId, revision: u64) -> IncomingSportsEvent {
        let now = Utc::now();
        IncomingSportsEvent {
            canonical_id: canonical_id.clone(),
            catalog_item_id: "cat-sports-db".into(),
            catalog_node_id: "node-sports-db".into(),
            revision: SportsEventRevision {
                revision,
                title: "City vs United".into(),
                competition: "Premier League".into(),
                home_competitor: Some("City".into()),
                away_competitor: Some("United".into()),
                doubleheader_game: None,
                schedule: EventScheduleWindow::new(
                    now + Duration::minutes(30),
                    0,
                    Some("UTC".into()),
                    Some(120),
                )
                .unwrap(),
                status: SportsEventStatus::Scheduled,
                postponed_to_utc: None,
                aliases: BTreeSet::new(),
                source_updated_at: now,
            },
            recording_refs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn sports_calendar_store_handles_missing_corrupt_and_tx_rollback() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sports_store.db")).unwrap();

        // 1. Missing key returns None.
        let initial = db.with_conn(|conn| load_calendar_opt(conn)).await.unwrap();
        assert!(initial.is_none());

        // 2. Uncommitted immediate transaction rollback leaves store empty.
        let ev = ProviderId::new("sportradar", "db-store-1").unwrap();
        let mut cal_v1 = SportsCalendar::new();
        let plan_v1 = cal_v1
            .plan_apply(&sample_event(&ev, 1), Utc::now())
            .unwrap();
        cal_v1.apply_planned(plan_v1).unwrap();

        let cal_v1_clone = cal_v1.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            save_calendar_tx(&tx, &cal_v1_clone)?;
            tx.rollback()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(db
            .with_conn(|conn| load_calendar_opt(conn))
            .await
            .unwrap()
            .is_none());

        // 3. Committed immediate transaction persists and reloads, and a subsequent
        //    rolled-back revision preserves the committed revision.
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            save_calendar_tx(&tx, &cal_v1)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let mut cal_v2 = db
            .with_conn(|conn| load_calendar_opt(conn))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cal_v2.get(&ev).unwrap().active_revision.revision, 1);

        let plan_v2 = cal_v2
            .plan_apply(&sample_event(&ev, 2), Utc::now())
            .unwrap();
        cal_v2.apply_planned(plan_v2).unwrap();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            save_calendar_tx(&tx, &cal_v2)?;
            tx.rollback()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let after_rollback = db
            .with_conn(|conn| load_calendar_opt(conn))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_rollback.get(&ev).unwrap().active_revision.revision, 1);

        // 4. Corrupt JSON in kv_settings returns Database error.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json = ?1 WHERE key = ?2",
                params!["{corrupt", SPORTS_CALENDAR_KV_KEY],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let err = db
            .with_conn(|conn| load_calendar_opt(conn))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Database(_)));
    }
}
