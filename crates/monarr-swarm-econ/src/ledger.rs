//! Closed-account double-entry `mBP` ledger with checked `i64` arithmetic,
//! `UNIQUE(idem_key)` idempotency, non-negative user/escrow wallets, and
//! automatic 50% `EPOCH_MINT` garnishment of unpaid clawback debt.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{EconError, MemberId, MBP_PER_BP};

/// Annual Mastery Free-Year burn (`150,000 BP = 150_000_000 mBP`).
pub const VOUCHER_BURN_MBP: i64 = 150_000 * MBP_PER_BP;

/// Request dispute bond (`250 BP`).
pub const DISPUTE_BOND_MBP: i64 = 250 * MBP_PER_BP;

/// Dispute rejected payout to fulfiller (`150 BP`; `100 BP` burned).
pub const DISPUTE_REJECTED_FILLER_MBP: i64 = 150 * MBP_PER_BP;

/// Dispute rejected burn (`100 BP`).
pub const DISPUTE_REJECTED_BURN_MBP: i64 = 100 * MBP_PER_BP;

/// Verified snatcher flag bond (`100 BP`).
pub const FLAG_BOND_MBP: i64 = 100 * MBP_PER_BP;

/// Uploader Defect Fee for `HonestDefect` (`200 BP`: `150 BP` Patrol + `50 BP` burn).
pub const DEFECT_FEE_MBP: i64 = 200 * MBP_PER_BP;

/// Target Patrol reward funded by Uploader fee / clawback (`150 BP`).
pub const PATROL_REWARD_MBP: i64 = 150 * MBP_PER_BP;

/// Treasury Security Patrol reward for `Malware` (`300 BP`).
pub const MALWARE_PATROL_MBP: i64 = 300 * MBP_PER_BP;

/// Standard request protocol burn rate (`5% = 500 bps`).
pub const REQUEST_BURN_BPS: i64 = 500;

/// Closed ledger account taxonomy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AccountId {
    TreasuryMint,
    BurnSink,
    ClawbackSink,
    User(MemberId),
    EscrowReq(String),
    EscrowDispute(String),
    EscrowFlag(String),
}

impl AccountId {
    pub fn user(id: impl Into<MemberId>) -> Self {
        Self::User(id.into())
    }

    pub fn is_user(&self) -> bool {
        matches!(self, Self::User(_))
    }

    pub fn is_escrow(&self) -> bool {
        matches!(
            self,
            Self::EscrowReq(_) | Self::EscrowDispute(_) | Self::EscrowFlag(_)
        )
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TreasuryMint => f.write_str("SYS:TREASURY_MINT"),
            Self::BurnSink => f.write_str("SYS:BURN_SINK"),
            Self::ClawbackSink => f.write_str("SYS:CLAWBACK_SINK"),
            Self::User(id) => write!(f, "USER:{id}"),
            Self::EscrowReq(id) => write!(f, "ESCROW:REQ:{id}"),
            Self::EscrowDispute(id) => write!(f, "ESCROW:DISPUTE:{id}"),
            Self::EscrowFlag(id) => write!(f, "ESCROW:FLAG:{id}"),
        }
    }
}

/// Complete double-entry transaction taxonomy (18 variants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TxKind {
    EpochMint,
    RewardMint,
    ReqLock,
    ReqSettle,
    ReqExpire90d,
    ReqCancel,
    DisputeLock,
    DisputeUpheld,
    DisputeRejected,
    FlagLock,
    FlagUpheldDefect,
    FlagUpheldFraud,
    FlagUpheldMalware,
    FlagSelfRetract,
    FlagRejected,
    SinkBurn,
    VoucherBurn,
    FraudClawback,
}

/// Single signed leg in a balanced ledger transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerLeg {
    pub account: AccountId,
    pub delta_mbp: i64,
}

/// Immutable balanced ledger transaction entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerTx {
    pub idem_key: String,
    pub kind: TxKind,
    pub ts_secs: i64,
    pub legs: Vec<LedgerLeg>,
}

