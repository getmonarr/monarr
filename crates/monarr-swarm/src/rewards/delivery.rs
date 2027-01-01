//! Acknowledgment of a local posting. A signed delivery report is neither
//! service evidence nor an instruction to spend, release or repay a budget.
use super::{allocation::Trust, *};

mod edition;
mod service;
pub use edition::EditionStatement;
use monarr_swarm_crypto::SwarmSigningKey;
pub use service::{
    Annual, Progress, Ribbon, ServiceCard, ServiceStatement, ServiceView, WalletAudit,
    WalletReport, WalletTotals,
};

const HELD: &str = "reward_reconciliation_held";
const ACKS: &str = "CREATE TABLE IF NOT EXISTS rescue_delivery_v1(
 id TEXT PRIMARY KEY NOT NULL REFERENCES swarm_ledger_tx(tx_id),
 report TEXT NOT NULL, received_at INTEGER NOT NULL)";

#[derive(Debug, Serialize)]
pub struct Posting {
    id: String,
    claim_digest: String,
    amount_mbp: i64,
    profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Acknowledgment {
    pub id: String,
    pub claim_digest: String,
    pub amount_mbp: i64,
    pub signature: String,
}

impl Posting {
    pub(super) fn new(c: &Claim) -> Result<Self> {
        Ok(Self {
            id: c.award.id.clone(),
            claim_digest: digest(c)?,
            amount_mbp: c.award.authorized_mbp,
            profile: c.award.profile_id.clone(),
        })
    }

    fn message(&self) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.rescue-delivery.v1", self))
    }

    pub fn acknowledge(&self, signer: &SwarmSigningKey) -> Result<Acknowledgment> {
        if signer.public_key_b64() != self.profile {
            return Err(HELD);
        }
        Ok(Acknowledgment {
            id: self.id.clone(),
            claim_digest: self.claim_digest.clone(),
            amount_mbp: self.amount_mbp,
            signature: signer.sign_b64(&self.message()?),
        })
    }

    pub(super) fn verify(&self, report: &Acknowledgment) -> Result<()> {
        if report.id != self.id
            || report.claim_digest != self.claim_digest
            || report.amount_mbp != self.amount_mbp
        {
            return Err(HELD);
        }
        verify(&self.profile, &self.message()?, &report.signature)
    }
}

/// Confirm the journal still has the exact interval and both observations.
/// This also protects idempotent retry after a partial journal restore.
pub(super) fn check_interval(
    db: &Connection,
    a: &Award,
    issuer: &str,
    expected: &str,
    ledger_id: Option<&str>,
) -> Result<()> {
    let g = &a.grant;
    let start = a.opening.observation.at;
    let ok: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_rescue_issued_v1
        WHERE id=?1 AND digest=?2 AND swarm=?3 AND member=?4 AND issuer=?5
         AND slot=?6 AND grant_hash=?7 AND edition=?8 AND generation=?9 AND root=?10
         AND ih=?11 AND subnet=?12 AND day=?13 AND qualified=?14 AND term_end=?15
         AND start=?16 AND finish=?17 AND amount=?18 AND ledger_id IS ?19)",
            params![
                a.id,
                expected,
                g.swarm_id,
                g.member_id,
                issuer,
                g.reservation_id,
                g.journal_key()?,
                g.edition_id,
                g.generation,
                g.pieces_root,
                g.info_hash_v1,
                g.subnet_tag,
                start / DAY,
                g.qualified_at,
                g.term_end,
                start,
                a.closing.observation.at,
                a.authorized_mbp,
                ledger_id
            ],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if !ok {
        return Err(HELD);
    }
    // Rebuild the carry for this slot at the original boundary, even
    // after more claims have settled. Do not trust a repeated price.
    let (seconds, paid): (i64, i64) = db
        .query_row(
            "SELECT coalesce(sum(finish-start),0),coalesce(sum(amount),0)
         FROM swarm_rescue_issued_v1 WHERE slot=?1 AND start<?2",
            params![g.reservation_id, start],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| DB)?;
    let rate = g.supplement_mbp_per_hour()?;
    checked_price(a, rate, seconds)?;
    if paid != cumulative_bonus_mbp(rate, seconds, g.bonus_limit_mbp)? {
        return Err(HELD);
    }
    coverage::check_record(db, g)?;
    for check in [&a.opening, &a.closing] {
        let present: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_rescue_checks_v1 WHERE challenge=?1 AND digest=?2)",
            params![check.observation.challenge_id, digest(check)?], |r|r.get(0)).map_err(|_| DB)?;
        if !present {
            return Err(HELD);
        }
    }
    Ok(())
}

