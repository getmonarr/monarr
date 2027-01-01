//! Private operator requests for a funded reservation. Only the nested
//! signed approval and the outer signed Job can leave the issuer.
use super::{
    verify_terms, Assignment, Grant, Job, Policy, Result, SigEnvelope, SwarmSigningKey,
    DOMAIN_RESCUE_PROBE, INVALID,
};
use crate::rewards::{
    allocation::{
        funding::{Acceptance, Commitment},
        Trust,
    },
    digest,
};

/// Same fields as the wire assignment, with an unsigned grant in approval.
/// A draft cannot be handed to a worker as a Job.
pub type Draft = Assignment<Grant>;

impl<A> Assignment<A> {
    fn map_approval<B>(self, map: impl FnOnce(A) -> B) -> Assignment<B> {
        Assignment {
            id: self.id,
            issued_at: self.issued_at,
            expires_at: self.expires_at,
            endpoint: self.endpoint,
            observer_id: self.observer_id,
            observer_lease_id: self.observer_lease_id,
            observer_key: self.observer_key,
            witness_key: self.witness_key,
            target: self.target,
            governance_digest: self.governance_digest,
            revocation_delta_seq: self.revocation_delta_seq,
            metainfo_sha256: self.metainfo_sha256,
            manifest_sha256: self.manifest_sha256,
            deadline_ms: self.deadline_ms,
            policy: self.policy,
            approval: map(self.approval),
        }
    }
}

impl Assignment {
    pub fn into_draft(self) -> Draft {
        self.map_approval(|approval| approval.payload)
    }
}

impl Draft {
    /// A historical commitment establishes accepted terms. The operator
    /// must separately check current standing, recovery and the open budget.
    pub fn confirm_funding(
        &self,
        trust: &Trust,
        policy: &Policy,
        acceptance: &Acceptance,
        commitment: &Commitment,
        now: i64,
    ) -> Result<String> {
        trust.validate()?;
        let scope = digest(trust)?;
        if self.manifest_sha256.is_none()
            || acceptance.scope_sha256.as_deref() != Some(&scope)
            || commitment.scope_sha256 != scope
            || commitment.committed_at > self.issued_at
            || digest(&self.policy)? != digest(policy)?
        {
            return Err(INVALID);
        }
        commitment.verify(&trust.authority_key, acceptance)?;
        // The short acceptance window can have closed before observation.
        // Recheck the offer at commitment and the actual job at issuance.
        let offer = &acceptance.offer;
        if offer.preview(trust, policy, commitment.committed_at)? != commitment.maximum_mbp {
            return Err(INVALID);
        }
        let mut identity = offer.quote.target.clone();
        identity.lease_id.clone_from(&self.target.lease_id);
        if self.target != identity {
            return Err(INVALID);
        }
        offer
            .quote
            .matches_service(&self.approval, &self.target.profile_id)?;
        verify_terms(
            self,
            &self.approval,
            &trust.swarm_id,
            &trust.issuer_key,
            now,
        )?;
        digest(&(
            "monarr.mycelium.issue-rescue-job.v1",
            trust,
            self,
            acceptance,
            commitment,
        ))
    }

    /// Bind the signed probe and the original job to the same preview.
    pub fn issue_confirmed(
        self,
        trust: &Trust,
        policy: &Policy,
        acceptance: &Acceptance,
        commitment: &Commitment,
        issuer: &SwarmSigningKey,
        confirmation: &str,
    ) -> Result<Job> {
        let now = chrono::Utc::now().timestamp();
        if issuer.public_key_b64() != trust.issuer_key
            || self.confirm_funding(trust, policy, acceptance, commitment, now)? != confirmation
        {
            return Err(INVALID);
        }
        let approval = SigEnvelope::sign(
            issuer,
            DOMAIN_RESCUE_PROBE,
            &trust.swarm_id,
            self.approval.clone(),
        )
        .map_err(|_| INVALID)?;
        self.map_approval(|_| approval).issue(issuer, now)
    }
}
