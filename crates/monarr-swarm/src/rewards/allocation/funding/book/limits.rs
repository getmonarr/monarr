//! Future daily exposure, total obligations and rolling *edition* liability
//! are different limits. Day maxima for a delayed start must not be added
//! together as if a member could serve ten days on a seven-day contract.
use super::*;

#[derive(Clone, Default)]
pub(super) struct Capacity<'a> {
    days: BTreeMap<(i64, u8, &'a str), (i64, i64)>,
    bindings: BTreeMap<(u8, &'a str), (&'a str, String)>,
    groups: BTreeMap<&'a str, Group<'a>>,
    actors: BTreeMap<(i64, &'a str), &'a Member>,
}
#[derive(Clone)]
struct Group<'a> {
    ceiling: i64,
    windows: Vec<(i64, i64, i64, Option<i64>)>,
    members: BTreeMap<&'a str, Vec<&'a Quote>>,
}

fn add(lhs: &mut i64, rhs: i64) -> Result<()> {
    *lhs = lhs.checked_add(rhs).ok_or(INSUFFICIENT)?;
    Ok(())
}

impl<'a> Capacity<'a> {
    // A daily member allowance cannot be reset through another alias or
    // key. A new standing lease for the same actor remains valid.
    fn actor(&mut self, q: &'a Quote) -> Result<()> {
        let m = &q.target;
        for day in q.grant.qualified_at / DAY..=(q.grant.term_end - 1) / DAY {
            for key in [&m.member_id, &m.member_key, &m.profile_id] {
                let prior = self.actors.entry((day, key)).or_insert(m);
                if prior.member_id != m.member_id
                    || prior.member_key != m.member_key
                    || prior.profile_id != m.profile_id
                {
                    return Err(UNFUNDED);
                }
            }
        }
        Ok(())
    }

    fn edition(&mut self, q: &'a Quote) -> Result<&mut Group<'a>> {
        let g = &q.grant;
        let (id, layout, bytes) = if let Some(m) = &g.coverage_v1 {
            (
                m.budget_id.as_str(),
                m.layout_key(g.audio_or_ebook)?,
                m.files.iter().map(|x| x.size_bytes).sum::<u64>(),
            )
        } else {
            (
                g.edition_id.as_str(),
                digest(&("single", &g.pieces_root, g.size_bytes, g.audio_or_ebook))?,
                g.size_bytes,
            )
        };
        // One canonical edition across all members, wrappers and dates.
        // A different order can keep the rate but cannot split the budget.
        let mut bind = |kind: u8, value: &'a str| -> Result<()> {
            let record = self
                .bindings
                .entry((kind, value))
                .or_insert_with(|| (id, layout.clone()));
            if record.0 != id || record.1 != layout {
                return Err(UNFUNDED);
            }
            Ok(())
        };
        bind(0, id)?;
        bind(1, &g.info_hash_v1)?;
        bind(2, &g.generation)?;
        if let Some(m) = &g.coverage_v1 {
            for f in &m.files {
                bind(0, &f.edition_id)?;
                bind(3, &f.pieces_root)?;
            }
        } else {
            bind(3, &g.pieces_root)?;
        }
        let group = self.groups.entry(id).or_insert_with(|| Group {
            ceiling: 5 * WEEK * rescue_supplement_mbp_per_hour(bytes, g.audio_or_ebook, 0),
            windows: Vec::new(),
            members: BTreeMap::new(),
        });
        let prior = group.members.entry(&g.member_id).or_default();
        for old in prior.iter() {
            let previous = &old.grant;
            if g.qualified_at < previous.term_end
                && previous.qualified_at < g.term_end
                && (q.target.profile_id != old.target.profile_id
                    || q.target.member_key != old.target.member_key
                    || q.latest_qualification != old.latest_qualification
                    || !coverage::compatible(g, previous))
            {
                return Err("reward_overlap");
            }
        }
        prior.push(q);
        Ok(group)
    }

    fn day(
        &mut self,
        g: &'a Grant,
        p: &PolicyTerms,
        trust: &Trust,
        day: i64,
        value: i64,
    ) -> Result<()> {
        // A zero-credit pre-midnight check can be required for tomorrow's
        // carry. Its signed daily ceilings still have to allow that check.
        for (kind, subject, cap) in [
            (0, &g.member_id, p.member_daily_mbp),
            (1, &g.subnet_tag, p.subnet_daily_mbp),
            (2, &g.swarm_id, p.swarm_daily_mbp.min(trust.daily_mbp)),
        ] {
            let (used, limit) = self.days.entry((day, kind, subject)).or_insert((0, cap));
            *limit = (*limit).min(cap);
            add(used, value)?;
            if *used > *limit {
                return Err(INSUFFICIENT);
            }
        }
        Ok(())
    }

