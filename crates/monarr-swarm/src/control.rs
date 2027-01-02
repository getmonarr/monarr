//! Shared operator surface. Identity and privileges come from verified local state,
//! never from HTTP, MCP or CLI request fields.
use crate::{
    flagging::{SubmitFlagInput, SwarmFlaggingService},
    ingest::{self, SwarmIngestPolicy},
    requests::{CreateRequestInput, SwarmRequestService},
    MonarrSwarmBackend, SwarmDb, SwarmModule,
};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use monarr_swarm_crypto::SwarmSigningKey;
use monarr_swarm_econ::{flagging::FlagEvidence, Rank};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

mod billing;
#[cfg(test)]
mod capmail_tests;
mod membership;
pub mod renewal;
use membership::Member;

/// Closed set of legacy CLI reads. Only the embedded Monarr owner serves
/// these projections. A standalone reader grant cannot request them.
#[derive(Clone, Debug, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum EmbeddedRead {
    Status,
    Standing,
    Tree,
    Search { query: String, limit: usize },
    Requests,
    Flags,
    IngestPolicy,
    Diagnostics,
}

fn policy(msg: &str) -> MonarrError {
    MonarrError::Policy(msg.into())
}
fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}
fn required<'a>(body: &'a Value, field: &str) -> Result<&'a str> {
    body[field]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse(format!("{field} required")))
}

fn dry_run(body: &Value) -> Result<bool> {
    match body.get("dry_run") {
        None => Ok(true),
        Some(Value::Bool(v)) => Ok(*v),
        _ => Err(policy("dry_run must be boolean")),
    }
}
fn sql_rows(conn: &rusqlite::Connection, query: &str, now: i64) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(query).map_err(db_err)?;
    let rows = stmt
        .query_map([now], |row| row.get::<_, String>(0))
        .map_err(db_err)?;
    rows.map(|r| {
        serde_json::from_str(&r.map_err(db_err)?).map_err(|_| policy("invalid persisted row"))
    })
    .collect()
}

#[derive(Deserialize, Default, PartialEq)]
struct PolicyUpdate {
    allow_qbittorrent: Option<bool>,
    auto_publish_enabled: Option<bool>,
    auto_cross_seed_enabled: Option<bool>,
    auto_backfill_enabled: Option<bool>,
    max_auto_publishes_per_hour: Option<u32>,
    require_probe_ok: Option<bool>,
    min_height_px: Option<u32>,
}

struct PolicyEdit {
    patch: PolicyUpdate,
    authorizer: String,
    // Only exclusive local commands can edit without a two-phase review.
    review: Option<(Uuid, String)>,
}

// Stored atomically with the rules in the owner's existing private row.
// Older profiles contain just the flattened rules. Do not infer a reviewer
// from the first operator who reads, freezes or resumes such a profile.
#[derive(Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyApproval {
    revision: Uuid,
    authorizer: String,
    approved_at: i64,
}

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
struct StoredPolicy {
    #[serde(flatten)]
    rules: SwarmIngestPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval: Option<PolicyApproval>,
    // Changing a limit does not make the editor the person who enabled
    // recurring scans. Keep the two approvals separate while enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schedule: Option<PolicyApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    freeze_revision: Option<Uuid>,
}

impl StoredPolicy {
    // Include the complete starting policy even on legacy profiles that
    // have no persisted revision. Never expose the approvers to the host.
    fn review_id(&self, generation: Uuid, frozen: bool) -> Result<String> {
        let bytes = serde_json::to_vec(&(generation, frozen, self))
            .map_err(|_| policy("invalid stored ingest policy"))?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }
}

/// Private snapshot carried by one embedded library scan. Its equality
/// includes the approving principal and both revisions. Deliberately no
/// Debug or Serialize implementation on the object passed to the host.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct BackfillPolicy(StoredPolicy);

impl BackfillPolicy {
    pub fn rules(&self) -> &SwarmIngestPolicy {
        &self.0.rules
    }

    pub fn revision(&self) -> Option<Uuid> {
        self.0.approval.as_ref().map(|approval| approval.revision)
    }

    pub fn schedule_id(&self) -> Option<Uuid> {
        self.0.schedule.as_ref().map(|approval| approval.revision)
    }
}

impl SwarmDb {
    async fn controls(
        &self,
        update: Option<PolicyEdit>,
        cryo: Option<bool>,
        dry: bool,
    ) -> Result<(bool, StoredPolicy)> {
        self.call_conn(move |conn| {
            let (active, raw): (bool, Option<String>) = conn
                .query_row(
                    "SELECT cryo,policy_json FROM swarm_controls WHERE singleton=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)?;
            let mut stored: StoredPolicy = raw
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| policy("invalid stored ingest policy"))?
                .unwrap_or_default();
            let write = update.is_some() || cryo.is_some();
            if let Some(PolicyEdit { patch, authorizer, review }) = update {
                // Check in the same serialized database call as the patch.
                // A check before queuing it would leave a second race.
                if let Some((generation, expected)) = review {
                    if stored.review_id(generation, active)? != expected {
                        return Err(policy("Mycelium sharing policy changed. Review it again."));
                    }
                }
                let p = &mut stored.rules;
                if let Some(allow) = patch.allow_qbittorrent {
                    p.allowed_source_backends
                        .retain(|b| !b.eq_ignore_ascii_case("qbittorrent"));
                    if allow {
                        p.allowed_source_backends.push("qbittorrent".into());
                    }
                }
                if let Some(v) = patch.auto_publish_enabled {
                    p.auto_publish_enabled = v;
                }
                if let Some(v) = patch.auto_cross_seed_enabled {
                    p.auto_cross_seed_enabled = v;
                }
                if let Some(v) = patch.auto_backfill_enabled {
                    p.auto_backfill_enabled = v;
                }
                let supported = p.auto_cross_seed_enabled
                    && p.allowed_source_backends.iter().any(|b| b == "qbittorrent");
                if !supported && patch.auto_backfill_enabled == Some(true) {
                    return Err(policy("Automatic backfill requires matching files and eligible qBittorrent imports"));
                }
                p.auto_backfill_enabled &= supported;
                if let Some(v) = patch.min_height_px {
                    p.min_height_px = (v > 0).then_some(v);
                }
                if let Some(v) = patch.require_probe_ok {
                    p.require_probe_ok = v;
                }
                if let Some(v) = patch.max_auto_publishes_per_hour {
                    p.max_auto_publishes_per_hour = v.min(ingest::HARD_MAX_AUTO_PUBLISHES_PER_HOUR);
                }
                if !dry {
                    let approval = PolicyApproval {
                        revision: Uuid::new_v4(),
                        authorizer,
                        approved_at: Utc::now().timestamp(),
                    };
                    if !p.auto_backfill_enabled {
                        stored.schedule = None;
                    } else if stored.schedule.is_none() && patch.auto_backfill_enabled == Some(true) {
                        stored.schedule = Some(approval.clone());
                    }
                    stored.approval = Some(approval);
                }
            }
            if write && !dry {
                if cryo.is_some_and(|next| next != active) {
                    stored.freeze_revision = Some(Uuid::new_v4());
                }
                let val = serde_json::to_string(&stored).map_err(|_| policy("invalid ingest policy"))?;
                let saved = conn.execute(
                    "UPDATE swarm_controls SET cryo=?1, policy_json=?2
                     WHERE singleton=1 AND cryo=?3 AND policy_json IS ?4",
                    params![cryo.unwrap_or(active), val, active, raw],
                )
                .map_err(db_err)?;
                if saved != 1 {
                    return Err(policy("Mycelium sharing policy changed. Review it again."));
                }
            }
            Ok((cryo.unwrap_or(active), stored))
        })
        .await
    }

    /// Re-read the pinned membership and require the precise committed pair.
    /// A valid but superseded token, or an epoch row without its key, cannot
    /// authorize a connection. Crypto verification is repeated at transport swap.
    pub(crate) async fn check_live_authority(
        &self,
        lease: &monarr_swarm_crypto::certs::SwarmStandingLease,
        raw: &str,
        psk: &[u8; 32],
        roster: &[monarr_swarm_crypto::certs::SwarmSupernodeCert],
    ) -> Result<(i64, bool)> {
        let member = self
            .member()
            .await?
            .ok_or_else(|| policy("no membership"))?;
        let now = Utc::now();
        let day = now.timestamp().div_euclid(86400);
        if !member.active
            || member.cryo
            || member.roster() != roster
            || member.lease_id != Some(lease.lease_id)
            || member.swarm != lease.swarm_id_hex
            || lease.operational_epoch_day != day as u64
            || lease.issued_at > now
            || lease.expires_at <= now
            || psk == &[0u8; 32]
        {
            return Err(policy("membership is inactive or mismatched"));
        }
        let generation = self
            .sync_profile_governance(&member.swarm, None, now)
            .await?
            .and_then(|n| i64::try_from(n).ok())
            .ok_or_else(|| policy("missing governance"))?;
        let head = self
            .renewal_head(&member.swarm, generation, roster, now)
            .await?;
        if head
            .as_ref()
            .is_some_and(|h| lease.issued_at < h.effective_at())
        {
            return Err(policy("lease predates governance"));
        }
        let governance_digest = head.map(|h| h.digest());
        let fingerprint = blake3::hash(raw.as_bytes()).to_hex().to_string();
        let key = blake3::hash(psk).to_hex().to_string();
        let rev = lease.operational_epoch_rev;
        let id = lease.lease_id.to_string();
        // Distinguish a verified key binding from the revision-zero legacy
        // exception in the same read that authorizes the exact live pair.
        let bound = self.call_conn(move |c| c.query_row(
            "SELECT json_type(l.capabilities_json,'$.renewal') IS NOT NULL
               FROM swarm_standing_leases l, swarm_operational_epochs e,
                    swarm_identity i, swarm_controls c
              WHERE i.member_id = l.member_id AND l.lease_id=?1 AND l.raw_token=?2
                AND l.revoked_at IS NULL AND l.standing='ACTIVE' AND c.cryo=0
                AND unixepoch(l.issued_at)<=unixepoch() AND unixepoch(l.expires_at)>unixepoch()
                AND e.epoch_day=?3 AND e.psk_vault_ref='swarm.epoch_psk'
                AND unixepoch(e.starts_at)<=unixepoch() AND unixepoch(e.expires_at)>unixepoch()
                AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN
                    (i.member_id,i.node_pubkey_b64,i.sponsor_cert_id,i.cluster_supernode_id,l.lease_id)
                    OR target_id IN (SELECT json_extract(value,'$.cert_id') FROM json_each(
                    (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1))
                    UNION SELECT json_extract(value,'$.ed25519_pubkey_b64') FROM json_each(
                    (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1))))
                AND (SELECT MAX(epoch_num) FROM swarm_governance_epochs)=?6
                AND ((json_extract(l.capabilities_json,'$.renewal.day')=?3
                  AND json_extract(l.capabilities_json,'$.renewal.governance_digest') IS ?7
                  AND json_extract(l.capabilities_json,'$.renewal.rev')=?4
                  AND json_extract(l.capabilities_json,'$.renewal.key_digest')=?5)
                  OR (?4=0 AND NOT EXISTS(SELECT 1 FROM swarm_standing_leases
                    WHERE json_type(capabilities_json,'$.renewal') IS NOT NULL)))",
            params![id,fingerprint,day,rev,key,generation,governance_digest], |r| r.get::<_,bool>(0)).optional().map_err(db_err)).await?
            .ok_or_else(|| policy("lease or operational key is not current"))?;
        Ok((generation, bound))
    }

    async fn standing(&self, now: i64) -> Result<Value> {
        self.call_conn(move |conn|{
            let raw:String=conn.query_row(
                "SELECT json_object(
                'member_id',i.member_id,
                'lease_ttl_secs',(SELECT max(0,unixepoch(expires_at)-?1) FROM swarm_standing_leases l WHERE member_id=i.member_id AND revoked_at IS NULL AND unixepoch(issued_at)<=?1 AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN(i.member_id,i.cluster_supernode_id,l.lease_id)) ORDER BY julianday(issued_at) DESC LIMIT 1),
                'lease_standing',(SELECT CASE WHEN unixepoch(expires_at) > ?1 THEN standing ELSE 'EXPIRED' END FROM swarm_standing_leases l WHERE member_id=i.member_id AND revoked_at IS NULL AND unixepoch(issued_at)<=?1 AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN(i.member_id,i.cluster_supernode_id,l.lease_id)) ORDER BY julianday(issued_at) DESC LIMIT 1),
                'psk_ttl_secs',(SELECT max(0,unixepoch(expires_at)-?1) FROM swarm_operational_epochs WHERE unixepoch(starts_at)<=?1 ORDER BY epoch_day DESC LIMIT 1),
                'pos_wake_margin_ms',(SELECT 15000-phase1_wake_ms FROM swarm_pos_journal WHERE seeder_id=i.member_id ORDER BY julianday(created_at) DESC LIMIT 1),
                'balance_mbp',(SELECT coalesce(sum(delta_mbp),0) FROM swarm_ledger_legs WHERE account_id='USER:'||i.member_id),
                'unpaid_clawback_debt_mbp',coalesce(m.unpaid_clawback_debt_mbp,0),
                'self_retract_count_90d',coalesce((SELECT sum(retract_count) FROM swarm_self_retracts sr WHERE sr.member_id=m.member_id AND sr.retracted_at>=?1-7776000),0),
                'auto_ingest_paused_reason',m.auto_ingest_paused_reason,
                'has_pending_voucher',json(CASE WHEN m.pending_voucher_nullifier IS NOT NULL THEN 'true' ELSE 'false' END),
            'activation_proof_claimed',coalesce(m.activation_proof_claimed,0))
                FROM swarm_controls c LEFT JOIN swarm_identity i ON i.singleton=c.singleton LEFT JOIN swarm_member_state m ON i.member_id=m.member_id", [now], |r|r.get(0)).map_err(db_err)?;
            let mut v:Value=serde_json::from_str(&raw).map_err(|_| policy("invalid standing"))?;
            v["activation_proof_claimed"]=json!(v["activation_proof_claimed"]==1);
            v["obligations"]=json!(sql_rows(conn,"SELECT json_object('info_hash_v1',info_hash_v1,'release_title',release_title,'status',status,'required_seed_secs',required_seed_secs,'verified_seed_secs',verified_seed_secs,'window_deadline_at',window_deadline_at,'remaining_secs',unixepoch(window_deadline_at)-?1,'last_pos_wake_ms',last_pos_wake_ms,'last_pos_burst_ms',last_pos_burst_ms) FROM swarm_obligations ORDER BY window_deadline_at LIMIT 500",now)?);
            Ok(v)
        }).await
    }

    async fn tree(&self, now: i64) -> Result<Value> {
        self.call_conn(move |conn|{
            let edges=sql_rows(conn,"WITH RECURSIVE frozen(cert_id) AS (
                SELECT target FROM swarm_invite_freezes WHERE expires_at>?1
                UNION SELECT t.cert_id FROM swarm_tree_edges t JOIN frozen p ON t.parent_id=p.cert_id)
                SELECT json_object('member_id',member_id,'parent_id',parent_id,'tree_depth',tree_depth,
                    'standing',standing,'bv_exclusion_until',bv_exclusion_until,
                'is_local',json(CASE WHEN member_id=(SELECT member_id FROM swarm_identity WHERE singleton=1) THEN 'true' ELSE 'false' END),
                'invites_frozen',json(CASE WHEN cert_id IN frozen THEN 'true' ELSE 'false' END))
                    FROM swarm_tree_edges ORDER BY tree_depth,member_id LIMIT 1000",now)?;
            let frozen=edges.iter().filter(|v|v["invites_frozen"]==true).count();
            Ok(json!({"max_depth":4,"summary":{"node_count":edges.len(),"frozen_count":frozen},"edges":edges}))
        }).await
    }
}

