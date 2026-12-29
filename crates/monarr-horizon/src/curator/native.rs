//! Authorize a date only when a strict majority of distinct known providers
//! agrees on the same event. No free text, URLs, external programs or network.
use super::*;
use crate::reconcile::source_authority_weight;
use monarr_db::rusqlite::{params, Error as SqlError};
use std::collections::{BTreeMap, HashSet};

pub(super) struct NativeCurator;

fn defer(reason: &str) -> CuratorDecision {
    CuratorDecision {
        decision: "defer_human".into(),
        chosen_observation_id: None,
        source_title_id: None,
        target_title_id: None,
        confidence: 0.0,
        reasoning: reason.into(),
    }
}

fn choose(conflict: &HorizonConflictRow, rows: &[HorizonObservationRow]) -> CuratorDecision {
    let (Some(event), Some(title), Some(first)) =
        (&conflict.event_id, &conflict.title_id, rows.first())
    else {
        return defer("A schedule entry and its source reports are required.");
    };
    if conflict.conflict_kind != "date_discrepancy"
        || conflict.status != "open"
        || !conflict.candidate_title_ids.is_empty()
        || !(3..=128).contains(&rows.len())
        || rows.len() != conflict.observation_ids.len()
    {
        return defer(
            "Only open date conflicts with at least three source reports can be resolved locally.",
        );
    }
    let mut ids: HashSet<_> = conflict.observation_ids.iter().collect();
    let mut votes = BTreeMap::<&str, &HorizonObservationRow>::new();
    let priority = |row: &HorizonObservationRow| {
        source_authority_weight(&row.source, &row.kind, &row.milestone)
    };
    for row in rows {
        if !ids.remove(&row.id)
            || row.matched_event_id.as_ref() != Some(event)
            || row.matched_title_id.as_ref() != Some(title)
            || row.observed_time_utc.is_none()
            || row.kind != first.kind
            || row.milestone != first.milestone
            || row.season != first.season
            || row.episode != first.episode
            || !matches!(
                row.source.as_str(),
                "tvmaze"
                    | "tvdb"
                    | "tmdb"
                    | "pogdesign"
                    | "epguides"
                    | "wikipedia"
                    | "the_numbers"
                    | "dvdsreleasedates"
                    | "bluray_rss"
            )
        {
            return defer("A source or event could not be verified.");
        }
        let vote = votes.entry(&row.source).or_insert(row);
        if vote.observed_time_utc != row.observed_time_utc
            || vote.has_exact_time != row.has_exact_time
        {
            return defer("The same provider supplied conflicting times.");
        }
        if row.id < vote.id {
            *vote = row;
        }
    }
    if votes.len() < 3 {
        return defer("At least three independent providers are required.");
    }
    // Date-only observations never certify a specific time. For a day with
    // incompatible exact times the curator must wait for human review.
    let mut days = BTreeMap::new();
    for row in votes.values().copied() {
        let Some(time) = row.observed_time_utc else {
            return defer("A report is missing its date.");
        };
        days.entry(time.date_naive())
            .or_insert_with(Vec::new)
            .push(row);
    }
    let Some(majority) = days.values().find(|group| group.len() * 2 > votes.len()) else {
        return defer("No release date has a majority.");
    };
    let exact: HashSet<_> = majority
        .iter()
        .filter(|row| row.has_exact_time)
        .map(|row| row.observed_time_utc)
        .collect();
    if exact.len() > 1 {
        return defer("Providers agree on the date but disagree on the exact time.");
    }
    // A precise time is used only if corroborated. Preserve an actual date-only
    // observation when one exact timestamp is surrounded by day-only votes.
    let precise = majority.iter().filter(|o| o.has_exact_time).count() >= 2;
    let best = majority
        .iter()
        .copied()
        .filter(|o| o.has_exact_time == precise)
        .max_by(|a, b| {
            priority(a)
                .total_cmp(&priority(b))
                .then_with(|| b.id.cmp(&a.id))
        });
    let Some(winner) = best.filter(|o| priority(o) >= 0.8) else {
        return defer("The agreeing sources lack a reliable observation for this milestone.");
    };
    let confidence =
        (majority.iter().map(|o| priority(o)).sum::<f64>() / majority.len() as f64) as f32;
    CuratorDecision {
        decision: "pick_observation".into(),
        chosen_observation_id: Some(winner.id.clone()),
        confidence,
        reasoning: format!(
            "{} of {} providers agree on the UTC release date. Selected an existing {} report.",
            majority.len(),
            votes.len(),
            winner.source
        ),
        source_title_id: None,
        target_title_id: None,
    }
}

