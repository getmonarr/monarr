//! NZBGet operator actions for ordinary, unbound uploads. A history mark
//! influences duplicate choice and its wire label, never completion proof.
use super::{
    check_root, checkpoint_value, compat, create_job_dir, duplicate,
    duplicate_decision::{self, State},
    initial_file_states, processing, JobRecord, UsenetEngine,
};
use chrono::Utc;
use monarr_core::{
    MonarrError, Result, TransferState, UsenetDuplicateMode as Mode, UsenetHistoryAction as Action,
    UsenetHistoryMark as Mark,
};
use monarr_db::{Database, UsenetImport, UsenetQueueIdentity, UsenetQueueLookup};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

type Jobs = BTreeMap<String, JobRecord>;

/// Hidden history has its own compact wire format. Build it from an
/// allowlist so regular job details cannot be exposed by adding a field.
pub(super) fn hidden_row(rec: &JobRecord, id: u32, name: &str, at: i64) -> Result<Value> {
    let policy = rec
        .duplicate
        .as_ref()
        .ok_or_else(|| MonarrError::Policy("invalid hidden duplicate".into()))?;
    let (status, duplicate) = match rec.history_mark {
        None => ("DELETED/DUPE", "DUPE"),
        Some(Mark::Bad) => ("FAILURE/BAD", "BAD"),
        Some(Mark::Success) => ("SUCCESS/HIDDEN", "SUCCESS"),
        Some(Mark::Good) => ("SUCCESS/GOOD", "GOOD"),
    };
    let total = rec.info.total_bytes;
    Ok(json!({
        "ID": id, "NZBID": id, "Kind": "DUP", "Name": name, "HistoryTime": at,
        "FileSizeHi": total >> 32, "FileSizeLo": total as u32, "FileSizeMB": total >> 20,
        "DupeKey": policy.key, "DupeMode": policy.mode, "DupeScore": policy.score,
        "DupStatus": duplicate, "Status": status
    }))
}

pub(super) fn project(rec: &JobRecord, row: &mut Value, history: bool) {
    row["MarkStatus"] = rec
        .history_mark
        .map_or_else(|| json!("NONE"), |mark| json!(mark));
    row["DeleteStatus"] = json!(match rec.info.client_state.as_deref() {
        Some("dupe_backup") => "DUPE",
        Some("dupe_good") => "GOOD",
        _ => "NONE",
    });
    if history {
        // The client counts parked data files, not the retained NZB recipe.
        row["RemainingFileCount"] = json!(0);
        row["ScriptStatus"] = json!("NONE");
        if let Some(mark) = rec.history_mark {
            row["Status"] = json!(match mark {
                Mark::Good => "SUCCESS/GOOD",
                Mark::Bad => "FAILURE/BAD",
                Mark::Success => "SUCCESS/MARK",
            });
        }
    }
}

fn eligible(rec: &JobRecord, owner: &UsenetQueueIdentity, categories: &[String]) -> bool {
    rec.duplicate.is_some()
        && !rec.active
        && duplicate::valid_record(rec)
        && compat::visible(&rec.info, owner, categories)
        && matches!(
            (rec.info.state, rec.info.client_state.as_deref()),
            (TransferState::Completed, Some("verified"))
                | (TransferState::Error, Some("failed"))
                | (TransferState::Paused, Some("dupe_backup"))
        )
}

