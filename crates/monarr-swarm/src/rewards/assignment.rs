//! A short-lived, issuer-signed instruction for one pinned observer. This is
//! separate from the shared reservation. Its endpoint never becomes a grant
//! to dial another peer, and its result cannot post or allocate an award.
use super::{key, valid_hex, Check, Grant, Member, Policy, Result, INVALID};
use crate::peer_transport::{RescueProbe, DOMAIN_RESCUE_PROBE};
use crate::pos::{POS_BURST_CLAMP_MAX_MS, POS_BURST_CLAMP_MIN_MS};
use monarr_swarm_crypto::{SigEnvelope, SwarmSigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

pub const DOMAIN: &str = "monarr.mycelium.rescue-assignment.v1";
pub const MAX_LIFETIME: i64 = 300;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment<A = SigEnvelope<Grant>> {
    pub id: String,
    pub issued_at: i64,
    pub expires_at: i64,
    pub endpoint: SocketAddr,
    pub observer_id: String,
    pub observer_lease_id: String,
    pub observer_key: String,
    pub witness_key: String,
    pub target: Member,
    pub governance_digest: String,
    pub revocation_delta_seq: u64,
    pub metainfo_sha256: String,
    /// Commitment to the publisher-signed manifest, including attribution.
    /// Historical jobs remain verifiable but cannot provision a new responder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    pub deadline_ms: u64,
    pub policy: Policy,
    pub approval: A,
}

pub type Job = SigEnvelope<Assignment>;

mod funded;
pub use funded::Draft;

impl Assignment {
    /// The issuer separately approves the operator, endpoint and target.
    /// The worker must also match them to its local trust and membership.
    pub fn issue(self, issuer: &SwarmSigningKey, now: i64) -> Result<Job> {
        let swarm = self.target.swarm_id.clone();
        let job = SigEnvelope::sign(issuer, DOMAIN, &swarm, self).map_err(|_| INVALID)?;
        verify_job(&job, &swarm, &issuer.public_key_b64(), now)?;
        Ok(job)
    }

    pub fn probe(&self) -> RescueProbe<'_> {
        RescueProbe {
            member: &self.target,
            policy: &self.policy,
            approval: &self.approval,
            deadline_ms: self.deadline_ms,
        }
    }

    /// Check the exact role, window, target lease, edition and both signatures.
    pub fn verify_result(&self, check: &Check, now: i64) -> Result<()> {
        let obs = &check.observation;
        if obs.witness_key != self.witness_key
            || obs.deadline_ms != self.deadline_ms
            || !(self.issued_at..self.expires_at).contains(&obs.at)
            || obs.at > now
        {
            return Err(INVALID);
        }
        check.verify(&self.policy.terms, &self.approval.payload, &self.target)
    }
}

/// Validate against independent issuer and swarm pins before using any part of
/// an instruction. Return the digest of the *whole* signed job for the journal.
pub fn verify_job(job: &Job, swarm: &str, issuer: &str, now: i64) -> Result<String> {
    let signer = key(issuer)?;
    job.verify(&signer, DOMAIN, swarm).map_err(|_| INVALID)?;
    let a = &job.payload;
    a.approval
        .verify(&signer, DOMAIN_RESCUE_PROBE, swarm)
        .map_err(|_| INVALID)?;
    verify_terms(a, &a.approval.payload, swarm, issuer, now)?;
    Ok(hex::encode(Sha256::digest(
        job.to_bounded_json().map_err(|_| INVALID)?,
    )))
}

// Keep the offline preview and signed worker's eligibility rules identical.
fn verify_terms<A>(
    a: &Assignment<A>,
    g: &Grant,
    swarm: &str,
    issuer: &str,
    now: i64,
) -> Result<()> {
    let m = &a.target;
    let p = &a.policy.terms;
    let observer = key(&a.observer_key)?;
    a.policy.verify(m, false, now)?;
    g.validate_coverage()?;
    if (p.require_coverage && g.coverage_v1.is_none())
        || m.issuer_key != issuer
        || m.swarm_id != swarm
        || !(POS_BURST_CLAMP_MIN_MS..=POS_BURST_CLAMP_MAX_MS).contains(&a.deadline_ms)
        || !valid_hex(&a.id, 32)
        || !valid_hex(&a.governance_digest, 64)
        || !valid_hex(&a.metainfo_sha256, 64)
        || (g.coverage_v1.is_some() && a.manifest_sha256.is_none())
        || a.manifest_sha256
            .as_ref()
            .is_some_and(|digest| !valid_hex(digest, 64))
        || a.endpoint.port() == 0
        || a.endpoint.ip().is_unspecified()
        || a.endpoint.ip().is_multicast()
        || a.issued_at < p.valid_from
        || a.expires_at > p.expires_at
        || !(a.issued_at..a.expires_at).contains(&now)
        || a.expires_at.saturating_sub(a.issued_at) > MAX_LIFETIME
        || a.issued_at < g.qualified_at
        || a.expires_at > g.term_end
        || g.term_end > p.expires_at
        || g.accepted_at < p.valid_from
        || g.qualified_at < g.accepted_at
        || g.verified_at_acceptance >= 5
        || g.policy_digest != p.commitment()?
        || g.swarm_id != swarm
        || g.member_id != m.member_id
        || g.member_key != m.member_key
        || a.observer_id == m.member_id
        || a.observer_lease_id == m.lease_id
        || [
            &a.observer_id,
            &a.observer_lease_id,
            &m.member_id,
            &m.lease_id,
        ]
        .iter()
        .any(|id| !uuid::Uuid::parse_str(id).is_ok_and(|v| v.to_string() == **id))
        || !p.witness_keys.contains(&a.witness_key)
    {
        return Err(INVALID);
    }
    for role in [
        &m.member_key,
        &m.profile_id,
        &p.issuer_key,
        &p.authority_key,
    ]
    .into_iter()
    .chain(&p.witness_keys)
    {
        if key(role)? == observer {
            return Err(INVALID);
        }
    }
    Ok(())
}

pub const RESULT_DOMAIN: &str = "monarr.mycelium.rescue-job-result.v1";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub job_sha256: String,
    pub check_sha256: String,
}

/// Ingest a single assignment reply against the original job, not against
/// values supplied by the respondent. Only this verified Check is submitted
/// to the existing independent review and allocation path.
pub fn verify_reply(
    job: &Job,
    swarm: &str,
    issuer: &str,
    receipt: &[u8],
    check: &[u8],
    now: i64,
) -> Result<Check> {
    let digest = verify_job(job, swarm, issuer, now)?;
    if check.len() > 96 * 1024 {
        return Err(INVALID);
    }
    let signed = SigEnvelope::<Receipt>::from_bounded_json(receipt).map_err(|_| INVALID)?;
    signed
        .verify(&key(&job.payload.witness_key)?, RESULT_DOMAIN, swarm)
        .map_err(|_| INVALID)?;
    if signed.payload.job_sha256 != digest
        || signed.payload.check_sha256 != hex::encode(Sha256::digest(check))
    {
        return Err(INVALID);
    }
    let result = serde_json::from_slice(check).map_err(|_| INVALID)?;
    job.payload.verify_result(&result, now)?;
    Ok(result)
}
#[cfg(test)]
mod tests;
