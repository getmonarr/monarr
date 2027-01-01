//! Advance funding for a single exclusive rescue authority. One signed quote
//! per covered file, one immutable commitment, and one or more independent
//! settlement intervals. A hold never creates wallet entries.
use super::*;
use std::collections::BTreeMap;

pub mod batch;
mod book;
mod rolling;
mod terms;
use book::{Book, Contract};
pub use terms::{Acceptance, Commitment, Offer, Quote};

const WEEK: i64 = 7 * DAY;
const INSUFFICIENT: &str = "reward_budget_held";
const UNFUNDED: &str = "reward_funding_held";

pub(super) const SCHEMA: &str = "
CREATE TABLE rescue_funding_v1(
 slot TEXT PRIMARY KEY, contract BLOB NOT NULL, recovery BLOB, stop BLOB);
CREATE TABLE rescue_funding_counts_v1(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 offers INTEGER NOT NULL, closes INTEGER NOT NULL, awards INTEGER NOT NULL, stamp INTEGER NOT NULL);
INSERT INTO rescue_funding_counts_v1 VALUES(1,0,0,0,0);";

#[derive(Default, Debug, Serialize)]
pub struct FundingStatement {
    pub budget_mbp: i64,
    /// All outstanding promises plus issued claims, whether delivered or not.
    pub committed_mbp: i64,
    pub issued_mbp: i64,
    pub remaining_mbp: i64,
    pub available_mbp: i64,
    pub offers: usize,
}

pub struct FundingResult {
    pub funded: bool,
    pub replayed: bool,
    pub rate_mbp_per_hour: i64,
    pub maximum_mbp: i64,
    pub commitment: Option<Commitment>,
}

pub struct ClosureResult {
    pub replayed: bool,
    pub cutoff: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Closure {
    at: i64,
    signature: String,
}

fn begin<'a>(
    db: &'a mut Connection,
    trust: &Trust,
    signer: Option<&SwarmSigningKey>,
) -> Result<rusqlite::Transaction<'a>> {
    if trust.funded_mbp.is_none()
        || signer.is_some_and(|k| k.public_key_b64() != trust.authority_key)
    {
        return Err(UNFUNDED);
    }
    let behavior = if signer.is_some() {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = db.transaction_with_behavior(behavior).map_err(|_| DB)?;
    trust.check_scope(&tx)?;
    Ok(tx)
}

pub(super) fn note_award(tx: &Connection, now: i64) -> Result<()> {
    if tx.execute("UPDATE rescue_funding_counts_v1 SET awards=awards+1,stamp=?1 WHERE singleton=1 AND stamp<=?1",[now]).map_err(|_|DB)?!=1{
        return Err(UNFUNDED);
    }
    Ok(())
}