pub(super) async fn edit(
    engine: &UsenetEngine,
    db: &Database,
    id: i32,
    categories: &[String],
    action: Action,
) -> Result<bool> {
    // This lookup also requires absence of a local catalog owner. The final
    // SQLite transaction repeats that guard after any filesystem work.
    let Some(owner) = db
        .native_queue_identities(UsenetQueueLookup::Handoff(id))
        .await?
        .pop()
    else {
        return Ok(false);
    };
    let hash = &owner.info_hash;
    let (state, mark, hidden_at) = {
        let jobs = engine.inner.jobs.read().await;
        let Some(rec) = jobs.get(hash).filter(|r| eligible(r, &owner, categories)) else {
            return Ok(false);
        };
        (rec.info.state, rec.history_mark, rec.history_hidden_at)
    };
    if state == TransferState::Completed
        && !matches!(db.usenet_import(hash).await?, UsenetImport::Ready(info)
        if info.info_hash == *hash && info.added_at.to_rfc3339() == owner.generation)
    {
        return Ok(false);
    }
    let mut jobs = engine.inner.jobs.write().await;
    let Some(rec) = jobs.get(hash).filter(|r| eligible(r, &owner, categories)) else {
        return Ok(false);
    };
    if state != rec.info.state || mark != rec.history_mark || hidden_at != rec.history_hidden_at {
        return Ok(false);
    }
    check_root(&engine.cfg, rec)?;
    match action {
        // NZBGet 26.3 acknowledges a return with no parked files without
        // resubmitting the NZB. Neither a missing article nor a duplicate
        // backup is a parked file. Only Redownload can start a fresh run.
        Action::Return => Ok(true),
        // Hidden duplicates have no active recipe in NZBGet. A mark can
        // change their history label, but cannot restore or start a job.
        Action::Process | Action::Redownload if hidden_at.is_some() => Ok(true),
        Action::Mark(mark) => apply_mark(engine, db, &mut jobs, &owner, mark).await,
        Action::Redownload => reacquire(engine, db, &mut jobs, &owner).await,
        Action::Process => reprocess(engine, db, &mut jobs, &owner).await,
    }
}

async fn apply_mark(
    engine: &UsenetEngine,
    db: &Database,
    jobs: &mut Jobs,
    owner: &UsenetQueueIdentity,
    mark: Mark,
) -> Result<bool> {
    let hash = &owner.info_hash;
    let rec = &jobs[hash];
    let mut entries = duplicate::entries(jobs, rec.info.category.as_deref());
    let Some(source) = entries.iter_mut().find(|entry| entry.id == hash) else {
        return Ok(false);
    };
    source.state = State::Failed;
    let source = *source;
    let mut suppress = Vec::new();
    let mut promote = None;
    if rec.history_hidden_at.is_none()
        && rec.history_mark != Some(mark)
        && source.mode != Mode::Force
    {
        if mark == Mark::Good {
            suppress = entries
                .iter()
                .filter(|entry| {
                    entry.state == State::Backup
                        && entry.mode != Mode::Force
                        && source.same_release(entry)
                })
                .map(|entry| entry.id.to_owned())
                .collect();
        } else if mark == Mark::Bad {
            promote = duplicate_decision::promote(&source, &entries).map(str::to_owned);
        }
    }
    let affected = promote.iter().chain(&suppress).cloned().collect::<Vec<_>>();
    let count = affected.len();
    let mut peers = if count == 0 {
        vec![]
    } else {
        db.native_queue_identities(UsenetQueueLookup::UnboundHashes(affected))
            .await?
    };
    if peers.len() != count
        || peers.iter().any(|q| {
            jobs.get(&q.info_hash).is_none_or(|r| {
                !duplicate::valid_record(r)
                    || r.info.added_at.to_rfc3339() != q.generation
                    || r.info.category != rec.info.category
            })
        })
    {
        return Ok(false);
    }
    let staged = if let Some(best) = &promote {
        let target = &jobs[best];
        check_root(&engine.cfg, target)?;
        let Some((info, data)) = duplicate::restored_backup(target)? else {
            return Ok(false);
        };
        Some((peers.pop().expect("one promotion owner"), info, data))
    } else {
        None
    };
    let at = Utc::now().timestamp();
    if !db
        .mark_native_usenet_history(
            owner,
            &rec.info,
            (rec.history_mark, rec.history_hidden_at),
            mark,
            staged.as_ref().map(|(id, _, data)| (id, data)),
            peers.into_iter().map(|q| (q, at)).collect(),
        )
        .await?
    {
        return Ok(false);
    }
    let rec = jobs.get_mut(hash).expect("source locked");
    rec.history_mark = Some(mark);
    rec.pending_backup = None;
    for id in suppress {
        jobs.get_mut(&id)
            .expect("candidate locked")
            .history_hidden_at = Some(at);
    }
    if let Some((q, info, _)) = staged {
        let target = jobs.get_mut(&q.info_hash).expect("backup locked");
        target.backup = None;
        target.info = info;
        if target.info.state == TransferState::Queued {
            engine.inner.wake.notify_one();
        }
    }
    Ok(true)
}

