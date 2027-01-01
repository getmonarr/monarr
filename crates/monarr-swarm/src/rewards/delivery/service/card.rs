//! An expiring, member-only view of the authority's audited service union.
//! An acknowledged correction changes the revision even when two opposite
//! adjustments cancel. The wallet rejects a card for either earlier state.
use super::*;

mod audit;
pub use audit::{WalletAudit, WalletReport, WalletTotals};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    actor: String,
    policy: String,
    trust: String,
    revision: String,
    view: ServiceView,
}

impl Body {
    fn message(&self) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.service-progress.v1", self))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCard {
    body: Body,
    signature: String,
}

fn revision(rows: &[RevisionRow]) -> Result<String> {
    if rows.is_empty() {
        return Err(HELD);
    }
    digest(&("monarr.mycelium.progress-wallet.v1", rows))
}

// A partial restore of the correction table must not bring an old positive
// card back to life while a debit still exists. Check all three transaction
// slots, including absent slots and zero-priced work, in one wallet snapshot.
fn check_ledger(db: &Connection, member: &str, row: &RevisionRow) -> Result<()> {
    if row.amount < 0 || (row.restore.is_some() && row.reverse.is_none()) {
        return Err(HELD);
    }
    let account = format!("USER:{member}");
    let mut check = db.prepare_cached(
        "SELECT CASE WHEN ?4=0 THEN
            NOT EXISTS(SELECT 1 FROM swarm_ledger_tx WHERE tx_id=?1 OR idem_key=?1)
            AND NOT EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1)
         ELSE
            EXISTS(SELECT 1 FROM swarm_ledger_tx WHERE tx_id=?1 AND idem_key=?1 AND kind=?2 AND ref_id=?3)
            AND (SELECT count(*) FROM swarm_ledger_legs WHERE tx_id=?1)=2
            AND EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1 AND leg_idx=0 AND account_id=?5 AND delta_mbp=?4)
            AND EXISTS(SELECT 1 FROM swarm_ledger_legs WHERE tx_id=?1 AND leg_idx=1 AND account_id=?6 AND delta_mbp=-?4)
         END"
    ).map_err(|_|DB)?;
    for (prefix, kind, hash, debit, left, right) in [
        (
            "rescue:v1:",
            "rescue_supplement_v1",
            Some(row.claim.as_str()),
            -row.amount,
            "SYS:TREASURY_MINT",
            account.as_str(),
        ),
        (
            "rescue:reverse:v1:",
            "rescue_correction_v1",
            row.reverse.as_deref(),
            -row.amount,
            account.as_str(),
            "SYS:CLAWBACK_SINK",
        ),
        (
            "rescue:restore:v1:",
            "rescue_correction_v1",
            row.restore.as_deref(),
            row.amount,
            account.as_str(),
            "SYS:CLAWBACK_SINK",
        ),
    ] {
        let amount = if hash.is_some() { debit } else { 0 };
        let matches: bool = check
            .query_row(
                params![
                    format!("{prefix}{}", row.id),
                    kind,
                    hash,
                    amount,
                    left,
                    right
                ],
                |r| r.get(0),
            )
            .map_err(|_| DB)?;
        if !matches {
            return Err(HELD);
        }
    }
    Ok(())
}

fn wallet_rows(db: &Connection, m: &Member) -> Result<Vec<RevisionRow>> {
    let corrected: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='swarm_rescue_wallet_corrections_v1')",
        [], |row| row.get(0),
    ).map_err(|_| DB)?;
    let sql = if corrected {
        "SELECT a.id,a.digest,a.amount,r.digest,s.digest,a.ledger_id,r.ledger_id,s.ledger_id
            FROM swarm_rescue_issued_v1 a
            LEFT JOIN swarm_rescue_wallet_corrections_v1 r ON r.award_id=a.id AND r.action='reverse'
            LEFT JOIN swarm_rescue_wallet_corrections_v1 s ON s.award_id=a.id AND s.action='restore'
            WHERE a.swarm=?1 AND a.member=?2 AND a.issuer=?3 ORDER BY a.id"
    } else {
        "SELECT id,digest,amount,NULL,NULL,ledger_id,NULL,NULL FROM swarm_rescue_issued_v1
            WHERE swarm=?1 AND member=?2 AND issuer=?3 ORDER BY id"
    };
    let mut stmt = db.prepare(sql).map_err(|_| DB)?;
    let mut records = stmt
        .query(params![m.swarm_id, m.member_id, m.issuer_key])
        .map_err(|_| DB)?;
    let mut rows = Vec::new();
    while let Some(r) = records.next().map_err(|_| DB)? {
        let row = RevisionRow {
            id: r.get(0).map_err(|_| DB)?,
            claim: r.get(1).map_err(|_| DB)?,
            amount: r.get(2).map_err(|_| DB)?,
            reverse: r.get(3).map_err(|_| DB)?,
            restore: r.get(4).map_err(|_| DB)?,
        };
        for (index, prefix, exists) in [
            (5, "rescue:v1:", true),
            (6, "rescue:reverse:v1:", row.reverse.is_some()),
            (7, "rescue:restore:v1:", row.restore.is_some()),
        ] {
            let expected = (exists && row.amount > 0).then(|| format!("{prefix}{}", row.id));
            if r.get::<_, Option<String>>(index).map_err(|_| DB)? != expected {
                return Err(HELD);
            }
        }
        check_ledger(db, &m.member_id, &row)?;
        rows.push(row);
    }
    Ok(rows)
}

