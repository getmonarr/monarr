//! An index over immutable commitments. No second source of balances.
//! Rebuild the exact plan and cross-check every signed reference on open.
use super::*;

pub(in crate::rewards::allocation) const SCHEMA: &str = "
CREATE TABLE rescue_batches_v1 (
 round INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL,
 request_hash TEXT NOT NULL, requested INTEGER NOT NULL, positions BLOB NOT NULL);";

pub(super) fn record(tx: &Connection, plan: &Plan, now: i64) -> Result<()> {
    let slots: Vec<_> = plan
        .quotes
        .iter()
        .map(|q| &q.grant.reservation_id)
        .collect();
    tx.execute(
        "INSERT INTO rescue_batches_v1(round,id,request_hash,requested,positions)
        VALUES(?1,?2,?3,?4,?5)",
        params![
            plan.round,
            plan.id,
            plan.request_sha256,
            plan.requested_mbp,
            canonical(&(slots, &plan.omitted, &plan.cohort_sha256))?
        ],
    )
    .map_err(|_| DB)?;
    if tx.execute("UPDATE rescue_funding_counts_v1 SET offers=offers+?1,stamp=?2 WHERE singleton=1 AND stamp<=?2",params![plan.quotes.len(),now]).map_err(|_|DB)?!=1 {
        return Err(UNFUNDED);
    }
    Ok(())
}

pub(in crate::rewards::allocation::funding) fn audit(
    db: &Connection,
    trust: &Trust,
    book: &Book,
) -> Result<BTreeMap<String, Plan>> {
    let scope = digest(trust)?;
    let mut index = BTreeMap::new();
    let mut used = BTreeSet::new();
    let mut stmt=db.prepare("SELECT round,id,request_hash,requested,positions FROM rescue_batches_v1 ORDER BY round").map_err(|_|DB)?;
    let mut rows = stmt.query([]).map_err(|_| DB)?;
    while let Some(row) = rows.next().map_err(|_| DB)? {
        let bytes: &[u8] = row.get_ref(4).map_err(|_| DB)?.as_blob().map_err(|_| DB)?;
        if bytes.len() > 2048 {
            return Err(UNFUNDED);
        }
        let (slots, omitted, cohort_sha256): (Vec<String>, Vec<String>, String) =
            serde_json::from_slice(bytes).map_err(|_| DB)?;
        if slots.is_empty()
            || slots.len() + omitted.len() > MAX_OFFERS
            || !valid_hex(&cohort_sha256, 64)
            || bytes != canonical(&(&slots, &omitted, &cohort_sha256))?
        {
            return Err(UNFUNDED);
        }
        let mut plan = Plan {
            id: row.get(1).map_err(|_| DB)?,
            round: row.get(0).map_err(|_| DB)?,
            request_sha256: row.get(2).map_err(|_| DB)?,
            requested_mbp: row.get(3).map_err(|_| DB)?,
            scope_sha256: scope.clone(),
            plan_sha256: String::new(),
            allocated_mbp: 0,
            quotes: Vec::new(),
            omitted,
            cohort_sha256,
        };
        if plan.round != index.len() as u64 + 1
            || !valid_hex(&plan.id, 32)
            || !valid_hex(&plan.request_sha256, 64)
        {
            return Err(UNFUNDED);
        }
        for slot in &slots {
            let c = &book.contracts.get(slot).ok_or(UNFUNDED)?.record;
            if !used.insert(slot.clone()) {
                return Err(UNFUNDED);
            }
            let mut q = c.quote().clone();
            q.batch_plan_sha256 = None;
            plan.allocated_mbp = plan
                .allocated_mbp
                .checked_add(c.commitment.maximum_mbp)
                .ok_or(UNFUNDED)?;
            plan.quotes.push(q);
        }
        plan.bind()?;
        if plan.requested_mbp < plan.allocated_mbp
            || slots.iter().any(|slot| {
                book.contracts[slot]
                    .record
                    .quote()
                    .batch_plan_sha256
                    .as_ref()
                    != Some(&plan.plan_sha256)
            })
            || index.insert(plan.id.clone(), plan).is_some()
        {
            return Err(UNFUNDED);
        }
    }
    if used.len() != book.contracts.len() {
        return Err(UNFUNDED);
    }
    Ok(index)
}
