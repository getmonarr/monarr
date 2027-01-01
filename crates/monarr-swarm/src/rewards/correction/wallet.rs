//! Append-only corrections to a posted service award. The original signed
//! interval, daily issuance and witness challenges remain consumed forever.
use super::*;

mod ledger;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS swarm_rescue_wallet_corrections_v1(
 award_id TEXT NOT NULL REFERENCES swarm_rescue_issued_v1(id),
 action TEXT NOT NULL CHECK(action IN ('reverse','restore')),
 digest TEXT NOT NULL UNIQUE,
 document TEXT NOT NULL,
 ledger_id TEXT UNIQUE REFERENCES swarm_ledger_tx(tx_id),
 PRIMARY KEY(award_id,action)) STRICT;";

fn link(reversal: &Order, restore: &Order) -> Result<()> {
    if restore.prior() != Some(digest(reversal)?.as_str())
        || restore.decided_at() < reversal.decided_at()
        || restore.review.decision.reference == reversal.review.decision.reference
        || restore.review.ack != reversal.review.ack
        || restore.authority() != reversal.authority()
    {
        return Err(HELD);
    }
    Ok(())
}

fn read_step(
    db: &Connection,
    c: &Claim,
    m: &Member,
    action: Action,
    initialized: bool,
) -> Result<Option<Order>> {
    let a = &c.award;
    let id = ledger::id(&a.id, action);
    let row = if initialized {
        db.query_row(
            "SELECT digest,CASE WHEN length(CAST(document AS BLOB))<=98304 THEN document END,
             ledger_id FROM swarm_rescue_wallet_corrections_v1 WHERE award_id=?1 AND action=?2",
            params![a.id, action.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| DB)?
    } else {
        None
    };
    let Some((hash, document, ledger_id)) = row else {
        ledger::absent(db, &id)?;
        return Ok(None);
    };
    let order: Order = serde_json::from_str(&document).map_err(|_| HELD)?;
    if order.action() != action
        || digest(&order)? != hash
        || ledger_id.as_deref() != (a.authorized_mbp > 0).then_some(id.as_str())
    {
        return Err(HELD);
    }
    // Both signatures and the original signed claim bind the historical key.
    // A later policy rotation need not invalidate proof of a past posting.
    order.verify(c, &m.issuer_key, order.authority())?;
    ledger::audit(db, c, &order, &hash)?;
    Ok(Some(order))
}

struct History {
    reverse: Option<Order>,
    restore: Option<Order>,
}

impl History {
    fn read(db: &Connection, c: &Claim, m: &Member) -> Result<Self> {
        let initialized = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='swarm_rescue_wallet_corrections_v1')",
            [], |r| r.get::<_, bool>(0),
        ).map_err(|_| DB)?;
        let reverse = read_step(db, c, m, Action::Reverse, initialized)?;
        let restore = read_step(db, c, m, Action::Restore, initialized)?;
        if let Some(next) = &restore {
            link(reverse.as_ref().ok_or(HELD)?, next)?;
        }
        Ok(Self { reverse, restore })
    }

    fn replay(&self, order: &Order) -> Result<bool> {
        let prior = match order.action() {
            Action::Reverse if self.restore.is_some() => return Err(HELD),
            Action::Reverse => &self.reverse,
            Action::Restore => {
                link(self.reverse.as_ref().ok_or(HELD)?, order)?;
                &self.restore
            }
        };
        match prior {
            Some(original) if digest(original)? == digest(order)? => Ok(true),
            Some(_) => Err(HELD),
            None => Ok(false),
        }
    }
}

/// Read-only gate shared by claim replay and delivery acknowledgments.
/// No correction table is required for pre-upgrade wallets.
pub(in crate::rewards) fn current_posting(db: &Connection, c: &Claim, m: &Member) -> Result<()> {
    let history = History::read(db, c, m)?;
    if history.restore.is_some() {
        // Never allow a missing original to be minted again over a restore.
        delivery::check_wallet(db, c, &m.issuer_key)?;
    } else if history.reverse.is_some() {
        return Err(HELD);
    }
    Ok(())
}

// The release itself may have been withdrawn after the award. Check live
// membership and decision authorities independently of catalog eligibility.
pub(in crate::rewards) fn active(db: &Connection, m: &Member, p: &PolicyTerms) -> Result<()> {
    if p.issuer_key != m.issuer_key {
        return Err(HELD);
    }
    active_authority(db, m, &p.authority_key)
}

