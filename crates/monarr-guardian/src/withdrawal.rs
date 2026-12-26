//! A tracker withdrawal starts a search, never a delete. Only a later audit
//! can retire an independently verified, superseded publication.
use super::{
    duplicate_hashes, evaluate_transfer_decision_with_context, share_limits, tagging,
    withdrawal_proof::{proof, WithdrawalProof},
    GuardianEngine, TransferSafetyContext,
};
use crate::seeding::{validate_rules, SeedRule};
use chrono::Utc;
#[cfg(test)]
use monarr_clients::QbittorrentBackend;
use monarr_core::{
    DeletePolicy, GuardianClassification, MonarrError, MonarrEvent, Result, SafetyDecision,
    ScheduledWritePermit, StorageResolution, TransferBackend, TransferInfo, TransferTrackerInfo,
};
use monarr_storage::{RecycleLocation, StorageEngine};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
mod accounting;
mod archive;
pub(super) mod episode;
mod local;
pub(crate) mod preference;

pub use local::{CleanupSession, ReviewedDeleteError, ReviewedOriginal, ReviewedRequest};
pub use monarr_core::STORAGE_POLICY_KEY;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoragePolicy {
    pub enabled: bool,
    #[serde(default)]
    pub cleanup_replaced: bool,
    /// Opt-in for new, individually verified retirements only. This setting
    /// never authorizes deletion of an existing recovery entry.
    #[serde(default)]
    pub permanent_delete: bool,
    /// Only relax bonus retention on the reviewed resolution replacement path.
    #[serde(default)]
    pub ignore_bonus_points: bool,
    #[serde(default = "default_minimum_other_seeders")]
    pub minimum_other_seeders: u32,
    #[serde(default)]
    pub target_resolution: StorageResolution,
    pub rules: Vec<SeedRule>,
}

fn default_minimum_other_seeders() -> u32 {
    monarr_core::MIN_OTHER_SEEDERS
}

impl Default for StoragePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            cleanup_replaced: false,
            permanent_delete: false,
            ignore_bonus_points: false,
            minimum_other_seeders: default_minimum_other_seeders(),
            target_resolution: StorageResolution::default(),
            rules: Vec::new(),
        }
    }
}

impl StoragePolicy {
    pub(crate) fn ignore_tracker_bonus(&self) -> bool {
        self.enabled && self.permanent_delete && self.ignore_bonus_points
    }

    pub fn validate(&mut self) -> Result<()> {
        if self.permanent_delete && !self.enabled {
            return Err(MonarrError::Config(
                "Enable automatic replacement before permanent deletion".into(),
            ));
        }
        if self.ignore_bonus_points && !self.ignore_tracker_bonus() {
            return Err(MonarrError::Config(
                "Ignoring tracker bonuses requires permanent resolution replacement".into(),
            ));
        }
        if self.minimum_other_seeders < monarr_core::MIN_OTHER_SEEDERS {
            return Err(MonarrError::Config(format!(
                "Require at least {} other seeders for replacements",
                monarr_core::MIN_OTHER_SEEDERS
            )));
        }
        if self.rules.len() > 256 {
            return Err(MonarrError::Config("Too many tracker rules".into()));
        }
        validate_rules(&mut self.rules)?;
        self.rules
            .sort_by(|a, b| a.tracker_domain.cmp(&b.tracker_domain));
        Ok(())
    }
    pub async fn load(db: &monarr_db::Database) -> Result<Self> {
        let Some(value) = db.get_kv(STORAGE_POLICY_KEY).await? else {
            return Ok(Self::default());
        };
        let mut policy: Self = serde_json::from_value(value)
            .map_err(|_| MonarrError::Config("Invalid saved storage policy".into()))?;
        policy.validate()?;
        Ok(policy)
    }
}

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

/// The last word before a client is told to drop a torrent.
pub(super) enum DetachGuard {
    Single(Box<Guard>),
    Pack(Box<local::PackGuard>),
}

impl DetachGuard {
    pub(super) fn storage_checked(&self) -> bool {
        match self {
            Self::Single(guard) => guard.storage_checked(),
            // Reads the seed again under the saved storage policy.
            Self::Pack(_) => true,
        }
    }

