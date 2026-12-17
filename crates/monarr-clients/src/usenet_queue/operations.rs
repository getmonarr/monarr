//! Version-scoped, non-destructive operations on owned downloader jobs.
//! A transport acknowledgement cannot confirm a queue mutation.
use super::{Job, Observation, UsenetQueueBackend};
use monarr_core::{
    config::UsenetQueueDriver::{Nzbget, Sabnzbd},
    MonarrError, QueueEdge, Result, TransferAction, TransferState, UsenetJobEdit,
    UsenetJobOperation as Op,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Debug, Serialize)]
struct Member {
    id: String,
    paused: Option<bool>,
}

pub(super) fn refused() -> MonarrError {
    MonarrError::Policy("external queue operation is unsupported or its owner changed".into())
}

pub(super) fn unconfirmed() -> MonarrError {
    MonarrError::Policy(
        "external queue change unconfirmed, inspect the original job before retrying".into(),
    )
}

fn endpoint(position: QueueEdge, len: usize) -> Result<usize> {
    if len == 0 {
        return Err(refused());
    }
    Ok(match position {
        QueueEdge::Top => 0,
        QueueEdge::Bottom => len - 1,
    })
}

struct Snapshot {
    row: Observation,
    position: usize,
    priorities: Vec<Option<i32>>,
    members: Vec<Member>,
}

impl Snapshot {
    fn confirmed(&self, op: &Op) -> bool {
        match op {
            Op::Pause => self.row.state == TransferState::Paused,
            Op::Resume => matches!(
                self.row.state,
                TransferState::Downloading | TransferState::Queued
            ),
            Op::Category { value } => self.row.category == *value,
            Op::Priority { value } => self.row.priority == Some(*value),
            Op::Move { position } => {
                endpoint(*position, self.priorities.len()).ok() == Some(self.position)
            }
            Op::MoveFile { file_id, position } => endpoint(*position, self.members.len())
                .ok()
                .and_then(|n| self.members.get(n))
                .is_some_and(|member| member.id == *file_id),
            Op::PauseFile { file_id } | Op::ResumeFile { file_id } => self
                .members
                .iter()
                .find(|m| m.id == *file_id)
                .is_some_and(|m| m.paused == Some(matches!(op, Op::PauseFile { .. }))),
            Op::Schedule { .. } | Op::RetryProcessing => false,
        }
    }
}

fn file_target(op: &Op) -> Option<&str> {
    match op {
        Op::MoveFile { file_id, .. } | Op::PauseFile { file_id } | Op::ResumeFile { file_id } => {
            Some(file_id)
        }
        _ => None,
    }
}

impl UsenetQueueBackend {
    async fn members(&self, id: &str) -> Result<Vec<Member>> {
        let data = match self.cfg.driver {
            Sabnzbd => self.sab("get_files", &[("value", id)]).await?["files"].take(),
            Nzbget => {
                let n = id.parse::<i32>().map_err(|_| refused())?;
                self.rpc("listfiles", json!([0, 0, n])).await?
            }
        };
        let rows = data
            .as_array()
            .filter(|r| r.len() <= 10_000)
            .ok_or_else(refused)?;
        let mut seen = HashSet::new();
        let mut members = Vec::new();
        for r in rows {
            let (key, paused) = match self.cfg.driver {
                Sabnzbd => {
                    match r["status"].as_str() {
                        Some("finished") => continue,
                        Some("active" | "queued") => {}
                        _ => return Err(refused()),
                    }
                    let key = r["nzf_id"]
                        .as_str()
                        .filter(|k| super::protocol::valid_id(k))
                        .ok_or_else(refused)?;
                    (key.to_owned(), None)
                }
                Nzbget => {
                    if r["NZBID"].as_u64().is_none_or(|n| n.to_string() != id) {
                        return Err(refused());
                    }
                    let key = r["ID"]
                        .as_u64()
                        .filter(|n| (1..=i32::MAX as u64).contains(n))
                        .ok_or_else(refused)?;
                    (
                        key.to_string(),
                        Some(r["Paused"].as_bool().ok_or_else(refused)?),
                    )
                }
            };
            if !seen.insert(key.clone()) {
                return Err(refused());
            }
            members.push(Member { id: key, paused });
        }
        Ok(members)
    }

    async fn queue_snapshot(&self, job: &Job, files: bool) -> Result<Snapshot> {
        let rows = self.observations(&[]).await?;
        let row = Observation::unique_identity(&rows, job)
            .filter(|row| {
                !row.in_history
                    && matches!(
                        row.state,
                        TransferState::Paused | TransferState::Queued | TransferState::Downloading
                    )
            })
            .ok_or_else(refused)?;
        if !self.allowed_category(&row.category)
            || (row.category != job.info.category.as_deref().unwrap_or_default()
                && Some(&row.category) != job.pending_category.as_ref())
        {
            return Err(refused());
        }
        let mut priorities = Vec::new();
        let mut position = None;
        for q in rows.iter().filter(|q| !q.in_history) {
            if q.id == row.id {
                position = Some(priorities.len());
            }
            priorities.push(q.priority);
        }
        let position = position.ok_or_else(refused)?;
        let members = if files {
            self.members(&row.id).await?
        } else {
            Vec::new()
        };
        Ok(Snapshot {
            row: row.clone(),
            position,
            priorities,
            members,
        })
    }

