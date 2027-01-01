//! Offline issuer review. A decision comes from an independent operator,
//! never from a witness receipt or the member requesting credit.
use super::*;

/// Expected recipient, edition, service interval price and evidence pins.
/// Only the allocator can supply pre-existing balances.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub id: String,
    pub target: Member,
    pub grant: Grant,
    pub prior_service_seconds: i64,
    pub authorized_mbp: i64,
    pub approved_at: i64,
    pub valid_until: i64,
    pub continuously_authorized: bool,
    pub reviewed_full_edition: bool,
    pub service_confirmed: bool,
    pub opening_job_id: String,
    pub closing_job_id: String,
    pub manifest_sha256: String,
    pub metainfo_sha256: String,
    pub governance_digest: String,
    pub revocation_delta_seq: u64,
}

impl Assignments {
    pub(super) fn review_bytes(&self, award: &Award) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.rescue-review.v2", award, self))
    }
}

impl Trust {
    // Both issuer and allocator require these invariants on v2 evidence,
    // even if an issuer signed the tuple outside the preparation API.
    pub(super) fn review_limits(
        &self,
        terms: &PolicyTerms,
        a: &Award,
        pair: &Assignments,
        rate: i64,
    ) -> Result<()> {
        pair.verify_continuity()?;
        if a.valid_until > terms.expires_at
            || a.prior_service_seconds > a.opening.observation.at - a.grant.qualified_at
        {
            return Err(HELD);
        }
        let amount = checked_price(a, rate, a.prior_service_seconds)?;
        for limit in [
            terms.member_daily_mbp,
            terms.subnet_daily_mbp,
            terms.swarm_daily_mbp,
            self.daily_mbp,
        ] {
            ceiling(0, 0, amount, limit)?;
        }
        Ok(())
    }

    fn checked_decision(
        &self,
        policy: &Policy,
        d: &Decision,
        pair: &Assignments,
        opening: &Check,
        closing: &Check,
        post: bool,
    ) -> Result<Award> {
        let actor = &d.target;
        self.check_recipient(actor, policy)?;
        let first = &pair.opening.job.payload;
        if d.opening_job_id != first.id
            || d.closing_job_id != pair.closing.job.payload.id
            || first.manifest_sha256.as_ref() != Some(&d.manifest_sha256)
            || d.metainfo_sha256 != first.metainfo_sha256
            || d.governance_digest != first.governance_digest
            || d.revocation_delta_seq != first.revocation_delta_seq
        {
            return Err(HELD);
        }
        let now = Utc::now().timestamp();
        policy.verify(actor, post, now)?;
        let award = Award {
            id: d.id.clone(),
            lease_id: actor.lease_id.clone(),
            profile_id: actor.profile_id.clone(),
            prior_service_seconds: d.prior_service_seconds,
            authorized_mbp: d.authorized_mbp,
            grant: d.grant.clone(),
            opening: opening.clone(),
            closing: closing.clone(),
            approved_at: d.approved_at,
            valid_until: d.valid_until,
            continuously_authorized: d.continuously_authorized,
            reviewed_full_edition: d.reviewed_full_edition,
            service_confirmed: d.service_confirmed,
            member_used_mbp: 0,
            subnet_used_mbp: 0,
            swarm_used_mbp: 0,
        };
        let rate = award.verify_evidence(actor, &policy.terms, now)?;
        pair.verify(actor, &award.grant, policy, opening, closing, now)?;
        self.review_limits(&policy.terms, &award, pair, rate)?;
        Ok(award)
    }

    /// Validate a proposed review without opening a journal or contacting a
    /// peer. Only an explicit issuer key can sign. Preview returns no document.
    pub fn prepare_review(
        &self,
        policy: &Policy,
        decision: &Decision,
        pair: &Assignments,
        opening: &Check,
        closing: &Check,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<Option<Review>> {
        if signer.is_some_and(|sk| sk.public_key_b64() != self.issuer_key) {
            return Err(HELD);
        }
        let award =
            self.checked_decision(policy, decision, pair, opening, closing, signer.is_some())?;
        let bytes = pair.review_bytes(&award)?;
        Ok(signer.map(|sk| Review {
            signature: sk.sign_b64(&bytes),
            award,
        }))
    }

    /// Revalidate an existing v2 document against the independent decision
    /// and exact evidence, without access to the signing key.
    pub fn verify_review(
        &self,
        policy: &Policy,
        decision: &Decision,
        pair: &Assignments,
        opening: &Check,
        closing: &Check,
        review: &Review,
    ) -> Result<()> {
        let expected = self.checked_decision(policy, decision, pair, opening, closing, true)?;
        if digest(&expected)? != digest(&review.award)? {
            return Err(HELD);
        }
        verify(
            &self.issuer_key,
            &pair.review_bytes(&expected)?,
            &review.signature,
        )
    }
}