    pub(super) async fn before_detach(&self, current: &TransferInfo) -> Result<()> {
        match self {
            Self::Single(guard) => guard.before_detach(current).await,
            Self::Pack(guard) => guard.before_detach(current).await,
        }
    }
}

#[derive(Clone)]
pub(super) struct Guard {
    gate: Arc<dyn monarr_core::ScheduledWriteGate>,
    engine: GuardianEngine,
    client: Arc<dyn TransferBackend>,
    raw_original: TransferInfo,
    original: TransferInfo,
    evidence: WithdrawalProof,
    decision: SafetyDecision,
    storage: Option<StoragePolicy>,
}

pub(super) fn localize_transfer(
    client: &dyn TransferBackend,
    t: &TransferInfo,
) -> Result<TransferInfo> {
    let mut out = t.clone();
    out.save_path = client.translate_remote_to_local(&out.save_path)?;
    if let Some(ref cp) = out.content_path {
        out.content_path = Some(client.translate_remote_to_local(cp)?);
    }
    if let Some(ref dp) = out.download_path {
        out.download_path = Some(client.translate_remote_to_local(dp)?);
    }
    for f in &mut out.files {
        f.path = client.translate_remote_to_local(&f.path)?;
    }
    Ok(out)
}

impl Guard {
    pub(super) fn storage_checked(&self) -> bool {
        self.storage.is_some()
    }
    async fn current(&self) -> Result<()> {
        let engine = &self.engine;
        let t = &self.original;
        if let Some(policy) = &self.storage {
            engine
                .check_storage_authority(&self.gate, self.evidence.kind(), policy)
                .await?;
            engine.set_rule_set(engine.store().load_rule_set().await?);
        } else {
            recheck_writer(engine, &self.gate).await?;
        }
        let config = engine.config();
        let clients = engine.transfers.bt_backends().await;
        if (self.storage.is_none() && !config.effective_withdrawal_repair())
            || engine.mutation_policy().lock_runtime_mutations
            || !clients.iter().any(|c| Arc::ptr_eq(c, &self.client))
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
        for other in clients.iter().filter(|c| !Arc::ptr_eq(c, &self.client)) {
            if other.get_transfer(&t.info_hash).await?.is_some() {
                return Err(held());
            }
        }
        self.client.validate_removal(&self.raw_original)?;
        let decision = if let Some(policy) = &self.storage {
            engine.storage_decision(t, policy)?
        } else {
            engine.withdrawal_decision(t)?
        };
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
        tagging::same_observation(&self.raw_original, current)?;
        let fresh_raw = if let Some(policy) = &self.storage {
            self.engine
                .inspect_storage_seed(self.client.as_ref(), &self.raw_original.info_hash, policy)
                .await?
        } else {
            inspect(self.client.as_ref(), &self.raw_original).await?
        };
        if !same_seed(&self.raw_original, &fresh_raw) {
            return Err(held());
        }
        let fresh_local = localize_transfer(self.client.as_ref(), &fresh_raw)?;
        if !same_seed(&self.original, &fresh_local) {
            return Err(held());
        }
        self.current().await
    }