impl Trust {
    /// The signed policy, issuer quote and member consent bind one economic
    /// commitment. Never assign a replacement slot to recover a lost response.
    pub fn fund(
        &self,
        db: &mut Connection,
        policy: &Policy,
        acceptance: &Acceptance,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<FundingResult> {
        let tx = begin(db, self, signer)?;
        let now = Utc::now().timestamp();
        let mut book = Book::load(self, &tx, now)?;
        let q = &acceptance.offer.quote;
        if self.batch_only || q.batch_plan_sha256.is_some() || q.grant.bonus_limit_mbp.is_some() {
            return Err(UNFUNDED);
        }
        let slot = &q.grant.reservation_id;
        let maximum_mbp = q.validate(self, policy)?;
        let mut result = FundingResult {
            funded: signer.is_some(),
            replayed: false,
            rate_mbp_per_hour: q.rate_mbp_per_hour,
            maximum_mbp,
            commitment: None,
        };
        if let Some(c) = book.contracts.get(slot) {
            if digest(acceptance)? != c.record.commitment.acceptance_sha256
                || digest(policy)? != digest(&c.record.policy)?
            {
                return Err("reward_id_conflict");
            }
            book.statement(self, now)?;
            result.replayed = true;
            result.funded = now < c.end();
            result.commitment = signer.map(|_| c.record.commitment.clone());
            return Ok(result);
        }
        acceptance.verify()?;
        if now < q.grant.accepted_at || now >= q.valid_until || now >= q.grant.term_end {
            return Err("reward_expired");
        }
        q.preview(self, policy, Utc::now().timestamp())?;
        let commitment = Commitment::new(self, acceptance, now, maximum_mbp, signer)?;
        let contract = Contract {
            acceptance: acceptance.clone(),
            policy: policy.clone(),
            commitment,
        };
        let data = canonical(&contract)?;
        if data.len() > 65536 {
            return Err(UNFUNDED);
        }
        book.insert(contract.clone(), None, None)?;
        book.statement(self, now)?;
        if signer.is_some() {
            tx.execute(
                "INSERT INTO rescue_funding_v1(slot,contract) VALUES(?1,?2)",
                params![slot, data],
            )
            .map_err(|_| DB)?;
            tx.execute(
                "UPDATE rescue_funding_counts_v1 SET offers=offers+1,stamp=?1 WHERE singleton=1",
                [now],
            )
            .map_err(|_| DB)?;
            self.audit_funding(&tx, now)?;
            let commit_time = Utc::now().timestamp();
            if commit_time < now {
                return Err(UNFUNDED);
            }
            q.preview(self, policy, commit_time)?;
            tx.commit().map_err(|_| DB)?;
            result.commitment = Some(contract.commitment);
        }
        Ok(result)
    }

    /// A stop takes precedence over stable recovery. Leave any earned
    /// intervals and their delivery history intact, including late reviews.
    pub fn close_funding(
        &self,
        db: &mut Connection,
        slot: &str,
        recovered: bool,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<ClosureResult> {
        if !valid_hex(slot, 32) {
            return Err(INVALID);
        }
        let tx = begin(db, self, signer)?;
        let now = Utc::now().timestamp();
        let book = Book::load(self, &tx, now)?;
        let c = book.contracts.get(slot).ok_or(UNFUNDED)?;
        let previous = if recovered {
            c.recovery.as_ref()
        } else {
            c.stop.as_ref()
        };
        if previous.is_some() {
            return Ok(ClosureResult {
                replayed: true,
                cutoff: c.end(),
            });
        }
        if (recovered && c.stop.is_some()) || now >= c.end() {
            return Err(UNFUNDED);
        }
        let cutoff = c.cutoff(recovered, now);
        if let Some(sk) = signer {
            let closure = Closure {
                at: now,
                signature: sk.sign_b64(&c.record.close_bytes(recovered, now)?),
            };
            let sql = if recovered {
                "UPDATE rescue_funding_v1 SET recovery=?2 WHERE slot=?1 AND recovery IS NULL"
            } else {
                "UPDATE rescue_funding_v1 SET stop=?2 WHERE slot=?1 AND stop IS NULL"
            };
            if tx
                .execute(sql, params![slot, canonical(&closure)?])
                .map_err(|_| DB)?
                != 1
            {
                return Err(UNFUNDED);
            }
            tx.execute(
                "UPDATE rescue_funding_counts_v1 SET closes=closes+1,stamp=?1 WHERE singleton=1",
                [now],
            )
            .map_err(|_| DB)?;
            self.audit_funding(&tx, now)?;
            tx.commit().map_err(|_| DB)?;
        }
        Ok(ClosureResult {
            replayed: false,
            cutoff,
        })
    }

    /// A consistent view of issued rewards, remaining promises and unused
    /// capacity. No per-member identifiers, balances or profile data.
    pub fn funding_statement(&self, db: &mut Connection) -> Result<FundingStatement> {
        let tx = begin(db, self, None)?;
        self.audit_funding(&tx, Utc::now().timestamp())
    }

    /// Rebuild the signed contracts once, under the same read transaction as
    /// the delivery journal. Re-check proofs at decision time, even if the
    /// member has since renewed or the original policy has expired.
    pub(in crate::rewards) fn service_verifier(
        &self,
        tx: &Connection,
        now: i64,
    ) -> Result<impl Fn(&Claim) -> Result<bool>> {
        let book = Book::load(self, tx, now)?;
        book.statement(self, now)?;
        let scope = digest(self)?;
        Ok(move |claim: &Claim| {
            let a = &claim.award;
            let record = &book
                .contracts
                .get(&a.grant.reservation_id)
                .ok_or(UNFUNDED)?
                .record;
            let mut actor = record.quote().target.clone();
            // The grant can outlive a lease. Both witness checks and the
            // authority signature must refer to the lease used for this work.
            actor.lease_id.clone_from(&a.lease_id);
            if a.approved_at > now
                || !uuid::Uuid::parse_str(&a.lease_id).is_ok_and(|id| id.to_string() == a.lease_id)
            {
                return Err(UNFUNDED);
            }
            record.policy.verify(&actor, true, a.approved_at)?;
            claim.verify(&actor, &record.policy.terms, a.approved_at)?;
            Ok(record.acceptance.scope_sha256.as_ref() == Some(&scope))
        })
    }

    pub(in crate::rewards) fn audit_funding(
        &self,
        tx: &Connection,
        now: i64,
    ) -> Result<FundingStatement> {
        Book::load(self, tx, now)?.statement(self, now)
    }

    pub(super) fn check_funded_award(&self, tx: &Connection, a: &Award, now: i64) -> Result<()> {
        let mut book = Book::load(self, tx, now)?;
        book.apply(a, now)?;
        book.statement(self, now)?;
        Ok(())
    }
}