fn db_error(err: SqlError) -> MonarrError {
    MonarrError::Database(err.to_string())
}
fn changed() -> MonarrError {
    MonarrError::Policy(
        "Horizon evidence changed or the event was pinned. Refresh the conflict.".into(),
    )
}

#[async_trait]
impl CuratorBackend for NativeCurator {
    fn backend_label(&self) -> String {
        "native".into()
    }

    async fn review(
        &self,
        conflict: &HorizonConflictRow,
        observations: &[HorizonObservationRow],
        _candidates: &[HorizonTitleRow],
    ) -> Result<String> {
        serde_json::to_string(&choose(conflict, observations))
            .map_err(|e| MonarrError::Parse(e.to_string()))
    }

    async fn apply(
        &self,
        db: &Database,
        conflict: &HorizonConflictRow,
        rows: &[HorizonObservationRow],
        decision: &CuratorDecision,
    ) -> Result<()> {
        if decision.decision != "pick_observation" || *decision != choose(conflict, rows) {
            return Err(changed());
        }
        let decision = decision.clone();
        let conflict = conflict.clone();
        let rows = rows.to_vec();
        // One transaction for the evidence check, pin, resolution and audit.
        // Never overwrite a manual pin or resolve a stale preview.
        db.with_conn(move |conn| commit(conn, &conflict, &rows, &decision))
            .await
    }
}