pub(super) fn check_wallet(db: &Connection, c: &Claim, issuer: &str) -> Result<()> {
    let a = &c.award;
    let claim_digest = digest(c)?;
    let id = format!("rescue:v1:{}", a.id);
    let amount = a.authorized_mbp;
    check_interval(
        db,
        a,
        issuer,
        &claim_digest,
        (amount > 0).then_some(id.as_str()),
    )?;
    if amount == 0 {
        let found: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx WHERE tx_id=?1 OR idem_key=?1)
             OR EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1)",
                [&id],
                |r| r.get(0),
            )
            .map_err(|_| DB)?;
        return if found { Err(HELD) } else { Ok(()) };
    }
    if amount < 0 {
        return Err(HELD);
    }
    let sigs = serde_json::to_string(&[&c.signature, &a.opening.signature, &a.closing.signature])
        .map_err(|_| INVALID)?;
    let exact: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx WHERE tx_id=?1 AND idem_key=?1
          AND kind='rescue_supplement_v1' AND epoch_day=?2 AND ref_id=?3 AND quorum_sigs_json=?4)
          AND (SELECT COUNT(*) FROM swarm_ledger_legs WHERE tx_id=?1)=2
          AND EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1 AND leg_idx=0
           AND account_id='SYS:TREASURY_MINT' AND delta_mbp=-?5)
          AND EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1 AND leg_idx=1
           AND account_id=?6 AND delta_mbp=?5)",
            params![
                id,
                a.opening.observation.at / DAY,
                claim_digest,
                sigs,
                amount,
                format!("USER:{}", a.grant.member_id)
            ],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if !exact {
        return Err(HELD);
    }
    Ok(())
}

impl SwarmModule {
    /// Audit a prior posting against its original document, under a fresh
    /// reward session. Expiry of the award precludes new issuance, not audit.
    pub async fn rescue_posting(&self, m: Member, c: Claim) -> Result<Posting> {
        let db = self
            .state
            .read()
            .await
            .as_ref()
            .map(|s| s.swarm_db.clone())
            .ok_or(DB)?;
        let a = &c.award;
        if !valid_hex(&a.id, 32)
            || m.profile_id != a.profile_id
            || m.swarm_id != a.grant.swarm_id
            || m.member_id != a.grant.member_id
            || m.member_key != a.grant.member_key
        {
            return Err(HELD);
        }
        // A later login can acknowledge an existing posting without proving
        // the original service window again. It must still be this profile's
        // live reward session for the current lease and token.
        let actor = m.reward_actor_digest()?;
        db.call_conn(move |conn| {
            let tx = conn.transaction().map_err(|_|monarr_core::MonarrError::Database(DB.into()))?;
            let active = tx.query_row("SELECT EXISTS(SELECT 1 FROM swarm_identity i
                JOIN swarm_controls s USING(singleton)
                JOIN swarm_standing_leases l ON l.member_id=i.member_id
                JOIN swarm_rescue_sessions_v1 a ON a.lease_id=l.lease_id AND a.token_hash=l.raw_token
                JOIN swarm_tree_edges e ON e.member_id=i.member_id
                WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3 AND l.lease_id=?4
                 AND a.actor_hash=?7 AND a.retired_at IS NULL AND a.successor IS NULL
                 AND a.started BETWEEN unixepoch(l.issued_at) AND unixepoch()
                 AND s.cryo=0 AND l.revoked_at IS NULL AND l.standing='ACTIVE' AND e.standing='ACTIVE'
                 AND unixepoch(l.issued_at)<=unixepoch() AND unixepoch(l.expires_at)>unixepoch()
                 AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN
                    (?2,?3,?4,?5,?6,i.cluster_supernode_id,i.sponsor_cert_id)))",
                params![m.swarm_id,m.member_id,m.member_key,m.lease_id,m.issuer_key,m.profile_id,actor],
                |r|r.get::<_,bool>(0)).unwrap_or(false);
            if !active { return Ok(Err("reward_authority_held")); }
            Ok(check_wallet(&tx,&c,&m.issuer_key)
                .and_then(|_| correction::wallet::current_posting(&tx,&c,&m))
                .and_then(|_| Posting::new(&c)))
        }).await.map_err(|_|DB)?
    }
}

#[derive(Debug, Serialize, Default)]
pub struct Statement {
    pub utc_day: i64,
    pub reserved_count: u64,
    pub reserved_mbp: i64,
    pub acknowledged_count: u64,
    pub acknowledged_mbp: i64,
    pub pending_count: u64,
    pub pending_mbp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrections: Option<correction::Totals>,
}

pub(super) fn reserved(db: &Connection, trust: &Trust, id: &str) -> Result<Claim> {
    let (review,document):(String,String) = db.query_row(
        "SELECT review,claim FROM swarm_ledger_tx WHERE tx_id=?1 AND length(CAST(claim AS BLOB))<=98304",
        [id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|_|HELD)?;
    let claim: Claim = serde_json::from_str(&document).map_err(|_| HELD)?;
    let a = &claim.award;
    if a.id != id || a.grant.swarm_id != trust.swarm_id || a.authorized_mbp < 0 {
        return Err(HELD);
    }
    verify(&trust.authority_key, &a.signing_bytes()?, &claim.signature)?;
    check_interval(db, a, &trust.issuer_key, &review, Some(id))?;
    Ok(claim)
}

pub(super) fn recorded(db: &Connection, id: &str) -> Result<Option<Acknowledgment>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT report FROM rescue_delivery_v1 WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| DB)?;
    raw.map(|s| serde_json::from_str(&s).map_err(|_| HELD))
        .transpose()
}

