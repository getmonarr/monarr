//! A tracker withdrawal starts a search, never a delete. Only a later audit
//! can retire an independently verified, superseded publication.
use super::{
    duplicate_hashes, evaluate_transfer_decision_with_context, share_limits, tagging,
    withdrawal_proof::{proof, WithdrawalProof},
    GuardianEngine, TransferSafetyContext,
};
use chrono::Utc;
use monarr_clients::QbittorrentBackend;
use monarr_core::{
    DeletePolicy, GuardianClassification, MonarrError, MonarrEvent, Result, SafetyDecision,
    ScheduledWritePermit, TransferBackend, TransferInfo, TransferTrackerInfo,
};
use monarr_storage::{RecycleLocation, StorageEngine};
use serde_json::json;
use std::sync::Arc;

fn held() -> MonarrError {
    MonarrError::Policy(
        "withdrawal evidence changed or incomplete, preserving files for review".into(),
    )
}

// Do not act on configurable substring matches alone, working mirrors, a
// tracker-wide incident, or an authentication/network error.
fn confirmed(domain: &str, rows: &[TransferTrackerInfo]) -> bool {
    !domain.is_empty()
        && !rows.is_empty()
        && rows.iter().all(|r| {
            let message = r
                .msg
                .trim()
                .trim_end_matches(['.', '!'])
                .to_ascii_lowercase();
            matches!(r.status.as_str(), "error" | "tracker_error")
                && url::Url::parse(&r.url).ok().is_some_and(|url| {
                    matches!(url.scheme(), "http" | "https" | "udp")
                        && url
                            .host_str()
                            .is_some_and(|host| host.eq_ignore_ascii_case(domain))
                })
                && matches!(
                    message.as_str(),
                    "unregistered torrent"
                        | "torrent not registered"
                        | "torrent is not registered"
                        | "torrent has been removed"
                        | "torrent was removed"
                        | "torrent has been trumped"
                        | "torrent trumped"
                        | "torrent deleted"
                )
        })
}