fn commit(
    conn: &mut monarr_db::rusqlite::Connection,
    conflict: &HorizonConflictRow,
    rows: &[HorizonObservationRow],
    decision: &CuratorDecision,
) -> Result<()> {
    let winner = rows
        .iter()
        .find(|o| Some(&o.id) == decision.chosen_observation_id.as_ref())
        .ok_or_else(changed)?;
    let detail = serde_json::to_string(decision).map_err(|e| MonarrError::Parse(e.to_string()))?;
    let allowed = serde_json::to_string(&conflict.observation_ids)
        .map_err(|e| MonarrError::Parse(e.to_string()))?;
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction().map_err(db_error)?;
    let updated = tx
        .execute(
            "UPDATE horizon_conflicts
            SET status = 'resolved_native', resolution_json = ?1, updated_at = ?2
          WHERE id = ?3 AND status = 'open' AND conflict_kind = 'date_discrepancy'
            AND updated_at = ?4 AND event_id = ?5 AND title_id = ?6
            AND observation_ids_json = ?7 AND candidate_title_ids_json = '[]'",
            params![
                detail,
                now,
                conflict.id,
                conflict.updated_at.to_rfc3339(),
                conflict.event_id,
                conflict.title_id,
                allowed,
            ],
        )
        .map_err(db_error)?;
    if updated != 1 {
        return Err(changed());
    }
    {
        let mut check = tx
            .prepare(
                "SELECT EXISTS(SELECT 1 FROM horizon_observations
              WHERE id = ?1 AND source = ?2 AND content_hash = ?3
                AND matched_event_id = ?4 AND matched_title_id = ?5
                AND has_exact_time = ?6 AND observed_time_utc = ?7 AND observed_at = ?8
                AND kind = ?9 AND milestone = ?10 AND season IS ?11 AND episode IS ?12)",
            )
            .map_err(db_error)?;
        for row in rows {
            let found: bool = check
                .query_row(
                    params![
                        row.id,
                        row.source,
                        row.content_hash,
                        conflict.event_id,
                        conflict.title_id,
                        row.has_exact_time,
                        row.observed_time_utc.map(|t| t.to_rfc3339()),
                        row.observed_at.to_rfc3339(),
                        row.kind,
                        row.milestone,
                        row.season,
                        row.episode,
                    ],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if !found {
                return Err(changed());
            }
        }
    }
    let pinned = tx
        .execute(
            "UPDATE horizon_events
            SET release_time_utc = ?1, has_exact_time = ?2, primary_source = ?3,
                pinned_observation_id = ?4, confidence = ?5, updated_at = ?6
          WHERE id = ?7 AND title_id = ?8 AND pinned_observation_id IS NULL
            AND kind = ?9 AND milestone = ?10 AND season IS ?11 AND episode IS ?12",
            params![
                winner.observed_time_utc.ok_or_else(changed)?.to_rfc3339(),
                winner.has_exact_time,
                winner.source,
                winner.id,
                decision.confidence,
                now,
                conflict.event_id,
                conflict.title_id,
                winner.kind,
                winner.milestone,
                winner.season,
                winner.episode,
            ],
        )
        .map_err(db_error)?;
    if pinned != 1 {
        return Err(changed());
    }
    tx.execute(
        "INSERT INTO horizon_audit_log
             (conflict_id, actor, decision, outcome, confidence, reasoning, detail_json, created_at)
         VALUES (?1, 'native', 'pick_observation', 'applied', ?2, ?3, ?4, ?5)",
        params![
            conflict.id,
            decision.confidence,
            decision.reasoning,
            detail,
            now
        ],
    )
    .map_err(db_error)?;
    tx.commit().map_err(db_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{reconcile::reconcile_sightings, sources::RawSighting};
    use chrono::TimeZone;

    #[tokio::test]
    async fn native_curator_requires_independent_evidence_and_respects_pins() {
        let db = Database::open_in_memory().unwrap();
        let when = Utc.with_ymd_and_hms(2026, 12, 10, 19, 0, 0).unwrap();
        let base = RawSighting {
            kind: "tv".into(),
            title: "Local Schedule".into(),
            tvmaze_id: Some(179),
            milestone: "episode_air".into(),
            season: Some(1),
            episode: Some(3),
            has_exact_time: true,
            observed_time_utc: Some(when),
            ..Default::default()
        };
        let sightings = ["tvmaze", "tvdb", "pogdesign"]
            .into_iter()
            .map(|source| RawSighting {
                source: source.into(),
                source_key: format!("{source}:179"),
                observed_time_utc: Some(if source == "tvmaze" {
                    when + chrono::Duration::days(3)
                } else {
                    when
                }),
                ..base.clone()
            })
            .collect();
        reconcile_sightings(&db, sightings, &[], 12, false, false)
            .await
            .unwrap();
        let cfg = HorizonCuratorConfig {
            backend: "native".into(),
            ..Default::default()
        };
        let engine = build_backend(&cfg).unwrap();
        let pass = run_curator_pass(&db, engine.as_ref(), 0.8, 1, true)
            .await
            .unwrap();
        assert_eq!(pass.would_apply, 1, "{pass:?}");
        let decision = pass.items[0].decision.as_ref().unwrap();
        let conflict = db
            .horizon_get_conflict(&pass.items[0].conflict_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conflict.status, "open");
        let obs = db
            .horizon_get_observations_by_ids(&conflict.observation_ids)
            .await
            .unwrap();
        let mut duplicate = obs.clone();
        duplicate[0].source = duplicate[1].source.clone();
        assert_eq!(choose(&conflict, &duplicate).decision, "defer_human");
        let mut changed = obs.clone();
        changed[0].content_hash.push('x');
        assert!(engine
            .apply(&db, &conflict, &changed, decision)
            .await
            .is_err());
        assert_eq!(
            db.horizon_get_conflict(&conflict.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "open"
        );
        let result = run_curator_pass(&db, engine.as_ref(), 0.8, 1, false)
            .await
            .unwrap();
        assert_eq!(result.applied, 1, "{result:?}");
        let event = db
            .horizon_get_event(conflict.event_id.as_ref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.release_time_utc, when);
        assert_eq!(event.primary_source, "tvdb");
        assert_eq!(event.pinned_observation_id, decision.chosen_observation_id);
        assert!(engine.apply(&db, &conflict, &obs, decision).await.is_err());
    }
}