impl Trust {
    /// No signer required. This only records the profile's response for
    /// an already committed claim. Unconfirmed funds remain fully reserved.
    pub fn reconcile(
        &self,
        db: &mut Connection,
        ack: &Acknowledgment,
        execute: bool,
    ) -> Result<bool> {
        if !valid_hex(&ack.id, 32) {
            return Err(INVALID);
        }
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| DB)?;
        self.check_scope(&tx)?;
        if self.funded_mbp.is_some() {
            self.audit_funding(&tx, Utc::now().timestamp())?;
        }
        let claim = reserved(&tx, self, &ack.id)?;
        Posting::new(&claim)?.verify(ack)?;
        correction::audit_structure(&tx)?;
        if self.correction_history(&tx, &claim)?.excluded() {
            return Err("reward_correction_held");
        }
        tx.execute_batch(ACKS).map_err(|_| DB)?;
        if let Some(previous) = recorded(&tx, &ack.id)? {
            if previous != *ack {
                return Err(HELD);
            }
            return Ok(true);
        }
        if execute {
            tx.execute(
                "INSERT INTO rescue_delivery_v1 VALUES(?1,?2,?3)",
                params![
                    ack.id,
                    serde_json::to_string(ack).map_err(|_| INVALID)?,
                    Utc::now().timestamp()
                ],
            )
            .map_err(|_| DB)?;
            if recorded(&tx, &ack.id)?.as_ref() != Some(ack) {
                return Err(HELD);
            }
            tx.commit().map_err(|_| DB)?;
        }
        Ok(false)
    }

    /// One consistent snapshot, including reservations without confirmation.
    /// No filenames, identity keys or recipient list in the operator summary.
    pub fn statement(&self, db: &mut Connection, day: i64) -> Result<Statement> {
        let tx = db.transaction().map_err(|_| DB)?;
        self.audit_day(&tx, day)
    }

    // Check cross-table links before trusting either a day or one actor's history.
    fn audit_links(&self, tx: &Connection) -> Result<bool> {
        self.check_scope(tx)?;
        let has_reports: bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='rescue_delivery_v1')",
            [],|r|r.get(0)).map_err(|_|DB)?;
        let has_orphans: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx AS t
            LEFT JOIN swarm_rescue_issued_v1 r ON r.ledger_id=t.tx_id WHERE r.id IS NULL)
            OR EXISTS(SELECT 1 FROM swarm_rescue_issued_v1 r
            LEFT JOIN swarm_ledger_tx t ON r.ledger_id=t.tx_id
            WHERE t.tx_id IS NULL OR r.ledger_id!=r.id OR r.day!=r.start/?1)",
                [DAY],
                |r| r.get(0),
            )
            .map_err(|_| DB)?;
        if has_orphans {
            return Err(HELD);
        }
        if has_reports
            && tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM rescue_delivery_v1 a
            LEFT JOIN swarm_ledger_tx t ON a.id=t.tx_id WHERE t.tx_id IS NULL)",
                    [],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|_| DB)?
        {
            return Err(HELD);
        }
        correction::audit_structure(tx)?;
        Ok(has_reports)
    }

    /// Check the same snapshot used for the next allocation. A missing row
    /// after a partial restore must never be treated as available budget.
    pub(super) fn audit_day(&self, tx: &rusqlite::Transaction<'_>, day: i64) -> Result<Statement> {
        let has_reports = self.audit_links(tx)?;
        if self.funded_mbp.is_some() {
            self.audit_funding(tx, Utc::now().timestamp())?;
        }
        let mut totals = Statement {
            utc_day: day,
            ..Default::default()
        };
        let mut stmt = tx
            .prepare("SELECT id FROM swarm_rescue_issued_v1 WHERE day=?1")
            .map_err(|_| DB)?;
        let ids = stmt
            .query_map([day], |r| r.get::<_, String>(0))
            .map_err(|_| DB)?;
        for row in ids {
            let id = row.map_err(|_| DB)?;
            let claim = reserved(tx, self, &id)?;
            let amount = claim.award.authorized_mbp;
            self.correction_history(tx, &claim)?
                .count(&mut totals.corrections)?;
            totals.reserved_count += 1;
            totals.reserved_mbp = totals.reserved_mbp.checked_add(amount).ok_or(HELD)?;
            if has_reports {
                if let Some(ack) = recorded(tx, &id)? {
                    Posting::new(&claim)?.verify(&ack)?;
                    totals.acknowledged_count += 1;
                    totals.acknowledged_mbp += amount;
                }
            }
        }
        if totals.reserved_mbp > self.daily_mbp {
            return Err(HELD);
        }
        totals.pending_count = totals.reserved_count - totals.acknowledged_count;
        totals.pending_mbp = totals.reserved_mbp - totals.acknowledged_mbp;
        Ok(totals)
    }
}