// The permit pins the transition, but shutdown, module state and the
// independent writer observer can still revoke permission during a long read.
async fn recheck_writer(
    engine: &GuardianEngine,
    gate: &Arc<dyn monarr_core::ScheduledWriteGate>,
) -> Result<()> {
    gate.check_write_authority("guardian_withdrawal", None)
        .await?;
    if engine
        .scheduled_write_gate()
        .is_none_or(|live| !Arc::ptr_eq(&live, gate))
    {
        return Err(held());
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Guard {
    gate: Arc<dyn monarr_core::ScheduledWriteGate>,
    engine: GuardianEngine,
    client: Arc<QbittorrentBackend>,
    original: TransferInfo,
    evidence: WithdrawalProof,
    decision: SafetyDecision,
}

impl Guard {
    async fn current(&self) -> Result<()> {
        let engine = &self.engine;
        let t = &self.original;
        recheck_writer(engine, &self.gate).await?;
        let config = engine.config();
        let clients = engine.transfers.qbit_backends().await;
        if !config.effective_withdrawal_repair()
            || engine.mutation_policy().lock_runtime_mutations
            || !matches!(clients.as_slice(),[qb] if Arc::ptr_eq(qb,&self.client))
            || engine.active_reader_check().is_none_or(|check| check(t))
            || engine.db.transfer_hash_is_restricted(&t.info_hash).await?
            || engine
                .store()
                .verify_transfer(t)
                .await?
                .is_none_or(|owner| {
                    owner.generation != self.evidence.generation
                        || owner.job_id != self.evidence.binding_id
                })
            || !self.evidence.recheck(&engine.db, t).await?
        {
            return Err(held());
        }
        self.client.validate_removal(t)?;
        if self.client.translate_remote_to_local(&t.files[0].path)? != t.files[0].path {
            return Err(held());
        }
        let decision = engine.withdrawal_decision(t)?;
        if decision.policy_digest != self.decision.policy_digest
            || decision.facts.files != self.decision.facts.files
        {
            return Err(held());
        }
        let id = &self.evidence.old_identity;
        if self.evidence.replacement_id.is_none()
            || match self.evidence.old_library {
                Some(_) => !decision.can_move_superseded_pair(id.dev, id.ino, Utc::now()),
                None => id.nlink != 1 || !decision.permissions.stage.is_known_safe(),
            }
        {
            return Err(held());
        }
        Ok(())
    }

    // Called inside the normal router's final authority check.
    pub(super) async fn before_detach(&self, current: &TransferInfo) -> Result<()> {
        tagging::same_observation(&self.original, current)?;
        let fresh = inspect(&self.client, &self.original).await?;
        if !same_seed(&self.original, &fresh) {
            return Err(held());
        }
        self.current().await
    }

    async fn retire(self) -> Result<()> {
        let e = &self.engine;
        let p = &self.evidence;
        let t = &self.original;
        let file = &t.files[0].path;
        let key = format!("guardian.withdrawal.v1.{}.{}", p.binding_id, p.generation);
        if e.db.get_kv(&key).await?.is_some() {
            return Err(held());
        }
        self.current().await?;
        let (library_bin, download_bin) = if let Some(lib) = &p.old_library {
            let (a, b) = StorageEngine::superseded_destinations(lib, file, &p.old_identity)?;
            (Some(a), b)
        } else {
            (
                None,
                file.parent()
                    .ok_or_else(held)?
                    .join(".monarr-recycle")
                    .join(format!(
                        "{}-{}-{}",
                        t.info_hash, p.old_identity.dev, p.old_identity.ino
                    )),
            )
        };
        let recycle = |stage| {
            if let Some(lib) = &p.old_library {
                StorageEngine::recycle_superseded_pair(lib, file, &p.old_identity, stage)
            } else {
                StorageEngine::recycle_file(file, &download_bin, &p.old_identity, stage)
            }
        };
        if recycle(false)? != RecycleLocation::Original {
            return Err(held());
        }
        let journal = |state: &str| {
            json!({"state":state,"binding_id":p.binding_id,"info_hash":t.info_hash,
            "generation":p.generation,"old":p.media_file_id,"replacement":p.replacement_id,
            "identity":p.old_identity,"download":file,"library":p.old_library,
            "download_bin":download_bin,"library_bin":library_bin,"at":Utc::now()})
        };
        // An interrupted or uncertain remote effect is held, never replayed.
        e.db.set_kv(&key, &journal("detach_pending")).await?;
        let (deleted, owner) = Box::pin(tagging::detach_with_final_check(
            &e.transfers,
            &e.db,
            t,
            DeletePolicy::TorrentOnly,
            false,
            e.active_reader_check(),
            Some(self.decision.facts.clone()),
            Some(Arc::new(self.clone())),
        ))
        .await?;
        let owner = owner.ok_or_else(held)?;
        if deleted != 0 || owner.job_id != p.binding_id || owner.generation != p.generation {
            return Err(held());
        }
        let after = async {
            e.db.set_kv(&key, &journal("detached")).await?;
            e.transfers
                .verify_detached_payload(t, &p.old_identity)
                .await?;
            self.current().await?;
            if recycle(true)? != RecycleLocation::Staged {
                return Err(held());
            }
            Ok(())
        }
        .await;
        // Even if staging failed, a confirmed client detach must not be replayed.
        e.db.confirm_torrent_removal(&owner).await?;
        let state = if after.is_ok() {
            "recycled"
        } else {
            "review_after_detach"
        };
        e.db.set_kv(&key, &journal(state)).await?;
        e.withdrawal_event(t, state).await?;
        after
    }
}

#[cfg(test)]
mod tests;

fn same_seed(a: &TransferInfo, b: &TransferInfo) -> bool {
    tagging::same_observation(a, b).is_ok()
        && a.save_path == b.save_path
        && a.category == b.category
        && a.tags == b.tags
        && a.state == b.state
        && a.is_private == b.is_private
        && a.tracker_domain == b.tracker_domain
        && b.progress == 1.0
        && b.ratio >= a.ratio
        && b.seed_time_secs >= a.seed_time_secs
        && a.total_bytes == b.total_bytes
        && matches!((a.files.as_slice(),b.files.as_slice()),([x],[y]) if x.path==y.path && x.index==y.index
            && x.size_bytes==y.size_bytes && x.priority==y.priority && y.progress==1.0)
}

async fn inspect(client: &QbittorrentBackend, t: &TransferInfo) -> Result<TransferInfo> {
    let d = client.inspect_transfer(&t.info_hash).await?;
    let domain = t.tracker_domain.as_deref().ok_or_else(held)?;
    tagging::same_observation(t, &d.info)?;
    if !matches!(d.info.files.as_slice(), [file] if client.translate_remote_to_local(&file.path)? == file.path)
        || !confirmed(domain, &d.trackers)
        || d.info.instance_id != client.instance_id()
        || d.info
            .tracker_domain
            .as_deref()
            .is_some_and(|v| !v.eq_ignore_ascii_case(domain))
    {
        return Err(held());
    }
    let mut fresh = d.info;
    fresh.tracker_domain = t.tracker_domain.clone();
    fresh.tracker_status = Some(d.trackers[0].msg.clone());
    Ok(fresh)
}

impl GuardianEngine {
    fn withdrawal_decision(&self, t: &TransferInfo) -> Result<SafetyDecision> {
        let now = Utc::now();
        let cfg = self.config();
        let rules = self.rule_set();
        let [file] = t.files.as_slice() else {
            return Err(held());
        };
        if !cfg.effective_withdrawal_repair()
            || self.mutation_policy().lock_runtime_mutations
            || !self
                .download_roots
                .iter()
                .any(|root| file.path.starts_with(root))
            || self.active_reader_check().is_none_or(|check| check(t))
        {
            return Err(held());
        }
        StorageEngine::catalog_source_identity(&file.path, &self.download_roots)?;
        let fs_key = crate::unregistered_first_seen_key(&t.instance_id, &t.info_hash);
        let first = self
            .unregistered_first_seen
            .read()
            .map_err(|_| held())?
            .get(&fs_key)
            .copied()
            .ok_or_else(held)?;
        if first < t.added_at
            || ((now - first).num_seconds().max(0) as u64) < cfg.unregistered_grace_secs
        {
            return Err(held());
        }
        let classified =
            share_limits::classify_transfer_with_rules(t, &cfg, &rules, Some(first), now);
        if classified.entry.classification != GuardianClassification::Unregistered
            || classified.effective_delete_policy != DeletePolicy::SafeHardlink
        {
            return Err(held());
        }
        let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.instance_id = Some(t.instance_id.clone());
        ctx.first_seen_unregistered = Some(first);
        ctx.delete_policy = Some(DeletePolicy::TorrentOnly);
        ctx.policy_revision = t.tracker_domain.clone();
        ctx.active_readers.blocks_detach = true;
        let (decision, _, _) = evaluate_transfer_decision_with_context(t, &ctx, now);
        if !decision.permissions.detach.is_known_safe()
            || decision
                .facts
                .tracker_rule
                .as_ref()
                .is_none_or(|r| !r.rule_verified || !r.duty_satisfied)
        {
            return Err(held());
        }
        Ok(decision)
    }

    async fn withdrawal_event(&self, t: &TransferInfo, action: &str) -> Result<()> {
        let reason = match action {
            "replacement_requested" => {
                "Confirmed tracker withdrawal. Search queued with original preserved."
            }
            "recycled" => "Replacement verified. Obsolete download detached and moved to recovery.",
            _ => "Client removal confirmed. Check the recovery journal before moving files.",
        };
        let count = self
            .db
            .record_guardian_audit_batch(
                vec![(
                    t.info_hash.clone(),
                    "Unregistered".into(),
                    action.to_owned(),
                    false,
                    reason.to_owned(),
                )],
                self.config().audit_retention_days,
            )
            .await?;
        if count != 1 {
            return Err(held());
        }
        self.events.publish(MonarrEvent::GuardianAction {
            info_hash: t.info_hash.clone(),
            action: action.into(),
            dry_run: false,
            reason: reason.into(),
            at: Utc::now(),
        });
        Ok(())
    }

    pub(super) async fn replace_withdrawals(&self) -> Result<()> {
        let cfg = self.config();
        if !cfg.effective_withdrawal_repair() || self.mutation_policy().lock_runtime_mutations {
            return Ok(());
        }
        let _lock = self.audit_lock.lock().await;
        let (audit, rows) = self.audit_with_policies(false).await?;
        if audit.hydration_degraded || audit.fleet_ip_limit_exceeded {
            return Err(held());
        }
        let ambiguous = duplicate_hashes(audit.entries.iter().map(|r| r.info_hash.as_str()));
        let clients = self.transfers.qbit_backends().await;
        let [client] = clients.as_slice() else {
            return Err(held());
        };
        let mut remaining = cfg.max_unregistered_per_pass.min(4);
        for (entry, (t, policy)) in audit.entries.iter().zip(rows) {
            if remaining == 0 {
                break;
            }
            if entry.classification != GuardianClassification::Unregistered
                || policy != DeletePolicy::SafeHardlink
                || ambiguous.contains(&t.info_hash.to_ascii_lowercase())
                || t.instance_id != client.instance_id()
                || self.db.transfer_hash_is_restricted(&t.info_hash).await?
            {
                continue;
            }
            let Ok(Some(owner)) = self.store().verify_transfer(&t).await else {
                continue;
            };
            let key = format!(
                "guardian.withdrawal.v1.{}.{}",
                owner.job_id, owner.generation
            );
            if self.db.get_kv(&key).await?.is_some() {
                continue;
            }
            let Ok(fresh) = inspect(client, &t).await else {
                continue;
            };
            let Ok(decision) = self.withdrawal_decision(&fresh) else {
                continue;
            };
            if client.validate_removal(&fresh).is_err() {
                continue;
            }
            let gate = self.scheduled_write_gate().ok_or_else(held)?;
            let _permit =
                ScheduledWritePermit::acquire(Some(gate.as_ref()), "guardian_withdrawal", None)
                    .await?;
            let Some(evidence) = proof(&self.db, &fresh).await? else {
                continue;
            };
            if evidence.replacement_id.is_none() {
                recheck_writer(self, &gate).await?;
                self.withdrawal_decision(&fresh)?;
                if self
                    .db
                    .queue_withdrawal_repair(
                        &evidence.binding_id,
                        &fresh.info_hash,
                        evidence.generation,
                        &evidence.media_file_id,
                    )
                    .await?
                {
                    remaining -= 1;
                    self.withdrawal_event(&fresh, "replacement_requested")
                        .await?;
                }
            } else {
                remaining -= 1;
                Guard {
                    gate,
                    engine: self.clone(),
                    client: client.clone(),
                    original: fresh,
                    evidence,
                    decision,
                }
                .retire()
                .await?;
            }
        }
        Ok(())
    }
}
