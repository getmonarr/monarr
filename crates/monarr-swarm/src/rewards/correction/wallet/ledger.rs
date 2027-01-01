//! A correction moves previously issued value to/from the existing clawback
//! sink. Never reopen the original treasury mint or issue a second grant.
use super::*;

const SINK: &str = "SYS:CLAWBACK_SINK";

pub(super) fn id(award_id: &str, action: Action) -> String {
    format!("rescue:{}:v1:{award_id}", action.as_str())
}

fn balance(db: &Connection, account: &str) -> Result<i64> {
    let n: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(delta_mbp),0) FROM swarm_ledger_legs WHERE account_id=?1",
            [account],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if n < 0 {
        return Err(HELD);
    }
    Ok(n)
}

pub(super) fn shortfall(db: &Connection, c: &Claim, action: Action) -> Result<i64> {
    let amount = c.award.authorized_mbp;
    if amount == 0 {
        return Ok(0);
    }
    let wallet = balance(db, &format!("USER:{}", c.award.grant.member_id))?;
    let sink = balance(db, SINK)?;
    match action {
        Action::Reverse => {
            sink.checked_add(amount).ok_or(HELD)?;
            Ok((amount - wallet).max(0))
        }
        Action::Restore => {
            wallet.checked_add(amount).ok_or(HELD)?;
            if sink < amount {
                return Err(HELD);
            }
            Ok(0)
        }
    }
}

fn signatures(order: &Order) -> Result<String> {
    serde_json::to_string(&[&order.signature, &order.review.signature]).map_err(|_| HELD)
}

fn delta(c: &Claim, order: &Order) -> i64 {
    match order.action() {
        Action::Reverse => -c.award.authorized_mbp,
        Action::Restore => c.award.authorized_mbp,
    }
}

pub(super) fn append(
    db: &Connection,
    c: &Claim,
    order: &Order,
    hash: &str,
) -> Result<Option<String>> {
    let amount = delta(c, order);
    if amount == 0 {
        return Ok(None);
    }
    let id = id(&c.award.id, order.action());
    db.execute(
        "INSERT INTO swarm_ledger_tx(tx_id,idem_key,epoch_day,kind,ref_id,quorum_sigs_json,created_at)
         VALUES(?1,?1,?2,'rescue_correction_v1',?3,?4,?5)",
        params![id, order.decided_at()/DAY, hash, signatures(order)?,
            Utc::now().to_rfc3339_opts(SecondsFormat::Secs,true)],
    ).map_err(|_| DB)?;
    db.execute(
        "INSERT INTO swarm_ledger_legs(tx_id,leg_idx,account_id,delta_mbp)
         VALUES(?1,0,?2,?3),(?1,1,?4,-?3)",
        params![
            id,
            format!("USER:{}", c.award.grant.member_id),
            amount,
            SINK
        ],
    )
    .map_err(|_| DB)?;
    Ok(Some(id))
}

pub(super) fn absent(db: &Connection, id: &str) -> Result<()> {
    let orphan: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx WHERE tx_id=?1 OR idem_key=?1)
         OR EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1)",
            [id],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if orphan {
        return Err(HELD);
    }
    Ok(())
}

pub(super) fn audit(db: &Connection, c: &Claim, order: &Order, hash: &str) -> Result<()> {
    let id = id(&c.award.id, order.action());
    let amount = delta(c, order);
    if amount == 0 {
        return absent(db, &id);
    }
    let exact: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx WHERE tx_id=?1 AND idem_key=?1
          AND kind='rescue_correction_v1' AND epoch_day=?2 AND ref_id=?3 AND quorum_sigs_json=?4)
          AND (SELECT COUNT(*) FROM swarm_ledger_legs WHERE tx_id=?1)=2
          AND EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1 AND leg_idx=0
           AND account_id=?5 AND delta_mbp=?6)
          AND EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1 AND leg_idx=1
           AND account_id=?7 AND delta_mbp=-?6)",
            params![
                id,
                order.decided_at() / DAY,
                hash,
                signatures(order)?,
                format!("USER:{}", c.award.grant.member_id),
                amount,
                SINK
            ],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if !exact {
        return Err(HELD);
    }
    Ok(())
}