/// Commit outcome returned by [`Ledger::commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    Applied,
    Duplicate,
}

/// Deterministic in-memory double-entry `mBP` ledger matching SQLite `swarm_ledger_tx`
/// + `swarm_ledger_legs` conservation invariants.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ledger {
    balances: BTreeMap<AccountId, i64>,
    unpaid_clawback_debt_mbp: BTreeMap<MemberId, i64>,
    seen_idem_keys: BTreeSet<String>,
    journal: Vec<LedgerTx>,
}

impl Ledger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn balance(&self, account: &AccountId) -> i64 {
        self.balances.get(account).copied().unwrap_or(0)
    }

    pub fn user_balance(&self, member: &MemberId) -> i64 {
        self.balance(&AccountId::User(member.clone()))
    }

    pub fn unpaid_debt(&self, member: &MemberId) -> i64 {
        self.unpaid_clawback_debt_mbp
            .get(member)
            .copied()
            .unwrap_or(0)
    }

    pub fn journal(&self) -> &[LedgerTx] {
        &self.journal
    }

    pub fn tx_count(&self) -> usize {
        self.journal.len()
    }

    pub fn balances(&self) -> &BTreeMap<AccountId, i64> {
        &self.balances
    }

    /// Commits a balanced transaction atomically after verifying all invariants:
    /// - non-empty `idem_key`; duplicate returns `CommitOutcome::Duplicate` with `0` delta
    /// - `legs.len() >= 2`
    /// - checked `i64` `SUM(delta_mbp) == 0`
    /// - `USER:* >= 0` and `ESCROW:* >= 0`
    pub fn commit(&mut self, tx: LedgerTx) -> Result<CommitOutcome, EconError> {
        if tx.idem_key.is_empty() {
            return Err(EconError::EmptyIdempotencyKey);
        }
        if self.seen_idem_keys.contains(&tx.idem_key) {
            return Ok(CommitOutcome::Duplicate);
        }
        if tx.legs.len() < 2 {
            return Err(EconError::InsufficientLegs(tx.legs.len()));
        }

        let mut sum: i64 = 0;
        let mut staged: BTreeMap<AccountId, i64> = BTreeMap::new();
        for leg in &tx.legs {
            sum = sum
                .checked_add(leg.delta_mbp)
                .ok_or(EconError::ArithmeticOverflow("ledger tx sum"))?;
            let current = staged
                .get(&leg.account)
                .copied()
                .unwrap_or_else(|| self.balance(&leg.account));
            let next = current
                .checked_add(leg.delta_mbp)
                .ok_or(EconError::ArithmeticOverflow("account balance"))?;
            staged.insert(leg.account.clone(), next);
        }
        if sum != 0 {
            return Err(EconError::UnbalancedTransaction(sum));
        }
        for (acct, next) in &staged {
            if acct.is_user() && *next < 0 {
                let avail = self.balance(acct);
                let needed = avail.checked_sub(*next).unwrap_or(i64::MAX);
                return Err(EconError::InsufficientBalance {
                    account: acct.to_string(),
                    needed_mbp: needed,
                    available_mbp: avail,
                });
            }
            if acct.is_escrow() && *next < 0 {
                return Err(EconError::NegativeEscrow(acct.to_string()));
            }
        }

        for (acct, next) in staged {
            self.balances.insert(acct, next);
        }
        self.seen_idem_keys.insert(tx.idem_key.clone());
        self.journal.push(tx);
        Ok(CommitOutcome::Applied)
    }

    /// Verifies closed-system global conservation (`SUM(all accounts) == 0`) and non-negativity.
    pub fn verify_global_conservation(&self) -> Result<(), EconError> {
        let mut total: i64 = 0;
        for (acct, &bal) in &self.balances {
            if acct.is_user() && bal < 0 {
                return Err(EconError::InsufficientBalance {
                    account: acct.to_string(),
                    needed_mbp: 0,
                    available_mbp: bal,
                });
            }
            if acct.is_escrow() && bal < 0 {
                return Err(EconError::NegativeEscrow(acct.to_string()));
            }
            total = total
                .checked_add(bal)
                .ok_or(EconError::ArithmeticOverflow("global sum"))?;
        }
        if total != 0 {
            return Err(EconError::UnbalancedTransaction(total));
        }
        Ok(())
    }

    /// Mints hourly/epoch PoS BP, automatically garnishing `50%` toward any
    /// `unpaid_clawback_debt_mbp` owed by `member`.
    pub fn commit_epoch_mint(
        &mut self,
        epoch: &str,
        member: &MemberId,
        infohash: &str,
        amount_mbp: i64,
        ts_secs: i64,
    ) -> Result<(CommitOutcome, i64), EconError> {
        if amount_mbp <= 0 {
            return Err(EconError::InvalidAmount("epoch mint must be > 0"));
        }
        let idem_key = format!("mint:{epoch}:{member}:{infohash}");
        if self.seen_idem_keys.contains(&idem_key) {
            return Ok((CommitOutcome::Duplicate, 0));
        }
        let debt = self.unpaid_debt(member);
        let garnish = debt.min(amount_mbp / 2);
        let net_user = amount_mbp
            .checked_sub(garnish)
            .ok_or(EconError::ArithmeticOverflow("epoch mint garnish"))?;

        let mut legs = vec![LedgerLeg {
            account: AccountId::TreasuryMint,
            delta_mbp: -amount_mbp,
        }];
        if net_user > 0 {
            legs.push(LedgerLeg {
                account: AccountId::User(member.clone()),
                delta_mbp: net_user,
            });
        }
        if garnish > 0 {
            legs.push(LedgerLeg {
                account: AccountId::ClawbackSink,
                delta_mbp: garnish,
            });
        }

        let outcome = self.commit(LedgerTx {
            idem_key,
            kind: TxKind::EpochMint,
            ts_secs,
            legs,
        })?;
        if outcome == CommitOutcome::Applied && garnish > 0 {
            self.reduce_debt(member, garnish);
        }
        Ok((outcome, garnish))
    }

    /// Mints a protocol reward (Upload, Rescue, Pioneer, Mentor, Shepherd, Streak, Arbitrator).
    pub fn commit_reward_mint(
        &mut self,
        kind_tag: &str,
        ref_id: &str,
        member: &MemberId,
        amount_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        if amount_mbp <= 0 {
            return Err(EconError::InvalidAmount("reward mint must be > 0"));
        }
        let tx = LedgerTx {
            idem_key: format!("rew:{kind_tag}:{ref_id}:{member}"),
            kind: TxKind::RewardMint,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::TreasuryMint,
                    delta_mbp: -amount_mbp,
                },
                LedgerLeg {
                    account: AccountId::User(member.clone()),
                    delta_mbp: amount_mbp,
                },
            ],
        };
        self.commit(tx)
    }

    /// Locks a requester/co-funder pledge into `ESCROW:REQ:{req_id}`.
    pub fn commit_req_lock(
        &mut self,
        req_id: &str,
        member: &MemberId,
        pledge_seq: u32,
        amount_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        if amount_mbp <= 0 {
            return Err(EconError::InvalidAmount("request pledge must be > 0"));
        }
        let tx = LedgerTx {
            idem_key: format!("reqlock:{req_id}:{member}:{pledge_seq}"),
            kind: TxKind::ReqLock,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::User(member.clone()),
                    delta_mbp: -amount_mbp,
                },
                LedgerLeg {
                    account: AccountId::EscrowReq(req_id.to_owned()),
                    delta_mbp: amount_mbp,
                },
            ],
        };
        self.commit(tx)
    }

    /// Settles a request escrow to `fulfiller`.
    /// `0%` fee applies **strictly** to pledges where `is_vanguard_at_pledge == true`;
    /// all other pledges burn `5%`.
    pub fn commit_req_settle(
        &mut self,
        req_id: &str,
        fulfiller: &MemberId,
        pledges: &[(MemberId, i64, bool)],
        ts_secs: i64,
    ) -> Result<(CommitOutcome, i64, i64), EconError> {
        let mut total: i64 = 0;
        let mut burn: i64 = 0;
        for &(_, amount, is_vanguard) in pledges {
            if amount <= 0 {
                return Err(EconError::InvalidAmount("pledge share must be > 0"));
            }
            total = total
                .checked_add(amount)
                .ok_or(EconError::ArithmeticOverflow("req settle total"))?;
            if !is_vanguard {
                let fee = amount
                    .checked_mul(REQUEST_BURN_BPS)
                    .ok_or(EconError::ArithmeticOverflow("req settle fee"))?
                    / 10_000;
                burn = burn
                    .checked_add(fee)
                    .ok_or(EconError::ArithmeticOverflow("req settle burn"))?;
            }
        }
        if total <= 0 {
            return Err(EconError::InvalidAmount("empty request escrow"));
        }
        let payout = total
            .checked_sub(burn)
            .ok_or(EconError::ArithmeticOverflow("req settle payout"))?;
        let mut legs = vec![
            LedgerLeg {
                account: AccountId::EscrowReq(req_id.to_owned()),
                delta_mbp: -total,
            },
            LedgerLeg {
                account: AccountId::User(fulfiller.clone()),
                delta_mbp: payout,
            },
        ];
        if burn > 0 {
            legs.push(LedgerLeg {
                account: AccountId::BurnSink,
                delta_mbp: burn,
            });
        }
        let outcome = self.commit(LedgerTx {
            idem_key: format!("reqset:{req_id}"),
            kind: TxKind::ReqSettle,
            ts_secs,
            legs,
        })?;
        Ok((outcome, payout, burn))
    }

    /// Expires an unfilled request after `90d` with `0%` burn.
    pub fn commit_req_expire_90d(
        &mut self,
        req_id: &str,
        refunds: &[(MemberId, i64)],
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        let mut total: i64 = 0;
        let mut legs = Vec::with_capacity(refunds.len() + 1);
        for (member, amount) in refunds {
            if *amount <= 0 {
                return Err(EconError::InvalidAmount("refund share must be > 0"));
            }
            total = total
                .checked_add(*amount)
                .ok_or(EconError::ArithmeticOverflow("req expire total"))?;
            legs.push(LedgerLeg {
                account: AccountId::User(member.clone()),
                delta_mbp: *amount,
            });
        }
        legs.insert(
            0,
            LedgerLeg {
                account: AccountId::EscrowReq(req_id.to_owned()),
                delta_mbp: -total,
            },
        );
        self.commit(LedgerTx {
            idem_key: format!("reqexp:{req_id}"),
            kind: TxKind::ReqExpire90d,
            ts_secs,
            legs,
        })
    }

    /// Cancels an open request: `95%` refunded, `5%` burned.
    pub fn commit_req_cancel(
        &mut self,
        req_id: &str,
        contributions: &[(MemberId, i64)],
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        let mut total: i64 = 0;
        let mut total_burn: i64 = 0;
        let mut legs = Vec::with_capacity(contributions.len() + 2);
        for (member, amount) in contributions {
            if *amount <= 0 {
                return Err(EconError::InvalidAmount("cancel contribution must be > 0"));
            }
            let burn = amount
                .checked_mul(REQUEST_BURN_BPS)
                .ok_or(EconError::ArithmeticOverflow("req cancel fee"))?
                / 10_000;
            let refund = amount
                .checked_sub(burn)
                .ok_or(EconError::ArithmeticOverflow("req cancel refund"))?;
            total = total
                .checked_add(*amount)
                .ok_or(EconError::ArithmeticOverflow("req cancel total"))?;
            total_burn = total_burn
                .checked_add(burn)
                .ok_or(EconError::ArithmeticOverflow("req cancel burn"))?;
            if refund > 0 {
                legs.push(LedgerLeg {
                    account: AccountId::User(member.clone()),
                    delta_mbp: refund,
                });
            }
        }
        if total_burn > 0 {
            legs.push(LedgerLeg {
                account: AccountId::BurnSink,
                delta_mbp: total_burn,
            });
        }
        legs.insert(
            0,
            LedgerLeg {
                account: AccountId::EscrowReq(req_id.to_owned()),
                delta_mbp: -total,
            },
        );
        self.commit(LedgerTx {
            idem_key: format!("reqcan:{req_id}"),
            kind: TxKind::ReqCancel,
            ts_secs,
            legs,
        })
    }

    pub fn commit_dispute_lock(
        &mut self,
        disp_id: &str,
        disputer: &MemberId,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        self.commit(LedgerTx {
            idem_key: format!("displock:{disp_id}"),
            kind: TxKind::DisputeLock,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::User(disputer.clone()),
                    delta_mbp: -DISPUTE_BOND_MBP,
                },
                LedgerLeg {
                    account: AccountId::EscrowDispute(disp_id.to_owned()),
                    delta_mbp: DISPUTE_BOND_MBP,
                },
            ],
        })
    }

    pub fn commit_dispute_upheld(
        &mut self,
        disp_id: &str,
        disputer: &MemberId,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        self.commit(LedgerTx {
            idem_key: format!("dispwin:{disp_id}"),
            kind: TxKind::DisputeUpheld,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::EscrowDispute(disp_id.to_owned()),
                    delta_mbp: -DISPUTE_BOND_MBP,
                },
                LedgerLeg {
                    account: AccountId::User(disputer.clone()),
                    delta_mbp: DISPUTE_BOND_MBP,
                },
            ],
        })
    }

    pub fn commit_dispute_rejected(
        &mut self,
        disp_id: &str,
        fulfiller: &MemberId,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        self.commit(LedgerTx {
            idem_key: format!("displose:{disp_id}"),
            kind: TxKind::DisputeRejected,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::EscrowDispute(disp_id.to_owned()),
                    delta_mbp: -DISPUTE_BOND_MBP,
                },
                LedgerLeg {
                    account: AccountId::User(fulfiller.clone()),
                    delta_mbp: DISPUTE_REJECTED_FILLER_MBP,
                },
                LedgerLeg {
                    account: AccountId::BurnSink,
                    delta_mbp: DISPUTE_REJECTED_BURN_MBP,
                },
            ],
        })
    }

    pub fn commit_flag_lock(
        &mut self,
        flag_id: &str,
        flagger: &MemberId,
        bond_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        if bond_mbp <= 0 {
            return Err(EconError::InvalidAmount("flag lock bond must be > 0"));
        }
        self.commit(LedgerTx {
            idem_key: format!("flaglock:{flag_id}"),
            kind: TxKind::FlagLock,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::User(flagger.clone()),
                    delta_mbp: -bond_mbp,
                },
                LedgerLeg {
                    account: AccountId::EscrowFlag(flag_id.to_owned()),
                    delta_mbp: bond_mbp,
                },
            ],
        })
    }

    /// `HonestDefect` (C4 anti-collusion locked): refunds `bond_mbp` and charges
    /// uploader a `200 BP` Defect Fee funding `75%` Patrol (`+150 BP` when funded,
    /// clamped to `max_patrol_mbp`) and routing the remainder (at least `50 BP` when
    /// funded) to `SYS:BURN_SINK`. Zero BP minted -> net pair EV `<= -50 BP`.
    /// Returns `(outcome, patrol_paid_mbp, defect_shortfall_mbp)`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_flag_upheld_defect(
        &mut self,
        flag_id: &str,
        flagger: &MemberId,
        uploader: &MemberId,
        bond_mbp: i64,
        max_patrol_mbp: i64,
        ts_secs: i64,
    ) -> Result<(CommitOutcome, i64, i64), EconError> {
        let idem_key = format!("flagdef:{flag_id}");
        if self.seen_idem_keys.contains(&idem_key) {
            return Ok((CommitOutcome::Duplicate, 0, 0));
        }

        let uploader_bal = self.user_balance(uploader).max(0);
        let paid = uploader_bal.min(DEFECT_FEE_MBP);
        let shortfall = DEFECT_FEE_MBP - paid;
        let patrol_paid = ((paid * 3) / 4).min(max_patrol_mbp.max(0));
        let burn_paid = paid - patrol_paid;

        let mut legs = Vec::new();
        if bond_mbp > 0 {
            legs.push(LedgerLeg {
                account: AccountId::EscrowFlag(flag_id.to_owned()),
                delta_mbp: -bond_mbp,
            });
            legs.push(LedgerLeg {
                account: AccountId::User(flagger.clone()),
                delta_mbp: bond_mbp,
            });
        }
        if paid > 0 {
            legs.push(LedgerLeg {
                account: AccountId::User(uploader.clone()),
                delta_mbp: -paid,
            });
            if patrol_paid > 0 {
                legs.push(LedgerLeg {
                    account: AccountId::User(flagger.clone()),
                    delta_mbp: patrol_paid,
                });
            }
            if burn_paid > 0 {
                legs.push(LedgerLeg {
                    account: AccountId::BurnSink,
                    delta_mbp: burn_paid,
                });
            }
        }
        if legs.is_empty() {
            // 0-bond Sentinel+ and 0-balance uploader: record shortfall debt with no empty tx.
            if shortfall > 0 {
                self.add_debt(uploader, shortfall);
            }
            self.seen_idem_keys.insert(idem_key);
            return Ok((CommitOutcome::Applied, 0, shortfall));
        }

        let outcome = self.commit(LedgerTx {
            idem_key,
            kind: TxKind::FlagUpheldDefect,
            ts_secs,
            legs,
        })?;
        if outcome == CommitOutcome::Applied && shortfall > 0 {
            self.add_debt(uploader, shortfall);
        }
        Ok((outcome, patrol_paid, shortfall))
    }

    /// `DeceptiveFraud`: bond refund + clawback `max(200 BP, release_bp_mbp)`
    /// funding up to `min(150 BP, max_patrol_mbp)` Patrol + remainder to `SYS:CLAWBACK_SINK` (`0` BP minted).
    /// Returns `(outcome, patrol_paid_mbp, clawback_shortfall_mbp)`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_flag_upheld_fraud(
        &mut self,
        flag_id: &str,
        flagger: &MemberId,
        uploader: &MemberId,
        bond_mbp: i64,
        release_bp_mbp: i64,
        max_patrol_mbp: i64,
        ts_secs: i64,
    ) -> Result<(CommitOutcome, i64, i64), EconError> {
        let idem_key = format!("flagfraud:{flag_id}");
        if self.seen_idem_keys.contains(&idem_key) {
            return Ok((CommitOutcome::Duplicate, 0, 0));
        }

        let target = DEFECT_FEE_MBP.max(release_bp_mbp.max(0));
        let uploader_bal = self.user_balance(uploader).max(0);
        let paid = uploader_bal.min(target);
        let shortfall = target - paid;
        let patrol_paid = paid.min(PATROL_REWARD_MBP).min(max_patrol_mbp.max(0));
        let sink_paid = paid - patrol_paid;

        let mut legs = Vec::new();
        if bond_mbp > 0 {
            legs.push(LedgerLeg {
                account: AccountId::EscrowFlag(flag_id.to_owned()),
                delta_mbp: -bond_mbp,
            });
            legs.push(LedgerLeg {
                account: AccountId::User(flagger.clone()),
                delta_mbp: bond_mbp,
            });
        }
        if paid > 0 {
            legs.push(LedgerLeg {
                account: AccountId::User(uploader.clone()),
                delta_mbp: -paid,
            });
            if patrol_paid > 0 {
                legs.push(LedgerLeg {
                    account: AccountId::User(flagger.clone()),
                    delta_mbp: patrol_paid,
                });
            }
            if sink_paid > 0 {
                legs.push(LedgerLeg {
                    account: AccountId::ClawbackSink,
                    delta_mbp: sink_paid,
                });
            }
        }
        if legs.is_empty() {
            if shortfall > 0 {
                self.add_debt(uploader, shortfall);
            }
            self.seen_idem_keys.insert(idem_key);
            return Ok((CommitOutcome::Applied, 0, shortfall));
        }

        let outcome = self.commit(LedgerTx {
            idem_key,
            kind: TxKind::FlagUpheldFraud,
            ts_secs,
            legs,
        })?;
        if outcome == CommitOutcome::Applied && shortfall > 0 {
            self.add_debt(uploader, shortfall);
        }
        Ok((outcome, patrol_paid, shortfall))
    }

    /// `Malware`: refunds bond + mints `+300 BP` Treasury Security Patrol reward.
    pub fn commit_flag_upheld_malware(
        &mut self,
        flag_id: &str,
        flagger: &MemberId,
        bond_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        let mut legs = vec![
            LedgerLeg {
                account: AccountId::TreasuryMint,
                delta_mbp: -MALWARE_PATROL_MBP,
            },
            LedgerLeg {
                account: AccountId::User(flagger.clone()),
                delta_mbp: MALWARE_PATROL_MBP,
            },
        ];
        if bond_mbp > 0 {
            legs.push(LedgerLeg {
                account: AccountId::EscrowFlag(flag_id.to_owned()),
                delta_mbp: -bond_mbp,
            });
            legs.push(LedgerLeg {
                account: AccountId::User(flagger.clone()),
                delta_mbp: bond_mbp,
            });
        }
        self.commit(LedgerTx {
            idem_key: format!("flagmal:{flag_id}"),
            kind: TxKind::FlagUpheldMalware,
            ts_secs,
            legs,
        })
    }

    /// `SelfRetract`: refunds open flag bond with `0 BP` Patrol reward.
    pub fn commit_flag_self_retract(
        &mut self,
        flag_id: &str,
        flagger: &MemberId,
        bond_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        if bond_mbp <= 0 {
            return Ok(CommitOutcome::Applied);
        }
        self.commit(LedgerTx {
            idem_key: format!("flagretract:{flag_id}"),
            kind: TxKind::FlagSelfRetract,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::EscrowFlag(flag_id.to_owned()),
                    delta_mbp: -bond_mbp,
                },
                LedgerLeg {
                    account: AccountId::User(flagger.clone()),
                    delta_mbp: bond_mbp,
                },
            ],
        })
    }

    /// `FlagRejected`: forfeits bond `50/50` to Uploader and Burn sink.
    pub fn commit_flag_rejected(
        &mut self,
        flag_id: &str,
        uploader: &MemberId,
        bond_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        if bond_mbp <= 0 {
            return Ok(CommitOutcome::Applied);
        }
        let to_uploader = bond_mbp / 2;
        let to_burn = bond_mbp - to_uploader;
        let mut legs = vec![LedgerLeg {
            account: AccountId::EscrowFlag(flag_id.to_owned()),
            delta_mbp: -bond_mbp,
        }];
        if to_uploader > 0 {
            legs.push(LedgerLeg {
                account: AccountId::User(uploader.clone()),
                delta_mbp: to_uploader,
            });
        }
        if to_burn > 0 {
            legs.push(LedgerLeg {
                account: AccountId::BurnSink,
                delta_mbp: to_burn,
            });
        }
        self.commit(LedgerTx {
            idem_key: format!("flaglose:{flag_id}"),
            kind: TxKind::FlagRejected,
            ts_secs,
            legs,
        })
    }

    /// Burns BP into `SYS:BURN_SINK` (Buffer Pass, Slot Boost, Extra Freeze, Reactor Core, Flair).
    pub fn commit_sink_burn(
        &mut self,
        kind_tag: &str,
        ref_id: &str,
        member: &MemberId,
        amount_mbp: i64,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        if amount_mbp <= 0 {
            return Err(EconError::InvalidAmount("sink burn must be > 0"));
        }
        self.commit(LedgerTx {
            idem_key: format!("burn:{kind_tag}:{ref_id}"),
            kind: TxKind::SinkBurn,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::User(member.clone()),
                    delta_mbp: -amount_mbp,
                },
                LedgerLeg {
                    account: AccountId::BurnSink,
                    delta_mbp: amount_mbp,
                },
            ],
        })
    }

    /// Burns `150,000 BP` for an Earned Free-Year Mastery voucher attestation.
    pub fn commit_voucher_burn(
        &mut self,
        member: &MemberId,
        year_epoch: &str,
        ts_secs: i64,
    ) -> Result<CommitOutcome, EconError> {
        self.commit(LedgerTx {
            idem_key: format!("vouch:{member}:{year_epoch}"),
            kind: TxKind::VoucherBurn,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::User(member.clone()),
                    delta_mbp: -VOUCHER_BURN_MBP,
                },
                LedgerLeg {
                    account: AccountId::BurnSink,
                    delta_mbp: VOUCHER_BURN_MBP,
                },
            ],
        })
    }

    /// Claws back up to `amount_mbp` from `member`, spilling any shortfall into
    /// `unpaid_clawback_debt_mbp` (garnished at `50%` on future `EPOCH_MINT`).
    /// Returns `(outcome, collected_mbp, shortfall_mbp)`.
    pub fn commit_fraud_clawback(
        &mut self,
        case_id: &str,
        member: &MemberId,
        amount_mbp: i64,
        ts_secs: i64,
    ) -> Result<(CommitOutcome, i64, i64), EconError> {
        if amount_mbp <= 0 {
            return Err(EconError::InvalidAmount("clawback amount must be > 0"));
        }
        let idem_key = format!("claw:{case_id}:{member}");
        if self.seen_idem_keys.contains(&idem_key) {
            return Ok((CommitOutcome::Duplicate, 0, 0));
        }

        let available = self.user_balance(member).max(0);
        let collected = available.min(amount_mbp);
        let shortfall = amount_mbp - collected;

        if collected == 0 {
            self.add_debt(member, shortfall);
            self.seen_idem_keys.insert(idem_key);
            return Ok((CommitOutcome::Applied, 0, shortfall));
        }

        let outcome = self.commit(LedgerTx {
            idem_key,
            kind: TxKind::FraudClawback,
            ts_secs,
            legs: vec![
                LedgerLeg {
                    account: AccountId::User(member.clone()),
                    delta_mbp: -collected,
                },
                LedgerLeg {
                    account: AccountId::ClawbackSink,
                    delta_mbp: collected,
                },
            ],
        })?;
        if outcome == CommitOutcome::Applied && shortfall > 0 {
            self.add_debt(member, shortfall);
        }
        Ok((outcome, collected, shortfall))
    }

    fn add_debt(&mut self, member: &MemberId, shortfall: i64) {
        if shortfall <= 0 {
            return;
        }
        let entry = self
            .unpaid_clawback_debt_mbp
            .entry(member.clone())
            .or_insert(0);
        *entry = entry.saturating_add(shortfall);
    }

    fn reduce_debt(&mut self, member: &MemberId, amount: i64) {
        if let Some(entry) = self.unpaid_clawback_debt_mbp.get_mut(member) {
            *entry = entry.saturating_sub(amount);
            if *entry == 0 {
                self.unpaid_clawback_debt_mbp.remove(member);
            }
        }
    }
}