    async fn send_edit(&self, op: &Op, snapshot: &Snapshot) -> Result<()> {
        let id = snapshot.row.id.as_str();
        match op {
            Op::Pause => return self.toggle(id, TransferAction::Pause).await,
            Op::Resume => return self.toggle(id, TransferAction::Resume).await,
            _ => {}
        }
        match self.cfg.driver {
            Sabnzbd => match op {
                Op::Priority { value } => {
                    self.sab(
                        "queue",
                        &[
                            ("name", "priority"),
                            ("value", id),
                            ("value2", &value.to_string()),
                        ],
                    )
                    .await?;
                }
                Op::Category { value } => {
                    self.sab("change_cat", &[("value", id), ("value2", value)])
                        .await?;
                }
                Op::Move { position } => {
                    let target = endpoint(*position, snapshot.priorities.len())?;
                    self.sab("switch", &[("value", id), ("value2", &target.to_string())])
                        .await?;
                }
                Op::MoveFile { file_id, position } => {
                    let edge = if *position == QueueEdge::Top {
                        "top"
                    } else {
                        "bottom"
                    };
                    self.sab(
                        "move_nzf_bulk",
                        &[("name", edge), ("value", id), ("nzf_ids", file_id)],
                    )
                    .await?;
                }
                _ => return Err(refused()),
            },
            Nzbget => {
                let (verb, param) = match op {
                    Op::Priority { value } => ("GroupSetPriority", value.to_string()),
                    Op::Category { value } => ("GroupSetCategory", value.clone()),
                    Op::Move {
                        position: QueueEdge::Top,
                    } => ("GroupMoveTop", String::new()),
                    Op::Move {
                        position: QueueEdge::Bottom,
                    } => ("GroupMoveBottom", String::new()),
                    Op::MoveFile {
                        position: QueueEdge::Top,
                        ..
                    } => ("FileMoveTop", String::new()),
                    Op::MoveFile {
                        position: QueueEdge::Bottom,
                        ..
                    } => ("FileMoveBottom", String::new()),
                    Op::PauseFile { .. } => ("FilePause", String::new()),
                    Op::ResumeFile { .. } => ("FileResume", String::new()),
                    _ => return Err(refused()),
                };
                let n = file_target(op)
                    .unwrap_or(id)
                    .parse::<i32>()
                    .map_err(|_| refused())?;
                if self.rpc("editqueue", json!([verb, param, [n]])).await? != true {
                    return Err(unconfirmed());
                }
            }
        }
        Ok(())
    }

