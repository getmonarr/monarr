//! The authority signs a private snapshot. The wallet binds its own
//! independently counted ledger to that exact snapshot. This report has
//! no payment, delegation or spending function.
use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WalletTotals {
    awards: u64,
    issued_mbp: i64,
    reversed_mbp: i64,
    restored_mbp: i64,
    net_mbp: i64,
}

impl WalletTotals {
    fn count(rows: &[RevisionRow]) -> Result<(Self, i64)> {
        let mut total = Self {
            awards: rows.len().try_into().map_err(|_| HELD)?,
            issued_mbp: 0,
            reversed_mbp: 0,
            restored_mbp: 0,
            net_mbp: 0,
        };
        let mut entries = 0_i64;
        for row in rows {
            if row.amount < 0 || (row.restore.is_some() && row.reverse.is_none()) {
                return Err(HELD);
            }
            for (exists, sum) in [
                (true, &mut total.issued_mbp),
                (row.reverse.is_some(), &mut total.reversed_mbp),
                (row.restore.is_some(), &mut total.restored_mbp),
            ] {
                if exists && row.amount > 0 {
                    entries = entries.checked_add(1).ok_or(HELD)?;
                    *sum = sum.checked_add(row.amount).ok_or(HELD)?;
                }
            }
        }
        total.net_mbp = total.issued_mbp - total.reversed_mbp + total.restored_mbp;
        Ok((total, entries))
    }