fn active_authority(db: &Connection, m: &Member, authority: &str) -> Result<()> {
    let (cert, roster): (String, String) = db.query_row(
        "SELECT s.member_cert_json,
          (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1)
         FROM swarm_identity i JOIN swarm_controls s USING(singleton)
         JOIN swarm_standing_leases l ON l.member_id=i.member_id
         JOIN swarm_rescue_sessions_v1 a ON a.lease_id=l.lease_id AND a.token_hash=l.raw_token
         JOIN swarm_tree_edges e ON e.member_id=i.member_id
         WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3 AND l.lease_id=?4
         AND a.actor_hash=?8 AND a.retired_at IS NULL AND a.successor IS NULL
         AND a.started BETWEEN unixepoch(l.issued_at) AND unixepoch()
         AND s.cryo=0 AND l.revoked_at IS NULL AND l.standing='ACTIVE' AND e.standing='ACTIVE'
         AND unixepoch(l.issued_at)<=unixepoch() AND unixepoch(l.expires_at)>unixepoch()
         AND NOT EXISTS (SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN
           (?2,?3,?4,?5,?6,?7,i.cluster_supernode_id,i.sponsor_cert_id))",
        params![m.swarm_id,m.member_id,m.member_key,m.lease_id,m.profile_id,m.issuer_key,authority,
            m.reward_actor_digest()?],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).map_err(|_| HELD)?;
    let cert: SwarmMemberCert = serde_json::from_str(&cert).map_err(|_| HELD)?;
    let roster: Vec<SwarmSupernodeCert> = serde_json::from_str(&roster).map_err(|_| HELD)?;
    let now = Utc::now();
    if cert.cert_id.to_string() != m.member_id
        || cert.member_ed25519_pubkey_b64 != m.member_key
        || cert.expires_at <= now
        || cert.verify(&m.swarm_id, &roster, now).is_err()
    {
        return Err(HELD);
    }
    let mut ids = BTreeSet::new();
    for key in [m.issuer_key.as_str(), authority] {
        let sn = roster
            .iter()
            .find(|sn| sn.ed25519_pubkey_b64 == key)
            .ok_or(HELD)?;
        if !ids.insert(sn.cert_id)
            || sn.validate(now).is_err()
            || sn.expires_at <= now
            || sn.issued_at > now
            || sn.cert_id == cert.cluster_anchor_cert_id
            || sn.cert_id == cert.parent_id
        {
            return Err(HELD);
        }
    }
    for id in ids.iter().chain(&cert.lineage_path) {
        if db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id=?1)",
                [id.to_string()],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|_| DB)?
        {
            return Err(HELD);
        }
    }
    Ok(())
}

fn apply(
    db: &mut Connection,
    m: &Member,
    policy: &Policy,
    c: &Claim,
    order: &Order,
    post: bool,
    access: impl SettlementAccess,
) -> Result<Adjustment> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB)?;
    order.verify(c, &m.issuer_key, &policy.terms.authority_key)?;
    delivery::check_wallet(&tx, c, &m.issuer_key)?;
    let replayed = History::read(&tx, c, m)?.replay(order)?;
    let shortfall = if replayed {
        0
    } else {
        ledger::shortfall(&tx, c, order.action())?
    };
    let write = post && !replayed && shortfall == 0;
    if write {
        tx.execute_batch(SCHEMA).map_err(|_| DB)?;
        let hash = digest(order)?;
        let id = ledger::append(&tx, c, order, &hash)?;
        tx.execute(
            "INSERT INTO swarm_rescue_wallet_corrections_v1(award_id,action,digest,document,ledger_id)
             VALUES(?1,?2,?3,?4,?5)",
            params![c.award.id,order.action().as_str(),hash,serde_json::to_string(order).map_err(|_|HELD)?,id],
        ).map_err(|_| DB)?;
        delivery::check_wallet(&tx, c, &m.issuer_key)?;
        if !History::read(&tx, c, m)?.replay(order)? {
            return Err(HELD);
        }
    }
    let receipt = Adjustment::new(order, write || replayed, replayed, shortfall)?;
    access.with_session(m, || {
        active(&tx, m, &policy.terms)?;
        policy.verify(m, post, Utc::now().timestamp())?;
        if write {
            tx.commit().map_err(|_| DB)?;
        }
        Ok(receipt)
    })
}

fn check_actor(m: &Member, c: &Claim) -> Result<()> {
    let a = &c.award;
    if !valid_hex(&a.id, 32)
        || m.profile_id != a.profile_id
        || m.swarm_id != a.grant.swarm_id
        || m.member_id != a.grant.member_id
        || m.member_key != a.grant.member_key
    {
        return Err(HELD);
    }
    Ok(())
}

fn recorded(db: &mut Connection, m: &Member, c: &Claim, action: Action) -> Result<Adjustment> {
    let tx = db.transaction().map_err(|_| DB)?;
    delivery::check_wallet(&tx, c, &m.issuer_key)?;
    let history = History::read(&tx, c, m)?;
    // A restoration supersedes a reversal. Never sign a stale debit
    // receipt for a wallet which already returned the points.
    let order = history.restore.or(history.reverse).ok_or(HELD)?;
    if order.action() != action {
        return Err(HELD);
    }
    active_authority(&tx, m, order.authority())?;
    Adjustment::new(&order, true, true, 0)
}

impl SwarmModule {
    /// Recover a confirmation after the wallet committed but delivery failed.
    /// The wallet supplies the exact countersigned order and its original
    /// authority. No posting permission, mutation or new order is involved.
    /// As with rescue_posting, the caller must sign under its captured session.
    pub async fn rescue_correction_posting(
        &self,
        m: Member,
        c: Claim,
        action: Action,
    ) -> Result<Adjustment> {
        check_actor(&m, &c)?;
        let db = self
            .state
            .read()
            .await
            .as_ref()
            .map(|s| s.swarm_db.clone())
            .ok_or(DB)?;
        db.call_conn(move |conn| Ok(recorded(conn, &m, &c, action)))
            .await
            .map_err(|_| DB)?
    }

    /// Apply or preview one countersigned correction to an existing award.
    /// A shortfall moves no points. Only a new explicit request can retry.
    pub async fn correct_rescue(
        &self,
        m: Member,
        policy: Policy,
        c: Claim,
        order: Order,
        post: bool,
        access: impl SettlementAccess,
    ) -> Result<Adjustment> {
        check_actor(&m, &c)?;
        policy.verify(&m, post, Utc::now().timestamp())?;
        let db = self
            .state
            .read()
            .await
            .as_ref()
            .map(|s| s.swarm_db.clone())
            .ok_or(DB)?;
        db.call_conn(move |conn| Ok(apply(conn, &m, &policy, &c, &order, post, access)))
            .await
            .map_err(|_| DB)?
    }
}
