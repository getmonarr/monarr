//! Operator controls for one native Usenet queue job.
use crate::{active_caller_policy, McpServer};
use chrono::{DateTime, Utc};
use monarr_core::{
    MonarrError, Result, TransferBackendKind, TransferState, UsenetJobEdit,
    UsenetJobOperation as Op,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const EDIT: &str = "monarr_usenet_job_edit";
const ACTIONS: &[&str] = &["schedule", "pause", "resume"];

// An omitted or mistyped rate must not clear a cap. The same applies to
// turning a timed pause into an indefinite one or clearing a manual pause.
pub(super) fn validate_policy_edit(action: &str, args: &Value) -> Result<()> {
    let valid = match action {
        "speed_limit" => args
            .get("bytes_per_second")
            .is_some_and(|v| v.is_null() || v.as_u64().is_some_and(|n| n > 0)),
        "pause" => args
            .get("duration_secs")
            .is_none_or(|v| v.as_u64().is_some_and(|n| (1..=30 * 86_400).contains(&n))),
        "resume" => args.get("clear_manual").is_none_or(Value::is_boolean),
        "quotas_put" | "schedule_put" => args["body"].is_object(),
        _ => false,
    };
    if !valid {
        return Err(MonarrError::Parse(
            "invalid native Usenet policy options".into(),
        ));
    }
    Ok(())
}

pub(super) fn definitions() -> [Value; 3] {
    let instance = json!({"type":"string","enum":["usenet"]});
    let hash = json!({"type":"string","pattern":"^[a-fA-F0-9]{40}$"});
    let branch = |actions: &[&str], mut props: Value| {
        props["action"] = json!({"type":"string","enum":actions});
        let required = props.as_object().unwrap().keys().collect::<Vec<_>>();
        json!({"type":"object","additionalProperties":false,"properties":props,"required":required})
    };
    let operations = [
        branch(&["pause", "resume"], json!({})),
        branch(
            &["schedule"],
            json!({
                "priority":{"type":"integer","minimum":i32::MIN,"maximum":i32::MAX},
                "resume_at":{"type":["string","null"],"format":"date-time"}
            }),
        ),
    ];
    [
        json!({
            "name":"monarr_usenet_queue",
            "description":"List only native Usenet jobs in scope. Pass the instance_id and info_hash to monarr_usenet_job to inspect supported edits. No download paths or provider messages are returned.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "properties":{
                    "state":{"type":"string","enum":["queued","fetching_metadata","checking","downloading","seeding","paused","completed","error"]},
                    "offset":{"type":"integer","minimum":0},
                    "limit":{"type":"integer","minimum":1,"maximum":250,"default":50}
                }}
        }),
        json!({
            "name":"monarr_usenet_job",
            "description":"Inspect an owned native Usenet queue job. Use the returned generation, schedule, and allowed actions for edits.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["instance_id","info_hash"],
                "properties":{"instance_id":instance,"info_hash":hash}}
        }),
        json!({
            "name":EDIT,
            "description":"Edit one inspected native Usenet queue job. Echo its exact generation. Confirm the same arguments when prompted.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["instance_id","info_hash","generation","operation"],
                "properties":{"instance_id":instance,"info_hash":hash,
                    "generation":{"type":"string","format":"date-time"},
                    "operation":{"type":"object","oneOf":operations},
                    "confirm_token":{"type":"string","minLength":1}}}
        }),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueFilter {
    state: Option<TransferState>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    instance_id: String,
    info_hash: String,
}

// Deliberate allowlist. New raw upstream fields must never automatically
// become agent-visible, even when untrusted-data fencing is disabled.
#[derive(Deserialize, Serialize)]
struct View {
    instance_id: String,
    info_hash: String,
    generation: DateTime<Utc>,
    actions: Vec<String>,
    schedule: Schedule,
}