    pub(super) fn add(
        &mut self,
        e: &'a Entry,
        trust: &Trust,
        now: i64,
        totals: &mut FundingStatement,
    ) -> Result<()> {
        self.exposure(
            e.record.quote(),
            &e.record.policy.terms,
            Some(e),
            trust,
            now,
            totals,
        )
    }

    // Quote-only projections run against a copy of the already audited
    // limits. Never synthesize a member signature, approval or journal row.
    pub(super) fn project(
        &mut self,
        q: &'a Quote,
        p: &PolicyTerms,
        trust: &Trust,
        totals: &mut FundingStatement,
    ) -> Result<()> {
        if q.grant.bonus_limit_mbp == Some(0) {
            // Even a fully omitted offer must pass identity and overlap checks.
            self.actor(q)?;
            self.edition(q)?;
            return Ok(());
        }
        self.exposure(q, p, None, trust, 0, totals)
    }

    fn exposure(
        &mut self,
        q: &'a Quote,
        p: &PolicyTerms,
        entry: Option<&'a Entry>,
        trust: &Trust,
        now: i64,
        totals: &mut FundingStatement,
    ) -> Result<()> {
        let rate = q.rate_mbp_per_hour;
        if trust.batch_only {
            self.actor(q)?;
        }
        let group = self.edition(q)?;
        let g = entry.map_or(&q.grant, Entry::grant);
        let start = g.qualified_at;
        let end = entry.map_or(g.term_end, Entry::end);
        let history = entry.map_or(&[][..], |e| e.issued.as_slice());
        let mut paid = BTreeMap::<i64, i64>::new();
        let mut issued = 0;
        for &(begin, _, amount) in history {
            add(paid.entry(begin / DAY).or_default(), amount)?;
            add(&mut issued, amount)?;
        }
        add(&mut totals.issued_mbp, issued)?;
        // No second payout after expiry. Preserve every historical charge,
        // including issued but undelivered claims, at its actual service time.
        let expired = now >= end.saturating_add(REVIEW_WINDOW);
        if expired || end <= start {
            if g.bonus_limit_mbp.is_some() {
                // Retain a conservative window for the amount actually issued.
                // Replaying each interval at the full rate could re-expand a
                // capped hold at expiry and strand other accepted contracts.
                if issued > 0 {
                    group.windows.push((start, end, rate, Some(issued)));
                }
            } else {
                for &(begin, finish, _) in history {
                    group.windows.push((begin, finish, rate, None));
                }
            }
            for (date, amount) in paid {
                self.day(g, p, trust, date, amount)?;
            }
            add(&mut totals.committed_mbp, issued)?;
            return Ok(());
        }
        group.windows.push((start, end, rate, g.bonus_limit_mbp));
        let maximum =
            ((end - start).min(WEEK) * rate / HOUR).min(g.bonus_limit_mbp.unwrap_or(i64::MAX));
        if issued > maximum {
            return Err(INSUFFICIENT);
        }
        add(&mut totals.committed_mbp, maximum)?;
        for date in start / DAY..=(end - 1) / DAY {
            let seconds = end.min((date + 1) * DAY) - start.max(date * DAY);
            // Later days can receive a fraction carried over midnight,
            // even when the preceding interval earned zero whole milli-BP.
            let carry = if date == start / DAY { 0 } else { HOUR - 1 };
            // Only the unissued balance can still move between days. Never
            // hold yesterday's payment a second time against tomorrow.
            let spent = paid.get(&date).copied().unwrap_or_default();
            let max_day = ((seconds * rate + carry) / HOUR).min(maximum - issued + spent);
            if spent > max_day {
                return Err(INSUFFICIENT);
            }
            self.day(g, p, trust, date, max_day)?;
        }
        Ok(())
    }

    pub(super) fn verify(&self) -> Result<()> {
        for g in self.groups.values() {
            if rolling::capped_peak(&g.windows).ok_or(INSUFFICIENT)? > g.ceiling {
                return Err(INSUFFICIENT);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
