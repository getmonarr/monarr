//! Offline single-writer budget for a closed rescue pilot. Every participating
//! installation must use this same authority. The schema contains no wallets.
//! An approval for delivery is returned only after the reservation commits.
use super::assignment::{verify_job, verify_reply, Job, Receipt};
use super::*;
use monarr_swarm_crypto::{SigEnvelope, SwarmSigningKey};

pub mod funding;
mod review;
pub use review::Decision;

fn disabled(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    pub swarm_id: String,
    pub issuer_key: String,
    pub authority_key: String,
    /// Dedicated maximum total issuance per UTC day for this journal.
    pub daily_mbp: i64,
    /// Set once at initialization. Omitting false preserves all v1 journal
    /// commitments. A strict journal cannot be opened by a legacy policy.
    #[serde(default, skip_serializing_if = "disabled")]
    pub require_assignments: bool,
    /// New journals can exclude legacy award-only issuer signatures. Omit
    /// false to preserve historical commitments, including assigned journals.
    #[serde(default, skip_serializing_if = "disabled")]
    pub require_bound_review: bool,
    /// Exclusive lifetime supplement budget. Pins advance funding into the
    /// journal identity. Legacy journals can only run the original protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funded_mbp: Option<i64>,
    /// Pin the allocator at creation. Old journals keep their original digest.
    #[serde(default, skip_serializing_if = "disabled")]
    pub batch_only: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boundary {
    pub job: Job,
    pub receipt: SigEnvelope<Receipt>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignments {
    pub opening: Boundary,
    pub closing: Boundary,
}

impl Assignments {
    // Both strict collection and v2 review require an uninterrupted history
    // and a commitment to the publisher-signed manifest on both jobs.
    fn verify_continuity(&self) -> Result<()> {
        Self::continuous(&self.opening.job, &self.closing.job)
    }

    fn continuous(opening: &Job, closing: &Job) -> Result<()> {
        let (start, end) = (&opening.payload, &closing.payload);
        if start.manifest_sha256.is_none()
            || start.governance_digest != end.governance_digest
            || start.revocation_delta_seq != end.revocation_delta_seq
            || start.issued_at > end.issued_at
        {
            return Err(HELD);
        }
        Ok(())
    }

    fn distinct(opening: &Job, closing: &Job) -> Result<()> {
        let (start, end) = (&opening.payload, &closing.payload);
        if start.id == end.id
            || start.observer_id == end.observer_id
            || start.observer_lease_id == end.observer_lease_id
            || start.observer_key == end.observer_key
            || start.witness_key == end.witness_key
            || start.metainfo_sha256 != end.metainfo_sha256
            || start.manifest_sha256 != end.manifest_sha256
            || start.revocation_delta_seq > end.revocation_delta_seq
        {
            return Err(HELD);
        }
        Ok(())
    }

    fn verify(
        &self,
        m: &Member,
        grant: &Grant,
        policy: &Policy,
        opening: &Check,
        closing: &Check,
        now: i64,
    ) -> Result<()> {
        Self::distinct(&self.opening.job, &self.closing.job)?;
        let grant_digest = digest(grant)?;
        let policy_digest = digest(policy)?;
        for (boundary, check) in [(&self.opening, opening), (&self.closing, closing)] {
            let job = &boundary.job;
            let at = check.observation.at;
            if at > now
                || job.payload.target != *m
                || digest(&job.payload.approval.payload)? != grant_digest
                || digest(&job.payload.policy)? != policy_digest
            {
                return Err(HELD);
            }
            let receipt = boundary.receipt.to_bounded_json().map_err(|_| HELD)?;
            // Verify each job at its signed observation time. No fresh dial
            // is allowed after expiry. Delayed review and exact recovery of
            // an existing claim use the award and policy expiry checks below.
            verify_reply(
                job,
                &m.swarm_id,
                &m.issuer_key,
                &receipt,
                &canonical(check)?,
                at,
            )?;
        }
        Ok(())
    }
}

/// Independent issuer authorization after reviewing the edition, the actor,
/// the standing lease and the grant. The authority supplies all prior balances.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub award: Award,
    pub signature: String,
}

impl Award {
    pub fn review_bytes(&self) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.rescue-review.v1", self))
    }
}

pub struct Reservation {
    pub amount_mbp: i64,
    pub replayed: bool,
    /// Never present for a preview, even a replay of a committed decision.
    pub claim: Option<Claim>,
}

const HELD: &str = "reward_coordinator_held";

impl Trust {
    fn check_recipient(&self, actor: &Member, policy: &Policy) -> Result<()> {
        self.validate()?;
        if !self.require_assignments
            || actor.swarm_id != self.swarm_id
            || actor.issuer_key != self.issuer_key
            || policy.terms.authority_key != self.authority_key
        {
            return Err(HELD);
        }
        Ok(())
    }