impl SwarmModule {
    // HTTP, MCP and the CLI all use this projection. An inactive bridge may
    // still have historical routing information in the local database.
    async fn public_capmail_status(&self, db: &SwarmDb) -> Result<Value> {
        if let Some(bridge) = self.capmail_bridge_if_open().await {
            let mut status = bridge.status_snapshot().await?.public_status();
            status["capmail_wire_version"] = json!(bridge.wire_version());
            Ok(status)
        } else {
            Ok(
                crate::capmail_bridge::load_capmail_status_from_db(db, false)
                    .await?
                    .public_status(),
            )
        }
    }

    // Keep the status read guard through the standing query. A pass cannot
    // publish and finish between these reads. Never wait for its mutex while
    // holding the guard, since the worker publishes under that mutex.
    async fn renewal_report(
        &self,
        backend: &MonarrSwarmBackend,
        status: &crate::live::RenewalStatus,
    ) -> (Value, bool, Option<&'static str>) {
        let mut report = json!(status);
        report["transport_epoch_day"] = Value::Null;
        report["transport_epoch_revision"] = Value::Null;
        report["transport_governance_generation"] = Value::Null;
        report["transport_key_bound"] = Value::Null;
        report["transport_lease_issued_at"] = Value::Null;
        report["transport_lease_expires_at"] = Value::Null;
        report["transport_issuer_activated"] = Value::Null;
        // The read guard prevents a pass finishing between the snapshot and
        // try_lock. Keep the worker mutex free during the read-only checks.
        let transport = backend.live_transport_arc();
        let version = match &transport {
            Some(t) if status.transport_ready => t.managed_transport_version().await,
            _ => None,
        };
        let Ok(_pass) = self.renewal_lock.try_lock() else {
            report["state"] = json!("renewing");
            report["governance_generation"] = Value::Null;
            report["transport_ready"] = json!(false);
            return (report, false, Some("Renewing membership"));
        };
        // Directly attached transports may have no renewal worker.
        if status.checked_at.is_none() {
            return (report, backend.has_live_transport(), None);
        }
        // An attached listener may be held or superseded between worker runs.
        if let Some(version) = version.filter(|v| {
            report["governance_generation"].as_u64() == Some(v.generation)
                && transport
                    .zip(backend.live_transport_arc())
                    .is_some_and(|(before, after)| std::sync::Arc::ptr_eq(&before, &after))
        }) {
            report["transport_epoch_day"] = json!(version.day);
            report["transport_epoch_revision"] = json!(version.revision);
            report["transport_governance_generation"] = json!(version.generation);
            report["transport_key_bound"] = json!(version.key_bound);
            report["transport_lease_issued_at"] = json!(version.issued_at);
            report["transport_lease_expires_at"] = json!(version.expires_at);
            report["transport_issuer_activated"] =
                json!(version.key_bound && status.last_issuer_lease == Some(version.lease_id));
            return (report, true, None);
        }
        report["transport_ready"] = json!(false);
        (report, false, Some("Peer credentials unavailable"))
    }

    async fn embedded_owner(&self) -> Result<std::sync::Arc<MonarrSwarmBackend>> {
        if !self.config().enabled {
            return Err(policy("Mycelium disabled"));
        }
        let state = self.state.read().await;
        let open = state
            .as_ref()
            .ok_or_else(|| policy("embedded Mycelium owner unavailable"))?;
        #[cfg(unix)]
        if self.paths().root_identity().ok() != Some(open.profile) {
            return Err(policy("embedded Mycelium profile changed"));
        }
        Ok(open.backend.clone())
    }

    /// The host binds this opaque value to a confirmation on both passes.
    /// Reading it never opens the profile or changes the policy.
    pub async fn ingest_policy_revision(&self) -> Result<String> {
        let backend = self.embedded_owner().await?;
        let (frozen, stored) = backend.swarm_db().controls(None, None, true).await?;
        stored.review_id(backend.control_generation, frozen)
    }

    pub async fn reviewed_ingest_policy(
        &self,
        body: Value,
        actor: &str,
        expected: &str,
    ) -> Result<Value> {
        let backend = self.embedded_owner().await?;
        let dry = dry_run(&body)?;
        backend
            .edit_ingest_policy(body, actor, dry, Some(expected))
            .await
    }

    /// Read from the running generation only. Opening a closed profile here
    /// would run recovery and could change transfer or repair state.
    pub async fn read_embedded(&self, read: EmbeddedRead) -> Result<Value> {
        let backend = self.embedded_owner().await?;
        let (action, body) = match read {
            EmbeddedRead::Status => ("status", json!({})),
            EmbeddedRead::Standing => ("standing", json!({})),
            EmbeddedRead::Tree => ("tree", json!({})),
            EmbeddedRead::Search { query, limit } => {
                ("search", json!({ "query": query, "limit": limit }))
            }
            EmbeddedRead::Requests => ("requests", json!({})),
            EmbeddedRead::Flags => ("flags", json!({})),
            EmbeddedRead::IngestPolicy => ("ingest_policy", json!({})),
            EmbeddedRead::Diagnostics => ("diagnostics", json!({})),
        };
        let value = self
            .dispatch_on(&backend, action, body, None, None, None)
            .await?;
        if !std::sync::Arc::ptr_eq(&self.embedded_owner().await?, &backend) {
            return Err(policy("embedded Mycelium owner changed"));
        }
        Ok(value)
    }

    /// Secret arguments are passed out of band only by the local CLI.
    pub async fn dispatch(
        &self,
        action: &str,
        body: Value,
        secret: Option<&SecretString>,
        key: Option<&SecretString>,
    ) -> Result<Value> {
        self.dispatch_as(action, body, secret, key, "embedded:owner")
            .await
    }

    /// The host authenticates this principal. Never take it from the JSON
    /// request or forward it to a peer, a public projection or a log.
    pub async fn dispatch_as(
        &self,
        action: &str,
        body: Value,
        secret: Option<&SecretString>,
        key: Option<&SecretString>,
        actor: &str,
    ) -> Result<Value> {
        if actor.trim().is_empty() || actor.chars().any(char::is_control) {
            return Err(policy("Mycelium operator required"));
        }
        if !self.config().enabled {
            return Err(policy("Mycelium disabled"));
        }
        let backend = self.ensure_opened().await?;
        self.dispatch_on(&backend, action, body, secret, key, Some(actor))
            .await
    }

