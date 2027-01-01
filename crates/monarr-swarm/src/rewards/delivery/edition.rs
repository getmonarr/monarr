//! Read-only evidence of simultaneous service for one member's edition term.
//! This is neither an additional reward nor a claim of a completed download.
use super::*;

#[derive(Debug, Serialize)]
pub struct EditionStatement {
    pub required_files: usize,
    pub files_with_evidence: usize,
    pub edition_bytes: u64,
    pub edition_rate_mbp_per_hour: i64,
    pub full_coverage_seconds: i64,
    pub full_acknowledged_seconds: i64,
    pub reserved_mbp: i64,
    pub acknowledged_mbp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_intervals: Option<u64>,
}

#[derive(Default)]
struct Timeline {
    // Half-open intervals. End events sort before starts at the same second.
    events: Vec<(i64, bool, usize, bool)>,
}

impl Timeline {
    fn add(&mut self, index: usize, from: i64, to: i64, acknowledged: bool) -> Result<()> {
        if from >= to || from / DAY != (to - 1) / DAY || to - from > HOUR {
            return Err(HELD);
        }
        self.events.push((from, true, index, acknowledged));
        self.events.push((to, false, index, acknowledged));
        Ok(())
    }

    fn totals(mut self, required: usize) -> Result<(usize, i64, i64)> {
        let mut seen = BTreeSet::new();
        let mut active = BTreeSet::new();
        let mut confirmed = BTreeSet::new();
        let (mut last, mut full, mut paid) = (0, 0, 0);
        self.events.sort_unstable();
        for (at, start, index, ack) in self.events {
            if active.len() == required {
                full += at - last;
            }
            if confirmed.len() == required {
                paid += at - last;
            }
            last = at;
            seen.insert(index);
            // Duplicate service of a file at the same instant is a ledger
            // fault. Never count a duplicate in place of a missing sibling.
            if index >= required
                || if start {
                    !active.insert(index) || (ack && !confirmed.insert(index))
                } else {
                    !active.remove(&index) || (ack && !confirmed.remove(&index))
                }
            {
                return Err(HELD);
            }
        }
        Ok((seen.len(), full, paid))
    }
}

impl Trust {
    /// Select a member and a signed edition term by an existing allocation.
    /// One UTC day, one snapshot and no public identifiers in the response.
    pub fn edition_statement(
        &self,
        db: &mut Connection,
        day: i64,
        id: &str,
    ) -> Result<EditionStatement> {
        if !self.require_bound_review || !valid_hex(id, 32) {
            return Err(HELD);
        }
        let tx = db.transaction().map_err(|_| DB)?;
        let totals = self.audit_day(&tx, day)?;
        let selected = reserved(&tx, self, id)?.award;
        if selected.opening.observation.at / DAY != day {
            return Err(HELD);
        }
        let reference = &selected.grant;
        let edition = reference.coverage_v1.as_ref().ok_or(HELD)?;
        reference.validate_coverage()?;
        let bytes = edition.files.iter().map(|f| f.size_bytes).sum();
        let mut timeline = Timeline::default();
        let mut excluded = 0;
        let mut factual = Timeline::default();
        let mut pending = 0i64;
        let mut acknowledged = 0i64;
        let mut stmt = tx
            .prepare(
                "SELECT id FROM swarm_rescue_issued_v1
                WHERE day=?1 AND member=?2 AND term_end=?3",
            )
            .map_err(|_| DB)?;
        let rows = stmt
            .query_map(params![day, reference.member_id, reference.term_end], |r| {
                r.get::<_, String>(0)
            })
            .map_err(|_| DB)?;
        for row in rows {
            let key = row.map_err(|_| DB)?;
            let claim = reserved(&tx, self, &key)?;
            let a = &claim.award;
            let g = &a.grant;
            let Some(map) = &g.coverage_v1 else {
                continue;
            };
            if map.budget_id != edition.budget_id {
                continue;
            }
            g.validate_coverage()?;
            if a.profile_id != selected.profile_id
                || g.accepted_at != reference.accepted_at
                || g.policy_digest != reference.policy_digest
                || g.verified_at_acceptance != reference.verified_at_acceptance
                || g.audio_or_ebook != reference.audio_or_ebook
                || map.files.len() != edition.files.len()
                || !map.files.iter().all(|f| edition.files.contains(f))
            {
                return Err(HELD);
            }
            let index = edition
                .files
                .iter()
                .position(|f| f.edition_id == g.edition_id)
                .ok_or(HELD)?;
            let ack = totals.acknowledged_count > 0 && recorded(&tx, &key)?.is_some();
            let (start, end) = (a.opening.observation.at, a.closing.observation.at);
            // Detect conflicting records even if a later decision excludes
            // an interval from eligible service. Keep all gross amounts.
            factual.add(index, start, end, ack)?;
            if self.correction_history(&tx, &claim)?.excluded() {
                excluded += 1;
            } else {
                timeline.add(index, start, end, ack)?;
            }
            let amount = if ack { &mut acknowledged } else { &mut pending };
            *amount = amount.checked_add(a.authorized_mbp).ok_or(HELD)?;
        }
        factual.totals(edition.files.len())?;
        let (seen, full, confirmed) = timeline.totals(edition.files.len())?;
        Ok(EditionStatement {
            required_files: edition.files.len(),
            files_with_evidence: seen,
            edition_bytes: bytes,
            edition_rate_mbp_per_hour: rescue_supplement_mbp_per_hour(
                bytes,
                reference.audio_or_ebook,
                reference.verified_at_acceptance,
            ),
            full_coverage_seconds: full,
            full_acknowledged_seconds: confirmed,
            reserved_mbp: acknowledged.checked_add(pending).ok_or(HELD)?,
            acknowledged_mbp: acknowledged,
            excluded_intervals: (excluded != 0).then_some(excluded),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_service_needs_every_file_at_the_same_time() {
        let mut t = Timeline::default();
        t.add(0, 0, 300, true).unwrap();
        t.add(1, 300, 600, true).unwrap();
        assert_eq!(t.totals(2), Ok((2, 0, 0)));
        let mut t = Timeline::default();
        t.add(0, 0, 400, true).unwrap();
        t.add(1, 200, 300, true).unwrap();
        t.add(1, 300, 500, false).unwrap();
        t.add(0, 500, 550, true).unwrap();
        assert_eq!(t.totals(2), Ok((2, 200, 100)));
        let mut t = Timeline::default();
        t.add(0, 0, 400, true).unwrap();
        t.add(0, 399, 500, false).unwrap();
        assert!(t.totals(2).is_err());
    }
}
