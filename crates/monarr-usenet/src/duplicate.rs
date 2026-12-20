//! Ordinary NZBGet uploads only. Peer markers, consumer tickets, native
//! catalog submissions and other categories cannot enter this arbitration.
use super::duplicate_decision::{self, Decision, Entry, State};
use super::{check_root, checkpoint_state, checkpoint_with_info, EngineInner, JobRecord};
use monarr_core::{
    MonarrError, Result, TransferInfo, TransferState, UsenetDuplicateMode as Mode,
    UsenetDuplicatePolicy as Policy,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;

type Jobs = BTreeMap<String, JobRecord>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Backup {
    // A manual pause survives promotion. Queue deadlines and individual
    // file controls remain attached to this job's original generation.
    pub(super) paused: bool,
}

fn valid_route(route: &str) -> bool {
    route.len() == 64
        && route
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn job_route(rec: &JobRecord) -> Option<Option<&str>> {
    if rec.verified_handoff || rec.generation == 0 {
        return None;
    }
    match rec.consumer.as_ref() {
        None => Some(None),
        Some(ticket) if ticket.is_ordinary() && super::consumer::protocol_matches(rec, false) => {
            ticket.ordinary_route().filter(|r| valid_route(r)).map(Some)
        }
        Some(_) => None,
    }
}

pub(super) fn valid_record(rec: &JobRecord) -> bool {
    if let Some(priority) = rec.initial_sab_priority {
        if !(-1..=2).contains(&priority)
            || rec.duplicate.is_some()
            || rec.consumer.is_some()
            || rec.verified_handoff
            || rec.at_front
            || rec.generation == 0
        {
            return false;
        }
    }
    if rec.history_hidden_at.is_some() && rec.backup.is_none() {
        return false;
    }
    let ownership_ok = match (&rec.consumer, &rec.duplicate) {
        (None, None) => true,
        (None, Some(policy)) => policy.valid() && !rec.verified_handoff && rec.generation != 0,
        (Some(ticket), None) => !ticket.is_ordinary() && ticket.ordinary_route().is_none(),
        (Some(ticket), Some(policy)) => {
            ticket.is_ordinary()
                && ticket.ordinary_route().is_some_and(valid_route)
                && super::consumer::protocol_matches(rec, false)
                && !rec.verified_handoff
                && rec.generation != 0
                && rec.history_mark.is_none()
                && rec.history_hidden_at.is_none()
                && rec
                    .info
                    .category
                    .as_deref()
                    .is_some_and(|c| !c.is_empty() && super::compat::valid_category(c))
                && policy.valid()
                && ticket.initial_priority == policy.initial_priority.map_or(0, |p| p.get())
        }
    };
    ownership_ok
        && match rec.backup {
            Some(_) => {
                rec.duplicate
                    .as_ref()
                    .is_some_and(|p| p.mode != Mode::Force)
                    && rec.info.state == TransferState::Paused
                    && rec.info.client_state.as_deref() == Some("dupe_backup")
                    && untouched(rec)
            }
            None => rec.info.client_state.as_deref() != Some("dupe_backup"),
        }
}

fn untouched(rec: &JobRecord) -> bool {
    !rec.active
        && rec.promotion.is_none()
        && rec.completed_segments.is_empty()
        && rec
            .file_states
            .iter()
            .all(|f| f.sanitized_name.is_none() && !f.finalized && f.checks.is_empty())
}

fn entry<'a>(id: &'a str, policy: &'a Policy, state: State) -> Entry<'a> {
    Entry {
        id,
        name: &policy.name,
        key: &policy.key,
        score: policy.score,
        mode: policy.mode,
        state,
    }
}

pub(super) fn entries<'a>(jobs: &'a Jobs, category: Option<&str>) -> Vec<Entry<'a>> {
    entries_for_route(jobs, category, None)
}