async fn reprocess(
    engine: &UsenetEngine,
    db: &Database,
    jobs: &mut Jobs,
    owner: &UsenetQueueIdentity,
) -> Result<bool> {
    let rec = &jobs[&owner.info_hash];
    if rec.info.state != TransferState::Error
        || !rec
            .file_states
            .iter()
            .all(|f| f.finalized && f.digest.is_some())
        || !processing::requires_work(&rec.file_states, engine.cfg.verify_par2)
    {
        // Acknowledge the same empty processing request as the reference.
        return Ok(true);
    }
    if !engine.cfg.processing.enabled
        || rec.has_file_pauses()
        || rec.promotion.is_some()
        || rec.completion_hook.as_ref().is_some_and(|r| r.is_claimed())
    {
        return Ok(false);
    }
    // The normal recheck path skips BODY entirely. It verifies retained
    // input digests again in the processing worker before publication.
    let mut info = rec.info.clone();
    info.state = TransferState::Queued;
    info.client_state = Some("recheck".into());
    info.tracker_status = None;
    if !db
        .retry_native_usenet_processing(owner, &rec.info, rec.history_mark)
        .await?
    {
        return Ok(false);
    }
    let rec = jobs.get_mut(&owner.info_hash).expect("retry locked");
    rec.info = info;
    rec.pending_backup = None;
    rec.history_mark = None;
    rec.job_cancel = CancellationToken::new();
    engine.inner.wake.notify_one();
    Ok(true)
}

async fn reacquire(
    engine: &UsenetEngine,
    db: &Database,
    jobs: &mut Jobs,
    owner: &UsenetQueueIdentity,
) -> Result<bool> {
    let rec = &jobs[&owner.info_hash];
    let root = rec
        .info
        .save_path
        .parent()
        .ok_or_else(|| MonarrError::Policy("invalid Usenet root".into()))?;
    let generation = rand::random::<u64>().max(1);
    let dir = create_job_dir(root, &rec.info.id, generation).await?;
    let mut info = rec.info.clone();
    info.save_path = dir.clone();
    info.added_at = Utc::now();
    info.state = TransferState::Queued;
    info.completed_at = None;
    info.client_state = None;
    info.tracker_status = None;
    info.download_rate_bps = 0;
    info.downloaded_bytes = 0;
    info.progress = 0.0;
    info.total_bytes = rec.doc.total_bytes;
    info.files.clear();
    info.last_activity_at = None;
    let fresh = JobRecord {
        info,
        duplicate: rec.duplicate.clone(),
        initial_sab_priority: None,
        catalog_binding_id: None,
        backup: None,
        pending_backup: None,
        history_mark: None,
        history_hidden_at: None,
        at_front: false,
        group_slot: None,
        schedule: super::scheduler::GroupSchedule {
            priority: rec.schedule.priority,
            resume_at: None,
        },
        space: Default::default(),
        doc: rec.doc.clone(),
        completed_segments: Default::default(),
        file_states: initial_file_states(&rec.doc),
        file_order: (0..rec.doc.files.len()).collect(),
        schedule_revision: 0,
        active_articles: super::article_counts(rec.doc.files.len()),
        generation,
        verified_handoff: false,
        consumer: None,
        promotion: None,
        completion_hook: None,
        job_cancel: CancellationToken::new(),
        done_notify: Default::default(),
        retry_after: None,
        active: false,
    };
    let saved = async {
        db.reacquire_native_usenet_job(
            owner,
            &rec.info,
            rec.history_mark,
            &fresh.info,
            &checkpoint_value(&fresh)?,
        )
        .await
    }
    .await;
    if !matches!(saved, Ok(true)) {
        // Only our new, still empty directory. Keep every previous output.
        let _ = tokio::fs::remove_dir(&dir).await;
        return saved;
    }
    jobs.insert(owner.info_hash.clone(), fresh);
    engine.inner.wake.notify_one();
    Ok(true)
}