fn scope(trust: &Trust, m: &Member, policy: &Policy, now: i64) -> Result<()> {
    trust.validate()?;
    policy.verify(m, false, now)?;
    if trust.funded_mbp.is_none()
        || trust.issuer_key != m.issuer_key
        || trust.swarm_id != m.swarm_id
        || trust.authority_key != policy.terms.authority_key
    {
        return Err(HELD);
    }
    Ok(())
}

impl Trust {
    /// A preview runs the same read-only audit without loading a signing key.
    /// No caller can supply counters, an identity, a time range or a revision.
    pub fn issue_progress(
        &self,
        db: &mut Connection,
        id: &str,
        policy: &Policy,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<Option<ServiceCard>> {
        let now = Utc::now().timestamp();
        let audit = self.audit_service(db, id, now)?;
        scope(self, &audit.actor, policy, now)?;
        if audit.changing || !audit.rows.iter().any(|row| row.id == id) {
            return Err(HELD);
        }
        let body = Body {
            actor: audit.actor.reward_actor_digest()?,
            policy: policy.terms.commitment()?,
            trust: digest(self)?,
            revision: revision(&audit.rows)?,
            view: ServiceView::build(
                audit.intervals,
                now,
                (now + DAY).min(policy.terms.expires_at),
            )?,
        };
        let Some(signer) = signer else {
            return Ok(None);
        };
        if signer.public_key_b64() != self.authority_key
            || Utc::now().timestamp() >= body.view.valid_until
        {
            return Err(HELD);
        }
        let signature = signer.sign_b64(&body.message()?);
        Ok(Some(ServiceCard { body, signature }))
    }
}

impl ServiceCard {
    fn verify_for(&self, member: &Member, trust: &Trust, policy: &Policy, now: i64) -> Result<()> {
        let b = &self.body;
        scope(trust, member, policy, now)?;
        if b.actor != member.reward_actor_digest()?
            || b.trust != digest(trust)?
            || b.policy != policy.terms.commitment()?
            || b.view.as_of < policy.terms.valid_from
            || b.view.as_of > now
            || b.view.valid_until <= now
            || b.view.valid_until > policy.terms.expires_at
            || b.view.valid_until - b.view.as_of > DAY
        {
            return Err(HELD);
        }
        verify(&trust.authority_key, &b.message()?, &self.signature)
    }
}

impl SwarmModule {
    /// Private control only. Keep the final session check on the wallet actor
    /// so a delayed request cannot outlive a logout or a lease transition.
    pub async fn private_progress(
        &self,
        member: Member,
        trust: Trust,
        policy: Policy,
        card: ServiceCard,
        access: impl SettlementAccess,
    ) -> Result<ServiceView> {
        self.with_progress_snapshot(member, trust, policy, card, access, |_, _, _, card| {
            Ok(card.body.view)
        })
        .await
    }