pub(super) fn entries_for_route<'a>(
    jobs: &'a Jobs,
    category: Option<&str>,
    route: Option<&str>,
) -> Vec<Entry<'a>> {
    if route.is_some_and(|r| !valid_route(r)) {
        return Vec::new();
    }
    let mut rows: Vec<_> = jobs
        .values()
        .filter(|rec| {
            rec.duplicate.is_some()
                && rec.info.category.as_deref() == category
                && job_route(rec) == Some(route)
                && valid_record(rec)
        })
        .collect();
    rows.sort_unstable_by_key(|rec| (rec.info.added_at, &rec.info.id));
    rows.into_iter()
        .map(|rec| {
            let policy = rec.duplicate.as_ref().unwrap();
            use monarr_core::UsenetHistoryMark::{Bad, Good, Success};
            let state = match (rec.info.state, rec.info.client_state.as_deref()) {
                (_, Some("dupe_good")) => State::Ineligible,
                _ if rec.history_mark == Some(Good) => State::Good,
                _ if rec.history_mark == Some(Bad) => State::Ineligible,
                _ if rec.history_mark == Some(Success) => State::Success,
                _ if rec.history_hidden_at.is_some() => State::Ineligible,
                (TransferState::Completed, _) => State::Success,
                (TransferState::Error, Some("failed")) => State::Failed,
                (TransferState::Paused, Some("dupe_backup")) if rec.backup.is_some() => {
                    State::Backup
                }
                _ if rec.backup.is_some() => State::Ineligible,
                (TransferState::Queued | TransferState::Paused, None)
                    if policy.mode != Mode::Force && untouched(rec) =>
                {
                    State::Queued
                }
                // In-flight work, manual review, retries and started files are
                // never preempted. A recoverable hold is not a terminal failure.
                _ => State::Processing,
            };
            entry(&rec.info.id, policy, state)
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Plan {
    pub(super) park: Vec<String>,
    pub(super) good: bool,
    pub(super) backup: Option<Backup>,
}

pub(super) fn admit(
    jobs: &Jobs,
    id: &str,
    category: Option<&str>,
    policy: Option<&Policy>,
    paused: bool,
    route: Option<&str>,
) -> Result<Plan> {
    let Some(policy) = policy else {
        return Ok(Plan::default());
    };
    let incoming = entry(id, policy, State::Queued);
    match duplicate_decision::decide(&incoming, &entries_for_route(jobs, category, route)) {
        Decision::Accept { park } => Ok(Plan {
            park: park.into_iter().map(str::to_owned).collect(),
            good: false,
            backup: None,
        }),
        Decision::Backup => Ok(Plan {
            park: vec![],
            good: false,
            backup: Some(Backup { paused }),
        }),
        Decision::Skip => Ok(Plan {
            good: true,
            ..Default::default()
        }),
        Decision::Replay => Err(MonarrError::Policy("duplicate Usenet submission".into())),
    }
}

pub(super) fn park_info(info: &mut TransferInfo) {
    info.state = TransferState::Paused;
    info.client_state = Some("dupe_backup".into());
}

impl Plan {
    // Stage without modifying the in-memory queue. Publish only after the
    // reservation and every guarded demotion have committed together.
    pub(super) fn snapshots(
        &self,
        jobs: &Jobs,
    ) -> Result<Vec<(String, String, serde_json::Value)>> {
        self.park
            .iter()
            .map(|id| {
                let rec = &jobs[id];
                let mut snapshot = checkpoint_state(rec);
                snapshot.backup = Some(Backup {
                    paused: rec.info.state == TransferState::Paused,
                });
                park_info(snapshot.info.to_mut());
                let data = serde_json::to_value(snapshot)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((id.clone(), rec.info.added_at.to_rfc3339(), data))
            })
            .collect()
    }

    pub(super) fn apply(&self, jobs: &mut Jobs) {
        for id in &self.park {
            let rec = jobs.get_mut(id).expect("admission holds the queue lock");
            rec.backup = Some(Backup {
                paused: rec.info.state == TransferState::Paused,
            });
            park_info(&mut rec.info);
        }
    }
}

/// Committed as part of the failed job, then consumed exactly once. A later
/// upload of the same NZB cannot inherit an old promotion.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Target {
    info_hash: String,
    generation: String,
}

pub(super) fn select(jobs: &Jobs, id: &str) -> Option<Target> {
    let failed = jobs.get(id)?;
    if !valid_record(failed)
        || failed.info.state != TransferState::Error
        || failed.info.client_state.as_deref() != Some("failed")
        || failed.history_mark.is_some()
    {
        return None;
    }
    let route = job_route(failed)?;
    let policy = failed.duplicate.as_ref()?;
    let rows = entries_for_route(jobs, failed.info.category.as_deref(), route);
    let best = duplicate_decision::promote(&entry(id, policy, State::Failed), &rows)?;
    Some(Target {
        info_hash: best.to_owned(),
        generation: jobs[best].info.added_at.to_rfc3339(),
    })
}

pub(super) async fn recover(inner: &EngineInner, jobs: &mut Jobs) -> Result<()> {
    let pending: Vec<_> = jobs
        .values()
        .filter(|rec| rec.pending_backup.is_some())
        .map(|rec| rec.info.id.clone())
        .collect();
    for id in pending {
        promote(inner, jobs, &id).await?;
    }
    Ok(())
}

pub(super) async fn promote(inner: &EngineInner, jobs: &mut Jobs, id: &str) -> Result<()> {
    let Some(target) = jobs.get(id).and_then(|rec| rec.pending_backup.as_ref()) else {
        return Ok(());
    };
    if select(jobs, id).as_ref() != Some(target) {
        return Ok(());
    }
    let best = target.info_hash.clone();
    let rec = &jobs[&best];
    check_root(&inner.cfg, rec)?;
    let Some((info, data)) = restored_backup(rec)? else {
        return Ok(());
    };
    let db = inner
        .db
        .read()
        .await
        .clone()
        .ok_or_else(|| MonarrError::Database("missing Usenet database".into()))?;
    if db
        .promote_native_usenet_backup(&jobs[id].info, &rec.info, &data)
        .await?
    {
        jobs.get_mut(id)
            .expect("failure remains locked")
            .pending_backup = None;
        let promoted = jobs.get_mut(&best).expect("backup remains locked");
        promoted.backup = None;
        promoted.info = info;
        if promoted.info.state == TransferState::Queued {
            inner.wake.notify_one();
        }
    }
    Ok(())
}

pub(super) fn restored_backup(
    rec: &JobRecord,
) -> Result<Option<(TransferInfo, serde_json::Value)>> {
    let Some(backup) = rec.backup else {
        return Ok(None);
    };
    let mut info = rec.info.clone();
    info.state = if backup.paused {
        TransferState::Paused
    } else {
        TransferState::Queued
    };
    info.client_state = None;
    let mut proposed = checkpoint_with_info(rec, Cow::Borrowed(&info));
    proposed.backup = None;
    let data = serde_json::to_value(proposed).map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(Some((info, data)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{consumer, scheduler, NzbDocument};
    use chrono::Utc;
    use monarr_core::{config::NzbgetExportConfig, UsenetHistoryMark};
    use std::{
        collections::BTreeSet,
        num::NonZeroI32,
        path::PathBuf,
        sync::{atomic::AtomicUsize, Arc},
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    fn sample_export(suffix: &str) -> NzbgetExportConfig {
        NzbgetExportConfig {
            directory: PathBuf::from(format!("/tmp/monarr-export-{suffix}")),
            client_root: format!("/imports/{suffix}"),
        }
    }

    fn sample_policy(name: &str, key: &str, score: i32, priority: Option<i32>) -> Policy {
        Policy {
            name: name.into(),
            key: key.into(),
            score,
            mode: Mode::Score,
            initial_priority: priority.and_then(NonZeroI32::new),
            initial_top: false,
        }
    }

    fn sample_record(
        id: &str,
        category: Option<&str>,
        duplicate: Option<Policy>,
        ticket: Option<consumer::Ticket>,
    ) -> JobRecord {
        JobRecord {
            info: TransferInfo {
                id: id.into(),
                info_hash: id.into(),
                name: id.into(),
                category: category.map(str::to_owned),
                state: TransferState::Queued,
                added_at: Utc::now(),
                ..TransferInfo::default()
            },
            duplicate,
            initial_sab_priority: None,
            catalog_binding_id: None,
            backup: None,
            pending_backup: None,
            history_mark: None,
            history_hidden_at: None,
            at_front: false,
            group_slot: None,
            schedule: scheduler::GroupSchedule::default(),
            space: scheduler::Space::default(),
            doc: NzbDocument {
                files: Vec::new(),
                total_bytes: 0,
            },
            completed_segments: BTreeSet::new(),
            file_states: Vec::new(),
            file_order: Vec::new(),
            schedule_revision: 0,
            active_articles: Arc::<[AtomicUsize]>::from(Vec::new()),
            generation: 1,
            verified_handoff: false,
            consumer: ticket,
            promotion: None,
            completion_hook: None,
            job_cancel: CancellationToken::new(),
            done_notify: Arc::new(Notify::new()),
            retry_after: None,
            active: false,
        }
    }

    #[test]
    fn ordinary_export_duplicate_partitions_by_category_and_exact_route() {
        let export_a = sample_export("a");
        let export_b = sample_export("b");
        let low_policy = sample_policy("Release.720p", "series=1", 10, None);
        let high_policy = sample_policy("Release.1080p", "series=1", 50, None);

        let ticket_a =
            consumer::Ticket::new_ordinary(&export_a, b"nzb-a", "tv", &low_policy).unwrap();
        let route_a = ticket_a.ordinary_route().unwrap().to_owned();
        let ticket_a_movies =
            consumer::Ticket::new_ordinary(&export_a, b"nzb-am", "movies", &low_policy).unwrap();
        let ticket_b =
            consumer::Ticket::new_ordinary(&export_b, b"nzb-b", "tv", &low_policy).unwrap();
        let sab_ticket = consumer::Ticket::new_sab(&export_a, b"nzb-sab", "tv", 0).unwrap();
        let drone_ticket = consumer::Ticket::new(
            &export_a,
            "DroneRelease".into(),
            "0123456789abcdef0123456789abcdef".into(),
            "tv",
            0,
        )
        .unwrap();

        let mut jobs = BTreeMap::new();
        jobs.insert(
            "nonexport".into(),
            sample_record("nonexport", Some("tv"), Some(low_policy.clone()), None),
        );
        jobs.insert(
            "export_a_tv".into(),
            sample_record(
                "export_a_tv",
                Some("tv"),
                Some(low_policy.clone()),
                Some(ticket_a),
            ),
        );
        jobs.insert(
            "export_a_movies".into(),
            sample_record(
                "export_a_movies",
                Some("movies"),
                Some(low_policy.clone()),
                Some(ticket_a_movies),
            ),
        );
        jobs.insert(
            "export_b_tv".into(),
            sample_record("export_b_tv", Some("tv"), Some(low_policy), Some(ticket_b)),
        );
        jobs.insert(
            "sab_tv".into(),
            sample_record("sab_tv", Some("tv"), None, Some(sab_ticket)),
        );
        jobs.insert(
            "drone_tv".into(),
            sample_record("drone_tv", Some("tv"), None, Some(drone_ticket)),
        );

        let nonexport_rows = entries(&jobs, Some("tv"));
        assert_eq!(
            nonexport_rows.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec!["nonexport"]
        );

        let route_a_rows = entries_for_route(&jobs, Some("tv"), Some(&route_a));
        assert_eq!(
            route_a_rows.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec!["export_a_tv"]
        );

        let plan = admit(
            &jobs,
            "incoming_a",
            Some("tv"),
            Some(&high_policy),
            false,
            Some(&route_a),
        )
        .unwrap();
        assert_eq!(plan.park, vec!["export_a_tv"]);

        plan.apply(&mut jobs);
        let winner_ticket =
            consumer::Ticket::new_ordinary(&export_a, b"nzb-win", "tv", &high_policy).unwrap();
        let mut winner = sample_record(
            "incoming_a",
            Some("tv"),
            Some(high_policy),
            Some(winner_ticket),
        );
        winner.info.state = TransferState::Error;
        winner.info.client_state = Some("failed".into());
        jobs.insert("incoming_a".into(), winner);

        let promoted = select(&jobs, "incoming_a").unwrap();
        assert_eq!(promoted.info_hash, "export_a_tv");
        assert!(select(&jobs, "nonexport").is_none());
    }

    #[test]
    fn valid_record_enforces_ordinary_ticket_and_policy_invariants() {
        let export = sample_export("valid");
        let policy = sample_policy("Release.1080p", "series=42", 25, Some(5));
        let ticket = consumer::Ticket::new_ordinary(&export, b"nzb-1", "tv", &policy).unwrap();

        let base = sample_record(
            "job1",
            Some("tv"),
            Some(policy.clone()),
            Some(ticket.clone()),
        );
        assert!(valid_record(&base));

        let mut missing_policy = sample_record("job2", Some("tv"), None, Some(ticket.clone()));
        assert!(!valid_record(&missing_policy));
        missing_policy.duplicate = Some(sample_policy("Release.1080p", "series=42", 25, Some(1)));
        assert!(!valid_record(&missing_policy));

        let mut with_handoff = sample_record(
            "job3",
            Some("tv"),
            Some(policy.clone()),
            Some(ticket.clone()),
        );
        with_handoff.verified_handoff = true;
        assert!(!valid_record(&with_handoff));

        let mut with_zero_gen = sample_record(
            "job4",
            Some("tv"),
            Some(policy.clone()),
            Some(ticket.clone()),
        );
        with_zero_gen.generation = 0;
        assert!(!valid_record(&with_zero_gen));

        let mut with_mark = sample_record(
            "job5",
            Some("tv"),
            Some(policy.clone()),
            Some(ticket.clone()),
        );
        with_mark.history_mark = Some(UsenetHistoryMark::Good);
        assert!(!valid_record(&with_mark));

        let empty_cat = sample_record("job6", Some(""), Some(policy), Some(ticket));
        assert!(!valid_record(&empty_cat));

        let sab = consumer::Ticket::new_sab(&export, b"nzb-sab", "tv", 0).unwrap();
        assert!(!valid_record(&sample_record(
            "sab_dupe",
            Some("tv"),
            Some(sample_policy("Release.1080p", "series=42", 25, None)),
            Some(sab),
        )));
    }
}
