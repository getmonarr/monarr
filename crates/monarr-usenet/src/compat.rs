//! Shared offline projections and authenticated native queue operations.
//! Default responses are opaque. A peer may request a verified manifest, or
//! a dedicated NZBGet consumer may use its own isolated, verified copies.

mod age;
mod groups;
mod order;
mod pars;

use monarr_core::{
    config::UsenetQueueDriver, MonarrError, Result, TransferBackendKind, TransferInfo,
    TransferState,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

// Match the existing external adapter's maximum of 40 pages of 250 jobs.
const MAX_NATIVE_JOBS: usize = 10_000;

use super::{consumer, UsenetEngine};
use monarr_core::{
    config::UsenetCompatConfig, AddTransferRequest, DeletePolicy, TransferAction, TransferSource,
    UsenetFileSelection, UsenetQueueCommand,
};
use monarr_db::{UsenetQueueIdentity, UsenetQueueLookup};

pub use crate::duplicate_decision::{
    canonical_release_key, decide_rss_candidate, Decision as DuplicateDecision,
    Entry as DuplicateEntry, State as DuplicateState,
};
pub use crate::providers::{
    window_bounds_utc, ProviderCandidate, ProviderQuotaLedger, ProviderQuotaPolicy,
    ProviderQuotaStatus, QuotaWindow,
};
pub use crate::scheduler::{
    ActivePauseSource, LiveScheduleStatus, QueuePauseState, RecurringScheduleController,
    RecurringScheduleRule, ScheduleAction, ScheduleDay, ScheduleSnapshot,
};
pub use crate::watch::{
    preview_rss_feed, preview_sorting_path, RssDecisionKind, RssFeedItem, RssFilterAction,
    RssFilterRule, RssItemPreview, RssMatchKind, RssPreviewReport, SortingCategoryKind,
    SortingMetadata, SortingPreviewResult, SortingRule,
};

/// Render operator-visible UTC quota statuses including exact remaining bytes,
/// reset timestamps, and countdown seconds (credential-free).
///
/// Standalone preview/projection helper kept public for control-plane and UI wiring.
pub fn project_provider_quota_status(
    statuses: &[ProviderQuotaStatus],
    evaluated_at_utc: chrono::DateTime<chrono::Utc>,
) -> Value {
    json!({
        "evaluated_at_utc": evaluated_at_utc.to_rfc3339(),
        "providers": statuses.iter().map(|s| json!({
            "provider_name": s.provider_name,
            "window": s.window,
            "limit_bytes": s.limit_bytes,
            "used_bytes": s.used_bytes,
            "remaining_bytes": s.remaining_bytes,
            "exhausted": s.exhausted,
            "window_start_utc": s.window_start_utc.to_rfc3339(),
            "next_reset_at_utc": s.next_reset_at_utc.to_rfc3339(),
            "reset_countdown_secs": s.reset_countdown_secs,
            "clock_rewound": s.clock_rewound,
        })).collect::<Vec<_>>()
    })
}

/// Render operator-visible recurring schedule status distinguishing explicit manual
/// pause overrides from scheduled pause windows, plus the next UTC transition.
///
/// Standalone preview/projection helper kept public for control-plane and UI wiring.
pub fn project_schedule_status(snapshot: &ScheduleSnapshot) -> Value {
    json!({
        "pause_state": snapshot.pause_state,
        "pause_source": snapshot.pause_source,
        "manual_paused": snapshot.manual_paused,
        "scheduled_paused": snapshot.scheduled_paused,
        "dispatch_allowed": snapshot.dispatch_allowed,
        "effective_speed_limit_bps": snapshot.effective_speed_limit_bps,
        "active_rule_id": snapshot.active_rule_id,
        "next_transition_at_utc": snapshot.next_transition_at_utc.map(|t| t.to_rfc3339()),
        "next_transition_countdown_secs": snapshot.next_transition_countdown_secs,
        "next_action": snapshot.next_action,
    })
}

/// Render an RSS filter dry-run preview report for operator inspection.
///
/// Standalone preview/projection helper kept public for control-plane and UI wiring.
pub fn project_rss_preview(report: &RssPreviewReport) -> Value {
    json!({
        "dry_run": report.dry_run,
        "evaluated_at_utc": report.evaluated_at_utc.to_rfc3339(),
        "total": report.total,
        "accepted": report.accepted,
        "rejected": report.rejected,
        "held": report.held,
        "items": report.items,
    })
}

/// Render a sorting rule path preview result for operator confirmation.
///
/// Standalone preview/projection helper kept public for control-plane and UI wiring.
pub fn project_sorting_preview(preview: &SortingPreviewResult) -> Value {
    json!({
        "rule_name": preview.rule_name,
        "relative_path": preview.relative_path,
        "resolved_path": preview.resolved_path,
        "approved_root": preview.approved_root,
        "safe": preview.safe,
    })
}

pub(super) fn valid_category(category: &str) -> bool {
    category.len() <= 32
        && category
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn permitted(category: &str, categories: &[String]) -> bool {
    valid_category(category) && categories.iter().any(|c| c == category)
}

pub(super) fn visible(
    job: &TransferInfo,
    identity: &UsenetQueueIdentity,
    categories: &[String],
) -> bool {
    job.instance_id == "usenet"
        && job.backend == TransferBackendKind::Usenet
        && job.id == identity.info_hash
        && job.info_hash == identity.info_hash
        && job.added_at.to_rfc3339() == identity.generation
        && permitted(job.category.as_deref().unwrap_or_default(), categories)
}

fn sab_id(id: i32) -> String {
    format!("SABnzbd_nzo_{id}")
}

fn status(job: &TransferInfo) -> Result<(bool, &'static str, &'static str)> {
    Ok(match job.state {
        TransferState::Queued => (false, "Queued", "QUEUED"),
        TransferState::FetchingMetadata => (false, "Grabbing", "FETCHING"),
        TransferState::Downloading => (false, "Downloading", "DOWNLOADING"),
        TransferState::Checking if job.client_state.as_deref() == Some("pending_unpack") => {
            (false, "Queued", "PP_QUEUED")
        }
        TransferState::Checking => (false, "Verifying", "VERIFYING_SOURCES"),
        TransferState::Paused if job.client_state.as_deref() == Some("dupe_backup") => {
            (true, "Deleted", "DELETED/DUPE")
        }
        TransferState::Paused if job.client_state.as_deref() == Some("dupe_good") => {
            (true, "Deleted", "DELETED/GOOD")
        }
        TransferState::Paused => (false, "Paused", "PAUSED"),
        // A recoverable provider, disk or validation hold keeps its binding.
        TransferState::Error
            if matches!(
                job.client_state.as_deref(),
                Some("held" | "needs_attention")
            ) =>
        {
            (false, "Paused", "PAUSED")
        }
        TransferState::Completed => (true, "Completed", "SUCCESS/ALL"),
        TransferState::Error => (true, "Failed", "FAILURE/INTERNAL"),
        TransferState::Seeding => {
            return Err(MonarrError::Parse("invalid native Usenet state".into()))
        }
    })
}

fn rejected(driver: UsenetQueueDriver) -> Value {
    match driver {
        UsenetQueueDriver::Sabnzbd => json!({"status":false,"nzo_ids":[]}),
        UsenetQueueDriver::Nzbget => json!({"result":0}),
    }
}

impl UsenetEngine {
    /// One job owner serves both protocols. HTTP credentials are checked by
    /// the web layer. Config scope and generation checks stay with the owner.
    pub async fn queue_command(
        &self,
        driver: UsenetQueueDriver,
        command: UsenetQueueCommand,
        cfg: &UsenetCompatConfig,
    ) -> Result<Value> {
        use UsenetQueueDriver::{Nzbget, Sabnzbd};
        if !cfg.enabled
            || (command.mutates() && !cfg.writable)
            || (cfg.nzbget_export.is_some() && cfg.sabnzbd_export.is_some())
            || (cfg.sabnzbd_export.is_some() && cfg.verified_handoff)
            || (cfg.nzbget_export.is_some() && driver != Nzbget)
            || (cfg.sabnzbd_export.is_some() && driver != Sabnzbd)
        {
            return Err(MonarrError::Policy("native queue access disabled".into()));
        }
        self.ensure_jobs_loaded().await?;
        let db = self.inner.db.read().await.clone().ok_or_else(|| {
            MonarrError::Policy("queue endpoints require persistent storage".into())
        })?;
        let missing = || MonarrError::NotFound("unknown native queue job".into());
        let sab_export = cfg.sabnzbd_export.is_some();
        let export = if cfg.nzbget_export.is_some() || sab_export {
            match consumer::current(&self.inner, cfg).await {
                Ok(export) => Some(export),
                Err(_) if matches!(command, UsenetQueueCommand::Version) => None,
                Err(_)
                    if matches!(
                        command,
                        UsenetQueueCommand::AppendNzbget { .. }
                            | UsenetQueueCommand::AppendSab { .. }
                    ) || (driver == Nzbget
                        && matches!(
                            command,
                            UsenetQueueCommand::Append {
                                marker: None,
                                verified_handoff: false,
                                duplicate: Some(_),
                                ..
                            }
                        )) =>
                {
                    return Ok(rejected(driver))
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let in_scope = |rec: &super::JobRecord| {
            rec.history_hidden_at.is_none()
                && match export.as_ref() {
                    Some(route) => {
                        !rec.info.category.as_deref().unwrap_or_default().is_empty()
                            && consumer::eligible(rec, route)
                            && consumer::protocol_matches(rec, sab_export)
                    }
                    None => rec.consumer.is_none(),
                }
        };
        match command {
            UsenetQueueCommand::SabSort { field, descending } => {
                let accepted = driver == Sabnzbd
                    && export.is_none()
                    && groups::sort_sab(self, &db, &cfg.categories, field, descending).await?;
                Ok(json!({"status":accepted}))
            }
            UsenetQueueCommand::SabSwitch { id, destination } => {
                let moved = if driver == Sabnzbd && export.is_none() {
                    groups::schedule_sab(
                        self,
                        &db,
                        &cfg.categories,
                        id,
                        groups::SabEdit::Switch(destination),
                    )
                    .await?
                } else {
                    None
                };
                let (position, priority) = moved.unwrap_or((-1, 0));
                Ok(json!({"result":{"position":position,"priority":priority}}))
            }
            UsenetQueueCommand::SabPriority { id, priority } => {
                let moved = if driver == Sabnzbd && export.is_none() {
                    groups::schedule_sab(
                        self,
                        &db,
                        &cfg.categories,
                        id,
                        groups::SabEdit::Priority(priority),
                    )
                    .await?
                } else {
                    None
                };
                Ok(json!({"position":moved.map_or(-1, |p| p.0)}))
            }
            UsenetQueueCommand::MoveGroups { ids, movement } => {
                let accepted = driver == Nzbget
                    && export.is_none()
                    && groups::apply(self, &db, &cfg.categories, ids, movement).await?;
                Ok(json!({"result":accepted}))
            }
            UsenetQueueCommand::GroupSetPriority { id, priority } => {
                if driver != Nzbget || export.is_some() || id <= 0 {
                    return Ok(json!({"result":false}));
                }
                let Some(owner) = db
                    .native_queue_identities(UsenetQueueLookup::Handoff(id))
                    .await?
                    .pop()
                else {
                    return Ok(json!({"result":false}));
                };
                let accepted = self
                    .set_queue_priority(&db, &owner, &cfg.categories, priority)
                    .await?;
                Ok(json!({"result":accepted}))
            }
            UsenetQueueCommand::History { id, action } => {
                let accepted = driver == Nzbget
                    && export.is_none()
                    && id > 0
                    && super::history::edit(self, &db, id, &cfg.categories, action).await?;
                Ok(json!({"result":accepted}))
            }
            UsenetQueueCommand::Files { group, range } => {
                if driver == Sabnzbd && export.is_some() {
                    return Err(MonarrError::Policy("native queue access disabled".into()));
                }
                if range.as_ref().is_some_and(|ids| {
                    driver != Nzbget || group.is_some() || *ids.start() <= 0 || ids.is_empty()
                }) {
                    return Err(MonarrError::Parse("invalid queue file range".into()));
                }
                let lookup = match group {
                    Some(id) if id > 0 => UsenetQueueLookup::Id(id),
                    None if driver == Nzbget => {
                        let jobs = self.inner.jobs.read().await;
                        let mut hashes = Vec::new();
                        for row in jobs.values() {
                            if permitted(
                                row.info.category.as_deref().unwrap_or_default(),
                                &cfg.categories,
                            ) && in_scope(row)
                                && !status(&row.info)?.0
                            {
                                if hashes.len() >= MAX_NATIVE_JOBS {
                                    return Err(MonarrError::Policy(
                                        "too many visible queue groups".into(),
                                    ));
                                }
                                hashes.push(row.info.id.clone());
                            }
                        }
                        UsenetQueueLookup::Hashes(hashes)
                    }
                    _ => return Err(MonarrError::Parse("invalid queue group".into())),
                };
                // Don't hold the transfer lock over SQLite. Check the current
                // generation and grant again after acquiring the identities.
                let identities = file_owners(&db, lookup, export.is_some()).await?;
                let jobs = self.inner.jobs.read().await;
                let mut groups = Vec::with_capacity(identities.len());
                for identity in &identities {
                    let Some(record) = jobs.get(&identity.info_hash) else {
                        continue;
                    };
                    if in_scope(record)
                        && visible(&record.info, identity, &cfg.categories)
                        && !status(&record.info)?.0
                    {
                        groups.push((identity, record));
                    }
                }
                groups.sort_unstable_by_key(|(_, record)| record.queue_position());
                let mut files = Vec::new();
                let now = chrono::Utc::now().timestamp();
                for (identity, record) in groups {
                    append_files(driver, identity, record, range.as_ref(), now, &mut files)?;
                }
                // A revoked, removed or unknown group has the same empty view.
                let mut body = json!({});
                body[if driver == Sabnzbd { "files" } else { "result" }] = Value::Array(files);
                Ok(body)
            }
            UsenetQueueCommand::ToggleFiles { .. } | UsenetQueueCommand::PausePars { .. } => {
                if driver != Nzbget {
                    return Err(MonarrError::Parse("invalid queue file edit".into()));
                }
                let (selection, parity, paused) = match command {
                    UsenetQueueCommand::ToggleFiles { ids, paused } => {
                        (UsenetFileSelection::Files(ids), None, paused)
                    }
                    UsenetQueueCommand::PausePars {
                        selection,
                        extra_only,
                    } => (selection, Some(extra_only), true),
                    _ => unreachable!(),
                };
                let (lookup, requested) = match selection {
                    UsenetFileSelection::Group(id) if id > 0 => (UsenetQueueLookup::Id(id), None),
                    UsenetFileSelection::Files(ids) if ids.len() <= 256 => {
                        let first =
                            ids.first().copied().filter(|id| *id > 0).ok_or_else(|| {
                                MonarrError::Parse("invalid queue file IDs".into())
                            })?;
                        (UsenetQueueLookup::File(first), Some(ids))
                    }
                    _ => return Err(MonarrError::Parse("invalid queue file selection".into())),
                };
                let owners = file_owners(&db, lookup, export.is_some()).await?;
                let [owner] = owners.as_slice() else {
                    return Ok(json!({"result":false}));
                };
                let mut jobs = self.inner.jobs.write().await;
                let Some(rec) = jobs.get_mut(&owner.info_hash) else {
                    return Ok(json!({"result":false}));
                };
                if !in_scope(rec) || !editable(rec, owner, &cfg.categories) {
                    return Ok(json!({"result":false}));
                }
                let ids = match parity {
                    Some(extra_only) => pars::select(rec, owner, requested.as_ref(), extra_only),
                    None => requested,
                };
                let Some(ids) = ids else {
                    return Ok(json!({"result":false}));
                };
                let accepted = edit_files(&self.inner, &db, rec, owner, ids, paused).await?;
                Ok(json!({"result":accepted}))
            }
            UsenetQueueCommand::MoveFiles {
                group,
                ids,
                movement,
            } => {
                let lookup = match (driver, group, ids.first()) {
                    (Sabnzbd, Some(group), Some(_))
                        if export.is_none()
                            && group > 0
                            && movement != monarr_core::UsenetFileMove::Reorder =>
                    {
                        UsenetQueueLookup::Id(group)
                    }
                    (Nzbget, None, Some(&first)) if first > 0 => UsenetQueueLookup::File(first),
                    _ => return Err(MonarrError::Parse("invalid file move".into())),
                };
                let owners = file_owners(&db, lookup, export.is_some()).await?;
                let mut jobs = self.inner.jobs.write().await;
                let accepted = match owners.as_slice() {
                    [owner] => match jobs.get_mut(&owner.info_hash) {
                        Some(rec) if in_scope(rec) && editable(rec, owner, &cfg.categories) => {
                            order::apply(&db, owner, rec, &ids, movement).await?
                        }
                        _ => false,
                    },
                    _ => false,
                };
                Ok(match driver {
                    Nzbget => json!({"result":accepted}),
                    Sabnzbd if accepted => {
                        json!({"status":true,"nzf_ids":ids.iter().map(|id|format!("SABnzbd_nzf_{id}")).collect::<Vec<_>>()})
                    }
                    Sabnzbd => json!({"status":false,"nzf_ids":[]}),
                })
            }
            UsenetQueueCommand::Output {
                id,
                marker,
                info_hash,
            } => {
                if !cfg.verified_handoff {
                    return Err(missing());
                }
                let identity = db
                    .native_queue_identities(UsenetQueueLookup::Handoff(id))
                    .await?
                    .pop()
                    .filter(|i| i.marker == marker && i.info_hash == info_hash)
                    .ok_or_else(missing)?;
                let permitted_job = |job: &super::JobRecord| {
                    job.verified_handoff
                        && visible(&job.info, &identity, &cfg.categories)
                        && job.info.state == TransferState::Completed
                };
                if !self
                    .inner
                    .jobs
                    .read()
                    .await
                    .get(&info_hash)
                    .is_some_and(permitted_job)
                {
                    return Err(missing());
                }
                // Validate the durable publication and current file identities
                // off the queue lock, then recheck ownership after the await.
                let monarr_db::UsenetImport::Ready(durable) = db.usenet_import(&info_hash).await?
                else {
                    return Err(missing());
                };
                let output = {
                    let jobs = self.inner.jobs.read().await;
                    let rec = jobs
                        .get(&info_hash)
                        .filter(|r| permitted_job(r))
                        .ok_or_else(missing)?;
                    super::handoff::verified_output(rec, &durable)?
                };
                Ok(match driver {
                    Sabnzbd => json!({"output": output}),
                    Nzbget => json!({"result": output}),
                })
            }
            UsenetQueueCommand::Version => {
                let version = concat!("Monarr ", env!("CARGO_PKG_VERSION"));
                Ok(match driver {
                    Sabnzbd if export.is_some() => json!({"version":consumer::VERSION}),
                    Sabnzbd => json!({"version":version}),
                    Nzbget if export.is_some() => json!({"result":consumer::VERSION}),
                    Nzbget => json!({"result":version}),
                })
            }
            UsenetQueueCommand::Categories => {
                // Use only the configured scope. Never infer categories from
                // queue contents or advertise ungranted uncategorized access.
                let mut seen = BTreeSet::new();
                let mut categories = Vec::new();
                for name in &cfg.categories {
                    if valid_category(name) && seen.insert(name) {
                        if categories.len() >= MAX_NATIVE_JOBS {
                            return Err(MonarrError::Policy("too many queue categories".into()));
                        }
                        if !name.is_empty() {
                            categories.push(name.as_str());
                        } else if driver == Sabnzbd && export.is_none() {
                            categories.push("*");
                        }
                    }
                }
                Ok(match driver {
                    Sabnzbd => json!({"categories":categories}),
                    Nzbget => {
                        // Expose a contiguous list of names only. Never serialize
                        // daemon settings, server credentials or filesystem paths.
                        let names: Vec<_> = categories.into_iter().enumerate().map(|(i, name)| {
                            json!({"Name":format!("Category{}.Name", i + 1),"Value":name})
                        }).collect();
                        json!({"result":names})
                    }
                })
            }
            UsenetQueueCommand::List { .. } | UsenetQueueCommand::Status => {
                let summary = matches!(command, UsenetQueueCommand::Status);
                let (history, start, limit, filters) = match command {
                    UsenetQueueCommand::List {
                        history,
                        start,
                        limit,
                        filters,
                    } => (history, start, limit, filters),
                    _ if driver == Nzbget => (false, 0, MAX_NATIVE_JOBS, Default::default()),
                    _ => return Err(MonarrError::Parse("unsupported queue summary".into())),
                };
                let legacy_nzbget_list =
                    if !summary && driver == Nzbget && export.is_none() && !cfg.verified_handoff {
                        match self
                            .inner
                            .consumer_scope
                            .get()
                            .and_then(std::sync::Weak::upgrade)
                        {
                            Some(live) => &live.read().await.usenet_compat == cfg,
                            None => false,
                        }
                    } else {
                        false
                    };
                let jobs = self.inner.jobs.read().await;
                // Filter before applying bounds. History and categories that
                // are outside this request cannot exhaust the active queue.
                let mut hashes = Vec::new();
                let include_hidden =
                    driver == Nzbget && history && filters.include_hidden && export.is_none();
                for row in jobs.values() {
                    let category = row.info.category.as_deref().unwrap_or_default();
                    let hidden = include_hidden
                        && row.consumer.is_none()
                        && row.history_hidden_at.is_some()
                        && row.backup.is_some()
                        && super::duplicate::valid_record(row);
                    let legacy_nzbget = legacy_nzbget_list
                        && row.history_hidden_at.is_none()
                        && !row.verified_handoff
                        && !category.is_empty()
                        && consumer::protocol_matches(row, false);
                    if !(hidden || legacy_nzbget || in_scope(row))
                        || (export.is_some() && category.is_empty())
                        || !permitted(category, &cfg.categories)
                        || (!filters.categories.is_empty()
                            && !filters.categories.contains(category))
                    {
                        continue;
                    }
                    let (terminal, sab, _) = status(&row.info)?;
                    if terminal != history
                        || (!filters.statuses.is_empty() && !filters.statuses.contains(sab))
                    {
                        continue;
                    }
                    if hashes.len() >= MAX_NATIVE_JOBS {
                        return Err(MonarrError::Policy(
                            "too many visible jobs for one snapshot".into(),
                        ));
                    }
                    hashes.push(row.info.id.clone());
                }
                let expected = hashes.len();
                let lookup = if export.is_some() {
                    UsenetQueueLookup::UnboundHashes(hashes)
                } else {
                    UsenetQueueLookup::Hashes(hashes)
                };
                let identities = db.native_queue_identities(lookup).await?;
                if export.is_none() && identities.len() != expected {
                    return Err(missing());
                }
                let mut rows = Vec::with_capacity(expected);
                for id in &identities {
                    let record = jobs.get(&id.info_hash).ok_or_else(missing)?;
                    let job = &record.info;
                    if !visible(job, id, &cfg.categories) {
                        return Err(missing());
                    }
                    if filters.ids.is_empty() || filters.ids.contains(&id.id) {
                        rows.push(Live {
                            identity: id,
                            record,
                            export: export.as_ref(),
                        });
                    }
                }
                if !history && driver == Sabnzbd {
                    rows.sort_unstable_by_key(|row| row.record.sab_position());
                } else if !history && !summary {
                    rows.sort_unstable_by_key(|row| row.record.queue_position());
                } else if history && export.is_some() {
                    rows.sort_unstable_by_key(|row| {
                        std::cmp::Reverse((row.record.info.completed_at, row.identity.id))
                    });
                }
                let global_paused = self
                    .inner
                    .global_paused
                    .load(super::AtomicOrdering::Acquire);
                if summary {
                    return nzb_status(&rows, global_paused);
                }
                let view = match (driver, history) {
                    (_, true) => "history",
                    (Sabnzbd, _) => "queue",
                    (Nzbget, _) => "listgroups",
                };
                let reply = render(
                    driver,
                    view,
                    rows.iter().map(|row| (&row.record.info, Some(*row))),
                    start,
                    limit,
                    global_paused,
                )?;
                if history {
                    if let Some(export) = export.as_ref() {
                        let proofs = rows
                            .iter()
                            .skip(start)
                            .take(limit)
                            .filter_map(|row| {
                                consumer::receipt(row.record).map(|proof| (row.identity.id, proof))
                            })
                            .collect();
                        drop(jobs);
                        return consumer::verify_history(
                            &self.inner,
                            cfg,
                            export.clone(),
                            proofs,
                            reply,
                        )
                        .await;
                    }
                }
                Ok(reply)
            }
            UsenetQueueCommand::Append { .. }
            | UsenetQueueCommand::AppendNzbget { .. }
            | UsenetQueueCommand::AppendSab { .. } => {
                let (
                    bytes,
                    category,
                    paused,
                    marker,
                    verified_handoff,
                    ticket,
                    duplicate,
                    sab_priority,
                ) = match command {
                    UsenetQueueCommand::Append {
                        bytes,
                        category,
                        paused,
                        marker,
                        verified_handoff,
                        duplicate,
                    } if export.is_none() => (
                        bytes,
                        category,
                        paused,
                        marker,
                        verified_handoff,
                        None,
                        duplicate,
                        None,
                    ),
                    UsenetQueueCommand::Append {
                        bytes,
                        category,
                        paused,
                        marker: None,
                        verified_handoff: false,
                        duplicate: Some(policy),
                    } if driver == Nzbget && export.is_some() => {
                        let Some(export) = export.as_ref() else {
                            return Ok(rejected(driver));
                        };
                        if category.is_empty()
                            || !permitted(&category, &cfg.categories)
                            || !policy.valid()
                        {
                            return Ok(rejected(driver));
                        }
                        let Ok(ticket) =
                            consumer::Ticket::new_ordinary(export, &bytes, &category, &policy)
                        else {
                            return Ok(rejected(driver));
                        };
                        (
                            bytes,
                            category,
                            paused,
                            Some(ticket.marker()),
                            false,
                            Some(ticket),
                            Some(policy),
                            None,
                        )
                    }
                    UsenetQueueCommand::AppendSab {
                        bytes,
                        category,
                        paused,
                        priority,
                    } if driver == Sabnzbd && (-1..=2).contains(&priority) => {
                        let ticket = if let Some(export) = export.as_ref() {
                            let Ok(ticket) =
                                consumer::Ticket::new_sab(export, &bytes, &category, priority)
                            else {
                                return Ok(rejected(driver));
                            };
                            Some(ticket)
                        } else {
                            None
                        };
                        let marker = ticket.as_ref().map(consumer::Ticket::marker);
                        let sab_priority = ticket.is_none().then_some(priority);
                        (
                            bytes,
                            category,
                            paused,
                            marker,
                            false,
                            ticket,
                            None,
                            sab_priority,
                        )
                    }
                    UsenetQueueCommand::AppendNzbget {
                        bytes,
                        category,
                        priority,
                        paused,
                        title,
                        drone,
                    } if driver == Nzbget => {
                        let Some(export) = export.as_ref() else {
                            return Ok(rejected(driver));
                        };
                        let Ok(ticket) =
                            consumer::Ticket::new(export, title, drone, &category, priority)
                        else {
                            return Ok(rejected(driver));
                        };
                        (
                            bytes,
                            category,
                            paused,
                            Some(ticket.marker()),
                            false,
                            Some(ticket),
                            None,
                            None,
                        )
                    }
                    _ => return Ok(rejected(driver)),
                };
                if (export.is_some() && category.is_empty())
                    || !permitted(&category, &cfg.categories)
                    || duplicate.as_ref().is_some_and(|policy| {
                        driver != Nzbget
                            || (marker.is_some()
                                && !ticket.as_ref().is_some_and(consumer::Ticket::is_ordinary))
                            || verified_handoff
                            || !policy.valid()
                    })
                    || (verified_handoff && (!cfg.verified_handoff || marker.is_none()))
                    || marker.as_ref().is_some_and(|s| {
                        s.len() != 32
                            || !s
                                .bytes()
                                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    })
                {
                    return Ok(rejected(driver));
                }
                let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(bytes));
                req.category = (!category.is_empty()).then_some(category);
                req.paused = paused;
                let job = match self
                    .add_native(
                        req,
                        marker.clone(),
                        verified_handoff,
                        ticket,
                        duplicate,
                        sab_priority,
                    )
                    .await
                {
                    Ok(job) => job,
                    Err(MonarrError::Parse(_) | MonarrError::Policy(_)) => {
                        return Ok(rejected(driver))
                    }
                    Err(err) => return Err(err),
                };
                // Concurrent submissions can find an existing job. A new marker
                // must never claim a previous submission by content alone.
                let lookup = if export.is_some() {
                    UsenetQueueLookup::UnboundHashes(vec![job.id.clone()])
                } else {
                    UsenetQueueLookup::Hashes(vec![job.id.clone()])
                };
                let identity = db
                    .native_queue_identities(lookup)
                    .await?
                    .pop()
                    .ok_or_else(missing)?;
                if !visible(&job, &identity, &cfg.categories) {
                    return Err(missing());
                }
                if marker.is_some_and(|m| m != identity.marker) {
                    return Ok(rejected(driver));
                }
                Ok(match driver {
                    Sabnzbd => json!({"status":true,"nzo_ids":[sab_id(identity.id)]}),
                    Nzbget => json!({"result":identity.id}),
                })
            }
            UsenetQueueCommand::Toggle { id, paused } => {
                if export.is_some() && id <= 0 {
                    return Err(missing());
                }
                let lookup = if export.is_some() {
                    UsenetQueueLookup::Handoff(id)
                } else {
                    UsenetQueueLookup::Id(id)
                };
                let identity = db
                    .native_queue_identities(lookup)
                    .await?
                    .pop()
                    .ok_or_else(missing)?;
                let jobs = self.inner.jobs.read().await;
                let Some(rec) = jobs.get(&identity.info_hash) else {
                    return Err(missing());
                };
                if !in_scope(rec)
                    || (export.is_some()
                        && rec
                            .consumer
                            .as_ref()
                            .is_none_or(|t| t.marker() != identity.marker))
                {
                    return Err(missing());
                }
                drop(jobs);
                let action = if paused {
                    TransferAction::Pause
                } else {
                    TransferAction::Resume
                };
                self.control_native(
                    &identity.info_hash,
                    action,
                    DeletePolicy::TorrentOnly,
                    super::ControlGuard::Queue(&identity, &cfg.categories),
                )
                .await?;
                Ok(match driver {
                    Sabnzbd => json!({"status":true,"nzo_ids":[sab_id(id)]}),
                    Nzbget => json!({"result":true}),
                })
            }
        }
    }
}

// File commands must lose access along with listgroups when the local catalog
// claims a consumer job. Resolve a file ID to its exact group before checking.
async fn file_owners(
    db: &monarr_db::Database,
    lookup: UsenetQueueLookup,
    consumer: bool,
) -> Result<Vec<UsenetQueueIdentity>> {
    use UsenetQueueLookup::{File, Handoff, Hashes, Id, UnboundHashes};
    let lookup = match (consumer, lookup) {
        (true, Id(id)) => Handoff(id),
        (true, Hashes(hashes)) => UnboundHashes(hashes),
        (true, File(id)) => {
            let owners = db.native_queue_identities(File(id)).await?;
            let [owner] = owners.as_slice() else {
                return Ok(Vec::new());
            };
            Handoff(owner.id)
        }
        (_, lookup) => lookup,
    };
    db.native_queue_identities(lookup).await
}

fn editable(rec: &super::JobRecord, owner: &UsenetQueueIdentity, categories: &[String]) -> bool {
    visible(&rec.info, owner, categories)
        && rec.generation != 0
        && rec.backup.is_none()
        && rec.info.client_state.as_deref() != Some("dupe_good")
        && rec.promotion.is_none()
        && matches!(
            rec.info.state,
            TransferState::Queued | TransferState::Downloading | TransferState::Paused
        )
        && !matches!(
            rec.info.client_state.as_deref(),
            Some("held" | "recheck" | "publishing" | "verifying" | "pending_unpack")
        )
        && owner.first_file_id > 0
        && owner.file_count == rec.file_states.len()
        && rec.doc.files.len() == owner.file_count
        && rec.file_order.len() == owner.file_count
}

/// Validate the entire batch while holding the same write lock as dispatch,
/// removal and publication. A cross-group request cannot partially succeed.
async fn edit_files(
    inner: &super::EngineInner,
    db: &monarr_db::Database,
    rec: &mut super::JobRecord,
    owner: &UsenetQueueIdentity,
    ids: BTreeSet<i32>,
    paused: bool,
) -> Result<bool> {
    let mut edits = Vec::new();
    for id in ids {
        let Ok(idx) = usize::try_from(i64::from(id) - owner.first_file_id) else {
            return Ok(false);
        };
        let Some(file) = rec.file_states.get(idx) else {
            return Ok(false);
        };
        // An older daemon can finish a held input if its operator explicitly
        // resumes the group. Allow releasing that hold after upgrading. Never
        // place a new hold on a finished input or edit an unrelated one.
        if file.finalized && (paused || !file.paused) {
            return Ok(false);
        }
        if file.paused != paused {
            edits.push(idx);
        }
    }
    if edits.is_empty() {
        return Ok(true);
    }
    let wake = !paused && rec.waiting_for_files();
    if wake {
        super::check_root(&inner.cfg, rec)?;
    }
    for &idx in &edits {
        rec.file_states[idx].paused = paused;
    }
    // Only release a wait imposed by the scheduler. Never undo a user's
    // explicit group pause, including after a restart.
    let previous = wake.then(|| {
        rec.info.state = TransferState::Queued;
        (
            rec.info.client_state.take(),
            rec.info.tracker_status.replace("queued".into()),
        )
    });
    let save = async {
        let holds = rec
            .file_states
            .iter()
            .enumerate()
            .filter_map(|(idx, file)| file.paused.then_some(idx))
            .collect();
        db.save_usenet_queue_control(
            &rec.info,
            &super::checkpoint_value(rec)?,
            owner,
            Some(holds),
        )
        .await
    };
    if let Err(err) = save.await {
        for idx in edits {
            rec.file_states[idx].paused = !paused;
        }
        if let Some((client, status)) = previous {
            rec.info.state = TransferState::Paused;
            rec.info.client_state = client;
            rec.info.tracker_status = status;
        }
        return Err(err);
    }
    if !paused {
        rec.schedule_revision = rec.schedule_revision.wrapping_add(1);
    }
    if wake {
        rec.job_cancel = tokio_util::sync::CancellationToken::new();
        inner.wake.notify_one();
    }
    Ok(true)
}

/// Use the original input manifest, not the possibly different imported media.
/// Opaque names never claim to be confirmed filenames on the filesystem.
fn append_files(
    driver: UsenetQueueDriver,
    identity: &UsenetQueueIdentity,
    record: &super::JobRecord,
    range: Option<&std::ops::RangeInclusive<i32>>,
    now: i64,
    files: &mut Vec<Value>,
) -> Result<()> {
    use UsenetQueueDriver::{Nzbget, Sabnzbd};
    let states = &record.file_states;
    if states.is_empty()
        || identity.first_file_id <= 0
        || states.len() != identity.file_count
        || states.len() != record.doc.files.len()
        || states.len() != record.active_articles.len()
    {
        return Err(MonarrError::Policy(
            "invalid or oversized queue file view".into(),
        ));
    }
    // Intersect the requested IDs with this manifest before allocating any
    // rows. A range can cross revoked groups and gaps from removed jobs.
    let mut indices = 0..states.len();
    if let Some(ids) = range {
        let offset = |id: i64| (id - identity.first_file_id).clamp(0, states.len() as i64) as usize;
        indices = offset(i64::from(*ids.start()))..offset(i64::from(*ids.end()) + 1);
    }
    if indices.is_empty() {
        return Ok(());
    }
    if indices.len() > super::MAX_NZB_FILES.saturating_sub(files.len()) {
        return Err(MonarrError::Policy("too many visible queue files".into()));
    }
    let name = format!("monarr_{}", identity.marker);
    let paused = status(&record.info)?.1 == "Paused" && !record.waiting_for_files();
    let mut active = Vec::new();
    for &index in record.file_order.iter().filter(|i| indices.contains(i)) {
        let state = &states[index];
        let posted = record.doc.files[index].posted_at;
        let id = identity
            .first_file_id
            .checked_add(index as i64)
            .and_then(|id| i32::try_from(id).ok())
            .ok_or_else(|| MonarrError::Policy("queue file ID range exhausted".into()))?;
        let filename = format!("{name}_{id}");
        let total = state.expected_size;
        let remaining = file_remaining(state);
        match driver {
            Sabnzbd => {
                // Every source is scheduled by the native engine. There are
                // no optional (SAB "queued") parity files in this manifest.
                let row = json!({
                    "status": if state.finalized { "finished" } else { "active" },
                    "nzf_id": format!("SABnzbd_nzf_{id}"),
                    "filename": filename, "bytes": format!("{total}.00"),
                    "age": age::file_age(posted.or(Some(record.info.added_at.timestamp())), now),
                    "mb": format!("{:.2}", total as f64 / 1_048_576.0),
                    "mbleft": format!("{:.2}", remaining as f64 / 1_048_576.0),
                });
                if state.finalized {
                    files.push(row);
                } else {
                    active.push(row);
                }
            }
            Nzbget => {
                let progress = if state.finalized {
                    1000
                } else if total == 0 {
                    0
                } else {
                    (u128::from(total - remaining) * 1000 / u128::from(total)) as u32
                };
                files.push(json!({
                    "ID":id, "NZBID":identity.id, "NZBName":name, "NZBFilename":format!("{name}.nzb"),
                    "NZBNicename":name, "Priority":record.schedule.priority, "PostTime":posted.unwrap_or(0),
                    "ActiveDownloads": record.active_articles[index].load(super::AtomicOrdering::Relaxed),
                    "Filename":filename, "FilenameConfirmed":false, "Paused":paused || state.paused,
                    "Category":record.info.category.as_deref().unwrap_or_default(),
                    "FileSizeHi":total >> 32, "FileSizeLo":total as u32,
                    "RemainingSizeHi":remaining >> 32, "RemainingSizeLo":remaining as u32,
                    "Progress":progress,
                }));
            }
        }
    }
    files.extend(active);
    Ok(())
}

/// Render a single SABnzbd queue/history object or NZBGet listgroups/history
/// RPC envelope. No HTTP, filesystem access, or queue mutation is involved.
pub fn project(client: UsenetQueueDriver, view: &str, jobs: &[TransferInfo]) -> Result<Value> {
    render(
        client,
        view,
        jobs.iter().map(|j| (j, None)),
        0,
        MAX_NATIVE_JOBS,
        false,
    )
}

#[derive(Clone, Copy)]
struct Live<'a> {
    identity: &'a UsenetQueueIdentity,
    record: &'a super::JobRecord,
    export: Option<&'a monarr_core::config::NzbgetExportConfig>,
}

fn file_remaining(file: &super::FileState) -> u64 {
    if file.finalized {
        0
    } else {
        file.expected_size.saturating_sub(file.downloaded_bytes)
    }
}

fn live_sizes(record: &super::JobRecord, paused: bool) -> (u64, u64, u64) {
    let group_paused = paused && !record.waiting_for_files();
    let mut total = 0u64;
    let mut remaining = 0u64;
    let mut held = 0u64;
    for file in &record.file_states {
        let left = file_remaining(file);
        total = total.saturating_add(file.expected_size);
        remaining = remaining.saturating_add(left);
        if group_paused || file.paused {
            held = held.saturating_add(left);
        }
    }
    (total, remaining, held)
}

fn nzb_status(rows: &[Live<'_>], global_paused: bool) -> Result<Value> {
    let mut remaining = 0u64;
    let mut rate = 0u64;
    let mut processing = 0usize;
    let mut standby = true;
    for row in rows {
        let job = &row.record.info;
        let (_, left, held) = live_sizes(row.record, status(job)?.1 == "Paused");
        // NZBGet status excludes paused bytes, while listgroups includes
        // those same bytes in both RemainingSize and PausedSize.
        remaining = remaining
            .checked_add(left - held)
            .ok_or_else(|| MonarrError::Policy("queue size exceeds status range".into()))?;
        match job.state {
            TransferState::Downloading => {
                standby = false;
                rate = rate.saturating_add(job.download_rate_bps);
            }
            TransferState::Checking => processing += 1,
            _ => {}
        }
    }
    Ok(json!({"result":{
        "RemainingSizeLo":remaining as u32, "RemainingSizeHi":remaining >> 32,
        "RemainingSizeMB":remaining >> 20, "DownloadRate":rate,
        "DownloadRateLo":rate as u32, "DownloadRateHi":rate >> 32,
        "PostJobCount":processing, "ServerStandBy":standby, "DownloadPaused":global_paused
    }}))
}

fn render<'a>(
    client: UsenetQueueDriver,
    view: &str,
    jobs: impl Iterator<Item = (&'a TransferInfo, Option<Live<'a>>)>,
    start: usize,
    limit: usize,
    global_paused: bool,
) -> Result<Value> {
    use UsenetQueueDriver::{Nzbget, Sabnzbd};
    let history = match (client, view) {
        (_, "history") => true,
        (Sabnzbd, "queue") | (Nzbget, "listgroups") => false,
        _ => return Err(MonarrError::Parse("unsupported Usenet queue view".into())),
    };
    let mut markers = BTreeSet::new();
    let mut numeric_ids = BTreeSet::new();
    let mut slots = Vec::new();
    let mut count = 0;
    for (job, live) in jobs.filter(|(job, _)| {
        job.backend == TransferBackendKind::Usenet && job.instance_id == "usenet"
    }) {
        if markers.len() >= MAX_NATIVE_JOBS {
            return Err(MonarrError::Policy(
                "too many native Usenet jobs for one snapshot".into(),
            ));
        }
        if job.id != job.info_hash
            || job.id.len() != 40
            || !job
                .id
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(MonarrError::Parse(
                "invalid native Usenet job identity".into(),
            ));
        }

        // Native identities are 160 bits of a content digest. Take a stable
        // 128-bit marker and fold the remaining 32 bits into positive signed
        // NZBGet IDs. Reject ambiguity across both views before filtering.
        let (digest, suffix) = job.id.split_at(32);
        let marker = live.map_or(digest, |row| row.identity.marker.as_str());
        if !markers.insert(marker) {
            return Err(MonarrError::Policy(
                "ambiguous native Usenet job marker".into(),
            ));
        }
        let numeric_id = u32::from_str_radix(suffix, 16)
            .map_err(|_| MonarrError::Parse("invalid native Usenet identity".into()))?
            % i32::MAX as u32
            + 1;
        let numeric_id = live.map_or(numeric_id, |row| row.identity.id as u32);
        if client == Nzbget && !numeric_ids.insert(numeric_id) {
            return Err(MonarrError::Policy(
                "ambiguous NZBGet job identifier".into(),
            ));
        }
        let (terminal, sab, nzb) = status(job)?;
        if terminal != history {
            continue;
        }
        count += 1;
        if count <= start || slots.len() >= limit {
            continue;
        }
        // Native names come from untrusted NZB subjects and can contain
        // credentials. Never reflect them, client errors, tags or paths.
        let name = format!("monarr_{marker}");
        let category = job
            .category
            .as_deref()
            .filter(|s| valid_category(s))
            .unwrap_or_default();
        // The NZB supplies estimates. Once an article arrives yEnc provides
        // the decoded file length. Keep both group views and holds in the
        // same units as their live input rows.
        let (total, remaining, paused) =
            if let Some(Live { record, .. }) = live.filter(|_| !history) {
                live_sizes(record, sab == "Paused")
            } else {
                let remaining = if job.state == TransferState::Completed {
                    0
                } else {
                    job.total_bytes.saturating_sub(job.downloaded_bytes)
                };
                (job.total_bytes, remaining, 0)
            };
        if let Some(Live { record, .. }) = live.filter(|_| client == Nzbget && history) {
            if let Some(at) = record.history_hidden_at {
                slots.push(super::history::hidden_row(record, numeric_id, &name, at)?);
                continue;
            }
        }
        let row = match client {
            Sabnzbd => {
                let percentage = if job.state == TransferState::Completed {
                    100.0
                } else if total == 0 {
                    0.0
                } else {
                    100.0 * (total - remaining) as f64 / total as f64
                };
                let cat = if category.is_empty() { "*" } else { category };
                let mut row = json!({
                    "nzo_id": live.map_or_else(|| format!("SABnzbd_nzo_{marker}"), |row| sab_id(row.identity.id)),
                    "status": sab,
                    "percentage": format!("{percentage:.2}"),
                });
                if history {
                    row["name"] = json!(name);
                    row["category"] = json!(cat);
                    row["bytes"] = json!(total);
                    row["loaded"] = json!(false);
                    row["fail_message"] = json!(if job.state == TransferState::Error {
                        "Native job failed"
                    } else {
                        ""
                    });
                    if let Some(completed) = job.completed_at {
                        row["completed"] = json!(completed.timestamp());
                    }
                } else {
                    row["filename"] = json!(name);
                    if let Some(live) = live {
                        row["priority"] = match live.record.schedule.priority {
                            -1 => json!("Low"),
                            0 => json!("Normal"),
                            1 => json!("High"),
                            2 => json!("Force"),
                            other => json!(other),
                        };
                    }
                    row["time_added"] = json!(job.added_at.timestamp());
                    row["cat"] = json!(cat);
                    row["mb"] = json!(format!("{:.2}", total as f64 / 1_048_576.0));
                    row["mbleft"] = json!(format!("{:.2}", remaining as f64 / 1_048_576.0));
                }
                if let Some(Live {
                    record,
                    identity,
                    export: Some(export),
                }) = live
                {
                    consumer::project_sab(&mut row, record, identity, export, history)?;
                }
                row
            }
            Nzbget => {
                let mut row = json!({
                    "NZBID": numeric_id,
                    "NZBName": name,
                    "Kind": "NZB",
                    "Category": category,
                    "Status": nzb,
                    "FileSizeHi": total >> 32,
                    "FileSizeLo": total as u32,
                    "FileSizeMB": total >> 20,
                    "DownloadedSizeHi": job.downloaded_bytes >> 32,
                    "DownloadedSizeLo": job.downloaded_bytes as u32,
                    "DownloadedSizeMB": job.downloaded_bytes >> 20,
                    "RemainingSizeHi": remaining >> 32,
                    "RemainingSizeLo": remaining as u32,
                });
                if history {
                    row["ID"] = json!(numeric_id);
                    row["Name"] = json!(name);
                    if let Some(completed) = job.completed_at {
                        row["HistoryTime"] = json!(completed.timestamp());
                    }
                } else {
                    row["RemainingSizeMB"] = json!(remaining >> 20);
                }
                // The offline projection lacks NZB input files and article
                // state. Transfer files can be post-processed outputs.
                if let Some(Live {
                    record,
                    identity,
                    export,
                }) = live
                {
                    if let Some(export) = export {
                        consumer::project(&mut row, record, identity, export, history)?;
                        if record
                            .consumer
                            .as_ref()
                            .is_some_and(consumer::Ticket::is_ordinary)
                        {
                            if let Some(policy) = &record.duplicate {
                                row["DupeKey"] = json!(policy.key);
                                row["DupeScore"] = json!(policy.score);
                                row["DupeMode"] = json!(policy.mode);
                                super::history::project(record, &mut row, history);
                            }
                        }
                    } else {
                        row["Parameters"] = json!([]);
                        if record.consumer.is_none() {
                            if let Some(policy) = &record.duplicate {
                                row["DupeKey"] = json!(policy.key);
                                row["DupeScore"] = json!(policy.score);
                                row["DupeMode"] = json!(policy.mode);
                                super::history::project(record, &mut row, history);
                            }
                        }
                    }
                    row["FileCount"] = json!(record.doc.files.len());
                    row["TotalArticles"] = json!(record.total_segment_count());
                    row["SuccessArticles"] = json!(record.completed_segments.len());
                    // In history this field counts parked files, not unfinished files.
                    if !history {
                        row["MinPriority"] = json!(record.schedule.priority);
                        row["MaxPriority"] = json!(record.schedule.priority);
                        let active: usize = record
                            .active_articles
                            .iter()
                            .map(|n| n.load(super::AtomicOrdering::Relaxed))
                            .sum();
                        row["ActiveDownloads"] = json!(active);
                        row["PausedSizeHi"] = json!(paused >> 32);
                        row["PausedSizeLo"] = json!(paused as u32);
                        row["PausedSizeMB"] = json!(paused >> 20);
                        row["RemainingFileCount"] =
                            json!(record.file_states.iter().filter(|f| !f.finalized).count());
                    }
                }
                row
            }
        };
        slots.push(row);
    }
    Ok(match client {
        Sabnzbd if !history => {
            json!({ (view): { "paused": global_paused, "noofslots": count, "slots": slots } })
        }
        Sabnzbd => json!({ (view): { "noofslots": count, "slots": slots } }),
        Nzbget => json!({ "id": 1, "result": slots }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use UsenetQueueDriver::{Nzbget, Sabnzbd};

    fn native(n: u8, state: TransferState) -> TransferInfo {
        let id = monarr_core::usenet_job_id("usenet", &[n]);
        TransferInfo {
            id: id.clone(),
            info_hash: id,
            name: "https://user:secret@example.invalid/sample.nzb".into(),
            save_path: "/private/secret".into(),
            error_message: Some("secret".into()),
            category: Some("tv".into()),
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            state,
            total_bytes: (3 << 32) + 128,
            downloaded_bytes: (1 << 32) + 64,
            ..Default::default()
        }
    }

    #[test]
    fn queue_views_are_native_only_and_preserve_large_counts_without_exposing_subjects() {
        let mut other = native(2, TransferState::Downloading);
        other.instance_id = "external".into();
        let mut held = native(3, TransferState::Error);
        held.client_state = Some("needs_attention".into());
        held.category = Some("https://secret".into());
        let jobs = [
            native(1, TransferState::Downloading),
            other,
            held,
            native(4, TransferState::Completed),
        ];
        let sab = project(Sabnzbd, "queue", &jobs).unwrap();
        let nzb = project(Nzbget, "listgroups", &jobs).unwrap();
        assert_eq!(sab["queue"]["paused"], false);
        assert_eq!(sab["queue"]["noofslots"], 2);
        let row = &sab["queue"]["slots"][0];
        assert_eq!(row["percentage"], "33.33");
        assert_eq!(row["cat"], "tv");
        assert_eq!(row["time_added"], jobs[0].added_at.timestamp());
        assert_eq!(sab["queue"]["slots"][1]["status"], "Paused");
        assert_eq!(nzb["result"].as_array().unwrap().len(), 2);
        let group = &nzb["result"][0];
        assert_eq!(group["NZBName"], row["filename"]);
        assert_eq!(group["Kind"], "NZB");
        assert_eq!(group["RemainingSizeHi"], 2);
        assert_eq!(group["RemainingSizeLo"], 64);
        assert_eq!(group["RemainingSizeMB"], 8192);
        assert_eq!(group["FileSizeHi"], 3);
        assert_eq!(group["FileSizeLo"], 128);
        assert_eq!(group["FileSizeMB"], 12288);
        assert_eq!(group["DownloadedSizeHi"], 1);
        assert_eq!(group["DownloadedSizeLo"], 64);
        assert_eq!(group["DownloadedSizeMB"], 4096);
        assert!(group.get("FileCount").is_none());
        assert!(group.get("SuccessArticles").is_none());
        for output in [sab, nzb] {
            assert!(!output.to_string().contains("secret"));
        }
        assert_eq!(
            project(Sabnzbd, "queue", &[]).unwrap()["queue"],
            json!({"paused":false,"noofslots":0,"slots":[]})
        );
    }

    #[test]
    fn history_reuses_ids_and_excludes_recoverable_holds() {
        let mut jobs = [
            native(0, TransferState::Checking),
            native(1, TransferState::Error),
        ];
        jobs[1].client_state = Some("held".into());
        let before = project(Nzbget, "listgroups", &jobs).unwrap();
        jobs[0].state = TransferState::Completed;
        jobs[0].completed_at = Some(jobs[0].added_at);
        let nzb = project(Nzbget, "history", &jobs).unwrap();
        assert_eq!(nzb["result"].as_array().unwrap().len(), 1);
        assert_eq!(nzb["result"][0]["NZBID"], before["result"][0]["NZBID"]);
        assert_eq!(nzb["result"][0]["Status"], "SUCCESS/ALL");
        assert_eq!(nzb["result"][0]["Name"], before["result"][0]["NZBName"]);
        assert_eq!(
            nzb["result"][0]["HistoryTime"],
            jobs[0].added_at.timestamp()
        );
        assert!(nzb["result"][0].get("RemainingFileCount").is_none());
        assert_eq!(nzb["result"][0]["RemainingSizeHi"], 0);
        assert!(nzb["result"][0].get("DestDir").is_none());
        jobs[1].client_state = Some("failed".into());
        let sab = project(Sabnzbd, "history", &jobs).unwrap();
        assert!(sab["history"].get("paused").is_none());
        assert_eq!(sab["history"]["noofslots"], 2);
        assert_eq!(sab["history"]["slots"][0]["status"], "Completed");
        assert_eq!(sab["history"]["slots"][1]["status"], "Failed");
        assert!(!sab.to_string().contains("secret"));
        assert!(sab["history"]["slots"][0].get("storage").is_none());
    }

    #[test]
    fn incompatible_views_and_ambiguous_ids_fail_closed() {
        let mut jobs = [
            native(1, TransferState::Queued),
            native(2, TransferState::Completed),
        ];
        assert!(project(Sabnzbd, "listgroups", &jobs).is_err());
        assert!(project(Nzbget, "append", &jobs).is_err());
        let suffix = jobs[0].id[32..].to_owned();
        jobs[1].id.replace_range(32.., &suffix);
        jobs[1].info_hash = jobs[1].id.clone();
        assert!(project(Nzbget, "history", &jobs).is_err());
        assert!(project(Sabnzbd, "history", &jobs).is_ok());
        jobs[1] = jobs[0].clone();
        assert!(project(Sabnzbd, "queue", &jobs).is_err());
        jobs[1].id = "https://secret".into();
        let err = project(Nzbget, "history", &jobs).unwrap_err();
        assert!(!err.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn native_queue_categories_only_advertise_granted_names() {
        use monarr_core::config::UsenetConfig;
        let temp = tempfile::tempdir().unwrap();
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                download_dir: temp.path().into(),
                ..Default::default()
            },
            monarr_db::Database::open_in_memory().unwrap(),
        );
        let mut scope = UsenetCompatConfig {
            enabled: true,
            writable: false,
            categories: ["tv", "tv", "private/path", "", "movies", "*"]
                .map(String::from)
                .into(),
            ..Default::default()
        };
        let cmd = UsenetQueueCommand::Categories;
        assert!(!cmd.mutates());
        assert_eq!(
            engine.queue_command(Sabnzbd, cmd, &scope).await.unwrap(),
            json!({"categories":["tv","*","movies"]})
        );
        assert_eq!(
            engine
                .queue_command(Nzbget, UsenetQueueCommand::Categories, &scope)
                .await
                .unwrap(),
            json!({"result":[
                {"Name":"Category1.Name","Value":"tv"},
                {"Name":"Category2.Name","Value":"movies"}
            ]})
        );
        scope.categories.clear();
        assert_eq!(
            engine
                .queue_command(Sabnzbd, UsenetQueueCommand::Categories, &scope)
                .await
                .unwrap(),
            json!({"categories":[]})
        );
        scope.enabled = false;
        assert!(engine
            .queue_command(Sabnzbd, UsenetQueueCommand::Categories, &scope)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn native_queue_filters_intersect_scope_before_paging() {
        use monarr_core::{config::UsenetConfig, UsenetQueueFilters};
        let temp = tempfile::tempdir().unwrap();
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                download_dir: temp.path().into(),
                ..Default::default()
            },
            monarr_db::Database::open_in_memory().unwrap(),
        );
        let mut scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: ["blocked", "tv", "movies"].map(String::from).into(),
            ..Default::default()
        };
        let mut ids = Vec::new();
        for (i, category) in ["blocked", "tv", "movies", "tv"].into_iter().enumerate() {
            let nzb = format!(
                r#"<nzb><file subject="hidden-{i}" poster="p"><groups><group>alt.test</group></groups><segments><segment bytes="42" number="1">test{i}@example.invalid</segment></segments></file></nzb>"#
            );
            let cmd = UsenetQueueCommand::Append {
                bytes: nzb.into_bytes(),
                category: category.to_owned(),
                paused: true,
                marker: None,
                verified_handoff: false,
                duplicate: None,
            };
            let row = engine.queue_command(Nzbget, cmd, &scope).await.unwrap();
            let id = row["result"].as_i64().unwrap() as i32;
            assert!(id > 0);
            ids.push(id);
        }
        // An unpaused job in a revoked category must not contribute to
        // status counters. Individual pauses never set the global flag.
        let resume = UsenetQueueCommand::Toggle {
            id: ids[0],
            paused: false,
        };
        assert_eq!(
            engine.queue_command(Nzbget, resume, &scope).await.unwrap()["result"],
            true
        );
        let summary = engine
            .queue_command(Nzbget, UsenetQueueCommand::Status, &scope)
            .await
            .unwrap();
        assert_eq!(summary["result"]["RemainingSizeLo"], 42);
        scope.categories.retain(|c| c != "blocked");
        scope.writable = false;
        let summary = engine
            .queue_command(Nzbget, UsenetQueueCommand::Status, &scope)
            .await
            .unwrap();
        assert_eq!(summary["result"]["RemainingSizeLo"], 0);
        assert_eq!(summary["result"]["DownloadPaused"], false);
        assert_eq!(summary["result"]["ServerStandBy"], true);
        let files = |group| UsenetQueueCommand::Files { group, range: None };
        let all = engine
            .queue_command(Nzbget, files(None), &scope)
            .await
            .unwrap();
        assert_eq!(all["result"].as_array().unwrap().len(), 3);
        assert_eq!(all["result"][0]["NZBID"], ids[1]);
        let first = all["result"][0]["ID"].as_i64().unwrap() as i32;
        let range = |ids| UsenetQueueCommand::Files {
            group: None,
            range: Some(ids),
        };
        let page = engine
            .queue_command(Nzbget, range(1..=first), &scope)
            .await
            .unwrap();
        assert_eq!(page["result"], json!([all["result"][0]]));
        let page = engine
            .queue_command(Nzbget, range(first + 1..=i32::MAX), &scope)
            .await
            .unwrap();
        assert_eq!(page["result"], json!([all["result"][1], all["result"][2]]));
        assert!(engine
            .queue_command(Sabnzbd, range(1..=first), &scope)
            .await
            .is_err());
        for id in [ids[0], i32::MAX] {
            let view = engine
                .queue_command(Sabnzbd, files(Some(id)), &scope)
                .await
                .unwrap();
            assert_eq!(view, json!({"files":[]}));
        }
        assert!(!all.to_string().contains("hidden"));
        let list = |start, ids, status: &str| UsenetQueueCommand::List {
            history: false,
            start,
            limit: 1,
            filters: UsenetQueueFilters {
                include_hidden: false,
                categories: ["tv".to_owned(), "blocked".to_owned()].into(),
                ids,
                statuses: [status.to_owned()].into(),
            },
        };
        let page = list(1, ids.iter().copied().collect(), "Paused");
        let result = engine.queue_command(Sabnzbd, page, &scope).await.unwrap();
        assert_eq!(result["queue"]["paused"], false);
        assert_eq!(result["queue"]["noofslots"], 2);
        assert_eq!(result["queue"]["slots"].as_array().unwrap().len(), 1);
        assert_eq!(result["queue"]["slots"][0]["nzo_id"], sab_id(ids[3]));
        assert!(!result.to_string().contains("hidden"));
        let only = list(0, [ids[3], i32::MAX].into(), "Paused");
        let result = engine.queue_command(Sabnzbd, only, &scope).await.unwrap();
        assert_eq!(result["queue"]["noofslots"], 1);
        assert_eq!(result["queue"]["slots"][0]["nzo_id"], sab_id(ids[3]));
        for cmd in [
            list(0, [ids[0]].into(), "Paused"),
            list(0, [ids[1]].into(), "Queued"),
        ] {
            let result = engine.queue_command(Sabnzbd, cmd, &scope).await.unwrap();
            assert_eq!(
                result["queue"],
                json!({"paused":false,"noofslots":0,"slots":[]})
            );
        }
    }

    #[tokio::test]
    async fn native_queue_replay_conflicts_and_stale_requests() {
        use monarr_core::{config::UsenetConfig, TransferBackend};
        let temp = tempfile::tempdir().unwrap();
        let cfg = UsenetConfig {
            download_dir: temp.path().into(),
            ..Default::default()
        };
        let db = monarr_db::Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let mut scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: vec!["tv".into()],
            ..Default::default()
        };
        let bytes = br#"<nzb><file subject="do-not-reflect" poster="poster" date="1600000001"><groups><group>alt.test</group></groups><segments><segment bytes="42" number="1">test@example.invalid</segment></segments></file></nzb>"#;
        let hash = monarr_core::usenet_job_id("usenet", bytes);
        let add = |ch: &str| UsenetQueueCommand::Append {
            bytes: bytes.to_vec(),
            category: "tv".into(),
            paused: true,
            marker: Some(ch.repeat(32)),
            verified_handoff: false,
            duplicate: None,
        };
        let list = || UsenetQueueCommand::List {
            history: false,
            start: 0,
            limit: 100,
            filters: Default::default(),
        };
        let first = engine
            .queue_command(Nzbget, add("a"), &scope)
            .await
            .unwrap();
        let id = first["result"].as_i64().unwrap() as i32;
        assert!(id > 0);
        let files = |group| UsenetQueueCommand::Files { group, range: None };
        let before = engine
            .queue_command(Nzbget, files(Some(id)), &scope)
            .await
            .unwrap();
        assert_eq!(before["result"][0]["FileSizeLo"], 42);
        assert_eq!(before["result"][0]["Paused"], true);
        assert_eq!(before["result"][0]["PostTime"], 1_600_000_001);
        assert_eq!(before["result"][0]["ActiveDownloads"], 0);
        assert_eq!(
            before["result"][0]["NZBNicename"],
            before["result"][0]["NZBName"]
        );
        assert!(!before.to_string().contains("do-not-reflect"));
        drop(engine);
        // The client lost the HTTP response. Retrying the same upload after
        // restart must reconcile, even through the other protocol.
        let engine = UsenetEngine::new_with_db(cfg, db);
        assert_eq!(
            engine
                .queue_command(Nzbget, files(None), &scope)
                .await
                .unwrap(),
            before
        );
        let sab = engine
            .queue_command(Sabnzbd, add("a"), &scope)
            .await
            .unwrap();
        assert_eq!(sab["nzo_ids"], json!([sab_id(id)]));
        assert_eq!(
            engine
                .queue_command(Nzbget, add("b"), &scope)
                .await
                .unwrap()["result"],
            0
        );
        let rows = engine.queue_command(Nzbget, list(), &scope).await.unwrap();
        assert_eq!(rows["result"].as_array().unwrap().len(), 1);
        assert_eq!(rows["result"][0]["FileCount"], 1);
        assert_eq!(rows["result"][0]["RemainingFileCount"], 1);
        assert_eq!(rows["result"][0]["TotalArticles"], 1);
        assert_eq!(rows["result"][0]["SuccessArticles"], 0);
        assert_eq!(
            rows["result"][0]["NZBName"],
            format!("monarr_{}", "a".repeat(32))
        );
        let resume = || UsenetQueueCommand::Toggle { id, paused: false };
        scope.categories = vec!["movies".into()];
        assert_eq!(
            engine
                .queue_command(Sabnzbd, add("a"), &scope)
                .await
                .unwrap()["status"],
            false
        );
        assert_eq!(
            engine.queue_command(Nzbget, list(), &scope).await.unwrap()["result"],
            json!([])
        );
        assert!(engine
            .queue_command(Nzbget, resume(), &scope)
            .await
            .is_err());
        scope.categories = vec!["tv".into()];
        let observed = engine.get_transfer(&hash).await.unwrap().unwrap();
        engine
            .remove_observed_transfer(&observed, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let later = engine
            .queue_command(Nzbget, add("b"), &scope)
            .await
            .unwrap();
        assert!(later["result"].as_i64().unwrap() > i64::from(id));
        assert!(engine
            .remove_observed_transfer(&observed, DeletePolicy::ForceDelete)
            .await
            .is_err());
        assert_eq!(
            engine
                .queue_command(Nzbget, files(Some(id)), &scope)
                .await
                .unwrap()["result"],
            json!([])
        );
        let after = engine
            .queue_command(Nzbget, files(None), &scope)
            .await
            .unwrap();
        assert_ne!(before["result"][0]["ID"], after["result"][0]["ID"]);
        assert!(engine
            .queue_command(Nzbget, resume(), &scope)
            .await
            .is_err());
        assert_eq!(
            engine.get_transfer(&hash).await.unwrap().unwrap().state,
            TransferState::Paused
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sabnzbd_export_restricts_commands_rejects_mixed_config_and_isolates_tickets() {
        use monarr_core::config::{NzbgetExportConfig, UsenetConfig, WebConfig};
        use monarr_core::{
            UsenetFileMove, UsenetQueueFilters, UsenetSabDestination, UsenetSabSort,
        };
        use std::{os::unix::fs::PermissionsExt, sync::Arc};
        use tokio::sync::RwLock;

        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let directory = base.join("export");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let export = NzbgetExportConfig {
            directory,
            client_root: "/imports".into(),
        };
        let mut scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("fixture".into()),
            categories: vec!["tv".into(), String::new(), "movies".into()],
            sabnzbd_export: Some(export.clone()),
            ..Default::default()
        };
        let web = Arc::new(RwLock::new(WebConfig {
            usenet_compat: scope.clone(),
            ..Default::default()
        }));
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                download_dir: base.join("downloads"),
                ..Default::default()
            },
            monarr_db::Database::open_in_memory().unwrap(),
        )
        .with_consumer_scope(Arc::downgrade(&web));

        // Reject mixed export / handoff configs and mismatched drivers.
        let mut mixed_both = scope.clone();
        mixed_both.nzbget_export = Some(export);
        assert!(engine
            .queue_command(Sabnzbd, UsenetQueueCommand::Version, &mixed_both)
            .await
            .is_err());
        assert!(engine
            .queue_command(Nzbget, UsenetQueueCommand::Version, &mixed_both)
            .await
            .is_err());
        let mut mixed_handoff = scope.clone();
        mixed_handoff.verified_handoff = true;
        assert!(engine
            .queue_command(Sabnzbd, UsenetQueueCommand::Version, &mixed_handoff)
            .await
            .is_err());
        assert!(engine
            .queue_command(Nzbget, UsenetQueueCommand::Version, &scope)
            .await
            .is_err());

        // Discovery omits wildcard "*" category and reports consumer version.
        assert_eq!(
            engine
                .queue_command(Sabnzbd, UsenetQueueCommand::Categories, &scope)
                .await
                .unwrap(),
            json!({"categories":["tv","movies"]})
        );
        assert_eq!(
            engine
                .queue_command(Sabnzbd, UsenetQueueCommand::Version, &scope)
                .await
                .unwrap(),
            json!({"version":consumer::VERSION})
        );

        let nzb = br#"<nzb><file subject="hidden" poster="p"><groups><group>alt.test</group></groups><segments><segment bytes="42" number="1">sabexport@example.invalid</segment></segments></file></nzb>"#.to_vec();
        let hash = monarr_core::usenet_job_id("usenet", &nzb);
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::AppendSab {
                        bytes: nzb.clone(),
                        category: String::new(),
                        paused: true,
                        priority: 0,
                    },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"status":false,"nzo_ids":[]})
        );
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::Append {
                        bytes: nzb.clone(),
                        category: "tv".into(),
                        paused: true,
                        marker: Some("a".repeat(32)),
                        verified_handoff: false,
                        duplicate: None,
                    },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"status":false,"nzo_ids":[]})
        );
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::AppendNzbget {
                        bytes: nzb.clone(),
                        category: "tv".into(),
                        priority: 0,
                        paused: true,
                        title: "Show".into(),
                        drone: "0123456789abcdef0123456789abcdef".into(),
                    },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"status":false,"nzo_ids":[]})
        );

        let added = engine
            .queue_command(
                Sabnzbd,
                UsenetQueueCommand::AppendSab {
                    bytes: nzb,
                    category: "tv".into(),
                    paused: true,
                    priority: 0,
                },
                &scope,
            )
            .await
            .unwrap();
        assert_eq!(added["status"], true);
        let nzo = added["nzo_ids"][0].as_str().unwrap();
        let id: i32 = nzo.strip_prefix("SABnzbd_nzo_").unwrap().parse().unwrap();
        {
            let jobs = engine.inner.jobs.read().await;
            let rec = jobs.get(&hash).unwrap();
            assert!(crate::duplicate::valid_record(rec));
            assert_eq!(rec.initial_sab_priority, None);
            assert_eq!(rec.consumer.as_ref().map(|t| t.initial_priority), Some(0));
        }

        // Unrelated controls are rejected.
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::SabSort {
                        field: UsenetSabSort::Name,
                        descending: false,
                    },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"status":false})
        );
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::SabSwitch {
                        id,
                        destination: UsenetSabDestination::Index(0),
                    },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"result":{"position":-1,"priority":0}})
        );
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::SabPriority { id, priority: 1 },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"position":-1})
        );
        assert!(engine
            .queue_command(
                Sabnzbd,
                UsenetQueueCommand::MoveFiles {
                    group: Some(id),
                    ids: vec![1],
                    movement: UsenetFileMove::Top,
                },
                &scope,
            )
            .await
            .is_err());
        assert!(engine
            .queue_command(
                Sabnzbd,
                UsenetQueueCommand::Files {
                    group: Some(id),
                    range: None,
                },
                &scope,
            )
            .await
            .is_err());

        // Queue listing and individual pause/resume work for the owned job.
        let list = || UsenetQueueCommand::List {
            history: false,
            start: 0,
            limit: 10,
            filters: UsenetQueueFilters::default(),
        };
        let queue = engine.queue_command(Sabnzbd, list(), &scope).await.unwrap();
        assert_eq!(queue["queue"]["paused"], false);
        assert_eq!(queue["queue"]["noofslots"], 1);
        assert_eq!(queue["queue"]["slots"][0]["status"], "Paused");
        assert_eq!(queue["queue"]["slots"][0]["nzo_id"], nzo);
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::Toggle { id, paused: false },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"status":true,"nzo_ids":[nzo]})
        );
        assert_eq!(
            engine
                .queue_command(
                    Sabnzbd,
                    UsenetQueueCommand::Toggle { id, paused: true },
                    &scope,
                )
                .await
                .unwrap(),
            json!({"status":true,"nzo_ids":[nzo]})
        );

        // Normal non-export caller cannot read or control an export ticket.
        scope.sabnzbd_export = None;
        let normal_queue = engine.queue_command(Sabnzbd, list(), &scope).await.unwrap();
        assert_eq!(
            normal_queue["queue"],
            json!({"paused":false,"noofslots":0,"slots":[]})
        );
        assert!(engine
            .queue_command(
                Sabnzbd,
                UsenetQueueCommand::Toggle { id, paused: false },
                &scope,
            )
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn revoked_nzbget_export_keeps_placeholder_list_only_and_blocks_other_access() {
        use monarr_core::config::{NzbgetExportConfig, UsenetConfig, WebConfig};
        use std::{os::unix::fs::PermissionsExt, sync::Arc};
        use tokio::sync::RwLock;

        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let directory = base.join("export");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("fixture".into()),
            categories: vec!["tv".into()],
            nzbget_export: Some(NzbgetExportConfig {
                directory,
                client_root: "/imports".into(),
            }),
            ..Default::default()
        };
        let web = Arc::new(RwLock::new(WebConfig {
            usenet_compat: scope.clone(),
            ..Default::default()
        }));
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                download_dir: base.join("downloads"),
                ..Default::default()
            },
            monarr_db::Database::open_in_memory().unwrap(),
        )
        .with_consumer_scope(Arc::downgrade(&web));

        let title = "Show.S01E01";
        let drone = "0123456789abcdef0123456789abcdef";
        let nzb = br#"<nzb><file subject="private-subject"><segments><segment bytes="42" number="1">clip@example.invalid</segment></segments></file></nzb>"#.to_vec();
        let added = engine
            .queue_command(
                Nzbget,
                UsenetQueueCommand::AppendNzbget {
                    bytes: nzb,
                    category: "tv".into(),
                    priority: 0,
                    paused: true,
                    title: title.into(),
                    drone: drone.into(),
                },
                &scope,
            )
            .await
            .unwrap();
        let id = added["result"].as_i64().unwrap() as i32;
        assert!(id > 0);
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    UsenetQueueCommand::Toggle { id, paused: false },
                    &scope,
                )
                .await
                .unwrap()["result"],
            true
        );

        let mut revoked = scope.clone();
        revoked.nzbget_export = None;
        web.write().await.usenet_compat = revoked.clone();

        let list = || UsenetQueueCommand::List {
            history: false,
            start: 0,
            limit: 10,
            filters: Default::default(),
        };
        // Stale credentials fail closed.
        assert!(engine.queue_command(Nzbget, list(), &scope).await.is_err());

        // Scoped NZBGet list sees only the anonymized placeholder.
        let rows = engine
            .queue_command(Nzbget, list(), &revoked)
            .await
            .unwrap()["result"]
            .clone();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["NZBID"], id);
        assert!(rows[0]["NZBName"].as_str().unwrap().starts_with("monarr_"));
        assert_eq!(rows[0]["Parameters"], json!([]));
        assert!(!rows.to_string().contains(title));
        assert!(!rows.to_string().contains(drone));
        assert!(!rows.to_string().contains("/imports"));

        // Other NZBGet commands and SABnzbd readback remain hidden/refused.
        let status = engine
            .queue_command(Nzbget, UsenetQueueCommand::Status, &revoked)
            .await
            .unwrap();
        assert_eq!(status["result"]["RemainingSizeLo"], 0);
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    UsenetQueueCommand::Files {
                        group: None,
                        range: None,
                    },
                    &revoked,
                )
                .await
                .unwrap()["result"],
            json!([])
        );
        assert!(engine
            .queue_command(
                Nzbget,
                UsenetQueueCommand::Toggle { id, paused: false },
                &revoked,
            )
            .await
            .is_err());
        assert_eq!(
            engine
                .queue_command(Sabnzbd, list(), &revoked)
                .await
                .unwrap()["queue"],
            json!({"paused":false,"noofslots":0,"slots":[]})
        );

        // Rotated key or verified_handoff grant does not expose the old ticket.
        let mut rotated = revoked.clone();
        rotated.api_key = Some("rotated".into());
        web.write().await.usenet_compat = rotated;
        assert_eq!(
            engine
                .queue_command(Nzbget, list(), &revoked)
                .await
                .unwrap()["result"],
            json!([])
        );
        let mut handoff = revoked.clone();
        handoff.verified_handoff = true;
        web.write().await.usenet_compat = handoff.clone();
        assert_eq!(
            engine
                .queue_command(Nzbget, list(), &handoff)
                .await
                .unwrap()["result"],
            json!([])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_nzbget_export_admits_replays_preempts_and_isolates_routes() {
        use monarr_core::config::{NzbgetExportConfig, UsenetConfig, WebConfig};
        use monarr_core::{
            UsenetDuplicateMode, UsenetDuplicatePolicy, UsenetHistoryAction, UsenetHistoryMark,
            UsenetQueueFilters,
        };
        use std::{os::unix::fs::PermissionsExt, sync::Arc};
        use tokio::sync::RwLock;

        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let directory = base.join("export");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("fixture".into()),
            categories: vec!["tv".into()],
            nzbget_export: Some(NzbgetExportConfig {
                directory,
                client_root: "/imports".into(),
            }),
            ..Default::default()
        };
        let web = Arc::new(RwLock::new(WebConfig {
            usenet_compat: scope.clone(),
            ..Default::default()
        }));
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                download_dir: base.join("downloads"),
                ..Default::default()
            },
            monarr_db::Database::open_in_memory().unwrap(),
        )
        .with_consumer_scope(Arc::downgrade(&web));

        let policy = |name: &str, key: &str, score: i32| UsenetDuplicatePolicy {
            name: name.into(),
            key: key.into(),
            score,
            mode: UsenetDuplicateMode::Score,
            initial_priority: None,
            initial_top: false,
        };
        let nzb1 = br#"<nzb><file subject="https://user:secret@example.invalid/1"><segments><segment bytes="42" number="1">ord1@example.invalid</segment></segments></file></nzb>"#.to_vec();
        let nzb2 = br#"<nzb><file subject="https://user:secret@example.invalid/2"><segments><segment bytes="42" number="1">ord2@example.invalid</segment></segments></file></nzb>"#.to_vec();
        let nzb3 = br#"<nzb><file subject="https://user:secret@example.invalid/3"><segments><segment bytes="42" number="1">ord3@example.invalid</segment></segments></file></nzb>"#.to_vec();

        // Reject invalid ordinary export combinations.
        for bad in [
            UsenetQueueCommand::Append {
                bytes: nzb1.clone(),
                category: "tv".into(),
                paused: true,
                marker: None,
                verified_handoff: false,
                duplicate: None,
            },
            UsenetQueueCommand::Append {
                bytes: nzb1.clone(),
                category: "tv".into(),
                paused: true,
                marker: Some("a".repeat(32)),
                verified_handoff: false,
                duplicate: Some(policy("Show.S01E01", "tvdb:1:1", 10)),
            },
            UsenetQueueCommand::Append {
                bytes: nzb1.clone(),
                category: "tv".into(),
                paused: true,
                marker: None,
                verified_handoff: true,
                duplicate: Some(policy("Show.S01E01", "tvdb:1:1", 10)),
            },
            UsenetQueueCommand::Append {
                bytes: nzb1.clone(),
                category: String::new(),
                paused: true,
                marker: None,
                verified_handoff: false,
                duplicate: Some(policy("Show.S01E01", "tvdb:1:1", 10)),
            },
            UsenetQueueCommand::Append {
                bytes: nzb1.clone(),
                category: "tv".into(),
                paused: true,
                marker: None,
                verified_handoff: false,
                duplicate: Some(policy("monarr_reserved", "tvdb:1:1", 10)),
            },
        ] {
            assert_eq!(
                engine.queue_command(Nzbget, bad, &scope).await.unwrap()["result"],
                0
            );
        }

        let p1 = policy("Show.S01E01.720p", "tvdb:1:1", 10);
        let add1 = || UsenetQueueCommand::Append {
            bytes: nzb1.clone(),
            category: "tv".into(),
            paused: true,
            marker: None,
            verified_handoff: false,
            duplicate: Some(p1.clone()),
        };
        let id1 = engine.queue_command(Nzbget, add1(), &scope).await.unwrap()["result"]
            .as_i64()
            .unwrap() as i32;
        assert!(id1 > 0);
        // Exact owner replay returns the same ID; changed policy conflicts.
        assert_eq!(
            engine.queue_command(Nzbget, add1(), &scope).await.unwrap()["result"],
            id1
        );
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    UsenetQueueCommand::Append {
                        bytes: nzb1.clone(),
                        category: "tv".into(),
                        paused: true,
                        marker: None,
                        verified_handoff: false,
                        duplicate: Some(policy("Show.S01E01.OTHER", "tvdb:1:1", 10)),
                    },
                    &scope,
                )
                .await
                .unwrap()["result"],
            0
        );

        let list = |history| UsenetQueueCommand::List {
            history,
            start: 0,
            limit: 10,
            filters: UsenetQueueFilters::default(),
        };
        let groups = engine
            .queue_command(Nzbget, list(false), &scope)
            .await
            .unwrap();
        assert_eq!(groups["result"].as_array().unwrap().len(), 1);
        assert_eq!(groups["result"][0]["NZBID"], id1);
        assert_eq!(groups["result"][0]["NZBName"], "Show.S01E01.720p");
        assert_eq!(groups["result"][0]["Category"], "tv");
        assert_eq!(groups["result"][0]["Parameters"], json!([]));
        assert_eq!(groups["result"][0]["DupeKey"], "tvdb:1:1");
        assert_eq!(groups["result"][0]["DupeScore"], 10);
        assert_eq!(groups["result"][0]["DupeMode"], "SCORE");
        assert_eq!(groups["result"][0]["MarkStatus"], "NONE");
        assert_eq!(groups["result"][0]["DeleteStatus"], "NONE");
        assert!(!groups.to_string().contains("secret"));

        // Named SCORE preemption parks the lower-score job within the same route.
        let p2 = policy("Show.S01E01.1080p", "tvdb:1:1", 20);
        let id2 = engine
            .queue_command(
                Nzbget,
                UsenetQueueCommand::Append {
                    bytes: nzb2,
                    category: "tv".into(),
                    paused: true,
                    marker: None,
                    verified_handoff: false,
                    duplicate: Some(p2),
                },
                &scope,
            )
            .await
            .unwrap()["result"]
            .as_i64()
            .unwrap() as i32;
        assert!(id2 > id1);

        let groups = engine
            .queue_command(Nzbget, list(false), &scope)
            .await
            .unwrap();
        assert_eq!(groups["result"].as_array().unwrap().len(), 1);
        assert_eq!(groups["result"][0]["NZBID"], id2);

        let history = engine
            .queue_command(Nzbget, list(true), &scope)
            .await
            .unwrap();
        assert_eq!(history["result"].as_array().unwrap().len(), 1);
        assert_eq!(history["result"][0]["NZBID"], id1);
        assert_eq!(history["result"][0]["Status"], "DELETED/DUPE");
        assert_eq!(history["result"][0]["DeleteStatus"], "DUPE");

        // History mutations stay denied for exports.
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    UsenetQueueCommand::History {
                        id: id1,
                        action: UsenetHistoryAction::Mark(UsenetHistoryMark::Bad),
                    },
                    &scope,
                )
                .await
                .unwrap()["result"],
            false
        );

        // Non-export duplicate admission must not cross routes or preempt export jobs.
        let mut non_export = scope.clone();
        non_export.nzbget_export = None;
        web.write().await.usenet_compat = non_export.clone();
        // Stale ordinary export uploads are rejected cleanly; other stale commands still error.
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    UsenetQueueCommand::Append {
                        bytes: nzb3.clone(),
                        category: "tv".into(),
                        paused: true,
                        marker: None,
                        verified_handoff: false,
                        duplicate: Some(policy("Show.S01E01.STALE", "tvdb:1:1", 40)),
                    },
                    &scope,
                )
                .await
                .unwrap()["result"],
            0
        );
        assert!(engine
            .queue_command(
                Nzbget,
                UsenetQueueCommand::Append {
                    bytes: nzb3.clone(),
                    category: "tv".into(),
                    paused: true,
                    marker: None,
                    verified_handoff: false,
                    duplicate: None,
                },
                &scope,
            )
            .await
            .is_err());
        assert!(engine
            .queue_command(Nzbget, list(false), &scope)
            .await
            .is_err());
        let id3 = engine
            .queue_command(
                Nzbget,
                UsenetQueueCommand::Append {
                    bytes: nzb3,
                    category: "tv".into(),
                    paused: true,
                    marker: None,
                    verified_handoff: false,
                    duplicate: Some(policy("Show.S01E01.2160p", "tvdb:1:1", 30)),
                },
                &non_export,
            )
            .await
            .unwrap()["result"]
            .as_i64()
            .unwrap() as i32;
        assert!(id3 > id2);
        let non_export_groups = engine
            .queue_command(Nzbget, list(false), &non_export)
            .await
            .unwrap();
        assert_eq!(non_export_groups["result"].as_array().unwrap().len(), 2);
        let revoked_row = non_export_groups["result"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["NZBID"] == id2)
            .unwrap();
        assert!(revoked_row["NZBName"]
            .as_str()
            .unwrap()
            .starts_with("monarr_"));
        assert!(revoked_row.get("DupeKey").is_none());
    }

    #[test]
    fn compat_projects_utc_quotas_pause_safe_schedule_rss_and_sorting_previews() {
        use chrono::TimeZone;

        let now = chrono::Utc
            .with_ymd_and_hms(2026, 12, 13, 21, 30, 0)
            .unwrap();
        let limit = crate::nntp::MAX_BODY_WIRE_BYTES * 2;
        let ledger = ProviderQuotaLedger::new(vec![ProviderQuotaPolicy {
            provider_name: "eu-main".into(),
            window: QuotaWindow::Daily,
            limit_bytes: limit,
        }])
        .unwrap();
        assert!(ledger.try_charge("eu-main", 250, now));
        let q_json = project_provider_quota_status(&ledger.statuses(now), now);
        assert_eq!(q_json["providers"][0]["remaining_bytes"], limit - 250);
        assert_eq!(
            q_json["providers"][0]["reset_countdown_secs"],
            2 * 3600 + 1800
        );
        assert_eq!(
            q_json["providers"][0]["next_reset_at_utc"],
            "2026-12-14T00:00:00+00:00"
        );

        let mut sched = RecurringScheduleController::new(
            None,
            vec![RecurringScheduleRule {
                id: "morning-resume".into(),
                days: vec![ScheduleDay::Mon],
                hour_utc: 6,
                minute_utc: 0,
                action: ScheduleAction::Resume,
                enabled: true,
            }],
        )
        .unwrap();
        sched.set_manual_pause(true);
        let snap = sched.evaluate_at(now);
        let s_json = project_schedule_status(&snap);
        assert_eq!(s_json["pause_state"], "manual_paused");
        assert_eq!(s_json["pause_source"], "manual");
        assert_eq!(s_json["dispatch_allowed"], false);
        assert_eq!(
            s_json["next_transition_at_utc"],
            "2026-12-14T06:00:00+00:00"
        );

        let report = preview_rss_feed(
            &[RssFilterRule {
                name: "tv-1080p".into(),
                action: RssFilterAction::Accept,
                pattern: Some("1080p".into()),
                match_kind: RssMatchKind::Substring,
                case_sensitive: false,
                min_size_bytes: None,
                max_size_bytes: None,
                max_age_secs: None,
                categories: vec!["tv".into()],
                duplicate_key: None,
                duplicate_score: None,
                enabled: true,
            }],
            &[RssFeedItem {
                id: "item-1".into(),
                title: "Show.S01E01.1080p".into(),
                category: "tv".into(),
                size_bytes: Some(500),
                published_at_utc: Some(now),
                link: "https://example.invalid/1.nzb".into(),
            }],
            now,
            true,
        )
        .unwrap();
        let r_json = project_rss_preview(&report);
        assert_eq!(r_json["dry_run"], true);
        assert_eq!(r_json["accepted"], 1);

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sort = preview_sorting_path(
            &SortingRule {
                name: "tv".into(),
                kind: SortingCategoryKind::Series,
                template: "{title}/Season {season:02}/{title} - S{season:02}E{episode:02}.{ext}"
                    .into(),
                approved_root: root,
            },
            &SortingMetadata {
                kind: SortingCategoryKind::Series,
                title: "Show".into(),
                year: None,
                season: Some(1),
                episode: Some(2),
                episode_title: None,
                air_date: None,
                quality: None,
                extension: "mkv".into(),
            },
        )
        .unwrap();
        let p_json = project_sorting_preview(&sort);
        assert_eq!(p_json["safe"], true);
        assert_eq!(p_json["relative_path"], "Show/Season 01/Show - S01E02.mkv");
    }

    #[test]
    fn usn12_global_pause_reflected_in_nzbget_status_and_sabnzbd_queue() {
        let status_json = nzb_status(&[], true).unwrap();
        assert_eq!(status_json["result"]["DownloadPaused"], true);
        let status_active = nzb_status(&[], false).unwrap();
        assert_eq!(status_active["result"]["DownloadPaused"], false);

        let sab_paused = render(Sabnzbd, "queue", std::iter::empty(), 0, 10, true).unwrap();
        assert_eq!(sab_paused["queue"]["paused"], true);
        let sab_active = render(Sabnzbd, "queue", std::iter::empty(), 0, 10, false).unwrap();
        assert_eq!(sab_active["queue"]["paused"], false);
    }
}
