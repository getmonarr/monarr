//! Passive evidence for one registered provider. Retained events are scoped to an
//! ID, which can outlive its route and credentials. Never certify live recovery.
use super::{IndexerHub, MonarrError, Result};
use chrono::{DateTime, Utc};
use monarr_db::rusqlite::{self, params, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

const FRESH_FOR_SECS: i64 = 3600;

#[derive(Serialize)]
struct Activity {
    kind: &'static str,
    successful: bool,
    at: Option<DateTime<Utc>>,
}

fn recent_activity(
    conn: &rusqlite::Connection,
    id: &str,
    probe: bool,
) -> rusqlite::Result<Option<Activity>> {
    // The partial observation index covers at most 10,000 records. Never join
    // grab_history or select indexer_health.last_error (untrusted provider text).
    conn.prepare_cached(
        "SELECT event_type, successful, CASE WHEN length(date)<=64 THEN date END
         FROM indexer_events WHERE grab_id IS NULL AND indexer_id=?1 AND (event_type=5)=?2
         ORDER BY id DESC LIMIT 1",
    )?
    .query_row(params![id, probe], |row| {
        let kind = match row.get::<_, u8>(0)? {
            2 => "search",
            3 => "rss",
            4 => "authentication",
            5 => "probe",
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        Ok(Activity {
            kind,
            successful: row.get(1)?,
            at: row
                .get::<_, Option<String>>(2)?
                .and_then(|s| s.parse().ok()),
        })
    })
    .optional()
}

// Live budget snapshots prune in-memory state. Read the shared ledger without
// syncing it, and withhold usage on malformed data or clock disagreement.
fn hourly_usage(raw: Option<String>, now: i64) -> Option<usize> {
    let stamps: Vec<i64> = serde_json::from_str(&raw?).ok()?;
    if stamps.iter().any(|&stamp| stamp > now || stamp < 0) {
        return None;
    }
    Some(stamps.into_iter().filter(|&t| t > now - 3600).count())
}

/// A run of failed observations followed by the first recorded success.
/// A manual reset alone is not evidence that requests can reach the provider.
pub struct TvBacklogRecovery {
    pub indexer_id: String,
    pub failed_at: DateTime<Utc>,
    pub recovered_at: DateTime<Utc>,
}

impl IndexerHub {
    /// Persisted observations let the scheduler catch a recovery across restarts.
    /// Bound the catch-up to one day after recovery and a week of observations.
    pub async fn tv_backlog_recoveries(&self) -> Result<Vec<TvBacklogRecovery>> {
        let providers: Vec<_> = self
            .indexers
            .read()
            .await
            .iter()
            .filter(|m| m.tv_hunt_enabled() && m.breaker.check_ready().is_ok())
            .map(|m| m.cfg.id.clone())
            .collect();
        if providers.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.clock.now_utc();
        self.db
            .with_conn(move |conn| {
                let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT date,event_type,successful FROM indexer_events
                 WHERE grab_id IS NULL AND indexer_id=?1 AND date BETWEEN ?2 AND ?3
                 ORDER BY id",
                    )
                    .map_err(err)?;
                let start = (now - chrono::Duration::days(7))
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                let end = now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                let mut windows = Vec::new();
                for id in providers {
                    let mut rows = stmt.query(params![id, start, end]).map_err(err)?;
                    let mut failure = None;
                    let mut count = 0;
                    while let Some(row) = rows.next().map_err(err)? {
                        if !row.get::<_, bool>(2).map_err(err)? {
                            // A single authentication rejection opens the circuit immediately.
                            if failure.is_none() {
                                failure = row
                                    .get::<_, String>(0)
                                    .map_err(err)?
                                    .parse::<DateTime<Utc>>()
                                    .ok();
                            }
                            count = if row.get::<_, i64>(1).map_err(err)? == 4 {
                                super::CIRCUIT_FAILURE_THRESHOLD
                            } else {
                                count + 1
                            };
                            continue;
                        }
                        if let Some(failed_at) = failure
                            .take()
                            .filter(|_| count >= super::CIRCUIT_FAILURE_THRESHOLD)
                        {
                            if let Ok(recovered_at) = row
                                .get::<_, String>(0)
                                .map_err(err)?
                                .parse::<DateTime<Utc>>()
                            {
                                if recovered_at > failed_at
                                    && recovered_at >= now - chrono::Duration::days(1)
                                {
                                    windows.push(TvBacklogRecovery {
                                        indexer_id: id.clone(),
                                        failed_at,
                                        recovered_at,
                                    });
                                }
                            }
                        }
                        count = 0;
                    }
                }
                Ok(windows)
            })
            .await
    }

    /// Explain observed conditions without probing, changing gates or hydrating providers.
    pub async fn diagnose_indexer(&self, id: &str) -> Result<Value> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            return Err(MonarrError::Parse("invalid indexer_id".into()));
        }
        let (enabled, searchable, failures, until, cap, reserve, key) = {
            let registry = self.indexers.read().await;
            let mut matches = registry.iter().filter(|m| m.cfg.id == id);
            let m = matches
                .next()
                .ok_or_else(|| MonarrError::NotFound("unknown indexer".into()))?;
            if matches.next().is_some() {
                return Err(MonarrError::Policy("ambiguous indexer_id".into()));
            }
            let (failures, until, _) = m.breaker.snapshot();
            (
                m.cfg.enabled,
                m.searchable,
                failures,
                until,
                m.quota.max_per_hour(),
                m.quota.interactive_reserve(),
                m.quota.kv_key(),
            )
        };
        let provider = id.to_owned();
        let (activity, probe, ledger) = self
            .db
            .with_conn(move |conn| {
                let unavailable = |_| MonarrError::Database("indexer evidence unavailable".into());
                let activity = recent_activity(conn, &provider, false).map_err(unavailable)?;
                let probe = recent_activity(conn, &provider, true).map_err(unavailable)?;
                let ledger: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM kv_settings
                 WHERE key=?1 AND length(CAST(value_json AS BLOB))<=65536",
                        [key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(unavailable)?;
                Ok((activity, probe, ledger))
            })
            .await?;
        let now = self.clock.now_utc();
        let used = hourly_usage(ledger, now.timestamp());
        let freshness = match activity.as_ref().and_then(|a| a.at) {
            Some(at) if at > now => "unknown",
            Some(at) if (now - at).num_seconds() < FRESH_FOR_SECS => "recent",
            Some(_) => "stale",
            None => "unknown",
        };
        let (finding, guidance) = if !enabled {
            (
                "disabled",
                "Check whether this indexer is intentionally disabled.",
            )
        } else if !searchable {
            (
                "not_searchable",
                "Review the configured provider and its search capability.",
            )
        } else if freshness == "recent"
            && activity
                .as_ref()
                .is_some_and(|a| a.kind == "authentication" && !a.successful)
        {
            ("authentication_failed", "Have the operator check credentials and permissions. Respect the authentication backoff.")
        } else if until.is_some() {
            (
                "circuit_open",
                "Wait for the circuit cooldown and observe the next scheduled activity.",
            )
        } else if used.is_some_and(|n| n >= cap as usize) {
            (
                "quota_exhausted",
                "Wait for the rolling hourly allowance to replenish.",
            )
        } else if freshness == "stale" {
            (
                "stale",
                "The retained evidence is old. Wait for fresh scheduled traffic.",
            )
        } else if freshness == "unknown" {
            ("unknown", "No reliable search or RSS evidence is available. Check scheduled activity and clock settings.")
        } else if failures > 0 || activity.as_ref().is_some_and(|a| !a.successful) {
            ("recent_failure", "Review provider availability and routing. Observe the next scheduled search or RSS request.")
        } else {
            ("recent_success", "This ID has a recent successful observation. Confirm current routing before inferring recovery.")
        };
        Ok(json!({
            "indexer_id": id, "observed_at": now, "enabled": enabled, "searchable": searchable,
            "circuit": { "open": until.is_some(), "open_until": until, "consecutive_failures": failures },
            "hourly_quota": { "cap": cap, "interactive_reserve": reserve, "used": used },
            "evidence": {
                "scope": "indexer_id", "freshness": freshness, "fresh_for_secs": FRESH_FOR_SECS,
                // Type 4 replaces the original event kind even for active tests.
                "authentication_origin": "not_recorded",
                "latest_activity": activity, "latest_probe": probe,
            },
            "finding": finding, "guidance": guidance, "recovery_verified": false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::IndexerClock;
    use crate::{
        ControllableIndexerClock, Database, EventBus, IndexerConfig, IndexerKind, SecretString,
    };
    use std::sync::Arc;

    fn fixture() -> Result<(IndexerHub, Arc<ControllableIndexerClock>)> {
        let clock = Arc::new(ControllableIndexerClock::new(Utc::now()));
        let hub = IndexerHub::from_configs_with_clock(
            &[IndexerConfig {
                id: "one".into(),
                name: "private label".into(),
                url: "https://private.invalid/api?token=do-not-echo".into(),
                kind: IndexerKind::Torznab,
                api_key: Some(SecretString::new("do-not-echo")),
                max_queries_per_hour: Some(2),
                enabled: true,
                ..Default::default()
            }],
            Database::open_in_memory()?,
            EventBus::default(),
            clock.clone(),
        )?;
        Ok((hub, clock))
    }

    async fn changes(db: &Database) -> Result<i64> {
        db.with_conn(|conn| {
            conn.query_row("SELECT total_changes()", [], |row| row.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    #[tokio::test]
    async fn tv_recovery_needs_failure_and_first_success_on_the_same_provider() -> Result<()> {
        let (hub, clock) = fixture()?;
        let now = clock.now_utc();
        let at = move |hours| now - chrono::Duration::hours(hours);
        hub.db
            .with_conn(move |conn| {
                for (id, hours, ty, ok) in [
                    ("one", 42, 4, false),
                    ("one", 26, 5, true), // too old
                    ("one", 20, 2, false),
                    ("one", 19, 2, true), // transient
                    ("one", 17, 4, false),
                    ("other", 16, 5, true),
                    ("one", 15, 4, false),
                    ("one", 14, 5, true),
                    ("one", 13, 5, true),
                    ("one", 8, 2, false),
                    ("one", 7, 2, false),
                    ("one", 6, 2, false),
                    ("one", 4, 2, true),
                    ("one", 1, 4, false), // no recovery yet
                ] {
                    Database::record_indexer_event_at(conn, id, ty, ok, None, None, at(hours))?;
                }
                Ok(())
            })
            .await?;
        let windows = hub.tv_backlog_recoveries().await?;
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (windows[0].failed_at, windows[0].recovered_at),
            (at(17), at(14))
        );
        assert_eq!(
            (windows[1].failed_at, windows[1].recovered_at),
            (at(8), at(4))
        );
        Ok(())
    }

    #[tokio::test]
    async fn scoped_read_does_not_hydrate_spend_write_or_echo_provider_data() -> Result<()> {
        let (hub, clock) = fixture()?;
        let (key, quota) = {
            let registry = hub.indexers.read().await;
            let m = &registry[0];
            m.breaker.record_permanent_failure_transition(
                "https://private.invalid/do-not-echo".into(),
                600,
            );
            (m.quota.kv_key(), m.quota.clone())
        };
        let now = clock.advance_secs(1).timestamp();
        hub.db.set_kv(&key, &json!([now - 3600, now, now])).await?;
        let now_ts = clock.now_utc();
        hub.db
            .with_conn(move |conn| {
                Database::record_indexer_event_at(conn, "other", 2, true, None, None, now_ts)?;
                Database::record_indexer_event_at(conn, "one", 5, true, None, None, now_ts)
            })
            .await?;
        let before = changes(&hub.db).await?;
        let result = hub.diagnose_indexer("one").await?;
        assert_eq!(result["finding"], "circuit_open");
        assert_eq!(result["hourly_quota"]["used"], 2);
        assert!(result["evidence"]["latest_activity"].is_null());
        assert_eq!(result["evidence"]["latest_probe"]["successful"], true);
        assert_eq!(result["recovery_verified"], false);
        for secret in ["private", "do-not-echo", "https://"] {
            assert!(!result.to_string().contains(secret));
        }
        clock.advance_secs(601);
        assert_eq!(
            hub.diagnose_indexer("one").await?["finding"],
            "quota_exhausted"
        );
        assert_eq!(changes(&hub.db).await?, before);
        let registry = hub.indexers.read().await;
        assert!(registry[0].quota_needs_db_hydrate);
        assert!(Arc::ptr_eq(&registry[0].quota, &quota));
        assert_eq!(quota.snapshot().0, 0);
        Ok(())
    }

    #[tokio::test]
    async fn reset_and_successful_probe_do_not_establish_recovery() -> Result<()> {
        let (hub, clock) = fixture()?;
        let t0 = clock.now_utc();
        hub.db
            .with_conn(move |conn| {
                Database::record_indexer_event_at(conn, "one", 4, false, None, None, t0)?;
                Database::record_indexer_event_at(conn, "one", 5, true, None, None, t0)
            })
            .await?;
        hub.reset_circuit("one").await?;
        clock.advance_secs(60);
        let report = hub.diagnose_indexer("one").await?;
        assert_eq!(report["finding"], "authentication_failed");
        assert_eq!(report["evidence"]["authentication_origin"], "not_recorded");
        assert_eq!(report["circuit"]["open"], false);
        assert_eq!(report["recovery_verified"], false);
        let t1 = clock.now_utc();
        hub.db
            .with_conn(move |conn| {
                Database::record_indexer_event_at(conn, "one", 3, true, None, Some(0), t1)
            })
            .await?;
        let rss = hub.diagnose_indexer("one").await?;
        assert_eq!(rss["finding"], "recent_success");
        assert_eq!(rss["evidence"]["latest_activity"]["kind"], "rss");
        assert_eq!(rss["recovery_verified"], false);
        clock.advance_secs(FRESH_FOR_SECS);
        assert_eq!(hub.diagnose_indexer("one").await?["finding"], "stale");
        Ok(())
    }

    #[tokio::test]
    async fn probe_preview_rejects_replaced_or_disabled_clients_before_io() -> Result<()> {
        let (hub, _) = fixture()?;
        let before = changes(&hub.db).await?;
        let revision = hub.indexer_probe_revision("one").await?;
        hub.indexers.write().await[0].probe_generation = uuid::Uuid::new_v4();
        assert_ne!(hub.indexer_probe_revision("one").await?, revision);
        assert!(matches!(
            hub.test_indexer_if_current("one", &revision).await,
            Err(MonarrError::Policy(_))
        ));
        hub.indexers.write().await[0].cfg.enabled = false;
        assert!(hub.indexer_probe_revision("one").await.is_err());
        assert_eq!(changes(&hub.db).await?, before);
        Ok(())
    }

    #[tokio::test]
    async fn absent_activity_and_configuration_gates_are_distinct() -> Result<()> {
        let (hub, _) = fixture()?;
        assert_eq!(hub.diagnose_indexer("one").await?["finding"], "unknown");
        hub.indexers.write().await[0].searchable = false;
        assert_eq!(
            hub.diagnose_indexer("one").await?["finding"],
            "not_searchable"
        );
        hub.indexers.write().await[0].cfg.enabled = false;
        assert_eq!(hub.diagnose_indexer("one").await?["finding"], "disabled");
        for id in ["missing-secret", "https://private.invalid/?token=hidden"] {
            assert!(!hub
                .diagnose_indexer(id)
                .await
                .unwrap_err()
                .to_string()
                .contains(id));
        }
        Ok(())
    }
}