    /// Reject mismatched or stale archives before contacting any witness.
    /// A valid archive permits retrieval of completed reports only. It never
    /// authorizes a fresh measurement, a new observation endpoint or payment.
    pub fn verify_archive(
        &self,
        policy: &Policy,
        reservation: &str,
        opening: &Job,
        closing: &Job,
    ) -> Result<()> {
        let actor = &opening.payload.target;
        let grant = &opening.payload.approval.payload;
        let now = Utc::now().timestamp();
        self.check_recipient(actor, policy)?;
        policy.verify(actor, false, now)?;
        if !self.require_bound_review
            || !valid_hex(reservation, 32)
            || grant.reservation_id != reservation
            || closing.payload.issued_at > now
            || closing.payload.expires_at <= now.saturating_sub(REVIEW_WINDOW)
        {
            return Err(HELD);
        }
        Assignments::continuous(opening, closing)?;
        Assignments::distinct(opening, closing)?;
        for job in [opening, closing] {
            verify_job(job, &self.swarm_id, &self.issuer_key, job.payload.issued_at)?;
            if job.payload.target != *actor
                || digest(&job.payload.approval.payload)? != digest(grant)?
                || digest(&job.payload.policy)? != digest(policy)?
            {
                return Err(HELD);
            }
        }
        Ok(())
    }

    /// Validate two archived witness replies for one pinned reservation.
    /// This authenticates evidence only. A later issuer decision determines
    /// the distinct award ID, eligibility and amount for each interval.
    pub fn verify_collection(
        &self,
        policy: &Policy,
        reservation_id: &str,
        pair: &Assignments,
        opening: &Check,
        closing: &Check,
    ) -> Result<()> {
        let first = &pair.opening.job.payload;
        let actor = &first.target;
        let grant = &first.approval.payload;
        self.check_recipient(actor, policy)?;
        if !self.require_bound_review || reservation_id != grant.reservation_id {
            return Err(HELD);
        }
        let now = Utc::now().timestamp();
        policy.verify(actor, false, now)?;
        pair.verify_continuity()?;
        grant.verify_interval(
            actor,
            &policy.terms,
            &opening.observation,
            &closing.observation,
            now,
        )?;
        pair.verify(actor, grant, policy, opening, closing, now)
    }

    pub(super) fn check_scope(&self, db: &Connection) -> Result<()> {
        self.validate()?;
        let trust: String = db
            .query_row(
                "SELECT commitment FROM allocation_scope_v1 WHERE singleton=1",
                [],
                |r| r.get(0),
            )
            .map_err(|_| DB)?;
        if trust != digest(self)? {
            return Err(HELD);
        }
        Ok(())
    }

    /// Check the local budget pins before previewing or creating a journal.
    pub fn validate(&self) -> Result<()> {
        if !valid_hex(&self.swarm_id, 64)
            || self.daily_mbp <= 0
            || (self.batch_only && self.funded_mbp.is_none())
            || (self.require_bound_review && !self.require_assignments)
            || self
                .funded_mbp
                .is_some_and(|v| v <= 0 || !self.require_bound_review)
            || key(&self.issuer_key)? == key(&self.authority_key)?
        {
            return Err(HELD);
        }
        Ok(())
    }