#[derive(Deserialize, Serialize)]
struct Schedule {
    info_hash: String,
    added_at: DateTime<Utc>,
    priority: i32,
    resume_at: Option<DateTime<Utc>>,
    eligible_at: Option<DateTime<Utc>>,
    space_blocked: bool,
    editable: bool,
    state: TransferState,
}

fn invalid() -> MonarrError {
    MonarrError::Parse("invalid native Usenet job reference or operation".into())
}

fn refused() -> MonarrError {
    MonarrError::Policy(
        "Usenet job or action unavailable. Inspect the original job before any further change"
            .into(),
    )
}

fn parse(args: &Value, write: bool) -> Result<(Target, Option<UsenetJobEdit>)> {
    let mut target = args.clone();
    let edit = if write {
        let object = target.as_object_mut().ok_or_else(invalid)?;
        if object.remove("confirm_token").is_some_and(|value| {
            value
                .as_str()
                .is_none_or(|s| s.trim().is_empty() || s.len() > 256)
        }) {
            return Err(invalid());
        }
        let operation = object.remove("operation").ok_or_else(invalid)?;
        let cmd: UsenetJobEdit = serde_json::from_value(json!({
            "generation":object.remove("generation"),
            "operation":operation
        }))
        .map_err(|_| invalid())?;
        // A tagged unit variant can deserialize while silently discarding
        // extra fields. Require the canonical operation with exactly its keys.
        let canonical_keys = match &cmd.operation {
            Op::Pause | Op::Resume => {
                serde_json::to_value(&cmd.operation).map_err(|_| invalid())? == operation
            }
            Op::Schedule { .. } => operation.as_object().is_some_and(|m| {
                m.len() == 3
                    && m.contains_key("action")
                    && m.contains_key("priority")
                    && m.contains_key("resume_at")
            }),
            _ => false,
        };
        if !canonical_keys || cmd.remote_id.is_some() {
            return Err(invalid());
        }
        Some(cmd)
    } else {
        None
    };
    let mut target: Target = serde_json::from_value(target).map_err(|_| invalid())?;
    if target.instance_id != "usenet"
        || target.info_hash.len() != 40
        || !target.info_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid());
    }
    target.info_hash.make_ascii_lowercase();
    Ok((target, edit))
}

impl View {
    fn permits(&self, cmd: &UsenetJobEdit, action: &str) -> bool {
        cmd.generation == self.generation
            && cmd.remote_id.is_none()
            && self.schedule.editable
            && self.actions.iter().any(|a| a == action)
            && match &cmd.operation {
                Op::Schedule { .. } => action == "schedule",
                Op::Pause => action == "pause",
                Op::Resume => action == "resume",
                _ => false,
            }
    }
}

impl McpServer {
    pub(super) async fn native_usenet_queue(&self, args: Value) -> Result<Value> {
        let page: QueueFilter = serde_json::from_value(args).map_err(|_| invalid())?;
        let limit = page.limit.unwrap_or(50);
        let offset = page.offset.unwrap_or(0);
        if !(1..=250).contains(&limit) {
            return Err(invalid());
        }
        let caller = active_caller_policy();
        let mut jobs = self.control.list_transfers().await?;
        jobs.retain(|job| {
            job.backend == TransferBackendKind::Usenet
                && job.instance_id == "usenet"
                && page.state.is_none_or(|s| s == job.state)
                && caller
                    .as_ref()
                    .is_none_or(|p| p.is_download_path_allowed(&job.save_path))
        });
        jobs.sort_unstable_by(|a, b| (a.added_at, &a.info_hash).cmp(&(b.added_at, &b.info_hash)));
        let total = jobs.len();
        let rows: Vec<_> = jobs.into_iter().skip(offset).take(limit).map(|job| json!({
            "instance_id":job.instance_id, "info_hash":job.info_hash, "generation":job.added_at,
            "state":job.state, "total_bytes":job.total_bytes, "downloaded_bytes":job.downloaded_bytes,
            "files_count":job.files.len(), "completed_at":job.completed_at
        })).collect();
        Ok(self
            .fence_payload_live(json!({
                "total":total, "offset":offset, "limit":limit, "count":rows.len(), "jobs":rows
            }))
            .await)
    }

