//! Fair allocation of a bounded set of issuer nominations. The proposed
//! distribution is read-only. Every funded member must countersign their
//! own final quote bound to that same distribution before the writer commits.
use super::*;

mod division;
mod journal;
#[cfg(test)]
mod tests;
pub(super) use division::divide;
pub(super) use journal::audit;
pub(in crate::rewards::allocation) use journal::SCHEMA;

const MAX_OFFERS: usize = 16;
const STALE: &str = "reward_batch_changed";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: String,
    pub policy: Policy,
    pub offers: Vec<Offer>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: String,
    pub round: u64,
    pub scope_sha256: String,
    pub request_sha256: String,
    /// Rotation depends only on committed batches for this exact set
    /// of members, including anyone omitted for lack of funds.
    pub cohort_sha256: String,
    pub plan_sha256: String,
    pub requested_mbp: i64,
    pub allocated_mbp: i64,
    pub quotes: Vec<Quote>,
    /// Slots with no funded offer. No acceptance, transfer or debt is implied.
    pub omitted: Vec<String>,
}

pub struct BatchResult {
    pub plan: Plan,
    pub replayed: bool,
    pub commitments: BTreeMap<String, Commitment>,
}

fn order(o: &Offer) -> (&str, &str, &str, i64, &str) {
    let g = &o.quote.grant;
    let budget = g
        .coverage_v1
        .as_ref()
        .map_or(g.edition_id.as_str(), |m| &m.budget_id);
    (
        &g.member_id,
        budget,
        &g.edition_id,
        g.qualified_at,
        &g.reservation_id,
    )
}

impl Request {
    // Sign and commit only while *all* nominations are live, including those
    // that received zero. Replays recover evidence and grant no new rights.
    fn check_clock(&self, since: i64) -> Result<()> {
        let now = Utc::now().timestamp();
        if now < since
            || self
                .offers
                .iter()
                .any(|o| now >= o.quote.valid_until.min(o.quote.grant.term_end))
        {
            return Err("reward_expired");
        }
        Ok(())
    }

    fn prepare(&self, trust: &Trust, book: &Book, now: i64) -> Result<(Plan, bool)> {
        if !trust.batch_only
            || !valid_hex(&self.id, 32)
            || !(1..=MAX_OFFERS).contains(&self.offers.len())
        {
            return Err(UNFUNDED);
        }
        let mut offers = self.offers.clone();
        offers.sort_unstable_by(|a, b| order(a).cmp(&order(b)));
        let request_sha256 = digest(&(
            "monarr.mycelium.rescue-batch.v1",
            &self.id,
            &self.policy,
            &offers,
        ))?;
        if let Some(plan) = book.batches.get(&self.id) {
            if plan.request_sha256 != request_sha256 {
                return Err(STALE);
            }
            book.statement(trust, now)?;
            return Ok((plan.clone(), true));
        }

        let mut slots = BTreeSet::new();
        let mut members = BTreeMap::new();
        let mut keys = BTreeMap::new();
        let mut profiles = BTreeMap::new();
        let mut demands = Vec::with_capacity(offers.len());
        for offer in &offers {
            let q = &offer.quote;
            let g = &q.grant;
            if q.batch_plan_sha256.is_some()
                || g.bonus_limit_mbp.is_some()
                || !slots.insert(&g.reservation_id)
                || book.contracts.contains_key(&g.reservation_id)
                || members
                    .insert(&g.member_id, (&q.target, &g.subnet_tag))
                    .is_some_and(|p| p != (&q.target, &g.subnet_tag))
                || keys
                    .insert(&g.member_key, &g.member_id)
                    .is_some_and(|m| m != &g.member_id)
                || profiles
                    .insert(&q.target.profile_id, &g.member_id)
                    .is_some_and(|m| m != &g.member_id)
            {
                return Err(UNFUNDED);
            }
            if !(g.accepted_at..q.valid_until.min(g.term_end)).contains(&now) {
                return Err("reward_expired");
            }
            offer.verify()?;
            demands.push(q.validate(trust, &self.policy)?);
        }
        let round = book.batches.len() as u64 + 1;
        let cohort_sha256 = digest(&(
            "monarr.mycelium.rescue-cohort.v1",
            members.keys().collect::<Vec<_>>(),
        ))?;
        let cursor = book
            .batches
            .values()
            .filter(|p| p.cohort_sha256 == cohort_sha256)
            .count() as u64
            + 1;
        let shares = book.distribute(trust, now, &self.policy, &offers, &demands, cursor)?;
        let mut plan = Plan {
            id: self.id.clone(),
            round,
            scope_sha256: digest(trust)?,
            request_sha256,
            cohort_sha256,
            plan_sha256: String::new(),
            requested_mbp: demands.iter().sum(),
            allocated_mbp: shares.iter().sum(),
            quotes: Vec::new(),
            omitted: Vec::new(),
        };
        for ((offer, share), full) in offers.into_iter().zip(shares).zip(demands) {
            let mut q = offer.quote;
            if share == 0 {
                plan.omitted.push(q.grant.reservation_id);
            } else {
                q.grant.bonus_limit_mbp = (share < full).then_some(share);
                plan.quotes.push(q);
            }
        }
        plan.bind()?;
        Ok((plan, false))
    }
}