    /// The caller must exclusively create a new directory-owned journal, once.
    pub fn initialize(&self, db: &mut Connection) -> Result<()> {
        self.validate()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| DB)?;
        if tx
            .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get::<_, bool>(0)
            })
            .map_err(|_| DB)?
        {
            return Err(HELD);
        }
        tx.execute_batch("CREATE TABLE allocation_scope_v1(singleton INTEGER PRIMARY KEY CHECK(singleton=1), commitment TEXT NOT NULL);
            CREATE TABLE swarm_ledger_tx(tx_id TEXT PRIMARY KEY, review TEXT NOT NULL, claim TEXT NOT NULL);").map_err(|_|DB)?;
        tx.execute_batch(SCHEMA).map_err(|_| DB)?;
        if self.funded_mbp.is_some() {
            tx.execute_batch(funding::SCHEMA).map_err(|_| DB)?;
            if self.batch_only {
                tx.execute_batch(funding::batch::SCHEMA).map_err(|_| DB)?;
            }
        }
        tx.execute(
            "INSERT INTO allocation_scope_v1 VALUES(1,?1)",
            [digest(self)?],
        )
        .map_err(|_| DB)?;
        tx.commit().map_err(|_| DB)
    }

    /// Reserve by the issuer-approved evidence ID. A crash or output write
    /// failure consumes the allocation. Exact retry recovers the same document.
    pub fn reserve(
        &self,
        db: &mut Connection,
        policy: &Policy,
        review: &Review,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<Reservation> {
        self.reserve_with_assignments(db, policy, review, None, signer)
    }

    /// The budget owner independently verifies both assignment receipts.
    /// The same evidence bundle is required for preview, issue and recovery.
    pub fn reserve_with_assignments(
        &self,
        db: &mut Connection,
        policy: &Policy,
        review: &Review,
        assignments: Option<&Assignments>,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<Reservation> {
        self.validate()?;
        if self.require_assignments != assignments.is_some()
            || (review.award.grant.coverage_v1.is_some() && !self.require_bound_review)
            || (review.award.grant.bonus_limit_mbp.is_some() && !self.batch_only)
        {
            return Err(HELD);
        }
        let terms = &policy.terms;
        let mut a = review.award.clone();
        let m = Member {
            swarm_id: self.swarm_id.clone(),
            issuer_key: self.issuer_key.clone(),
            member_id: a.grant.member_id.clone(),
            member_key: a.grant.member_key.clone(),
            profile_id: a.profile_id.clone(),
            lease_id: a.lease_id.clone(),
        };
        if terms.authority_key != self.authority_key
            || signer.is_some_and(|sk| sk.public_key_b64() != self.authority_key)
            || (a.member_used_mbp, a.subnet_used_mbp, a.swarm_used_mbp) != (0, 0, 0)
            || !uuid::Uuid::parse_str(&a.lease_id).is_ok_and(|id| id.to_string() == a.lease_id)
        {
            return Err(HELD);
        }
        let now = Utc::now().timestamp();
        policy.verify(&m, signer.is_some(), now)?;
        // Legacy decisions signed the award alone. A current signature can
        // only verify with the exact two signed jobs and their receipts.
        let assigned_signature = self.require_bound_review
            || verify(&self.issuer_key, &a.review_bytes()?, &review.signature).is_err();
        if assigned_signature {
            let pair = assignments.ok_or(HELD)?;
            verify(&self.issuer_key, &pair.review_bytes(&a)?, &review.signature)?;
            if !terms.posting_allowed {
                return Err("reward_shadow_only");
            }
        }
        let rate = a.verify_evidence(&m, terms, now)?;
        let evidence = if let Some(pair) = assignments {
            pair.verify(&m, &a.grant, policy, &a.opening, &a.closing, now)?;
            if assigned_signature {
                self.review_limits(terms, &a, pair, rate)?;
            }
            digest(&("monarr.mycelium.assigned-review.v1", review, pair))?
        } else {
            digest(review)?
        };
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| DB)?;
        // This single-writer pilot reuses the statement's consistency checks
        // inside the write lock, before even a preview can rely on totals.
        self.audit_day(&tx, a.opening.observation.at / DAY)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT review,claim FROM swarm_ledger_tx WHERE tx_id=?1",
                [&a.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| DB)?;
        let current = Utc::now().timestamp();
        if current >= terms.expires_at || current >= a.valid_until || current < a.approved_at {
            return Err("reward_expired");
        }
        if let Some((saved, doc)) = existing {
            if saved != evidence {
                return Err("reward_id_conflict");
            }
            let claim: Claim = serde_json::from_str(&doc).map_err(|_| DB)?;
            claim.verify(&m, terms, current)?;
            if self.correction_history(&tx, &claim)?.excluded() {
                return Err("reward_correction_held");
            }
            delivery::check_interval(&tx, &claim.award, &self.issuer_key, &saved, Some(&a.id))?;
            let mut original = claim.award.clone();
            (
                original.member_used_mbp,
                original.subnet_used_mbp,
                original.swarm_used_mbp,
            ) = (0, 0, 0);
            if digest(&original)? != digest(&a)? {
                return Err(HELD);
            }
            return Ok(Reservation {
                amount_mbp: a.authorized_mbp,
                replayed: true,
                claim: signer.map(|_| claim),
            });
        }
        if self.funded_mbp.is_some() {
            self.check_funded_award(&tx, &a, current)?;
        }
        let amount = interval_amount(&tx, &a, rate, &a.grant.journal_key()?)?;
        let (member, subnet, total) = daily_usage(&tx, &a.grant, a.opening.observation.at / DAY)?;
        ceiling(member, member, amount, terms.member_daily_mbp)?;
        ceiling(subnet, subnet, amount, terms.subnet_daily_mbp)?;
        ceiling(
            total,
            total,
            amount,
            terms.swarm_daily_mbp.min(self.daily_mbp),
        )?;
        let Some(sk) = signer else {
            return Ok(Reservation {
                amount_mbp: amount,
                replayed: false,
                claim: None,
            });
        };
        (a.member_used_mbp, a.subnet_used_mbp, a.swarm_used_mbp) = (member, subnet, total);
        let claim = Claim {
            signature: sk.sign_b64(&a.signing_bytes()?),
            award: a,
        };
        let doc = serde_json::to_string(&claim).map_err(|_| DB)?;
        if doc.len() > 96 * 1024 {
            return Err(HELD);
        }
        tx.execute(
            "INSERT INTO swarm_ledger_tx VALUES(?1,?2,?3)",
            params![claim.award.id, evidence, doc],
        )
        .map_err(|_| DB)?;
        record_interval(
            &tx,
            &claim.award,
            &self.issuer_key,
            &evidence,
            Some(&claim.award.id),
        )?;
        if self.funded_mbp.is_some() {
            funding::note_award(&tx, current)?;
            self.audit_funding(&tx, current)?;
        }
        tx.commit().map_err(|_| DB)?;
        Ok(Reservation {
            amount_mbp: amount,
            replayed: false,
            claim: Some(claim),
        })
    }
}