    async fn queue_view(&self, target: &Target, edit: Option<UsenetJobEdit>) -> Result<View> {
        let result = self
            .control
            .usenet_job(&target.instance_id, &target.info_hash, edit)
            .await
            .map_err(|e| match e {
                MonarrError::ModuleDisabled(_)
                | MonarrError::ModuleNotCompiled(_)
                | MonarrError::ModuleUnavailable(_) => e,
                _ => refused(),
            })?;
        let mut view: View = serde_json::from_value(result).map_err(|_| refused())?;
        if view.info_hash != target.info_hash
            || view.instance_id != "usenet"
            || view.schedule.info_hash != target.info_hash
            || view.schedule.added_at != view.generation
        {
            return Err(refused());
        }
        view.actions.retain(|a| ACTIONS.contains(&a.as_str()));
        if !view.schedule.editable {
            view.actions.clear();
        }
        Ok(view)
    }

    pub(super) async fn native_usenet_job(
        &self,
        name: &str,
        args: Value,
        write: bool,
    ) -> Result<Value> {
        if write {
            self.check_read_only(name, "usenet_job_edit").await?;
        }
        let (target, edit) = parse(&args, write)?;
        let caller = active_caller_policy();
        let mut view = self.queue_view(&target, None).await?;
        if let Some(policy) = &caller {
            if !policy.allowed_download_roots.is_empty() {
                let transfers = self.control.list_transfers().await.map_err(|_| refused())?;
                let mut matches = transfers.iter().filter(|t| {
                    t.backend == TransferBackendKind::Usenet
                        && t.instance_id == target.instance_id
                        && t.info_hash == target.info_hash
                        && t.added_at == view.generation
                });
                let job = matches.next().ok_or_else(refused)?;
                if matches.next().is_some() || !policy.is_download_path_allowed(&job.save_path) {
                    return Err(refused());
                }
            }
            if !policy.allow_destructive || !policy.permits_tool(EDIT) {
                view.actions.clear();
            }
        }
        if self.effective_cfg().await.read_only {
            view.actions.clear();
        }
        if let Some(cmd) = edit {
            let action = args["operation"]["action"].as_str().ok_or_else(invalid)?;
            if !view.permits(&cmd, action) {
                self.audit(
                    name,
                    action,
                    false,
                    false,
                    "denied",
                    "job or action unavailable",
                )
                .await;
                return Err(refused());
            }
            // Domain-separated SHA-256 fingerprint. No supplied token or raw
            // upstream error enters the audit log.
            let owner = caller.as_ref().map(|p| (&p.actor_id, &p.token_id));
            let input = serde_json::to_vec(&(owner, &target.instance_id, &target.info_hash, &cmd))
                .map_err(|_| invalid())?;
            let digest = monarr_core::usenet_job_id("mcp-operator", &input);
            let desc = format!("usenet_job/{action}/{digest}");
            if let Some(preview) = self
                .enforce_confirm_or_preview(
                    name,
                    &desc,
                    &args,
                    "Confirm this exact operation on the inspected native Usenet job.",
                )
                .await?
            {
                return Ok(preview);
            }
            self.check_read_only(name, &desc).await?;
            let result = self
                .queue_view(&target, Some(cmd))
                .await
                .and_then(|updated| {
                    if updated.generation == view.generation {
                        Ok(updated)
                    } else {
                        Err(refused())
                    }
                });
            self.audit(
                name,
                &desc,
                false,
                true,
                if result.is_ok() { "ok" } else { "unconfirmed" },
                action,
            )
            .await;
            view = result?;
        }
        Ok(self.fence_payload_live(json!(view)).await)
    }
}