    async fn dispatch_on(
        &self,
        backend: &std::sync::Arc<MonarrSwarmBackend>,
        action: &str,
        body: Value,
        secret: Option<&SecretString>,
        key: Option<&SecretString>,
        actor: Option<&str>,
    ) -> Result<Value> {
        let db = backend.swarm_db();
        let catalog = backend.catalog_db();
        let now = Utc::now();
        let ts = now.timestamp();
        let dry = dry_run(&body)?;
        let requests = SwarmRequestService::new(db.clone());
        match action {
            "file_repairs" => return backend.file_repairs().await,
            "rebuild_files" => {
                return backend
                    .rebuild_files(
                        required(&body, "info_hash")?,
                        required(&body, "generation")?,
                        dry,
                    )
                    .await
            }
            "cryo_freeze" => {
                let enabled = body["enabled"]
                    .as_bool()
                    .ok_or_else(|| policy("enabled must be boolean"))?;
                db.controls(None, Some(enabled), dry).await?;
                return Ok(json!({"dry_run":dry,"cryo_active":enabled,"applied":!dry}));
            }
            "ingest_policy_set" => {
                let actor = actor.ok_or_else(|| policy("Mycelium operator required"))?;
                return backend.edit_ingest_policy(body, actor, dry, None).await;
            }
            "tree" => return db.tree(ts).await,
            "search" => {
                let q = required(&body, "query")?;
                let limit = body["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
                let hits = catalog.search_fts(q.into(), limit).await?;
                let rows: Vec<_>=hits.into_iter().map(|h|json!({"info_hash_v1":h.info_hash_v1,"raw_info_sha256":h.raw_info_sha256,"title":h.title,"release_group":h.release_group,"edition":h.edition,"quarantined_state":h.quarantined_state})).collect();
                return Ok(json!({"query":q,"count":rows.len(),"results":rows}));
            }
            "requests" => {
                let rows: Vec<_>=requests.list_open_requests().await?.into_iter().map(|r|json!({
                    "request_id":r.request_id,"requester_id":r.requester_id,"media_kind":r.media_kind,"title":r.title,
                    "fenced_peer_notes":r.fenced_peer_notes,"escrow_mbp":r.escrow_mbp,"burn_mbp":r.burn_mbp,
                    "status":r.status,"filled_info_hash":r.filled_info_hash,"filler_id":r.filler_id,"expires_at":r.expires_at
                })).collect();
                return Ok(json!({"requests":rows}));
            }
            "bounties" | "flags" => {
                let listing = action == "bounties";
                let mut rows = if listing {
                    catalog.call_conn(move |c| sql_rows(c,"SELECT json_object('info_hash_v1',info_hash_v1,'title',title,'bounty_multiplier',bounty_multiplier,'effective_seeders_subnets',effective_seeders_subnets,'fulfills_request_id',fulfills_request_id,'quarantined_state',quarantined_state,'is_freeleech',json(CASE WHEN is_freeleech=1 THEN 'true' ELSE 'false' END)) FROM catalog_releases WHERE quarantined_state='active' AND unixepoch(published_at)<=?1 ORDER BY bounty_multiplier DESC,log_seq DESC LIMIT 50",ts)).await?
                } else {
                    db.call_conn(move |c|sql_rows(c,"SELECT json_object('flag_id',flag_id,'info_hash_v1',info_hash_v1,'reason_code',reason_code,'severity_class',severity_class,'bond_mbp',bond_mbp,'status',status,'created_at',created_at) FROM swarm_flags WHERE unixepoch(created_at)<=?1 ORDER BY created_at DESC LIMIT 500",ts)).await?
                };
                let mut state = None;
                let mut owned = std::collections::HashSet::new();
                if let Some(member) = db.member().await? {
                    if !listing {
                        state = Some(
                            SwarmFlaggingService::new(db.clone(), catalog.clone(), member.swarm)
                                .member_state(&member.id, ts)
                                .await?,
                        );
                    }
                    if member.active && !member.cryo && !rows.is_empty() {
                        // Offer actions only for our own releases. This is only a UI hint.
                        // Apply still checks the actual owner, signature and current state.
                        let hashes: Vec<_> = rows
                            .iter()
                            .filter_map(|row| row["info_hash_v1"].as_str())
                            .collect();
                        let filter = json!(hashes).to_string();
                        owned = catalog
                            .call_conn(move |c| {
                                let mut stmt = c
                                    .prepare_cached(
                                        "SELECT info_hash_v1 FROM catalog_releases
                                WHERE info_hash_v1 IN (SELECT value FROM json_each(?1))
                                  AND uploader_id=?2 AND quarantined_state <> 'tombstoned'",
                                    )
                                    .map_err(db_err)?;
                                let rows = stmt
                                    .query_map(params![filter, member.id], |r| {
                                        r.get::<_, String>(0)
                                    })
                                    .map_err(db_err)?;
                                rows.collect::<rusqlite::Result<_>>().map_err(db_err)
                            })
                            .await?;
                    }
                }
                for row in &mut rows {
                    row["local_release"] = json!(row["info_hash_v1"]
                        .as_str()
                        .is_some_and(|id| owned.contains(id)));
                }
                return if listing {
                    Ok(json!({"bounties":rows}))
                } else {
                    Ok(json!({"flags":rows, "member_state":state}))
                };
            }
            "diagnostics" => {
                let sw = db.pragma_snapshot().await?;
                let cat = catalog.pragma_snapshot().await?;
                let valid = |p: &crate::DbPragmaSnapshot| {
                    p.synchronous == 2
                        && p.locking_mode.eq_ignore_ascii_case("exclusive")
                        && p.journal_mode.eq_ignore_ascii_case("wal")
                };
                let capmail = self.public_capmail_status(db).await?;
                let mut out = json!({"swarm_db_integrity":db.integrity_check().await?,"catalog_db_integrity":catalog.integrity_check().await?,
                    "swarm_db_journal_mode":sw.journal_mode,"catalog_db_journal_mode":cat.journal_mode,
                    "swarm_db_locking_mode":sw.locking_mode,"catalog_db_locking_mode":cat.locking_mode,
                    "cache_total_bytes":catalog.cache_total_bytes().await?,"cache_max_bytes":self.config().catalog_cache_max_bytes,
                    "data_dir_exists":self.paths().root().exists(),
                    "checks":[{"name":"swarm_db_exclusive_wal_full","ok":valid(&sw)},{"name":"catalog_db_exclusive_wal_full","ok":valid(&cat)}]});
                let status = self.renewal_status.read().await;
                let (report, available, _) = self.renewal_report(backend, &status).await;
                out["membership_renewal"] = report;
                out["peer_transport_available"] = json!(available);
                if let (Some(dst), Value::Object(fields)) = (out.as_object_mut(), capmail) {
                    dst.extend(fields);
                }
                return Ok(out);
            }
            "capmail_sync" => {
                let bridge = self
                    .capmail_bridge_if_open()
                    .await
                    .ok_or_else(|| policy("CAPMail bridge not active"))?;
                if dry {
                    let snap = bridge.status_snapshot().await?;
                    let plan = bridge.route_plan().await?;
                    return Ok(json!({
                        "dry_run":true,
                        "address_configured":!bridge.config().address.is_empty(),
                        "configured_peer_count":bridge.config().peers.len(),
                        "known_peers":snap.capmail_peer_count,
                        "unconfigured_certificates":plan.unconfigured_certificates,
                        "withheld_routes":plan.withheld_routes,
                        "capmail_wire_version":bridge.wire_version(),
                    }));
                }
                bridge.discover_server().await?;
                let beacons_sent = bridge.broadcast_beacon().await?;
                let processed = bridge.poll_inbox_once().await?;
                let snap = bridge.status_snapshot().await?;
                return Ok(json!({
                    "dry_run":false,
                    "beacons_sent":beacons_sent,
                    "messages_processed":processed,
                    "capmail_peer_count":snap.capmail_peer_count,
                    "capmail_wire_version":bridge.wire_version(),
                }));
            }
            "capmail_ping" => {
                let bridge = self
                    .capmail_bridge_if_open()
                    .await
                    .ok_or_else(|| policy("CAPMail bridge not active"))?;
                // A malformed explicit destination must never expand to a broadcast.
                let explicit = body.get("to").map(|_| required(&body, "to")).transpose()?;
                let targets = bridge.ping_targets(explicit).await?;
                if targets.is_empty() {
                    return Err(policy("no CAPMail ping target configured"));
                }
                if dry {
                    return Ok(json!({"dry_run":true,"target_count":targets.len()}));
                }
                let mut ping_ids = Vec::with_capacity(targets.len());
                for t in &targets {
                    ping_ids.push(json!({"ping_id":bridge.ping_peer(t).await?}));
                }
                return Ok(json!({"dry_run":false,"target_count":targets.len(),"pings":ping_ids}));
            }
            "capmail_announce" => {
                let bridge = self
                    .capmail_bridge_if_open()
                    .await
                    .ok_or_else(|| policy("CAPMail bridge not active"))?;
                let hash_opt = body
                    .get("info_hash_v1")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(raw_manifest) = body.get("manifest").filter(|v| !v.is_null()) {
                    let manifest_bytes = match raw_manifest {
                        Value::String(s) => s.as_bytes().to_vec(),
                        other => serde_json::to_vec(other)
                            .map_err(|_| policy("invalid manifest JSON"))?,
                    };
                    let manifest =
                        crate::catalog::ReleaseManifest::from_bounded_json(&manifest_bytes)?;
                    let (local_swarm,local_member,local_pk_b64):(String,String,String)=db.call_conn(|c|{
                        c.query_row("SELECT swarm_id,member_id,node_pubkey_b64 FROM swarm_identity WHERE singleton=1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(db_err)
                    }).await?;
                    let local_pk = monarr_swarm_crypto::decode_ed25519_pubkey_b64(&local_pk_b64)
                        .map_err(|_| policy("invalid local node pubkey"))?;
                    manifest.verify(&local_pk, &local_swarm)?;
                    let payload = manifest.payload();
                    if !payload.uploader_id.eq_ignore_ascii_case(&local_member) {
                        return Err(policy(
                            "manifest uploader_id does not match enrolled local member",
                        ));
                    }
                    if let Some(h) = hash_opt {
                        crate::requests::validate_hex40(h, "info_hash_v1")?;
                        if !payload.info_hash_v1.eq_ignore_ascii_case(h) {
                            return Err(policy("manifest info_hash_v1 does not match request"));
                        }
                    }
                    let ih = payload.info_hash_v1.clone();
                    if dry {
                        return Ok(
                            json!({"dry_run":true,"info_hash_v1":ih,"title":payload.title,"will_upsert":true}),
                        );
                    }
                    let manifest_json = String::from_utf8(manifest.to_bounded_json()?)
                        .map_err(|_| policy("non-UTF8 manifest JSON"))?;
                    let mut rel_input = payload.to_catalog_release_input(
                        manifest_json,
                        manifest.publisher_sig_b64().to_string(),
                    )?;
                    let resolved_seq:i64=catalog.call_conn({
                        let ih_c=ih.clone();
                        let desired=rel_input.log_seq;
                        move |c|{
                            let conflict:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM catalog_releases WHERE log_seq=?1 AND info_hash_v1<>?2)",params![desired,ih_c],|r|r.get(0)).map_err(db_err)?;
                            if !conflict{return Ok(desired);}
                            c.query_row("SELECT COALESCE(MAX(log_seq),0)+1 FROM catalog_releases",[],|r|r.get(0)).map_err(db_err)
                        }
                    }).await?;
                    rel_input.log_seq = resolved_seq;
                    let head = payload.raw_info_sha256.clone();
                    let stamp = now.to_rfc3339();
                    catalog.upsert_release(rel_input).await?;
                    if let Some(t_b64) = body
                        .get("torrent_base64")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        use base64::Engine as _;
                        let t_bytes = base64::engine::general_purpose::STANDARD
                            .decode(t_b64)
                            .map_err(|_| policy("invalid torrent_base64"))?;
                        let bt_cfg = crate::strict_swarm_bt_config(self.paths(), self.config());
                        let expected_ih = ih.clone();
                        let expected_sha = head.clone();
                        let verified = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                            let meta = crate::validate_swarm_metainfo(&t_bytes, &bt_cfg)?;
                            let (_, raw_info_opt) =
                                monarr_metainfo::bencode::decode_with_raw_info(&t_bytes)
                                    .map_err(|_| policy("invalid announced torrent bencode"))?;
                            let raw_info = raw_info_opt
                                .ok_or_else(|| policy("announced torrent missing info dict"))?;
                            let got_sha =
                                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(raw_info));
                            if meta.info_hash_v1_hex != expected_ih || got_sha != expected_sha {
                                return Err(policy(
                                    "announced torrent_base64 does not match manifest hashes",
                                ));
                            }
                            Ok(t_bytes)
                        })
                        .await
                        .map_err(|_| policy("announced torrent verify aborted"))??;
                        catalog
                            .put_cached_torrent(head.clone(), verified, None)
                            .await?;
                    }
                    catalog.call_conn(move |c|{
                        c.execute("INSERT INTO catalog_sync_state(singleton,merkle_head_hex,log_seq,last_synced_at,last_peer_id) VALUES(1,?1,?2,?3,?4) \
                            ON CONFLICT(singleton) DO UPDATE SET merkle_head_hex=excluded.merkle_head_hex,log_seq=MAX(catalog_sync_state.log_seq,excluded.log_seq),last_synced_at=excluded.last_synced_at,last_peer_id=excluded.last_peer_id",
                            params![head,resolved_seq,stamp,local_member]).map_err(db_err)?;
                        Ok(())
                    }).await?;
                    let sent = bridge.announce_release(&ih).await?;
                    return Ok(
                        json!({"dry_run":false,"info_hash_v1":ih,"upserted":true,"sent_to":sent}),
                    );
                }
                let hash = required(&body, "info_hash_v1")?;
                crate::requests::validate_hex40(hash, "info_hash_v1")?;
                if dry {
                    return Ok(json!({"dry_run":true,"info_hash_v1":hash}));
                }
                let sent = bridge.announce_release(hash).await?;
                return Ok(json!({"dry_run":false,"info_hash_v1":hash,"sent_to":sent}));
            }
            "epoch_install" => {
                let summary: monarr_swarm_crypto::certs::SwarmOperationalEpochSummary =
                    serde_json::from_value(body["summary"].clone())
                        .map_err(|_| policy("valid operational epoch summary required"))?;
                let starts_at: DateTime<Utc> = body["starts_at"]
                    .as_str()
                    .ok_or_else(|| policy("starts_at RFC3339 required"))
                    .and_then(|s| {
                        DateTime::parse_from_rfc3339(s)
                            .map(|dt| dt.with_timezone(&Utc))
                            .map_err(|_| policy("invalid starts_at"))
                    })?;
                let expires_at: DateTime<Utc> = body["expires_at"]
                    .as_str()
                    .ok_or_else(|| policy("expires_at RFC3339 required"))
                    .and_then(|s| {
                        DateTime::parse_from_rfc3339(s)
                            .map(|dt| dt.with_timezone(&Utc))
                            .map_err(|_| policy("invalid expires_at"))
                    })?;
                let psk_vault_ref = body["psk_vault_ref"].as_str().unwrap_or("swarm.epoch_psk");
                if dry {
                    return Ok(
                        json!({"dry_run":true,"epoch_day":summary.day,"psk_vault_ref":psk_vault_ref,"starts_at":starts_at,"expires_at":expires_at}),
                    );
                }
                db.install_operational_epoch(&summary, psk_vault_ref, starts_at, expires_at)
                    .await?;
                return Ok(
                    json!({"dry_run":false,"installed":true,"epoch_day":summary.day,"expires_at":expires_at}),
                );
            }
            "request_create" if dry => {
                let amount = body["escrow_mbp"]
                    .as_i64()
                    .ok_or_else(|| policy("escrow_mbp required"))?;
                crate::requests::validate_request_fields(
                    required(&body, "title")?,
                    body["media_kind"].as_str().unwrap_or("movie"),
                )?;
                return Ok(
                    json!({"dry_run":true,"cost_preview":SwarmRequestService::preview_create(amount,false)?}),
                );
            }
            "voucher_redeem" => return self.redeem(db, secret, key, dry, now).await,
            "voucher_reconcile" => return self.voucher_reconcile(db, key, dry, now).await,
            "billing_activate_seat" => {
                return self.billing_activate_seat(db, secret, key, dry, now).await
            }
            "billing_confirm_activation" => {
                return self
                    .billing_confirm_activation(db, secret, key, dry, now)
                    .await
            }
            "invites" => {
                if let Some(token) = secret {
                    return db
                        .install_lease(&body, token.expose_secret(), key, now, dry)
                        .await;
                }
            }
            "ignition" => return self.ignition().await,
            _ => {}
        }
        if matches!(
            action,
            "status" | "standing" | "ingest_policy" | "ingest_preview"
        ) {
            let (cryo, stored) = db.controls(None, None, true).await?;
            let mut p = stored.rules;
            let status = self.renewal_status.read().await;
            let now = Utc::now();
            let ts = now.timestamp();
            let mut v = db.standing(ts).await?;
            let (report, available, warning) = self.renewal_report(backend, &status).await;
            drop(status);
            let pause = if cryo {
                Some("cryo_freeze".to_owned())
            } else {
                ingest::query_active_auto_publish_flag_reason(db)
                    .await?
                    .or_else(|| v["auto_ingest_paused_reason"].as_str().map(str::to_owned))
            };
            p.circuit_breaker_paused_reason = pause.clone();
            if action == "ingest_policy" {
                let mut val = json!(p);
                val["recent_auto_publishes_1h"] =
                    json!(ingest::count_recent_auto_publishes(db, now).await?);
                val["hard_max_auto_publishes_per_hour"] =
                    json!(ingest::HARD_MAX_AUTO_PUBLISHES_PER_HOUR);
                val["walls"] = json!([
                    "Tracker isolation",
                    "Separate egress and identity",
                    "Private hybrid metainfo",
                    "Shared seeds stay read-only on the original file"
                ]);
                return Ok(val);
            }
            if action == "ingest_preview" {
                return backend
                    .preview(&p, &body, v["member_id"].as_str().unwrap_or_default(), now)
                    .await;
            }
            v["membership_renewal"] = report;
            let (level, label) = if v["member_id"].is_null() {
                (1, "Not enrolled")
            } else if v["unpaid_clawback_debt_mbp"].as_i64().unwrap_or(0) > 0 {
                (2, "Debt outstanding")
            } else if v["lease_ttl_secs"].as_i64().unwrap_or_default() <= 0
                || v["lease_standing"] != "ACTIVE"
            {
                (1, "No active lease")
            } else if pause.is_some() {
                (1, "Paused")
            } else if v["psk_ttl_secs"].as_i64().unwrap_or_default() <= 0 {
                (1, "Epoch key unavailable")
            } else if let Some(reason) = warning {
                (1, reason)
            } else {
                (0, "Healthy")
            };
            let sync:Option<i64>=catalog.call_conn(move |c| c.query_row("SELECT max(0,?1-unixepoch(last_synced_at)) FROM catalog_sync_state WHERE singleton=1",[ts],|r|r.get(0)).optional().map_err(db_err)).await?;
            // Count current authenticated sessions without scanning the transfer
            // table or parsing every staged torrent inside the database actor.
            let peers = backend
                .live_transport_arc()
                .map_or(0, |t| t.active_peer_count());
            if action == "status" {
                v.as_object_mut().unwrap().remove("obligations");
            }
            let capmail = self.public_capmail_status(db).await?;
            let extra = json!({"module":"swarm","compiled":true,"enabled":true,"opened":true,"peer_transport_available":available,"standing_state":level,"standing_label":label,"urgent_count":usize::from(level==2),
                "auto_ingest_paused_reason":pause,"catalog_sync_age_secs":sync,"cryo_active":cryo,"private_swarm_peers":peers,"observed_at":now});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            if let (Some(dst), Value::Object(fields)) = (v.as_object_mut(), capmail) {
                dst.extend(fields);
            }
            return Ok(v);
        }
        let member = db
            .member()
            .await?
            .ok_or_else(|| policy("Mycelium enrollment required"))?;
        if matches!(action, "adopt" | "subtree_freeze") {
            return db.governance(action, &body, member, now, dry).await;
        }
        if member.cryo || !member.active {
            return Err(policy(
                "active standing lease required and Cryo-Freeze must be off",
            ));
        }
        let sign = member.signer(key)?;
        let flags = SwarmFlaggingService::new(db.clone(), catalog.clone(), member.swarm.clone());
        match action {
            "invites" => db.invite(member, &body, sign, now, dry).await,
            "request_create" => {
                let input = CreateRequestInput {
                    request_id: Uuid::new_v4().to_string(),
                    requester_id: member.id,
                    requester_subtree: member.cluster,
                    requester_subnet: member.subnet,
                    requester_is_vanguard: false,
                    title: required(&body, "title")?.to_owned(),
                    media_kind: body["media_kind"].as_str().unwrap_or("movie").to_owned(),
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    season: None,
                    episode: None,
                    peer_notes: body["notes"].as_str().map(str::to_owned),
                    quality_contract: Default::default(),
                    amount_mbp: body["escrow_mbp"]
                        .as_i64()
                        .ok_or_else(|| policy("escrow_mbp required"))?,
                };
                SwarmRequestService::preview_create(input.amount_mbp, false)?;
                let r = requests.create_request(input, ts).await?;
                Ok(
                    json!({"dry_run":false,"request_id":r.request_id,"escrow_mbp":r.escrow_mbp,"status":r.status}),
                )
            }
            "flag_submit" => {
                let hash = required(&body, "info_hash_v1")?;
                crate::requests::validate_hex40(hash, "info_hash_v1")?;
                let reason = required(&body, "reason_code")?;
                if !matches!(
                    body["severity_class"].as_str(),
                    None | Some("quality" | "subjective")
                ) {
                    return Err(policy("mechanical flags require verified evidence"));
                }
                if dry {
                    return Ok(
                        json!({"dry_run":true,"bond_mbp":SwarmFlaggingService::snatcher_flag_bond_mbp()}),
                    );
                }
                let id = Uuid::new_v4().to_string();
                let out = flags
                    .submit_flag(
                        SubmitFlagInput {
                            flag_id: id.clone(),
                            info_hash_v1: hash.into(),
                            reporter_id: member.id,
                            reporter_sponsor_id: member.cluster,
                            reporter_subnet: member.subnet,
                            reporter_rank: Rank::Initiate,
                            reporter_is_supernode: false,
                            reason_code: reason.into(),
                            evidence: FlagEvidence::Subjective,
                            mismatch_proof: None,
                            malware_proof: None,
                        },
                        ts,
                        Some(&sign),
                    )
                    .await?;
                Ok(
                    json!({"dry_run":false,"flag_id":id,"catalog_state":out.catalog_state,"swap_receipt_bps":out.swap_receipt_bps}),
                )
            }
            "retract" => {
                let hash = required(&body, "info_hash_v1")?;
                crate::requests::validate_hex40(hash, "info_hash_v1")?;
                if dry {
                    return Ok(json!({"dry_run":true,"info_hash_v1":hash}));
                }
                let out = flags
                    .self_retract(hash, &member.id, ts, Some(&sign))
                    .await?;
                Ok(
                    json!({"dry_run":false,"hnr_obligations_waived":out.hnr_obligations_waived,"self_retract_count_90d":out.self_retract_count_90d}),
                )
            }
            "bounty_fill" => {
                let _writer = self.ingest_lock.lock().await;
                backend.fill(&body, member, &sign, dry).await
            }
            _ => Err(MonarrError::NotFound("unknown Mycelium action".into())),
        }
    }

    /// Runtime bridge facade: returns `(enabled_and_open, log_seq, last_synced_at)`.
    /// Returns `(false, 0, None)` cleanly when disabled or not yet opened.
    pub async fn catalog_status(&self) -> Result<(bool, u64, Option<String>)> {
        if !self.config().enabled {
            return Ok((false, 0, None));
        }
        let Some(backend) = self.backend_if_open().await else {
            return Ok((false, 0, None));
        };
        let row: Option<(i64, String)> = backend
            .catalog_db()
            .call_conn(|c| {
                c.query_row(
                    "SELECT log_seq, last_synced_at FROM catalog_sync_state WHERE singleton = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        if let Some((seq, ts)) = row {
            return Ok((true, u64::try_from(seq.max(0)).unwrap_or(0), Some(ts)));
        }
        let max_seq: i64 = backend
            .catalog_db()
            .call_conn(|c| {
                c.query_row(
                    "SELECT COALESCE(MAX(log_seq), 0) FROM catalog_releases",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        Ok((true, u64::try_from(max_seq.max(0)).unwrap_or(0), None))
    }

    /// Runtime bridge facade: verify `quarantined_state = 'active'` before returning cached
    /// `.torrent` bytes for `raw_info_sha256` (fails closed when disabled, unopened, or quarantined).
    pub async fn fetch_active_torrent(&self, raw_info_sha256: &str) -> Result<Vec<u8>> {
        if !self.config().enabled {
            return Err(policy("Mycelium disabled"));
        }
        let Some(backend) = self.backend_if_open().await else {
            return Err(policy("Mycelium not opened"));
        };
        let key = raw_info_sha256.trim().to_ascii_lowercase();
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(policy("invalid raw_info_sha256"));
        }
        let lookup = key.clone();
        let active_row: Option<String> = backend
            .catalog_db()
            .call_conn(move |c| {
                c.query_row(
                    "SELECT info_hash_v1 FROM catalog_releases \
                     WHERE raw_info_sha256 = ?1 AND quarantined_state = 'active'",
                    [lookup],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        let Some(info_hash_v1) = active_row else {
            return Err(policy("release unavailable or quarantined"));
        };
        if let Some(cached) = backend
            .catalog_db()
            .get_cached_torrent(key.clone(), None)
            .await?
        {
            let meta = crate::backend::validate_swarm_metainfo(&cached, backend.bt_config())?;
            if meta.info_hash_v1_hex != info_hash_v1
                || meta.info_hash_v2_hex.as_deref() != Some(key.as_str())
            {
                return Err(policy(
                    "Cached Mycelium torrent does not match the active release",
                ));
            }
            return Ok(cached);
        }
        if let Some(transport) = backend.live_transport_arc() {
            return transport
                .fetch_metainfo_from_peers(&info_hash_v1, &key)
                .await;
        }
        Err(MonarrError::NotFound(
            "torrent not present in catalog cache".into(),
        ))
    }

    /// Runtime bridge facade: evaluate an imported media candidate against the persisted
    /// `SwarmIngestPolicy` and `cryo` state. Returns `Ok(None)` when disabled, unopened,
    /// both automatic actions are off, or `cryo == true`; returns `Err(...)` when the
    /// auto-ingest circuit breaker is tripped so callers can emit `SwarmAlert`.
    pub async fn auto_ingest_candidate(
        &self,
        candidate_json: Value,
        node_key: Option<&SecretString>,
    ) -> Result<Option<String>> {
        Ok(self
            .ingest_with_policy(candidate_json, node_key, None)
            .await?
            .1)
    }

    pub async fn backfill_policy(&self, node_key: &SecretString) -> Result<SwarmIngestPolicy> {
        Ok(self.backfill_revision(node_key).await?.0.rules)
    }

    /// Capture both the policy and its private authorization in one read.
    pub async fn backfill_revision(&self, node_key: &SecretString) -> Result<BackfillPolicy> {
        let backend = self
            .backend_if_open()
            .await
            .ok_or_else(|| policy("Mycelium is unavailable"))?;
        let db = backend.swarm_db();
        ingest::require_legacy_profile(db).await?;
        let (frozen, stored) = db.controls(None, None, true).await?;
        let p = &stored.rules;
        if frozen
            || p.circuit_breaker_paused_reason.is_some()
            || !p.auto_cross_seed_enabled
            || !p.allowed_source_backends.iter().any(|b| b == "qbittorrent")
        {
            return Err(policy(
                "Enable eligible qBittorrent imports and matching files, and resume Mycelium first",
            ));
        }
        let member = db
            .member()
            .await?
            .filter(|m| m.active && !m.cryo)
            .ok_or_else(|| policy("Active membership required"))?;
        if ingest::query_circuit_breaker_reason(db, &member.id)
            .await?
            .is_some()
            || ingest::query_active_auto_publish_flag_reason(db)
                .await?
                .is_some()
        {
            return Err(policy("Automatic sharing paused"));
        }
        member.signer(Some(node_key))?;
        Ok(BackfillPolicy(stored))
    }

    /// Size is only a cheap prefilter. Ingest still verifies exact content.
    pub async fn active_release_sizes(&self) -> Result<std::collections::HashSet<u64>> {
        let backend = self
            .backend_if_open()
            .await
            .ok_or_else(|| policy("Mycelium is unavailable"))?;
        backend
            .catalog_db()
            .call_conn(|c| {
                let mut q = c
                    .prepare(
                        "SELECT DISTINCT total_bytes FROM catalog_releases WHERE quarantined_state='active'",
                    )
                    .map_err(db_err)?;
                let rows = q.query_map([], |r| r.get(0)).map_err(db_err)?;
                rows.collect::<rusqlite::Result<_>>().map_err(db_err)
            })
            .await
    }

    pub async fn seeded_imports(&self) -> Result<std::collections::HashSet<String>> {
        let backend = self
            .backend_if_open()
            .await
            .ok_or_else(|| policy("Mycelium is unavailable"))?;
        backend.swarm_db().call_conn(|c|{
            let mut q=c.prepare("SELECT q.media_file_id FROM swarm_ingest_queue q JOIN swarm_staged_torrents t
                ON q.published_info_hash=t.info_hash_v1 WHERE q.decision IN ('publish','cross_seed')").map_err(db_err)?;
            let rows=q.query_map([],|r|r.get(0)).map_err(db_err)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db_err)
        }).await
    }

    pub async fn publication_slot_available(&self, limit: u32) -> Result<bool> {
        let backend = self
            .backend_if_open()
            .await
            .ok_or_else(|| policy("Mycelium is unavailable"))?;
        let db = backend.swarm_db();
        ingest::require_legacy_profile(db).await?;
        Ok(ingest::count_recent_auto_publishes(db, Utc::now()).await? < limit)
    }

    pub async fn backfill_import(
        &self,
        input: Value,
        key: &SecretString,
        expected: &SwarmIngestPolicy,
    ) -> Result<ingest::IngestDisposition> {
        let owner = std::sync::Arc::downgrade(&self.embedded_owner().await?);
        let reviewed = self.backfill_revision(key).await?;
        if reviewed.rules() != expected {
            return Err(policy("Backfill scope or sharing settings changed"));
        }
        self.backfill_import_for_owner(input, key, &reviewed, &owner)
            .await
    }

    /// A queued scan must still address the same open owner after waiting
    /// for the import writer. A review must never reopen a disabled profile.
    pub async fn backfill_import_for_owner(
        &self,
        input: Value,
        key: &SecretString,
        expected: &BackfillPolicy,
        owner: &std::sync::Weak<MonarrSwarmBackend>,
    ) -> Result<ingest::IngestDisposition> {
        Ok(self
            .ingest_with_policy(input, Some(key), Some((expected, owner)))
            .await?
            .0)
    }

    async fn ingest_with_policy(
        &self,
        candidate_json: Value,
        node_key: Option<&SecretString>,
        expected: Option<(&BackfillPolicy, &std::sync::Weak<MonarrSwarmBackend>)>,
    ) -> Result<(ingest::IngestDisposition, Option<String>)> {
        // Serialize release lookup, signing and staging with new import events.
        let _writer = self.ingest_lock.lock().await;
        if !self.config().enabled {
            return Ok((ingest::IngestDisposition::SkippedDisabled, None));
        }
        let backend = if let Some((_, owner)) = expected {
            let active = self.embedded_owner().await?;
            if !owner.ptr_eq(&std::sync::Arc::downgrade(&active)) {
                return Err(policy("Backfill owner changed"));
            }
            active
        } else {
            self.ensure_opened().await?
        };
        let db = backend.swarm_db();
        let catalog = backend.catalog_db();
        let (cryo, stored) = db.controls(None, None, true).await?;
        if let Some((expected, _)) = expected {
            if cryo
                || expected.0 != stored
                || candidate_json["source_backend"] != "qbittorrent"
                || candidate_json["exclusive"] != false
            {
                return Err(policy("Backfill scope or sharing settings changed"));
            }
        }
        let policy_cfg = &stored.rules;
        if (!policy_cfg.auto_publish_enabled && !policy_cfg.auto_cross_seed_enabled) || cryo {
            return Ok((ingest::IngestDisposition::SkippedDisabled, None));
        }
        let member = db
            .member()
            .await?
            .ok_or_else(|| policy("Mycelium enrollment required for auto-ingest"))?;
        if member.cryo || !member.active {
            return Err(policy(
                "active standing lease required and Cryo-Freeze must be off",
            ));
        }
        let signer = member.signer(node_key)?;
        let mut candidate: ingest::IngestCandidate = serde_json::from_value(candidate_json)
            .map_err(|_| policy("invalid auto-ingest candidate payload"))?;
        if candidate.source_backend == "qbittorrent" {
            // The import event and the background scan may see the same file.
            // Decide under ingest_lock so only the first one stages it.
            let id = candidate.media_file_id.clone();
            let staged: bool = db
                .call_conn(move |c| {
                    c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM swarm_ingest_queue q
                    JOIN swarm_staged_torrents t ON q.published_info_hash=t.info_hash_v1
                    WHERE q.media_file_id=?1 AND q.decision IN ('publish','cross_seed'))",
                        [id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)
                })
                .await?;
            if staged {
                return Ok((ingest::IngestDisposition::SkippedDisabled, None));
            }
            // Only the library's catalog title may be published, never the source release string.
            let title = candidate.title.trim();
            let low = title.to_ascii_lowercase();
            if title.is_empty()
                || title.len() > 220
                || title.chars().any(char::is_control)
                || title.contains(['/', '\\', '@', '?', '#', '=', '%'])
                || low.contains("passkey")
                || candidate
                    .source_tracker_domain
                    .as_ref()
                    .is_some_and(|d| low.contains(&d.to_ascii_lowercase()))
                || title
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|t| t.len() >= 24)
            {
                return Err(policy("unsafe Mycelium catalog title"));
            }
            candidate.verify_container_magic = true;
            if let (Some(season), Some(episode)) = (candidate.season, candidate.episode) {
                candidate.title = format!("{title} S{season:02}E{episode:02}");
            } else if !candidate.season_files.is_empty() {
                let season = candidate
                    .season
                    .ok_or_else(|| policy("missing pack season"))?;
                candidate.title = format!("{title} S{season:02}");
            } else if let Some(year) = candidate.year {
                candidate.title = format!("{title} ({year})");
            }
        }
        let short_len = member.swarm.len().min(16);
        let swarm_id_short = member.swarm[..short_len].to_string();
        let svc = ingest::SwarmIngestService::new(
            self.paths().clone(),
            self.config(),
            db.clone(),
            catalog.clone(),
            member.swarm.clone(),
            swarm_id_short,
            member.id.clone(),
        )?;
        let next_log_seq: i64 = catalog
            .call_conn(|c| {
                c.query_row(
                    "SELECT COALESCE(MAX(log_seq), 0) + 1 FROM catalog_releases",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        let outcome = svc
            .ingest_candidate(
                policy_cfg,
                &candidate,
                &signer,
                u64::try_from(next_log_seq.max(1)).unwrap_or(1),
                Utc::now(),
            )
            .await?;
        match outcome.disposition {
            ingest::IngestDisposition::BlockedCircuitBreaker => Err(policy(&outcome.reason)),
            ingest::IngestDisposition::Publish | ingest::IngestDisposition::CrossSeed => {
                let hash = outcome
                    .matched_info_hash
                    .ok_or_else(|| policy("missing seed identity"))?;
                let lookup = hash.clone();
                let (raw, v2): (String, String) = catalog
                    .call_conn(move |c| {
                        c.query_row(
                            "SELECT raw_info_sha256, info_hash_v2 FROM catalog_releases
                             WHERE info_hash_v1=?1 AND quarantined_state='active'",
                            [lookup],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .map_err(db_err)
                    })
                    .await?;
                ingest::require_legacy_seed(db, &hash, &v2).await?;
                let bytes = if let Some(path) = outcome.torrent_path {
                    tokio::fs::read(path).await?
                } else {
                    self.fetch_active_torrent(&raw).await?
                };
                let paths = self.paths().clone();
                let cfg = backend.bt_config().clone();
                let expected = hash.clone();
                let digest = raw.clone();
                let (meta, bytes) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let meta = crate::backend::validate_swarm_metainfo(&bytes, &cfg)?;
                    if meta.info_hash_v1_hex != expected
                        || meta.info_hash_v2_hex.as_deref() != Some(v2.as_str())
                        || crate::peer_transport::torrent_raw_info_sha256(&bytes)? != digest
                    {
                        return Err(policy("Mycelium release identity mismatch"));
                    }
                    crate::peer_transport::verify_assembled_seed_files(
                        &paths.seeds_dir(),
                        &expected,
                        &meta,
                    )?;
                    ingest::persist_swarm_torrent_0600(&paths.torrents_dir(), &expected, &bytes)?;
                    Ok((meta, bytes))
                })
                .await
                .map_err(|_| policy("Mycelium seed verification interrupted"))??;
                catalog.put_cached_torrent(raw, bytes, None).await?;
                let count = meta.pieces_v1.len();
                let bits = monarr_bt::mycelium::Bitfield::full(count);
                db.call_conn(move|c|{
                    let inserted=c.execute("INSERT INTO swarm_staged_torrents
                        (info_hash_v1,info_hash_v2,total_bytes,added_at,state,total_pieces,verified_pieces,verified_map,generation)
                        SELECT ?1,?2,?3,unixepoch(),'seeding',?4,?4,?5,lower(hex(randomblob(16)))
                        FROM swarm_controls WHERE singleton=1 AND cryo=0 ON CONFLICT DO NOTHING",
                        params![meta.info_hash_v1_hex,meta.info_hash_v2_hex,meta.total_size,count,bits.as_bytes()]).map_err(db_err)?;
                    if inserted == 0 && !c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM swarm_staged_torrents
                         WHERE info_hash_v1=?1 AND info_hash_v2=?2 AND state='seeding' AND broker_seed IS NULL)",
                        params![meta.info_hash_v1_hex,meta.info_hash_v2_hex],
                        |r| r.get::<_, bool>(0),
                    ).map_err(db_err)? {
                        return Err(policy("Mycelium frozen or transfer already staged"));
                    }
                    Ok(())
                }).await?;
                // Only the original publisher may announce this signed manifest.
                if outcome.disposition == ingest::IngestDisposition::Publish {
                    if let Some(bridge) = self.capmail_bridge_if_open().await {
                        let (frozen, current) = db.controls(None, None, true).await?;
                        if !frozen
                            && current == stored
                            && current.rules.auto_publish_enabled
                            && current
                                .rules
                                .allowed_source_backends
                                .contains(&candidate.source_backend)
                        {
                            bridge.announce_release(&hash).await?;
                        }
                    }
                }
                Ok((outcome.disposition, Some(hash)))
            }
            _ => Ok((outcome.disposition, None)),
        }
    }
}

impl MonarrSwarmBackend {
    async fn edit_ingest_policy(
        &self,
        body: Value,
        actor: &str,
        dry: bool,
        expected: Option<&str>,
    ) -> Result<Value> {
        if actor.trim().is_empty() || actor.chars().any(char::is_control) {
            return Err(policy("Mycelium operator required"));
        }
        let patch: PolicyUpdate =
            serde_json::from_value(body).map_err(|_| policy("invalid ingest policy update"))?;
        if !dry && patch == PolicyUpdate::default() {
            return Err(policy("Choose at least one sharing setting"));
        }
        let edit = PolicyEdit {
            patch,
            authorizer: monarr_core::principal_from_secret("mycelium:ingest", actor),
            review: expected.map(|base| (self.control_generation, base.to_owned())),
        };
        let (_, stored) = self.swarm_db().controls(Some(edit), None, dry).await?;
        Ok(json!({"dry_run":dry, "applied":!dry, "policy":stored.rules}))
    }

    async fn preview(
        &self,
        policy_cfg: &SwarmIngestPolicy,
        body: &Value,
        member: &str,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let candidates: Vec<ingest::IngestCandidate> =
            serde_json::from_value(body["candidates"].clone())
                .map_err(|_| policy("invalid imported media"))?;
        let items = ingest::preview_ingest_batch_with_db(
            policy_cfg,
            self.swarm_db(),
            self.catalog_db(),
            member,
            now,
            &candidates,
        )
        .await?;
        Ok(
            json!({"dry_run":true,"items":items,"disposition":items.first().map(|v|v.disposition),"count":items.len()}),
        )
    }

    async fn fill(
        &self,
        body: &Value,
        member: Member,
        signer: &SwarmSigningKey,
        dry: bool,
    ) -> Result<Value> {
        let request_id = required(body, "request_id")?.to_owned();
        let hash = required(body, "info_hash_v1")?.to_owned();
        crate::requests::validate_hex40(&hash, "info_hash_v1")?;
        let lookup = hash.clone();
        let raw:String=self.catalog_db().call_conn(move|c|c.query_row("SELECT manifest_json FROM catalog_releases WHERE info_hash_v1=?1 AND quarantined_state='active'",[lookup],|r|r.get(0)).map_err(db_err)).await?;
        let manifest = crate::catalog::ReleaseManifest::from_bounded_json(raw.as_bytes())?;
        manifest.verify(&signer.public_key_bytes(), &member.swarm)?;
        let release = manifest.payload();
        if release.info_hash_v1 != hash
            || release.uploader_id != member.id
            || release.fulfills_request_id.as_ref() != Some(&request_id)
            || release.files.is_empty()
        {
            return Err(policy("fill requires a matching local signed release"));
        }
        ingest::require_legacy_seed(self.swarm_db(), &hash, &release.info_hash_v2).await?;
        let svc = SwarmRequestService::new(self.swarm_db().clone());
        let names: Vec<_> = release.files.iter().map(|f| f.rel_path.clone()).collect();
        let seeds = self.paths().seeds_dir();
        let info = hash.clone();
        let files = release.files.clone();
        let pl = release.piece_length;
        let probe = tokio::task::spawn_blocking(move || -> Result<Value> {
            let mut best = None;
            let mut largest = 0;
            for f in files {
                let path = std::path::Path::new(&info).join(&f.rel_path);
                let mut fd = crate::open_seed_nofollow(&seeds, &path)?;
                if fd.metadata()?.len() != f.length {
                    return Err(policy("seed length mismatch"));
                }
                if f.length > largest {
                    best = monarr_probe::probe_verified_header(&mut fd)?.partial;
                    largest = f.length;
                }
                let (root, len) = ingest::hash_seed_descriptor(fd, &path, Some(pl))?;
                if root != f.pieces_root || len != f.length {
                    return Err(policy("seed content differs from signed release"));
                }
            }
            best.ok_or_else(|| policy("no verified media probe for this release"))
        })
        .await
        .map_err(|_| policy("seed verification stopped"))??;
        // Hashing an entire release may outlast the lease or a request's open window.
        let lookup = hash.clone();
        let raw_check = raw.clone();
        let active: bool = self.catalog_db().call_conn(move|c| c.query_row(
            "SELECT EXISTS(SELECT 1 FROM catalog_releases WHERE info_hash_v1=?1 AND manifest_json=?2 AND quarantined_state='active')",
            params![lookup, raw_check], |r|r.get(0)).map_err(db_err)).await?;
        if !active {
            return Err(policy("release changed during verification"));
        }
        let mut request = svc
            .get_request(&request_id)
            .await?
            .ok_or_else(|| policy("unknown request"))?;
        if !request
            .quality_contract
            .verify_probe(&probe, release.total_bytes, &names)
            .passed
        {
            return Err(policy("release does not meet request quality contract"));
        }
        if !self
            .swarm_db()
            .member()
            .await?
            .is_some_and(|current| current.authorizes_fill(&member))
        {
            return Err(policy("fill authorization changed during verification"));
        }
        let ts = Utc::now().timestamp();
        if dry {
            request
                .econ
                .submit_fulfillment(monarr_swarm_econ::MemberId::new(&member.id), true, ts)
                .map_err(crate::requests::map_econ_err)?;
            return Ok(json!({"dry_run":true,"request_id":request_id,"info_hash_v1":hash}));
        }
        let lease_id = member
            .lease_id
            .ok_or_else(|| policy("active standing lease required"))?;
        let authority_guard = crate::requests::FillAuthorityGuard {
            expected_member_id: member.id.clone(),
            expected_lease_id: lease_id.to_string(),
            expected_cert_json: member.cert_json,
            expected_subnet_json: member.subnet_json,
        };
        let r = svc
            .submit_fill(
                crate::requests::SubmitFillInput {
                    request_id,
                    fulfiller_id: member.id,
                    fulfiller_subtree: member.cluster,
                    fulfiller_subnet: member.subnet,
                    info_hash_v1: hash.clone(),
                    probe_json: probe,
                    total_bytes: release.total_bytes,
                    file_names: names,
                    authority_guard: Some(authority_guard),
                },
                ts,
            )
            .await?;
        let still_active: bool = self
            .catalog_db()
            .call_conn(move |c| {
                c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM catalog_releases WHERE info_hash_v1=?1 AND manifest_json=?2 AND quarantined_state='active')",
                    params![hash, raw],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        if !still_active {
            return Err(policy("release changed during fill commit"));
        }
        Ok(
            json!({"dry_run":false,"request_id":r.request_id,"status":r.status,"pos_hold_until":r.pos_hold_until}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LedgerLegInput, LedgerTxInput, SwarmConfig};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use chrono::Duration;
    use monarr_core::EventBus;
    use monarr_swarm_crypto::{
        certs::{StandingState, SwarmMemberCert, SwarmStandingLease, SwarmSupernodeCert},
        generate_x25519_pubkey_b64,
        genesis::{GenesisSupernode, SwarmGenesis},
        AlgId, SigEnvelope,
    };

    #[tokio::test]
    async fn embedded_read_never_opens_or_recovers_a_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::new(8),
        );
        assert!(module.read_embedded(EmbeddedRead::Status).await.is_err());
        assert!(!module.paths().root().exists());
        module.ensure_opened().await.unwrap();
        assert!(module.read_embedded(EmbeddedRead::Status).await.is_ok());
        #[cfg(unix)]
        {
            // Simulate a path resolving to another directory without moving
            // the live SQLite files.
            module.state.write().await.as_mut().unwrap().profile[1] ^= 1;
            let err = module
                .read_embedded(EmbeddedRead::Diagnostics)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("profile changed"));
        }
        module
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
        assert!(module.read_embedded(EmbeddedRead::Tree).await.is_err());
        assert!(module.backend_if_open().await.is_none());
    }

    #[tokio::test]
    async fn embedded_policy_revision_survives_restart_and_invalidates_queued_work() {
        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::new(4),
        );
        let backend = module.ensure_opened().await.unwrap();
        let db = backend.swarm_db();
        let legacy = SwarmIngestPolicy {
            min_height_px: Some(720),
            ..Default::default()
        };
        let raw = serde_json::to_string(&legacy).unwrap();
        db.call_conn(move |c| {
            c.execute(
                "UPDATE swarm_controls SET policy_json=?1 WHERE singleton=1",
                [raw],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await
        .unwrap();
        let (_, original) = db.controls(None, None, true).await.unwrap();
        assert_eq!(original.rules, legacy);
        assert!(original.approval.is_none());

        let actor = "web:swarm:session:reviewer-a";
        let patch = |dry| {
            json!({
                "dry_run": dry, "min_height_px": 1080, "actor": "forged",
                "approval": {"authorizer":"forged", "revision":"forged"}
            })
        };
        assert!(module
            .dispatch_as("ingest_policy_set", patch(false), None, None, " ")
            .await
            .is_err());
        let preview = module
            .dispatch_as("ingest_policy_set", patch(true), None, None, actor)
            .await
            .unwrap();
        assert_eq!(preview["policy"]["min_height_px"], 1080);
        assert!(original == db.controls(None, None, true).await.unwrap().1);
        let saved = module
            .dispatch_as("ingest_policy_set", patch(false), None, None, actor)
            .await
            .unwrap();
        let (_, reviewed) = db.controls(None, None, true).await.unwrap();
        let approval = reviewed.approval.as_ref().unwrap();
        assert_eq!(
            approval.authorizer,
            monarr_core::principal_from_secret("mycelium:ingest", actor)
        );
        assert!(approval.approved_at > 0);
        let raw = serde_json::to_string(&reviewed).unwrap();
        assert!(!raw.contains(actor) && !raw.contains("forged"));
        assert_eq!(
            serde_json::from_str::<SwarmIngestPolicy>(&raw).unwrap(),
            reviewed.rules
        );
        let public = module
            .read_embedded(EmbeddedRead::IngestPolicy)
            .await
            .unwrap();
        for projection in [preview, saved, public] {
            let encoded = projection.to_string();
            assert!(!encoded.contains("approval") && !encoded.contains(&approval.authorizer));
            assert!(!encoded.contains(actor) && !encoded.contains("forged"));
        }

        // A waiting writer must notice even when the final values match.
        let guard = module.ingest_lock.lock().await;
        let owner = std::sync::Arc::downgrade(&backend);
        let rules = BackfillPolicy(reviewed.clone());
        let key = SecretString::new("unused");
        let candidate = json!({"source_backend":"qbittorrent","exclusive":false});
        let pending = module.backfill_import_for_owner(candidate, &key, &rules, &owner);
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("backfill did not wait for the writer"),
            _ = std::future::ready(()) => {}
        }
        for enabled in [true, false] {
            module
                .dispatch(
                    "cryo_freeze",
                    json!({"dry_run":false,"enabled":enabled}),
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        drop(guard);
        let err = pending.await.unwrap_err();
        assert!(err.to_string().contains("sharing settings changed"));
        let (frozen, resumed) = db.controls(None, None, true).await.unwrap();
        assert!(!frozen && resumed.rules == reviewed.rules);
        assert!(resumed.approval == reviewed.approval && resumed != reviewed);
        module
            .dispatch_as(
                "ingest_policy_set",
                patch(false),
                None,
                None,
                "mcp:operator-b",
            )
            .await
            .unwrap();
        let (_, renewed) = db.controls(None, None, true).await.unwrap();
        let second = renewed.approval.as_ref().unwrap();
        assert_eq!(renewed.rules, reviewed.rules);
        assert_ne!(second.revision, approval.revision);
        assert_ne!(second.authorizer, approval.authorizer);
        drop(backend);
        module
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
        let reopened = module.ensure_opened().await.unwrap();
        assert!(
            reopened
                .swarm_db()
                .controls(None, None, true)
                .await
                .unwrap()
                .1
                == renewed
        );
        drop(reopened);
        module
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
    }

    #[tokio::test]
    async fn sharing_review_fences_parallel_edits_freeze_and_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::new(4),
        );
        assert!(module.ingest_policy_revision().await.is_err());
        assert!(module.backend_if_open().await.is_none());
        let backend = module.ensure_opened().await.unwrap();
        let first = module.ingest_policy_revision().await.unwrap();
        let schedule = |dry| {
            json!({"auto_backfill_enabled": true,
            "allow_qbittorrent":true, "auto_cross_seed_enabled":true, "dry_run":dry})
        };
        let preview = module
            .reviewed_ingest_policy(schedule(true), "operator-a", &first)
            .await
            .unwrap();
        assert_eq!(preview["policy"]["max_auto_publishes_per_hour"], 10);
        assert_eq!(module.ingest_policy_revision().await.unwrap(), first);
        let limit = |n| json!({"max_auto_publishes_per_hour":n, "dry_run":false});
        module
            .reviewed_ingest_policy(limit(1), "operator-b", &first)
            .await
            .unwrap();
        let second = module.ingest_policy_revision().await.unwrap();
        assert_ne!(first, second);
        let mut forged = schedule(false);
        forged["policy_revision"] = json!(second);
        assert!(module
            .reviewed_ingest_policy(forged, "operator-a", &first)
            .await
            .is_err());
        let (_, state) = backend.swarm_db().controls(None, None, true).await.unwrap();
        assert_eq!(state.rules.max_auto_publishes_per_hour, 1);
        assert!(!state.rules.auto_backfill_enabled && state.schedule.is_none());

        // Restoring the original value must not revive an old confirmation.
        module
            .reviewed_ingest_policy(limit(10), "operator-b", &second)
            .await
            .unwrap();
        assert!(module
            .reviewed_ingest_policy(schedule(false), "operator-a", &first)
            .await
            .is_err());
        let current = module.ingest_policy_revision().await.unwrap();
        let (a, b) = tokio::join!(
            module.reviewed_ingest_policy(limit(3), "operator-a", &current),
            module.reviewed_ingest_policy(limit(4), "operator-b", &current),
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let current = module.ingest_policy_revision().await.unwrap();
        for enabled in [true, false] {
            module
                .dispatch(
                    "cryo_freeze",
                    json!({"enabled":enabled, "dry_run":false}),
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        assert!(module
            .reviewed_ingest_policy(schedule(false), "operator-a", &current)
            .await
            .is_err());

        let current = module.ingest_policy_revision().await.unwrap();
        drop(backend);
        module
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
        assert!(module
            .reviewed_ingest_policy(schedule(false), "operator-a", &current)
            .await
            .is_err());
        assert!(module.backend_if_open().await.is_none());
        module.ensure_opened().await.unwrap();
        assert!(module
            .reviewed_ingest_policy(schedule(false), "operator-a", &current)
            .await
            .is_err());
        let latest = module.ingest_policy_revision().await.unwrap();
        let saved = module
            .reviewed_ingest_policy(schedule(false), "operator-a", &latest)
            .await
            .unwrap();
        assert_eq!(saved["policy"]["auto_backfill_enabled"], true);
        module
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
    }

    #[tokio::test]
    async fn scheduled_backfill_records_initiator_separately_from_later_policy_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::new(4),
        );
        let backend = module.ensure_opened().await.unwrap();
        let db = backend.swarm_db();
        let change =
            |settings, actor| module.dispatch_as("ingest_policy_set", settings, None, None, actor);
        let enable = json!({"auto_backfill_enabled":true,"allow_qbittorrent":true,
            "auto_cross_seed_enabled":true,"dry_run":false});
        change(enable.clone(), "operator-a").await.unwrap();
        let (_, first) = db.controls(None, None, true).await.unwrap();
        let original = first.schedule.as_ref().unwrap();
        assert!(first.schedule == first.approval);
        assert!(
            change(json!({"dry_run":false,"actor":"operator-a"}), "operator-b")
                .await
                .is_err()
        );
        assert!(db.controls(None, None, true).await.unwrap().1 == first);
        change(
            json!({"dry_run":false,"max_auto_publishes_per_hour":1}),
            "operator-b",
        )
        .await
        .unwrap();
        let (_, edited) = db.controls(None, None, true).await.unwrap();
        assert!(edited.schedule == first.schedule);
        let latest = edited.approval.as_ref().unwrap();
        assert_ne!(original.authorizer, latest.authorizer);
        assert_ne!(original.revision, latest.revision);
        assert_eq!(edited.rules.effective_max_auto_publishes_per_hour(), 1);
        // Disabling a prerequisite cancels this grant. A fresh opt-in gets
        // a new ID, even if every setting will have the same value again.
        change(
            json!({"dry_run":false,"allow_qbittorrent":false}),
            "operator-b",
        )
        .await
        .unwrap();
        let (_, stopped) = db.controls(None, None, true).await.unwrap();
        assert!(stopped.schedule.is_none() && !stopped.rules.auto_backfill_enabled);
        change(enable, "operator-b").await.unwrap();
        let (_, restarted) = db.controls(None, None, true).await.unwrap();
        let next = restarted.schedule.unwrap();
        assert_ne!(next.revision, original.revision);
        assert_eq!(next.authorizer, latest.authorizer);
        drop(backend);
        module
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
    }

    #[tokio::test]
    async fn operator_controls_survive_reopen_and_do_not_pretend_to_be_enrolled() {
        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                ..Default::default()
            },
            EventBus::new(4),
        );
        let read = |action| module.dispatch(action, json!({}), None, None);
        for action in [
            "status",
            "standing",
            "tree",
            "ingest_policy",
            "flags",
            "bounties",
            "requests",
            "diagnostics",
        ] {
            read(action).await.unwrap();
        }
        assert_eq!(read("status").await.unwrap()["lease_ttl_secs"], Value::Null);
        let mut update = json!({"auto_publish_enabled":true,"max_auto_publishes_per_hour":17,"min_height_px":1080});
        let preview = module
            .dispatch("ingest_policy_set", update.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(preview["policy"]["max_auto_publishes_per_hour"], 10);
        assert_eq!(
            read("ingest_policy").await.unwrap()["auto_publish_enabled"],
            false
        );
        update["dry_run"] = json!(false);
        module
            .dispatch("ingest_policy_set", update, None, None)
            .await
            .unwrap();
        module
            .dispatch(
                "cryo_freeze",
                json!({"dry_run":false,"enabled":true}),
                None,
                None,
            )
            .await
            .unwrap();
        module
            .shutdown_graceful(std::time::Duration::from_secs(1))
            .await;
        assert_eq!(read("standing").await.unwrap()["cryo_active"], true);
        assert_eq!(read("ingest_policy").await.unwrap()["min_height_px"], 1080);
        for action in [
            "invites",
            "adopt",
            "subtree_freeze",
            "request_create",
            "bounty_fill",
            "flag_submit",
            "retract",
            "voucher_redeem",
        ] {
            assert!(
                module
                    .dispatch(
                        action,
                        json!({"dry_run":false,"member_id":"forged","escrow_mbp":1000000}),
                        None,
                        None
                    )
                    .await
                    .is_err(),
                "{action}"
            );
        }
        assert!(!tmp.path().join("monarr.db").exists());
    }

    #[tokio::test]
    async fn verified_lease_is_bound_to_vault_key_and_escrow_uses_local_account() {
        let now = Utc::now() - Duration::seconds(2);
        let start = DateTime::from_timestamp(now.timestamp() / 3600 * 3600, 0).unwrap();
        let generate = || SwarmSigningKey::generate().unwrap();
        let root = generate();
        let node = generate();
        let mut seeds = Vec::new();
        let mut witnesses = Vec::new();
        for _ in 0..4 {
            let k = generate();
            let n = GenesisSupernode {
                cert_id: Uuid::new_v4(),
                ed25519_pubkey_b64: k.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 5,
            };
            witnesses.push((
                k,
                SwarmSupernodeCert::new_uniform(
                    n.cert_id,
                    n.ed25519_pubkey_b64.clone(),
                    n.x25519_pubkey_b64.clone(),
                    n.capmail_commitment.clone(),
                    5,
                    start,
                ),
            ));
            seeds.push(n);
        }
        let anchor = seeds[0].cert_id;
        let g = SwarmGenesis::new(root.public_key_b64(), "ab".repeat(32), start, seeds, vec![])
            .unwrap();
        let swarm = g.swarm_id_hex().unwrap();
        let id = Uuid::new_v4();
        let mut cert = SwarmMemberCert {
            cert_id: id,
            tree_depth: 1,
            cluster_anchor_cert_id: anchor,
            parent_id: anchor,
            lineage_path: vec![anchor],
            member_ed25519_pubkey_b64: node.public_key_b64(),
            capmail_commitment: "cd".repeat(32),
            can_invite: true,
            invite_quota: 1,
            issued_at: now,
            expires_at: now + Duration::days(30),
            witness_sigs: vec![],
        };
        cert.sign_witnesses(&swarm, &witnesses[1..3]).unwrap();
        let mut lease = SwarmStandingLease {
            proto_epoch: 1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: swarm.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id: id,
            cluster_anchor_cert_id: anchor,
            sponsor_cert_id: Some(anchor),
            standing_state: StandingState::Active,
            issued_at: now,
            expires_at: now + Duration::hours(3),
            operational_epoch_day: (now.timestamp() / 86400) as u64,
            operational_epoch_rev: 0,
            sealed_epoch_psk_b64: None,
            witness_sigs: vec![],
        };
        lease
            .sign_witnesses(&[&witnesses[1], &witnesses[2]])
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().to_owned(),
                ..Default::default()
            },
            EventBus::new(8),
        );
        let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
        let tok = SecretString::new(lease.encode().unwrap());
        let attest = |index: usize, lease_id: Uuid| {
            SigEnvelope::sign(
                &witnesses[index].0,
                "monarr.swarm.subnet_attestation.v1",
                &swarm,
                json!({"member_cert_id":id,"lease_id":lease_id,"subnet":{"V4":[8,8,8]}}),
            )
            .unwrap()
        };
        let a = attest(1, lease.lease_id);
        let b = attest(2, lease.lease_id);
        let enrollment = json!({"dry_run":false,"membership":{"genesis":g.sign_genesis(&root).unwrap(),"certificate":cert,"subnet_attestations":[a,b]},"swarm_id":swarm});
        let mut tampered = json!([a, b]);
        for proof in tampered.as_array_mut().unwrap() {
            proof["payload"]["subnet"] = json!({"V4":[1,1,1]});
        }
        let other = Uuid::new_v4();
        for invalid in [
            json!([]),
            json!([a]),
            json!([a, a]),
            json!([a, attest(0, lease.lease_id)]),
            json!([attest(1, other), attest(2, other)]),
            tampered,
        ] {
            let mut bad = enrollment.clone();
            bad["membership"]["subnet_attestations"] = invalid;
            assert!(module
                .dispatch("invites", bad, Some(&tok), Some(&key))
                .await
                .is_err());
        }
        let install = |key| module.dispatch("invites", enrollment.clone(), Some(&tok), Some(key));
        let wrong = SecretString::new(STANDARD.encode(generate().pkcs8_der()));
        assert!(install(&wrong).await.is_err());
        let result = install(&key).await.unwrap();
        assert!(!result.to_string().contains("scap1."));
        assert!(install(&key).await.is_err());
        let backend = module.ensure_opened().await.unwrap();
        let db = backend.swarm_db();
        let account = format!("USER:{id}");
        db.commit_ledger_tx(LedgerTxInput {
            tx_id: "mint-1".into(),
            idem_key: "mint-1".into(),
            epoch_day: 1,
            kind: "MINT".into(),
            ref_id: None,
            quorum_sigs_json: None,
            legs: vec![
                LedgerLegInput {
                    account_id: "SYS:TREASURY_MINT".into(),
                    delta_mbp: -2_000_000,
                },
                LedgerLegInput {
                    account_id: account,
                    delta_mbp: 2_000_000,
                },
            ],
        })
        .await
        .unwrap();
        let execute = |name, body| module.dispatch(name, body, None, Some(&key));
        let r=execute("request_create",json!({"dry_run":false,"title":"Test release","requester_id":"someone else","escrow_mbp":1_000_000})).await.unwrap();
        let read = execute("requests", json!({})).await.unwrap();
        assert_eq!(read["requests"][0]["request_id"], r["request_id"]);
        assert_eq!(read["requests"][0]["requester_id"], id.to_string());
        let standing = execute("standing", json!({})).await.unwrap();
        assert_eq!(standing["balance_mbp"], 1_000_000);
        assert_eq!(standing["has_pending_voucher"], false);
        assert!(execute(
            "request_create",
            json!({"title":"Example","media_kind":"unlisted","escrow_mbp":1_000_000})
        )
        .await
        .is_err());
        assert_eq!(
            execute("tree", json!({})).await.unwrap()["edges"][0]["is_local"],
            true
        );
        db.call_conn(|c| c.execute("INSERT INTO swarm_member_state(member_id, updated_at, pending_voucher_nullifier)
            SELECT member_id, 'now', 'fixture-pending' FROM swarm_identity WHERE singleton=1
            ON CONFLICT(member_id) DO UPDATE SET pending_voucher_nullifier=excluded.pending_voucher_nullifier",[])
            .map_err(db_err)).await.unwrap();
        for action in ["standing", "voucher_reconcile"] {
            let state = execute(action, json!({"dry_run":true})).await.unwrap();
            assert_eq!(state["has_pending_voucher"], true);
            assert!(!state.to_string().contains("fixture-pending"));
        }
        assert!(standing["lease_ttl_secs"].as_i64().unwrap() > 10_000);
        assert_eq!(
            execute("tree", json!({})).await.unwrap()["summary"]["node_count"],
            1
        );
        execute("invites", json!({"dry_run":false})).await.unwrap();
        assert!(execute("invites", json!({"dry_run":false})).await.is_err());
        let before = db.member().await.unwrap().unwrap();
        assert!(before.active);
        execute("cryo_freeze", json!({"dry_run":false, "enabled":true}))
            .await
            .unwrap();
        assert!(!db.member().await.unwrap().unwrap().authorizes_fill(&before));
        execute("cryo_freeze", json!({"dry_run":false, "enabled":false}))
            .await
            .unwrap();
        db.call_conn(move |c| c.execute(
            "INSERT INTO swarm_revocation_deltas(seq,target_kind,target_id,action,reason_code,evidence_hash,quorum_sigs_json,created_at)
             VALUES(1,'lease',?1,'revoke','test','test','[]',?2)",
            params![lease.lease_id.to_string(),now.to_rfc3339()]).map_err(db_err)).await.unwrap();
        assert!(!db.member().await.unwrap().unwrap().active);
        assert!(execute("standing", json!({})).await.unwrap()["lease_ttl_secs"].is_null());
        assert!(execute(
            "request_create",
            json!({"dry_run":false,"title":"Revoked","escrow_mbp":1_000_000})
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn membership_renewal_allows_attested_subnet_change_adopt_and_epoch_rotation() {
        use monarr_swarm_crypto::actions::SwarmAdoptionCert;
        use monarr_swarm_crypto::governance::{GovernanceEpochCheckpoint, DOMAIN_GOV_CHECKPOINT};

        let now = Utc::now() - Duration::seconds(10);
        let start = DateTime::from_timestamp(now.timestamp() / 3600 * 3600, 0).unwrap();
        let root = SwarmSigningKey::generate().unwrap();
        let node = SwarmSigningKey::generate().unwrap();
        let mut seeds = Vec::new();
        let mut witnesses = Vec::new();
        for _ in 0..4 {
            let k = SwarmSigningKey::generate().unwrap();
            let n = GenesisSupernode {
                cert_id: Uuid::new_v4(),
                ed25519_pubkey_b64: k.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 5,
            };
            witnesses.push((
                k,
                SwarmSupernodeCert::new_uniform(
                    n.cert_id,
                    n.ed25519_pubkey_b64.clone(),
                    n.x25519_pubkey_b64.clone(),
                    n.capmail_commitment.clone(),
                    5,
                    start,
                ),
            ));
            seeds.push(n);
        }
        let anchor0 = seeds[0].cert_id;
        let anchor1 = seeds[1].cert_id;
        let g = SwarmGenesis::new(root.public_key_b64(), "ab".repeat(32), start, seeds, vec![])
            .unwrap();
        let g_env = g.sign_genesis(&root).unwrap();
        let swarm = g.swarm_id_hex().unwrap();
        let id = Uuid::new_v4();
        let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));

        let make_cert = |anchor: Uuid,
                         issued: DateTime<Utc>,
                         roster: &[(SwarmSigningKey, SwarmSupernodeCert)]| {
            let mut cert = SwarmMemberCert {
                cert_id: id,
                tree_depth: 1,
                cluster_anchor_cert_id: anchor,
                parent_id: anchor,
                lineage_path: vec![anchor],
                member_ed25519_pubkey_b64: node.public_key_b64(),
                capmail_commitment: "cd".repeat(32),
                can_invite: true,
                invite_quota: 1,
                issued_at: issued,
                expires_at: issued + Duration::days(30),
                witness_sigs: vec![],
            };
            let w: Vec<_> = roster
                .iter()
                .filter(|(_, sn)| sn.cert_id != anchor)
                .take(2)
                .cloned()
                .collect();
            cert.sign_witnesses(&swarm, &w).unwrap();
            cert
        };
        let make_lease =
            |anchor: Uuid,
             issued: DateTime<Utc>,
             roster: &[(SwarmSigningKey, SwarmSupernodeCert)]| {
                let mut lease = SwarmStandingLease {
                    proto_epoch: 1,
                    alg: AlgId::Ed25519V1,
                    swarm_id_hex: swarm.clone(),
                    lease_id: Uuid::new_v4(),
                    member_cert_id: id,
                    cluster_anchor_cert_id: anchor,
                    sponsor_cert_id: Some(anchor),
                    standing_state: StandingState::Active,
                    issued_at: issued,
                    expires_at: issued + Duration::hours(3),
                    operational_epoch_day: (issued.timestamp() / 86400) as u64,
                    operational_epoch_rev: 0,
                    sealed_epoch_psk_b64: None,
                    witness_sigs: vec![],
                };
                let refs: Vec<_> = roster
                    .iter()
                    .filter(|(_, sn)| sn.cert_id != anchor)
                    .take(2)
                    .collect();
                lease.sign_witnesses(&refs).unwrap();
                lease
            };
        let attest_for =
            |lease_id: Uuid,
             anchor: Uuid,
             subnet: Value,
             roster: &[(SwarmSigningKey, SwarmSupernodeCert)]| {
                roster
                    .iter()
                    .filter(|(_, sn)| sn.cert_id != anchor)
                    .take(2)
                    .map(|(sk, _)| {
                        SigEnvelope::sign(
                            sk,
                            "monarr.swarm.subnet_attestation.v1",
                            &swarm,
                            json!({"member_cert_id": id, "lease_id": lease_id, "subnet": subnet}),
                        )
                        .unwrap()
                    })
                    .collect::<Vec<_>>()
            };

        let tmp = tempfile::tempdir().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().to_owned(),
                ..Default::default()
            },
            EventBus::new(8),
        );
        let t1 = now - Duration::seconds(6);
        let cert1 = make_cert(anchor0, t1, &witnesses);
        let lease1 = make_lease(anchor0, t1, &witnesses);
        let att1 = attest_for(
            lease1.lease_id,
            anchor0,
            json!({"V4": [8, 8, 8]}),
            &witnesses,
        );
        let tok1 = SecretString::new(lease1.encode().unwrap());
        let env1 = json!({
            "dry_run": false,
            "swarm_id": swarm,
            "membership": {"genesis": g_env, "certificate": cert1, "subnet_attestations": att1}
        });
        module
            .dispatch("invites", env1, Some(&tok1), Some(&key))
            .await
            .unwrap();

        // (a) Legitimate DHCP subnet change fails without valid attestations and succeeds with K-of-N attestations.
        let t2 = now - Duration::seconds(4);
        let lease2 = make_lease(anchor0, t2, &witnesses);
        let tok2 = SecretString::new(lease2.encode().unwrap());
        let bad_env2 = json!({
            "dry_run": false,
            "swarm_id": swarm,
            "membership": {"genesis": g_env, "certificate": cert1, "subnet_attestations": []}
        });
        assert!(module
            .dispatch("invites", bad_env2, Some(&tok2), Some(&key))
            .await
            .is_err());
        let att2 = attest_for(
            lease2.lease_id,
            anchor0,
            json!({"V4": [1, 1, 1]}),
            &witnesses,
        );
        let env2 = json!({
            "dry_run": false,
            "swarm_id": swarm,
            "membership": {"genesis": g_env, "certificate": cert1, "subnet_attestations": att2}
        });
        module
            .dispatch("invites", env2, Some(&tok2), Some(&key))
            .await
            .unwrap();
        let db = module.ensure_opened().await.unwrap().swarm_db().clone();
        assert_eq!(
            db.member().await.unwrap().unwrap().subnet,
            monarr_swarm_econ::SubnetPrefix::v4(1, 1, 1)
        );

        // (b) Renewal after adopt with updated cluster cert succeeds.
        let t_adopt = now - Duration::seconds(3);
        let mut adopt_cert = SwarmAdoptionCert {
            adopted_member_cert_id: id,
            adopted_member_pubkey_b64: node.public_key_b64(),
            new_supernode_cert_id: anchor1,
            new_tree_depth: 1,
            new_lineage_path: vec![anchor1],
            issued_at: t_adopt,
            witness_sigs: vec![],
        };
        adopt_cert
            .sign_witnesses(&swarm, &[&witnesses[2], &witnesses[3]])
            .unwrap();
        module
            .dispatch(
                "adopt",
                json!({
                    "dry_run": false,
                    "member_id": id.to_string(),
                    "new_parent_id": anchor1.to_string(),
                    "certificate": adopt_cert,
                }),
                None,
                Some(&key),
            )
            .await
            .unwrap();
        assert!(!db.member().await.unwrap().unwrap().active);

        let t3 = now - Duration::seconds(2);
        let cert3 = make_cert(anchor1, t3, &witnesses);
        let lease3 = make_lease(anchor1, t3, &witnesses);
        let att3 = attest_for(
            lease3.lease_id,
            anchor1,
            json!({"V4": [1, 1, 1]}),
            &witnesses,
        );
        let tok3 = SecretString::new(lease3.encode().unwrap());
        let env3 = json!({
            "dry_run": false,
            "swarm_id": swarm,
            "membership": {"genesis": g_env, "certificate": cert3, "subnet_attestations": att3}
        });
        module
            .dispatch("invites", env3, Some(&tok3), Some(&key))
            .await
            .unwrap();
        let after_adopt = db.member().await.unwrap().unwrap();
        assert!(after_adopt.active);
        assert_eq!(after_adopt.cluster, anchor1.to_string());

        // (c) Renewal after governance epoch 1 checkpoint succeeds using epoch 1 roster
        // (even with a newly rotated supernode key not present in genesis).
        let replacement_k = SwarmSigningKey::generate().unwrap();
        let replacement_sn = SwarmSupernodeCert::new_uniform(
            Uuid::new_v4(),
            replacement_k.public_key_b64(),
            generate_x25519_pubkey_b64().unwrap(),
            "ef".repeat(32),
            5,
            start,
        );
        let epoch1_witnesses = vec![
            witnesses[0].clone(),
            witnesses[1].clone(),
            witnesses[2].clone(),
            (replacement_k, replacement_sn),
        ];
        let epoch1_roster: Vec<_> = epoch1_witnesses.iter().map(|(_, sn)| sn.clone()).collect();
        let cp = GovernanceEpochCheckpoint {
            generation: 1,
            epoch_month: now.format("%Y-%m").to_string(),
            issued_at: now - Duration::seconds(1),
            active_root_pubkey_b64: root.public_key_b64(),
            active_supernode_cert_ids: epoch1_roster.iter().map(|s| s.cert_id).collect(),
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.0.0".into(),
            previous_min_protocol_version: None,
            announced_utc: None,
            sunset_utc: None,
            urgent_cve: false,
            urgent_cve_cosigs: vec![],
            trusted_zk_relay_domains: vec![],
        };
        let cp_env = SigEnvelope::sign(&root, DOMAIN_GOV_CHECKPOINT, &swarm, cp).unwrap();
        db.install_governance_checkpoint(&cp_env, &epoch1_roster, now)
            .await
            .unwrap();

        let lease4 = make_lease(anchor1, now, &epoch1_witnesses);
        let cert4 = make_cert(anchor1, now, &epoch1_witnesses);
        let att4 = attest_for(
            lease4.lease_id,
            anchor1,
            json!({"V4": [9, 9, 9]}),
            &epoch1_witnesses,
        );
        let tok4 = SecretString::new(lease4.encode().unwrap());
        let env4 = json!({
            "dry_run": false,
            "swarm_id": swarm,
            "membership": {"genesis": g_env, "certificate": cert4, "subnet_attestations": att4}
        });
        module
            .dispatch("invites", env4, Some(&tok4), Some(&key))
            .await
            .unwrap();
        let after_epoch1 = db.member().await.unwrap().unwrap();
        assert!(after_epoch1.active);
        assert_eq!(
            after_epoch1.subnet,
            monarr_swarm_econ::SubnetPrefix::v4(9, 9, 9)
        );
        assert!(after_epoch1.lease_id == Some(lease4.lease_id));
    }

    #[cfg(unix)]
    #[test]
    fn linked_db_and_journal_are_rejected_before_open() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("library");
        std::fs::write(&victim, b"unchanged").unwrap();
        for name in [
            "swarm.db",
            "swarm.db-journal",
            "swarm.db-wal",
            "swarm.db-shm",
        ] {
            let link = tmp.path().join(name);
            std::fs::hard_link(&victim, &link).unwrap();
            assert!(SwarmDb::open(&tmp.path().join("swarm.db")).is_err());
            std::fs::remove_file(link).unwrap();
        }
        assert_eq!(std::fs::read(victim).unwrap(), b"unchanged");
    }
}
