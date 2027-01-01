//! Rebuild the authority's view under its SQLite lock. This is a bounded
//! single-writer pilot. Avoid cached balances derived from incomplete rows.
use super::*;
mod limits;
use limits::Capacity;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Contract {
    pub(super) acceptance: Acceptance,
    pub(super) commitment: Commitment,
    pub(super) policy: Policy,
}

impl Contract {
    pub(super) fn quote(&self) -> &Quote {
        &self.acceptance.offer.quote
    }

    pub(super) fn close_bytes(&self, recovered: bool, at: i64) -> Result<Vec<u8>> {
        canonical(&(
            "monarr.mycelium.rescue-cutoff.v1",
            &self.commitment,
            recovered,
            at,
        ))
    }
    fn verify(&self, trust: &Trust, now: i64) -> Result<()> {
        self.quote().validate(trust, &self.policy)?;
        if self.quote().batch_plan_sha256.is_some() != trust.batch_only
            || self.commitment.committed_at > now
            || self.commitment.scope_sha256 != digest(trust)?
        {
            return Err(UNFUNDED);
        }
        self.commitment
            .verify(&trust.authority_key, &self.acceptance)
    }
}

pub(super) struct Entry {
    pub(super) record: Contract,
    pub(super) recovery: Option<Closure>,
    pub(super) stop: Option<Closure>,
    actual: Option<Grant>,
    // Existing authority signatures, including claims yet to reach a wallet.
    // Always read in service order. No offer balance enters the claim.
    issued: Vec<(i64, i64, i64)>,
    seconds: i64,
}

impl Entry {
    fn grant(&self) -> &Grant {
        self.actual.as_ref().unwrap_or(&self.record.quote().grant)
    }

    pub(super) fn cutoff(&self, recovered: bool, at: i64) -> i64 {
        let g = self.grant();
        if !recovered {
            return at.min(g.term_end);
        }
        let protected = self
            .actual
            .as_ref()
            .map_or(self.record.quote().latest_qualification, |g| g.qualified_at);
        at.max(protected.saturating_add(DAY)).min(g.term_end)
    }

    pub(super) fn end(&self) -> i64 {
        let end = self.grant().term_end;
        let stop = self.stop.as_ref().map_or(end, |s| s.at.min(end));
        self.recovery
            .as_ref()
            .map_or(stop, |r| stop.min(self.cutoff(true, r.at)))
    }