    fn check_wallet(db: &Connection, member: &Member, rows: &[RevisionRow]) -> Result<Self> {
        let (total, expected) = Self::count(rows)?;
        // check_ledger already matched every expected leg. Count the
        // reverse direction too. Two stray entries can cancel in the sum.
        let (entries, net): (i64, i64) = db
            .query_row(
                "SELECT count(*),coalesce(sum(l.delta_mbp),0)
                 FROM swarm_ledger_legs l LEFT JOIN swarm_ledger_tx t ON l.tx_id=t.tx_id
                 WHERE l.account_id=?1 AND (l.tx_id GLOB 'rescue:*' OR t.idem_key GLOB 'rescue:*'
                    OR t.kind IN ('rescue_supplement_v1','rescue_correction_v1'))",
                [format!("USER:{}", member.member_id)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| DB)?;
        if entries != expected || net != total.net_mbp {
            return Err(HELD);
        }
        Ok(total)
    }
}

fn challenge(card: &ServiceCard) -> Result<String> {
    let bytes = serde_json::to_vec(card).map_err(|_| HELD)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn message(hash: &str, totals: &WalletTotals) -> Result<Vec<u8>> {
    canonical(&("monarr.mycelium.wallet-audit.v1", hash, totals))
}

/// Constructed only after checking the signed progress card, every local
/// rescue entry and current authorization in the same wallet snapshot.
pub struct WalletAudit {
    profile: String,
    valid: std::ops::Range<i64>,
    card_sha256: String,
    totals: WalletTotals,
}

impl WalletAudit {
    pub fn totals(&self) -> &WalletTotals {
        &self.totals
    }

    pub fn sign(&self, signer: &SwarmSigningKey) -> Result<WalletReport> {
        if signer.public_key_b64() != self.profile || !self.valid.contains(&Utc::now().timestamp())
        {
            return Err(HELD);
        }
        Ok(WalletReport {
            card_sha256: self.card_sha256.clone(),
            signature: signer.sign_b64(&message(&self.card_sha256, &self.totals)?),
            totals: self.totals.clone(),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalletReport {
    card_sha256: String,
    totals: WalletTotals,
    signature: String,
}

impl WalletReport {
    pub fn card_sha256(&self) -> Result<&str> {
        if !valid_hex(&self.card_sha256, 64) {
            return Err(HELD);
        }
        Ok(&self.card_sha256)
    }
}

impl SwarmModule {
    pub async fn audit_rescue_wallet(
        &self,
        member: Member,
        trust: Trust,
        policy: Policy,
        card: ServiceCard,
        access: impl SettlementAccess,
    ) -> Result<WalletAudit> {
        self.with_progress_snapshot(
            member,
            trust,
            policy,
            card,
            access,
            |tx, member, rows, card| {
                Ok(WalletAudit {
                    profile: member.profile_id.clone(),
                    valid: card.body.view.as_of..card.body.view.valid_until,
                    card_sha256: challenge(&card)?,
                    totals: WalletTotals::check_wallet(tx, member, rows)?,
                })
            },
        )
        .await
    }
}

impl Trust {
    /// Compare a signed wallet report to the authority's current journal.
    /// Even restoring the previous net amount creates a new revision.
    pub fn verify_wallet(
        &self,
        db: &mut Connection,
        id: &str,
        policy: &Policy,
        card: &ServiceCard,
        report: &WalletReport,
    ) -> Result<WalletTotals> {
        if report.card_sha256()? != challenge(card)? {
            return Err(HELD);
        }
        let audit = self.audit_service(db, id, Utc::now().timestamp())?;
        if !audit.fully_scoped
            || audit.pending != 0
            || audit.changing
            || !audit.rows.iter().any(|row| row.id == id)
            || revision(&audit.rows)? != card.body.revision
        {
            return Err(HELD);
        }
        let (actual, _) = WalletTotals::count(&audit.rows)?;
        if report.totals != actual {
            return Err(HELD);
        }
        verify(
            &audit.actor.profile_id,
            &message(&report.card_sha256, &actual)?,
            &report.signature,
        )?;
        card.verify_for(&audit.actor, self, policy, Utc::now().timestamp())?;
        Ok(actual)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posting(amount: i64, reverse: bool, restore: bool) -> RevisionRow {
        RevisionRow {
            id: "a".into(),
            claim: "c".into(),
            amount,
            reverse: reverse.then(|| "r".into()),
            restore: restore.then(|| "s".into()),
        }
    }

    #[test]
    fn counts_zero_credit_and_corrected_intervals_and_rejects_overflow() {
        let (total, entries) = WalletTotals::count(&[
            posting(0, true, true),
            posting(10, true, true),
            posting(20, true, false),
            posting(30, false, false),
        ])
        .unwrap();
        assert_eq!(entries, 6);
        assert_eq!(
            total,
            WalletTotals {
                awards: 4,
                issued_mbp: 60,
                reversed_mbp: 30,
                restored_mbp: 10,
                net_mbp: 40
            }
        );
        assert!(WalletTotals::count(&[posting(0, false, true)]).is_err());
        assert!(WalletTotals::count(&[posting(-1, true, false)]).is_err());
        assert!(
            WalletTotals::count(&[posting(i64::MAX, true, false), posting(1, false, false)])
                .is_err()
        );
    }

    #[test]
    fn two_unattributed_rescue_legs_cannot_cancel_one_another() {
        let db = Connection::open_in_memory().unwrap();
        let m = Member {
            swarm_id: "s".into(),
            member_id: "m".into(),
            issuer_key: "i".into(),
            member_key: String::new(),
            profile_id: String::new(),
            lease_id: String::new(),
        };
        db.execute_batch("
            CREATE TABLE swarm_ledger_tx(tx_id,idem_key,kind,ref_id);
            CREATE TABLE swarm_ledger_legs(tx_id,leg_idx,account_id,delta_mbp);
            INSERT INTO swarm_ledger_tx VALUES('rescue:v1:a','rescue:v1:a','rescue_supplement_v1','c');
            INSERT INTO swarm_ledger_legs VALUES ('rescue:v1:a',0,'SYS:TREASURY_MINT',-7),('rescue:v1:a',1,'USER:m',7),
            ('other',0,'USER:m',20), ('rescue:v1:b',1,'USER:other',22);
        ").unwrap();
        let rows = [posting(7, false, false)];
        let read = || WalletTotals::check_wallet(&db, &m, &rows);
        assert_eq!(read().unwrap().net_mbp, 7);
        db.execute_batch("
            INSERT INTO swarm_ledger_legs VALUES ('rescue:v1:unknown',1,'USER:m',50),('rescue:reverse:v1:unknown',0,'USER:m',-50);").unwrap();
        check_ledger(&db, &m.member_id, &rows[0]).unwrap();
        assert!(read().is_err());
    }

    #[test]
    fn only_the_original_wallet_can_sign_for_a_current_snapshot() {
        let signer = SwarmSigningKey::generate().unwrap();
        let now = Utc::now().timestamp();
        let mut snapshot = WalletAudit {
            profile: signer.public_key_b64(),
            valid: now..now + 180,
            card_sha256: "aa".repeat(32),
            totals: WalletTotals::count(&[posting(7, false, false)]).unwrap().0,
        };
        assert!(snapshot
            .sign(&SwarmSigningKey::generate().unwrap())
            .is_err());
        let report = snapshot.sign(&signer).unwrap();
        let check = |snapshot: &WalletAudit| {
            verify(
                &snapshot.profile,
                &message(&snapshot.card_sha256, &snapshot.totals).unwrap(),
                &report.signature,
            )
        };
        check(&snapshot).unwrap();
        snapshot.totals.net_mbp += 1;
        assert!(check(&snapshot).is_err());
        snapshot.totals.net_mbp -= 1;
        snapshot.card_sha256 = "bb".repeat(32);
        assert!(check(&snapshot).is_err());
        snapshot.valid = now - 60..now;
        assert!(snapshot.sign(&signer).is_err());
    }
}
