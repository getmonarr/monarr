//! Independent, append-only allocation history. Original reservations,
//! funding commitments, acknowledgments, pricing carry and limits stay intact.
//! Each posting has at most four ordered events, all signed.
use super::*;

const EVENTS: &str = "CREATE TABLE IF NOT EXISTS rescue_correction_log_v1(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL REFERENCES swarm_ledger_tx(tx_id),
    step INTEGER NOT NULL CHECK(step BETWEEN 1 AND 4),
    document TEXT NOT NULL CHECK(length(CAST(document AS BLOB)) BETWEEN 1 AND 16384),
    UNIQUE(id,step))";

fn exists(db: &Connection) -> Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='rescue_correction_log_v1' AND type='table')",[],|r|r.get(0)).map_err(|_|DB)
}

/// The complete signed history is checked separately per affected award.
/// Missing links or sequence gaps are a hold, never a cleared disposition.
pub(in crate::rewards) fn audit_structure(db: &Connection) -> Result<()> {
    if !exists(db)? {
        return Ok(());
    }
    let clean:bool=db.query_row("SELECT
        NOT EXISTS(SELECT 1 FROM rescue_correction_log_v1 e LEFT JOIN rescue_delivery_v1 a ON e.id=a.id
          WHERE a.id IS NULL OR e.seq<1 OR e.step NOT BETWEEN 1 AND 4)
        AND (SELECT count(*) FROM rescue_correction_log_v1) =
            (SELECT coalesce(max(seq),0) FROM rescue_correction_log_v1)
        AND (SELECT count(*) FROM rescue_correction_log_v1) =
            (SELECT seq FROM sqlite_sequence WHERE name='rescue_correction_log_v1')",
            [],|r|r.get(0)).map_err(|_|HELD)?;
    if !clean {
        return Err(HELD);
    }
    Ok(())
}

#[derive(Default, Debug, Serialize)]
pub struct Totals {
    pub ordered_count: u64,
    pub confirmed_count: u64,
    pub excluded_count: u64,
    pub held_mbp: i64,
    pub returned_mbp: i64,
}

#[derive(Default)]
pub(in crate::rewards) struct History {
    reverse: Option<Order>,
    recovered: Option<Confirmation>,
    restore: Option<Order>,
    returned: Option<Confirmation>,
}

impl History {
    pub(in crate::rewards) fn in_flight(&self) -> bool {
        self.reverse.is_some() != self.recovered.is_some()
            || self.restore.is_some() != self.returned.is_some()
    }

    pub(in crate::rewards) fn order_digests(&self) -> Result<(Option<String>, Option<String>)> {
        Ok((
            self.reverse.as_ref().map(digest).transpose()?,
            self.restore.as_ref().map(digest).transpose()?,
        ))
    }

    pub(in crate::rewards) fn excluded(&self) -> bool {
        self.reverse.is_some() && self.returned.is_none()
    }
    pub(in crate::rewards) fn count(&self, totals: &mut Option<Totals>) -> Result<()> {
        if self.reverse.is_none() {
            return Ok(());
        }
        let report = totals.get_or_insert_with(Default::default);
        report.ordered_count += 1 + u64::from(self.restore.is_some());
        report.confirmed_count +=
            u64::from(self.recovered.is_some()) + u64::from(self.returned.is_some());
        report.excluded_count += u64::from(self.excluded());
        if let Some(ack) = &self.returned {
            report.returned_mbp = report
                .returned_mbp
                .checked_add(ack.amount_mbp)
                .ok_or(HELD)?;
        } else if let Some(ack) = &self.recovered {
            report.held_mbp = report.held_mbp.checked_add(ack.amount_mbp).ok_or(HELD)?;
        }
        Ok(())
    }
    fn order(&self, action: Action) -> Option<&Order> {
        match action {
            Action::Reverse => self.reverse.as_ref(),
            Action::Restore => self.restore.as_ref(),
        }
    }
    fn confirmation(&self, action: Action) -> Option<&Confirmation> {
        match action {
            Action::Reverse => self.recovered.as_ref(),
            Action::Restore => self.returned.as_ref(),
        }
    }
}

fn lock(db: &mut Connection, execute: bool) -> Result<rusqlite::Transaction<'_>> {
    db.transaction_with_behavior(if execute {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    })
    .map_err(|_| DB)
}

fn append(db: &Connection, id: &str, step: i64, document: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string(document).map_err(|_| INVALID)?;
    db.execute_batch(EVENTS).map_err(|_| DB)?;
    if db
        .execute(
            "INSERT INTO rescue_correction_log_v1(id,step,document) VALUES(?1,?2,?3)",
            params![id, step, text],
        )
        .map_err(|_| DB)?
        != 1
    {
        return Err(HELD);
    }
    audit_structure(db)
}