    fn apply(&mut self, a: &Award, now: i64) -> Result<()> {
        let q = self.record.quote();
        q.matches(a)?;
        if let Some(g) = &self.actual {
            if g.journal_key()? != a.grant.journal_key()? {
                return Err(UNFUNDED);
            }
        } else {
            self.actual = Some(a.grant.clone());
        }
        let (start, end) = (a.opening.observation.at, a.closing.observation.at);
        if start
            < a.grant
                .qualified_at
                .max(self.record.commitment.committed_at)
            || end > now.min(self.end())
            || end <= start
            || end - start > HOUR
            || start / DAY != (end - 1) / DAY
            || self.issued.last().is_some_and(|&(_, last, _)| start < last)
        {
            return Err(UNFUNDED);
        }
        let amount = checked_price(a, q.rate_mbp_per_hour, self.seconds)?;
        self.issued.push((start, end, amount));
        self.seconds += end - start;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Book {
    pub(super) contracts: BTreeMap<String, Entry>,
    pub(super) batches: BTreeMap<String, batch::Plan>,
}

fn parse<T: serde::de::DeserializeOwned + Serialize>(data: Vec<u8>) -> Result<T> {
    let value = serde_json::from_slice(&data).map_err(|_| DB)?;
    if canonical(&value)? != data {
        return Err(UNFUNDED);
    }
    Ok(value)
}

impl Book {
    pub(super) fn insert(
        &mut self,
        contract: Contract,
        recovery: Option<Closure>,
        stop: Option<Closure>,
    ) -> Result<()> {
        let q = contract.quote();
        let slot = q.grant.reservation_id.clone();
        let e = Entry {
            record: contract,
            recovery,
            stop,
            actual: None,
            issued: Vec::new(),
            seconds: 0,
        };
        if self.contracts.insert(slot, e).is_some() {
            return Err(UNFUNDED);
        }
        Ok(())
    }

    pub(super) fn apply(&mut self, a: &Award, now: i64) -> Result<()> {
        let e = self
            .contracts
            .get_mut(&a.grant.reservation_id)
            .ok_or(UNFUNDED)?;
        e.apply(a, now)
    }

    pub(super) fn load(trust: &Trust, db: &Connection, now: i64) -> Result<Self> {
        trust.check_scope(db)?;
        let (offers, closes, awards, stamp): (usize, usize, usize, i64) = db
            .query_row(
                "SELECT offers,closes,awards,stamp FROM rescue_funding_counts_v1 WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|_| DB)?;
        if stamp < 0 || now < stamp {
            return Err(UNFUNDED);
        }
        let mut book = Self::default();
        let mut seen = 0;
        let mut stmt=db.prepare("SELECT slot,contract,recovery,stop FROM rescue_funding_v1
            WHERE length(contract)<=65536 AND coalesce(length(recovery),0)<=1024 AND coalesce(length(stop),0)<=1024").map_err(|_|DB)?;
        let mut rows = stmt.query([]).map_err(|_| DB)?;
        while let Some(row) = rows.next().map_err(|_| DB)? {
            let slot: String = row.get(0).map_err(|_| DB)?;
            let record: Contract = parse(row.get(1).map_err(|_| DB)?)?;
            record.verify(trust, stamp)?;
            if record.quote().grant.reservation_id != slot {
                return Err(UNFUNDED);
            }
            let mut load_close = |col: usize, recovered: bool| -> Result<Option<Closure>> {
                let bytes: Option<Vec<u8>> = row.get(col).map_err(|_| DB)?;
                let Some(data) = bytes else { return Ok(None) };
                let c: Closure = parse(data)?;
                if c.at < record.commitment.committed_at
                    || c.at > stamp
                    || c.at >= record.quote().grant.term_end
                {
                    return Err(UNFUNDED);
                }
                verify(
                    &trust.authority_key,
                    &record.close_bytes(recovered, c.at)?,
                    &c.signature,
                )?;
                seen += 1;
                Ok(Some(c))
            };
            let recovery = load_close(2, true)?;
            let stop = load_close(3, false)?;
            book.insert(record, recovery, stop)?;
        }
        if book.contracts.len() != offers || seen != closes {
            return Err(UNFUNDED);
        }
        let mut claims = db
            .prepare("SELECT id FROM swarm_rescue_issued_v1 ORDER BY slot,start")
            .map_err(|_| DB)?;
        let mut count = 0;
        for id in claims
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|_| DB)?
        {
            let claim = delivery::reserved(db, trust, &id.map_err(|_| DB)?)?;
            book.apply(&claim.award, stamp)?;
            count += 1;
        }
        let journal: usize = db
            .query_row("SELECT count(*) FROM swarm_ledger_tx", [], |r| r.get(0))
            .map_err(|_| DB)?;
        if count != awards || journal != awards {
            return Err(UNFUNDED);
        }
        if trust.batch_only {
            book.batches = batch::audit(db, trust, &book)?;
        }
        Ok(book)
    }

    pub(super) fn statement(&self, trust: &Trust, now: i64) -> Result<FundingStatement> {
        self.capacity(trust, now).map(|(_, totals)| totals)
    }

    pub(super) fn distribute(
        &self,
        trust: &Trust,
        now: i64,
        policy: &Policy,
        offers: &[Offer],
        demands: &[i64],
        round: u64,
    ) -> Result<Vec<i64>> {
        let (capacity, totals) = self.capacity(trust, now)?;
        let mut quotes: Vec<_> = offers.iter().map(|o| o.quote.clone()).collect();
        batch::divide(offers, demands, totals.available_mbp, round, |shares| {
            let mut trial = capacity.clone();
            let mut held = FundingStatement::default();
            for ((q, &amount), &full) in quotes.iter_mut().zip(shares).zip(demands) {
                q.grant.bonus_limit_mbp = (amount < full).then_some(amount);
                trial.project(q, &policy.terms, trust, &mut held)?;
            }
            trial.verify()?;
            if held.committed_mbp > totals.available_mbp {
                return Err(INSUFFICIENT);
            }
            Ok(())
        })
    }

    fn capacity(&self, trust: &Trust, now: i64) -> Result<(Capacity<'_>, FundingStatement)> {
        let mut totals = FundingStatement {
            budget_mbp: trust.funded_mbp.ok_or(UNFUNDED)?,
            offers: self.contracts.len(),
            ..Default::default()
        };
        let mut capacity = Capacity::default();
        for entry in self.contracts.values() {
            capacity.add(entry, trust, now, &mut totals)?;
        }
        capacity.verify()?;
        if totals.issued_mbp > totals.committed_mbp || totals.committed_mbp > totals.budget_mbp {
            return Err(INSUFFICIENT);
        }
        totals.remaining_mbp = totals.committed_mbp - totals.issued_mbp;
        totals.available_mbp = totals.budget_mbp - totals.committed_mbp;
        Ok((capacity, totals))
    }
}