impl Plan {
    /// Hash the unbound projection, then bind each quote. The commitments
    /// authenticate this hash via the issuer and member signatures.
    fn bind(&mut self) -> Result<()> {
        self.plan_sha256 = digest(&("monarr.mycelium.rescue-distribution.v1", &self))?;
        for q in &mut self.quotes {
            q.batch_plan_sha256 = Some(self.plan_sha256.clone());
        }
        Ok(())
    }
}

impl Trust {
    pub fn plan_batch(&self, db: &mut Connection, request: &Request) -> Result<Plan> {
        let tx = begin(db, self, None)?;
        let now = Utc::now().timestamp();
        let book = Book::load(self, &tx, now)?;
        request.prepare(self, &book, now).map(|(plan, _)| plan)
    }

    /// An empty distribution never advances the rounding cursor. Atomic
    /// acceptance prevents a subset of a signed distribution being cherry-picked.
    pub fn fund_batch(
        &self,
        db: &mut Connection,
        request: &Request,
        acceptances: &[Acceptance],
        signer: Option<&SwarmSigningKey>,
    ) -> Result<BatchResult> {
        let tx = begin(db, self, signer)?;
        let now = Utc::now().timestamp();
        let book = Book::load(self, &tx, now)?;
        let (plan, replayed) = request.prepare(self, &book, now)?;
        if plan.quotes.is_empty() || acceptances.len() != plan.quotes.len() {
            return Err(UNFUNDED);
        }
        let mut by_slot: BTreeMap<_, _> = acceptances
            .iter()
            .map(|a| (&a.offer.quote.grant.reservation_id, a))
            .collect();
        let mut commitments = BTreeMap::new();
        for q in &plan.quotes {
            let slot = &q.grant.reservation_id;
            let a = by_slot.remove(slot).ok_or(STALE)?;
            if digest(&a.offer.quote)? != digest(q)? {
                return Err(STALE);
            }
            let commitment = if replayed {
                let previous = &book.contracts.get(slot).ok_or(UNFUNDED)?.record.commitment;
                if digest(a)? != previous.acceptance_sha256 {
                    return Err(STALE);
                }
                previous.clone()
            } else {
                a.verify()?;
                let maximum = q.validate(self, &request.policy)?;
                request.check_clock(now)?;
                let receipt = Commitment::new(self, a, now, maximum, signer)?;
                let data = canonical(&Contract {
                    acceptance: a.clone(),
                    commitment: receipt.clone(),
                    policy: request.policy.clone(),
                })?;
                if data.len() > 65536 {
                    return Err(UNFUNDED);
                }
                if signer.is_some() {
                    tx.execute(
                        "INSERT INTO rescue_funding_v1(slot,contract) VALUES(?1,?2)",
                        params![slot, data],
                    )
                    .map_err(|_| DB)?;
                }
                receipt
            };
            if signer.is_some() {
                commitments.insert(slot.clone(), commitment);
            }
        }
        if !replayed && signer.is_some() {
            journal::record(&tx, &plan, now)?;
            self.audit_funding(&tx, now)?;
            request.check_clock(now)?;
            tx.commit().map_err(|_| DB)?;
        }
        Ok(BatchResult {
            plan,
            replayed,
            commitments,
        })
    }
}
