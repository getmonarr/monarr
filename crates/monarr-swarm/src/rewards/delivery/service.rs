//! Private operator preview of acknowledged time. No award issuance, public
//! ranking or wallet operation. Historical consent to a different scope cannot
//! qualify a claim for recognition in this journal.
use super::*;

mod card;
mod periods;
mod timeline;
pub use card::{ServiceCard, WalletAudit, WalletReport, WalletTotals};
pub use periods::{Annual, Ribbon, ServiceView};

#[derive(Serialize)]
struct RevisionRow {
    id: String,
    claim: String,
    amount: i64,
    reverse: Option<String>,
    restore: Option<String>,
}

struct Audit {
    actor: Member,
    intervals: Vec<(i64, i64)>,
    pending: u64,
    unscoped: u64,
    excluded: u64,
    changing: bool,
    fully_scoped: bool,
    rows: Vec<RevisionRow>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub verified_seconds: i64,
    pub first_watch_at: Option<i64>,
    pub qualifying_months: u32,
    pub long_service_at: Option<i64>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ServiceStatement {
    #[serde(flatten)]
    pub progress: Progress,
    pub confirmed_intervals: u64,
    pub pending_intervals: u64,
    pub unscoped_intervals: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_intervals: Option<u64>,
}

impl Trust {
    /// Select a member by an existing signed claim. Never accept a display
    /// name, an asserted counter or a caller-supplied time range.
    pub fn service_statement(&self, db: &mut Connection, id: &str) -> Result<ServiceStatement> {
        let a = self.audit_service(db, id, Utc::now().timestamp())?;
        Ok(ServiceStatement {
            confirmed_intervals: a.intervals.len() as u64,
            pending_intervals: a.pending,
            unscoped_intervals: a.unscoped,
            excluded_intervals: (a.excluded != 0).then_some(a.excluded),
            progress: timeline::summarize(a.intervals)?,
        })
    }

    fn audit_service(&self, db: &mut Connection, id: &str, now: i64) -> Result<Audit> {
        if self.funded_mbp.is_none() || !valid_hex(id, 32) {
            return Err(HELD);
        }
        let tx = db.transaction().map_err(|_| DB)?;
        let has_reports = self.audit_links(&tx)?;
        let selected = reserved(&tx, self, id)?.award;
        let verify_service = self.service_verifier(&tx, now)?;
        let mut stmt = tx
            .prepare("SELECT id FROM swarm_rescue_issued_v1 WHERE member=?1 ORDER BY id")
            .map_err(|_| DB)?;
        let rows = stmt
            .query_map([&selected.grant.member_id], |r| r.get::<_, String>(0))
            .map_err(|_| DB)?;
        let mut intervals = Vec::new();
        let mut pending = 0;
        let mut unscoped = 0;
        let mut excluded = 0;
        let mut changing = false;
        let mut fully_scoped = true;
        let mut revision = Vec::new();
        for row in rows {
            let key = row.map_err(|_| DB)?;
            let claim = reserved(&tx, self, &key)?;
            let a = &claim.award;
            // Trust pins swarm and issuer. Scope the remaining actor fields
            // exactly as reward_actor_digest does across lease renewals.
            if a.profile_id != selected.profile_id
                || a.grant.member_key != selected.grant.member_key
                || a.grant.member_id != selected.grant.member_id
            {
                return Err(HELD);
            }
            let scoped = verify_service(&claim)?;
            fully_scoped &= scoped;
            let ack = if has_reports {
                recorded(&tx, &key)?
            } else {
                None
            };
            let history = self.correction_history(&tx, &claim)?;
            if let Some(report) = &ack {
                Posting::new(&claim)?.verify(report)?;
                let (reverse, restore) = history.order_digests()?;
                changing |= history.in_flight();
                revision.push(RevisionRow {
                    id: key,
                    claim: report.claim_digest.clone(),
                    amount: report.amount_mbp,
                    reverse,
                    restore,
                });
            }
            // Legacy consent did not pin the authority. Preserve the financial
            // record but report that history separately. Zero-priced intervals
            // with valid consent and acknowledgments still represent time.
            if history.excluded() {
                excluded += 1;
            } else if !scoped {
                unscoped += 1;
            } else if ack.is_none() {
                pending += 1;
            } else {
                intervals.push((a.opening.observation.at, a.closing.observation.at));
            }
        }
        let actor = Member {
            swarm_id: selected.grant.swarm_id,
            member_id: selected.grant.member_id,
            member_key: selected.grant.member_key,
            issuer_key: self.issuer_key.clone(),
            profile_id: selected.profile_id,
            lease_id: selected.lease_id,
        };
        Ok(Audit {
            actor,
            intervals,
            pending,
            unscoped,
            excluded,
            changing,
            fully_scoped,
            rows: revision,
        })
    }
}