    async fn with_progress_snapshot<T: Send + 'static>(
        &self,
        member: Member,
        trust: Trust,
        policy: Policy,
        card: ServiceCard,
        access: impl SettlementAccess,
        inspect: impl FnOnce(&Connection, &Member, &[RevisionRow], ServiceCard) -> Result<T>
            + Send
            + 'static,
    ) -> Result<T> {
        let db = self
            .state
            .read()
            .await
            .as_ref()
            .map(|s| s.swarm_db.clone())
            .ok_or(DB)?;
        card.verify_for(&member, &trust, &policy, Utc::now().timestamp())?;
        db.call_conn(move |conn| {
            let read = || {
                let tx = conn.transaction().map_err(|_| DB)?;
                let rows = wallet_rows(&tx, &member)?;
                if revision(&rows)? != card.body.revision {
                    return Err(HELD);
                }
                correction::wallet::active(&tx, &member, &policy.terms)?;
                let window = card.body.view.as_of..card.body.view.valid_until;
                let result = inspect(&tx, &member, &rows, card)?;
                access.with_session(&member, || {
                    if !window.contains(&Utc::now().timestamp()) {
                        return Err(HELD);
                    }
                    Ok(result)
                })
            };
            Ok(read())
        })
        .await
        .map_err(|_| DB)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> SwarmSigningKey {
        SwarmSigningKey::generate().unwrap()
    }

    #[test]
    fn incomplete_restore_cannot_make_a_pre_reversal_card_current() {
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
            CREATE TABLE swarm_rescue_issued_v1(id,digest,amount,ledger_id,swarm,member,issuer);
            CREATE TABLE swarm_ledger_tx(tx_id,idem_key,kind,ref_id);
            CREATE TABLE swarm_ledger_legs(tx_id,leg_idx,account_id,delta_mbp);
            INSERT INTO swarm_rescue_issued_v1 VALUES('a','d',1,'rescue:v1:a','s','m','i'),('b','e',0,NULL,'s','m','i');
            INSERT INTO swarm_ledger_tx VALUES('rescue:v1:a','rescue:v1:a','rescue_supplement_v1','d');
            INSERT INTO swarm_ledger_legs VALUES('rescue:v1:a',0,'SYS:TREASURY_MINT',-1),('rescue:v1:a',1,'USER:m',1);").unwrap();
        let current = || wallet_rows(&db, &m).and_then(|rows| revision(&rows));
        let original = current().unwrap();
        db.execute_batch("
            INSERT INTO swarm_ledger_tx VALUES('rescue:reverse:v1:a','rescue:reverse:v1:a','rescue_correction_v1','r');
            INSERT INTO swarm_ledger_legs VALUES('rescue:reverse:v1:a',0,'USER:m',-1),('rescue:reverse:v1:a',1,'SYS:CLAWBACK_SINK',1);").unwrap();
        assert!(current().is_err());
        db.execute_batch(
            "CREATE TABLE swarm_rescue_wallet_corrections_v1(award_id,action,digest,ledger_id);",
        )
        .unwrap();
        assert!(current().is_err());
        db.execute_batch(
            "INSERT INTO swarm_rescue_wallet_corrections_v1 VALUES
            ('a','reverse','r','rescue:reverse:v1:a'), ('b','reverse','z',NULL);",
        )
        .unwrap();
        assert_ne!(original, current().unwrap());
        db.execute_batch("DELETE FROM swarm_ledger_legs WHERE account_id='SYS:CLAWBACK_SINK';")
            .unwrap();
        assert!(current().is_err());
    }

    #[test]
    fn scope_survives_lease_replacement_but_never_actor_or_policy_replacement() {
        let issuer = signer();
        let authority = signer();
        let mut m = Member {
            swarm_id: "ab".repeat(32),
            member_id: "one".into(),
            member_key: signer().public_key_b64(),
            profile_id: signer().public_key_b64(),
            issuer_key: issuer.public_key_b64(),
            lease_id: "old".into(),
        };
        let mut trust = Trust {
            swarm_id: m.swarm_id.clone(),
            issuer_key: m.issuer_key.clone(),
            authority_key: authority.public_key_b64(),
            daily_mbp: 500,
            require_assignments: true,
            require_bound_review: true,
            funded_mbp: Some(500),
            batch_only: true,
        };
        let now = 1_800_000_000;
        let terms = PolicyTerms {
            swarm_id: m.swarm_id.clone(),
            issuer_key: m.issuer_key.clone(),
            authority_key: trust.authority_key.clone(),
            witness_keys: vec![signer().public_key_b64(), signer().public_key_b64()],
            valid_from: now - 120,
            expires_at: now + 2 * DAY,
            posting_allowed: false,
            require_coverage: false,
            member_daily_mbp: 100,
            subnet_daily_mbp: 300,
            swarm_daily_mbp: 500,
        };
        let policy = Policy {
            signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        };
        let body = Body {
            actor: m.reward_actor_digest().unwrap(),
            policy: policy.terms.commitment().unwrap(),
            trust: digest(&trust).unwrap(),
            revision: "cd".repeat(32),
            view: ServiceView::build(vec![(now - 30, now)], now, now + DAY).unwrap(),
        };
        let mut card = ServiceCard {
            signature: authority.sign_b64(&body.message().unwrap()),
            body,
        };
        card.verify_for(&m, &trust, &policy, now).unwrap();
        m.lease_id = "replacement".into();
        card.verify_for(&m, &trust, &policy, now + DAY - 1).unwrap();
        for t in [now - 1, now + DAY] {
            assert!(card.verify_for(&m, &trust, &policy, t).is_err());
        }
        for other in [
            Member {
                member_id: "two".into(),
                ..m.clone()
            },
            Member {
                profile_id: signer().public_key_b64(),
                ..m.clone()
            },
            Member {
                member_key: signer().public_key_b64(),
                ..m.clone()
            },
            Member {
                issuer_key: signer().public_key_b64(),
                ..m.clone()
            },
            Member {
                swarm_id: "ef".repeat(32),
                ..m.clone()
            },
        ] {
            assert!(card.verify_for(&other, &trust, &policy, now).is_err());
        }
        trust.daily_mbp += 1;
        assert!(card.verify_for(&m, &trust, &policy, now).is_err());
        trust.daily_mbp -= 1;
        let mut replacement = policy.clone();
        replacement.terms.posting_allowed = true;
        replacement.signature = issuer.sign_b64(&replacement.terms.signing_bytes().unwrap());
        assert!(card.verify_for(&m, &trust, &replacement, now).is_err());
        card.body.view.valid_until -= 1;
        assert!(card.verify_for(&m, &trust, &policy, now).is_err());
    }
}