impl Trust {
    pub(in crate::rewards) fn correction_history(
        &self,
        db: &Connection,
        c: &Claim,
    ) -> Result<History> {
        let mut h = History::default();
        if !exists(db)? {
            return Ok(h);
        }
        let id = &c.award.id;
        let mut stmt=db.prepare("SELECT step, CASE WHEN length(CAST(document AS BLOB)) BETWEEN 1 AND 16384 THEN document END
            FROM rescue_correction_log_v1 WHERE id=?1 ORDER BY seq").map_err(|_|DB)?;
        let rows = stmt
            .query_map([id], |r| {
                Ok((r.get::<_, usize>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|_| DB)?;
        for (i, row) in rows.enumerate() {
            let (step, text) = row.map_err(|_| HELD)?;
            if step != i + 1 || step > 4 {
                return Err(HELD);
            }
            let action = if step <= 2 {
                Action::Reverse
            } else {
                Action::Restore
            };
            if step % 2 == 1 {
                let order: Order = serde_json::from_str(&text).map_err(|_| HELD)?;
                let ack = delivery::recorded(db, id)?.ok_or(HELD)?;
                order.verify(c, &self.issuer_key, &self.authority_key)?;
                self.verify_correction_review(
                    c,
                    &ack,
                    &order.review.decision,
                    h.reverse.as_ref(),
                    &order.review,
                )?;
                if order.action() != action {
                    return Err(HELD);
                }
                if step == 1 {
                    h.reverse = Some(order);
                } else {
                    h.restore = Some(order);
                }
            } else {
                let response: Confirmation = serde_json::from_str(&text).map_err(|_| HELD)?;
                response.verify(h.order(action).ok_or(HELD)?)?;
                if step == 2 {
                    h.recovered = Some(response);
                } else {
                    h.returned = Some(response);
                }
            }
        }
        Ok(h)
    }

    fn correction_target(
        &self,
        tx: &rusqlite::Transaction<'_>,
        id: &str,
    ) -> Result<(Claim, History)> {
        if !valid_hex(id, 32) {
            return Err(INVALID);
        }
        self.check_scope(tx)?;
        let claim = delivery::reserved(tx, self, id)?;
        self.audit_day(tx, claim.award.opening.observation.at / DAY)?;
        let history = self.correction_history(tx, &claim)?;
        Ok((claim, history))
    }

    /// Confirm only a previously acknowledged award. The original authority
    /// signs exactly what the independent reviewer signed. An appeal cannot
    /// authorize a second payment when the wallet never confirmed a debit.
    pub fn order_correction(
        &self,
        db: &mut Connection,
        review: &Review,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<(bool, Option<Order>)> {
        if signer.is_some_and(|s| s.public_key_b64() != self.authority_key) {
            return Err(HELD);
        }
        let d = &review.decision;
        let tx = lock(db, signer.is_some())?;
        let (claim, h) = self.correction_target(&tx, &d.id)?;
        let ack = delivery::recorded(&tx, &d.id)?.ok_or(HELD)?;
        let (step, previous) = match d.action {
            Action::Reverse if h.restore.is_none() => (1, None),
            Action::Restore if h.recovered.is_some() => (3, h.reverse.as_ref()),
            _ => return Err(HELD),
        };
        self.verify_correction_review(&claim, &ack, d, previous, review)?;
        if let Some(prior) = h.order(d.action) {
            if &prior.review != review {
                return Err(HELD);
            }
            return Ok((true, signer.map(|_| prior.clone())));
        }
        let Some(key) = signer else {
            return Ok((false, None));
        };
        let order = Order {
            review: review.clone(),
            signature: key.sign_b64(&Order::message(review)?),
        };
        append(&tx, &d.id, step, &order)?;
        if self.correction_history(&tx, &claim)?.order(d.action) != Some(&order) {
            return Err(HELD);
        }
        tx.commit().map_err(|_| DB)?;
        Ok((false, Some(order)))
    }

    /// Confirm a completed correction. A receipt can relay only the exact
    /// wallet outcome. The authority never signs on the member's behalf.
    pub fn reconcile_correction(
        &self,
        db: &mut Connection,
        ack: &Confirmation,
        execute: bool,
    ) -> Result<bool> {
        let tx = lock(db, execute)?;
        let (claim, h) = self.correction_target(&tx, &ack.id)?;
        ack.verify(h.order(ack.action).ok_or(HELD)?)?;
        if let Some(previous) = h.confirmation(ack.action) {
            return if previous == ack { Ok(true) } else { Err(HELD) };
        }
        if execute {
            let step = match ack.action {
                Action::Reverse => 2,
                Action::Restore => 4,
            };
            append(&tx, &ack.id, step, ack)?;
            if self
                .correction_history(&tx, &claim)?
                .confirmation(ack.action)
                != Some(ack)
            {
                return Err(HELD);
            }
            tx.commit().map_err(|_| DB)?;
        }
        Ok(false)
    }
}