    /// No free-form RPC forwarding. The client must use the generation and
    /// remote ID from its own inspection, even for idempotent changes.
    pub async fn queue_job(&self, hash: &str, edit: Option<UsenetJobEdit>) -> Result<Value> {
        let _lock = self.operations.lock().await;
        let mut job = self
            .jobs()
            .await?
            .into_iter()
            .find(|j| j.info.info_hash == hash)
            .ok_or_else(|| MonarrError::NotFound("owned external job not found".into()))?;
        if job.info.state == TransferState::Completed
            || job.processing_claimed()
            || job.remote_id.is_none()
            || self.cfg.verified_handoff
            || job.native_hash.is_some()
            || !self.allowed_category(job.info.category.as_deref().unwrap_or_default())
        {
            return Err(refused());
        }
        if let Some(cmd) = &edit {
            self.require_write()?;
            if cmd.generation != job.info.added_at || cmd.remote_id != job.remote_id {
                return Err(refused());
            }
            if matches!(cmd.operation, Op::RetryProcessing)
                != (job.info.state == TransferState::Error)
            {
                return Err(refused());
            }
            match &cmd.operation {
                Op::Schedule { .. } => return Err(refused()),
                Op::Category { value } => {
                    // A category may control path, user scripts and import scope.
                    // Only an unbound job can be reassigned within an explicit
                    // allowlist on this same configured destination mapping.
                    let old = job.info.category.as_deref().unwrap_or_default();
                    if old.is_empty()
                        || value.trim().is_empty()
                        || self.cfg.categories.is_empty()
                        || !self.allowed_category(value)
                        || !self
                            .db
                            .find_transfer_bindings_by_hash(hash)
                            .await?
                            .is_empty()
                        || job
                            .pending_category
                            .as_ref()
                            .is_some_and(|pending| pending != value && value != old)
                    {
                        return Err(refused());
                    }
                }
                _ if job.pending_category.is_some() => return Err(unconfirmed()),
                Op::Priority { value }
                    if match self.cfg.driver {
                        Sabnzbd => !(-1..=2).contains(value),
                        Nzbget => !(-100..=100).contains(value),
                    } =>
                {
                    return Err(refused())
                }
                Op::PauseFile { .. } | Op::ResumeFile { .. } if self.cfg.driver == Sabnzbd => {
                    return Err(refused())
                }
                _ => {}
            }
        }
        if job.info.state == TransferState::Error {
            return self.failed_job(job, edit.is_some()).await;
        }
        let version = self.version().await?;
        let supported = match self.cfg.driver {
            Sabnzbd => version == "5.1.3",
            Nzbget => version == "26.3",
        };
        if !supported && edit.is_some() {
            return Err(refused());
        }
        let files = supported
            && edit
                .as_ref()
                .is_none_or(|edit| file_target(&edit.operation).is_some());
        let mut snapshot = self.queue_snapshot(&job, files).await?;
        // SAB 5.1.3 can resume an individually paused job on priority
        // change. Changing category also applies that category's priority.
        // Do not try to compensate with a second, racy pause afterwards.
        let paused_sab = self.cfg.driver == Sabnzbd && snapshot.row.state == TransferState::Paused;
        if let Some(command) = edit {
            let op = command.operation;
            if matches!(op, Op::Priority { .. }) && snapshot.row.priority.is_none() {
                return Err(refused());
            }
            if file_target(&op).is_some_and(|file| !snapshot.members.iter().any(|m| m.id == file)) {
                return Err(refused());
            }
            if let (Sabnzbd, Op::Move { position }) = (self.cfg.driver, &op) {
                // SAB adopts the destination priority on a switch.
                let target = endpoint(*position, snapshot.priorities.len())?;
                if snapshot.row.priority.is_none()
                    || snapshot.priorities[target] != snapshot.row.priority
                {
                    return Err(refused());
                }
            }
            if !snapshot.confirmed(&op) {
                if paused_sab && matches!(op, Op::Priority { .. } | Op::Category { .. }) {
                    return Err(MonarrError::Policy(
                        "changing priority or category can resume a paused SABnzbd job".into(),
                    ));
                }
                // Never reissue an ambiguous category move. The operator can
                // acknowledge the category observed after a delayed change.
                if job.pending_category.is_some() {
                    return Err(unconfirmed());
                }
                if let Op::Category { value } = &op {
                    job.pending_category = Some(value.clone());
                    if job.submitted_category.is_none() {
                        job.submitted_category = job.info.category.clone();
                    }
                    job.hold("category change pending verification");
                    self.save(&job).await?;
                }
                self.require_write()?;
                let result = self.send_edit(&op, &snapshot).await;
                let fresh = self.queue_snapshot(&job, files).await;
                match fresh {
                    Ok(after)
                        if after.confirmed(&op)
                            && (!paused_sab
                                || matches!(op, Op::Resume)
                                || after.row.state == TransferState::Paused)
                            && (!matches!(op, Op::Move { .. })
                                || after.row.priority == snapshot.row.priority) =>
                    {
                        snapshot = after
                    }
                    _ => {
                        job.hold("queue change unconfirmed, inspect the original job");
                        self.save(&job).await?;
                        result?;
                        return Err(unconfirmed());
                    }
                }
            }
            if let Op::Category { value } = &op {
                job.info.category = Some(value.clone());
                job.pending_category = None;
            }
            self.observe(&mut job, &snapshot.row).await;
            self.save(&job).await?;
        }
        let paused_sab = self.cfg.driver == Sabnzbd && snapshot.row.state == TransferState::Paused;
        let mut actions = Vec::new();
        if supported
            && !self.cfg.read_only
            && !self.auth_blocked.load(std::sync::atomic::Ordering::Acquire)
        {
            if job.pending_category.is_none() {
                actions.extend(["pause", "resume", "move", "move_file"]);
                if !paused_sab && snapshot.row.priority.is_some() {
                    actions.push("priority");
                }
                if self.cfg.driver == Nzbget {
                    actions.extend(["pause_file", "resume_file"]);
                }
            }
            if !paused_sab
                && !self.cfg.categories.is_empty()
                && job.info.category.as_ref().is_some_and(|s| !s.is_empty())
                && self
                    .db
                    .find_transfer_bindings_by_hash(hash)
                    .await?
                    .is_empty()
            {
                actions.push("category");
            }
        }
        Ok(
            json!({"instance_id":self.cfg.id,"driver":self.cfg.driver,"version":version,
            "info_hash":hash,"generation":job.info.added_at,"remote_id":job.remote_id,
            "category":snapshot.row.category,"pending_category":job.pending_category,
            "client_state":snapshot.row.status,"state_reason":snapshot.row.reason,
            "state":snapshot.row.state, "priority":snapshot.row.priority,
            "position":snapshot.position,"files":files.then_some(snapshot.members),"actions":actions}),
        )
    }
}