    async fn retire(self) -> Result<()> {
        let e = &self.engine;
        let p = &self.evidence;
        let t = &self.original;
        let raw_t = &self.raw_original;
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
        let target = self.storage.as_ref().map(|p| p.target_resolution);
        let deletion = self.storage.as_ref().filter(|p| p.permanent_delete);
        let journal = |state: &str| {
            accounting::annotate(
                json!({"state":state,"target_resolution":target,"storage_720p":target.is_some_and(|r| r.px()==720),
            "permanent_delete":deletion.is_some(),"freed_bytes":if state=="deleted" {p.old_identity.size_bytes} else {0},
            "binding_id":p.binding_id,"info_hash":t.info_hash,
            "generation":p.generation,"old":p.media_file_id,"replacement":p.replacement_id,
            "identity":p.old_identity,"download":file,"library":p.old_library,
            "download_bin":download_bin,"library_bin":library_bin,"at":Utc::now()}),
            )
        };
        // An interrupted or uncertain remote effect is held, never replayed.
        e.db.set_kv(&key, &journal("detach_pending")).await?;
        let (deleted, owner) = Box::pin(tagging::detach_with_final_check(
            &e.transfers,
            &e.db,
            raw_t,
            DeletePolicy::TorrentOnly,
            false,
            e.active_reader_check(),
            Some(self.decision.facts.clone()),
            Some(Arc::new(DetachGuard::Single(Box::new(self.clone())))),
        ))
        .await?;
        let owner = owner.ok_or_else(held)?;
        if deleted != 0 || owner.job_id != p.binding_id || owner.generation != p.generation {
            return Err(held());
        }
        let mut staged = false;
        let after = async {
            e.db.set_kv(&key, &journal("detached")).await?;
            e.transfers
                .verify_detached_payload(raw_t, &p.old_identity)
                .await?;
            self.current().await?;
            if recycle(true)? != RecycleLocation::Staged {
                return Err(held());
            }
            staged = true;
            if self.storage.is_some()
                && e.db.mark_media_file_superseded(&p.media_file_id).await? != 1
            {
                return Err(held());
            }
            if let Some(policy) = deletion {
                e.db.set_kv(&key, &journal("delete_pending")).await?;
                e.transfers
                    .verify_detached_payload(raw_t, &p.old_identity)
                    .await?;
                if !p.staged_catalog_matches(&e.db).await?
                    || e.db.transfer_hash_is_restricted(&t.info_hash).await?
                    || !e
                        .transfers
                        .bt_backends()
                        .await
                        .iter()
                        .any(|c| Arc::ptr_eq(c, &self.client))
                {
                    return Err(held());
                }
                let _commit = e.lock_storage_policy().await;
                e.check_storage_authority(&self.gate, p.kind(), policy)
                    .await?;
                if e.active_reader_check().is_none_or(|check| check(t))
                    || !p.replacement_unchanged()
                {
                    return Err(held());
                }
                match (&p.old_library, &library_bin) {
                    (Some(lib), Some(bin)) => StorageEngine::purge_staged_original(
                        lib,
                        bin,
                        Some((file, &download_bin)),
                        &p.old_identity,
                    )?,
                    (None, None) => StorageEngine::purge_staged_original(
                        file,
                        &download_bin,
                        None,
                        &p.old_identity,
                    )?,
                    _ => return Err(held()),
                }
            }
            Ok(())
        }
        .await;
        // Even if staging failed, a confirmed client detach must not be replayed.
        e.db.confirm_torrent_removal(&owner).await?;
        let state = match &after {
            Ok(()) if deletion.is_some() => "deleted",
            Ok(()) => "recycled",
            Err(_) if staged => "review_after_staging",
            Err(_) => "review_after_detach",
        };
        e.db.set_kv(&key, &journal(state)).await?;
        e.withdrawal_event(t, state, target).await?;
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

async fn inspect(client: &dyn TransferBackend, t: &TransferInfo) -> Result<TransferInfo> {
    let d = client.inspect_transfer(&t.info_hash).await?;
    let domain = t.tracker_domain.as_deref().ok_or_else(held)?;
    tagging::same_observation(t, &d.info)?;
    let [file] = d.info.files.as_slice() else {
        return Err(held());
    };
    let _ = client.translate_remote_to_local(&file.path)?;
    if !confirmed(domain, &d.trackers)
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
    /// Serialize the policy save and final policy check through unlink.
    /// Hashing and client calls stay outside so users can opt out mid-job.
    pub async fn lock_storage_policy(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.storage_policy_lock.lock().await
    }

    async fn check_storage_authority(
        &self,
        gate: &Arc<dyn monarr_core::ScheduledWriteGate>,
        kind: monarr_core::MediaKind,
        policy: &StoragePolicy,
    ) -> Result<()> {
        if !policy.enabled {
            return Err(held());
        }
        self.check_recycle_authority(gate, kind, policy).await
    }

    // A reviewed recovery move does not require opting in to ongoing automation.
    // Keep all of the live authority and Guardian safeguards for both paths.
    async fn check_recycle_authority(
        &self,
        gate: &Arc<dyn monarr_core::ScheduledWriteGate>,
        kind: monarr_core::MediaKind,
        policy: &StoragePolicy,
    ) -> Result<()> {
        gate.check_write_authority("library_storage", Some(kind))
            .await?;
        if !self.storage_recycling_allowed(policy)
            || self
                .scheduled_write_gate()
                .is_none_or(|g| !Arc::ptr_eq(&g, gate))
            || StoragePolicy::load(&self.db).await? != *policy
            || (policy.permanent_delete && self.playback_hold().is_none_or(|check| check()))
        {
            return Err(held());
        }
        Ok(())
    }

    /// The reviewed storage policy grants only exact resolution replacements.
    /// Alongside withdrawal repair, require its full safety checks as well.
    /// General cleanup, pruning and all dry-run locks remain independent.
    pub fn storage_recycling_allowed(&self, policy: &StoragePolicy) -> bool {
        self.storage_mutation_allowed(policy.enabled)
    }

    /// Independent opt-in for previously superseded, proven local imports.
    /// This grants no authority over active files, torrents or general pruning.
    pub fn replaced_local_cleanup_allowed(&self, policy: &StoragePolicy) -> bool {
        policy.cleanup_replaced && self.storage_mutation_allowed(true)
    }

    fn storage_mutation_allowed(&self, reviewed_opt_in: bool) -> bool {
        let c = self.config();
        !c.dry_run
            && (!c.general_cleanup_locked() || (reviewed_opt_in && c.effective_withdrawal_repair()))
            && c.enforce_hnr
            && c.automation_enabled
            && !self.mutation_policy().lock_runtime_mutations
    }

    pub async fn storage_pair_eligible(
        &self,
        hash: &str,
        old: &str,
        replacement: &str,
        target: StorageResolution,
    ) -> Result<bool> {
        super::withdrawal_proof::storage_pair(&self.db, hash, old, replacement, target).await
    }

    pub(super) async fn resolve_unique_bt_owner(
        &self,
        hash: &str,
    ) -> Result<Arc<dyn TransferBackend>> {
        let clients = self.transfers.bt_backends().await;
        if clients.is_empty() {
            return Err(held());
        }
        let mut owners = Vec::new();
        for c in clients {
            if c.get_transfer(hash).await?.is_some() {
                owners.push(c);
            }
        }
        let [only] = owners.as_slice() else {
            return Err(held());
        };
        Ok(Arc::clone(only))
    }

    async fn inspect_storage_seed(
        &self,
        client: &dyn TransferBackend,
        hash: &str,
        policy: &StoragePolicy,
    ) -> Result<TransferInfo> {
        let info = self
            .inspect_cleared_seed(client, hash, policy, policy.permanent_delete)
            .await?;
        let [file] = info.files.as_slice() else {
            return Err(held());
        };
        let _ = client.translate_remote_to_local(&file.path)?;
        // Standalone cleanup preserves active seeds even when the separately
        // reviewed resolution policy would otherwise permit retirement.
        if policy.cleanup_replaced && info.state == monarr_core::TransferState::Seeding {
            return Err(held());
        }
        Ok(info)
    }

    /// Tracker clearance alone, for any number of files. The caller decides
    /// which payloads and which kind of approval it accepts.
    async fn inspect_cleared_seed(
        &self,
        client: &dyn TransferBackend,
        hash: &str,
        policy: &StoragePolicy,
        permanent: bool,
    ) -> Result<TransferInfo> {
        let d = client.inspect_transfer(hash).await?;
        self.set_rule_set(self.store().load_rule_set().await?);
        let statuses = self.storage_seed_status(&d, policy);
        if d.info.info_hash != hash
            || d.info.instance_id != client.instance_id()
            || d.verified_seed_routes().is_none()
            || d.info.tracker_domain.as_deref().is_none_or(str::is_empty)
            || statuses.is_empty()
            || statuses.iter().any(|s| s.storage_hold(permanent).is_some())
        {
            return Err(held());
        }
        Ok(d.info)
    }

    fn storage_decision(&self, t: &TransferInfo, policy: &StoragePolicy) -> Result<SafetyDecision> {
        let [file] = t.files.as_slice() else {
            return Err(held());
        };
        StorageEngine::catalog_source_identity(&file.path, &self.download_roots)?;
        self.seed_decision(t, policy)
    }

    fn seed_decision(&self, t: &TransferInfo, policy: &StoragePolicy) -> Result<SafetyDecision> {
        if !self.storage_recycling_allowed(policy)
            || self.active_reader_check().is_none_or(|check| check(t))
        {
            return Err(held());
        }
        let now = Utc::now();
        let mut cfg = self.config();
        let mut rules = self.rule_set();
        let tracker = share_limits::resolve_tracker_policy(t, &cfg, &rules);
        let ignore_bonus = policy.ignore_tracker_bonus() && tracker.effective_bonus_protection(t);
        if ignore_bonus {
            if !tracker.enforce_hnr
                || tracker.rule_name.is_none()
                || tracker.waiting_for_max_limit(t, now)
            {
                return Err(held());
            }
            let host = t.tracker_domain.as_deref().ok_or_else(held)?;
            // Reclassify this seed on private snapshots so bonus retention
            // cannot mask another veto. General Guardian rules stay intact.
            for rule in &mut cfg.tracker_rules {
                if crate::tracker_domains_equivalent(host, &rule.tracker_domain) {
                    rule.bonus_point_keep = false;
                }
            }
            for rule in &mut rules.tracker_rules {
                if crate::tracker_domains_equivalent(host, &rule.tracker_domain) {
                    rule.protect_bonus_points = false;
                }
            }
        }
        let classified = share_limits::classify_transfer_with_rules(t, &cfg, &rules, None, now);
        if classified.is_unregistered
            || classified.effective_delete_policy != DeletePolicy::SafeHardlink
        {
            return Err(held());
        }
        let mut ctx = TransferSafetyContext::for_guardian(&cfg, &rules, now);
        ctx.instance_id = Some(t.instance_id.clone());
        ctx.delete_policy = Some(DeletePolicy::TorrentOnly);
        ctx.policy_revision = if ignore_bonus {
            t.tracker_domain
                .as_ref()
                .map(|host| format!("storage.ignore_bonus_points:{host}"))
        } else {
            t.tracker_domain.clone()
        };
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

    /// Called only by the scheduled job. An inventory row never authorizes a
    /// removal. Reconstruct ownership and recheck the tracker at the final RPC.
    pub async fn recycle_for_resolution(
        &self,
        policy: &StoragePolicy,
        hash: &str,
        old: &str,
        replacement: &str,
        bin: &Path,
    ) -> Result<bool> {
        let _lock = self.audit_lock.lock().await;
        if !policy.enabled
            || !self.storage_recycling_allowed(policy)
            || StoragePolicy::load(&self.db).await? != *policy
            || self.db.transfer_hash_is_restricted(hash).await?
        {
            return Ok(false);
        }
        let Ok(client) = self.resolve_unique_bt_owner(hash).await else {
            return Ok(false);
        };
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", None).await?;
        let (audit, rows) = self.audit_with_policies(false).await?;
        if audit.hydration_degraded
            || audit.fleet_ip_limit_exceeded
            || rows
                .iter()
                .filter(|(t, _)| t.info_hash.eq_ignore_ascii_case(hash))
                .count()
                != 1
        {
            return Ok(false);
        }
        let fresh_raw = self
            .inspect_storage_seed(client.as_ref(), hash, policy)
            .await?;
        client.validate_removal(&fresh_raw)?;
        let fresh = localize_transfer(client.as_ref(), &fresh_raw)?;
        let decision = self.storage_decision(&fresh, policy)?;
        let Some(evidence) =
            super::withdrawal_proof::storage_proof(&self.db, &fresh, bin, policy.target_resolution)
                .await?
        else {
            return Ok(false);
        };
        if evidence.media_file_id != old || evidence.replacement_id.as_deref() != Some(replacement)
        {
            return Ok(false);
        }
        Guard {
            gate,
            engine: self.clone(),
            client,
            raw_original: fresh_raw,
            original: fresh,
            evidence,
            decision,
            storage: Some(policy.clone()),
        }
        .retire()
        .await?;
        Ok(true)
    }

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

    async fn withdrawal_event(
        &self,
        t: &TransferInfo,
        state: &str,
        target: Option<StorageResolution>,
    ) -> Result<()> {
        let (action, reason) = match (state, target) {
            ("deleted", Some(resolution)) => (
                format!("deleted_for_{}p", resolution.px()),
                format!(
                    "Verified {}p copy retained. Original permanently deleted after seeding checks.",
                    resolution.px()
                ),
            ),
            ("recycled", Some(resolution)) => (
                format!("recycled_for_{}p", resolution.px()),
                format!(
                    "Verified {}p copy retained. Original moved to recovery.",
                    resolution.px()
                ),
            ),
            ("released", Some(resolution)) => (
                format!("released_for_{}p", resolution.px()),
                format!(
                    "Reviewed removal of files with a verified {}p copy. Seeding stopped after its goals were met.",
                    resolution.px()
                ),
            ),
            ("replacement_requested", _) => (
                state.to_owned(),
                "Confirmed tracker withdrawal. Search queued with original preserved.".into(),
            ),
            ("recycled", None) => (
                state.to_owned(),
                "Replacement verified. Obsolete download detached and moved to recovery.".into(),
            ),
            _ => (
                state.to_owned(),
                "Client removal confirmed. Check the recovery journal before moving files.".into(),
            ),
        };
        let count = self
            .db
            .record_guardian_audit_batch(
                vec![(
                    t.info_hash.clone(),
                    if target.is_some() {
                        "LibraryStorage"
                    } else {
                        "Unregistered"
                    }
                    .into(),
                    action.clone(),
                    false,
                    reason.clone(),
                )],
                self.config().audit_retention_days,
            )
            .await?;
        if count != 1 {
            return Err(held());
        }
        self.events.publish(MonarrEvent::GuardianAction {
            info_hash: t.info_hash.clone(),
            action,
            dry_run: false,
            reason,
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
        let mut search_only = std::collections::HashSet::new();
        let (audit, rows) = self
            .audit_with_repair_candidates(false, Some(&mut search_only))
            .await?;
        if audit.hydration_degraded || audit.fleet_ip_limit_exceeded {
            return Err(held());
        }
        let ambiguous = duplicate_hashes(audit.entries.iter().map(|r| r.info_hash.as_str()));
        let clients = self.transfers.bt_backends().await;
        if clients.is_empty() {
            return Err(held());
        }
        let mut remaining = cfg.max_unregistered_per_pass.min(4);
        for (entry, (t, policy)) in audit.entries.iter().zip(rows) {
            if remaining == 0 {
                break;
            }
            let matching_clients: Vec<_> = clients
                .iter()
                .filter(|c| c.kind() == t.backend && c.instance_id() == t.instance_id)
                .cloned()
                .collect();
            let [client] = matching_clients.as_slice() else {
                continue;
            };
            if (entry.classification != GuardianClassification::Unregistered
                && !search_only.contains(&entry.info_hash))
                || policy != DeletePolicy::SafeHardlink
                || ambiguous.contains(&t.info_hash.to_ascii_lowercase())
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
            let Ok(fresh_raw) = inspect(client.as_ref(), &t).await else {
                continue;
            };
            let Ok(fresh) = localize_transfer(client.as_ref(), &fresh_raw) else {
                continue;
            };
            let Ok(decision) = self.withdrawal_decision(&fresh) else {
                continue;
            };
            if client.validate_removal(&fresh_raw).is_err() {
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
                    self.withdrawal_event(&fresh, "replacement_requested", None)
                        .await?;
                }
            } else if !search_only.contains(&entry.info_hash) {
                // A missing or failed tracker cannot authorize retirement even
                // with a valid replacement. Hold before journaling a detach.
                if client
                    .inspect_transfer(&t.info_hash)
                    .await?
                    .verified_seed_routes()
                    .is_none()
                {
                    continue;
                }
                remaining -= 1;
                Guard {
                    gate,
                    engine: self.clone(),
                    client: client.clone(),
                    raw_original: fresh_raw,
                    original: fresh,
                    evidence,
                    decision,
                    storage: None,
                }
                .retire()
                .await?;
            }
        }
        Ok(())
    }
}
