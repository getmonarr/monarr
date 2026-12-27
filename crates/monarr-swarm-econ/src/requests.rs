//! Escrowed `SwarmRequest` state machine (`OPEN -> PENDING_HOLD -> SETTLED |
//! DISPUTED -> (PENDING_HOLD | REOPENED) | EXPIRED_90D | CANCELLED`) with per-pledge
//! Vanguard `0%` burn isolation, self-fill neutrality, and deterministic `2-of-3`
//! cross-subtree/cross-subnet arbitration.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::ledger::{CommitOutcome, Ledger, DISPUTE_BOND_MBP};
use crate::{EconError, MemberId, Rank, SubnetPrefix, MBP_PER_BP, SECS_PER_DAY, SECS_PER_HOUR};

/// Minimum initial request bounty (`1,000 BP`).
pub const MIN_REQUEST_MBP: i64 = 1_000 * MBP_PER_BP;

/// Minimum co-fund pledge (`250 BP`).
pub const MIN_COFUND_MBP: i64 = 250 * MBP_PER_BP;

/// Mandatory PoS hold duration (`72h`).
pub const REQUEST_HOLD_SECS: i64 = 72 * SECS_PER_HOUR;

/// Minimum PoS pass rate required across the `72h` Hold (`>= 95%`).
pub const REQUEST_POS_PASS_RATE_MIN: f64 = 0.95;

/// Request expiration window (`90d`, `0%` burn refund).
pub const REQUEST_EXPIRY_SECS: i64 = 90 * SECS_PER_DAY;

/// Arbitration SLA (`72h`); silent arbitrator replaced at `36h`.
pub const ARBITRATION_SLA_SECS: i64 = 72 * SECS_PER_HOUR;
pub const ARBITRATOR_REPLACE_SECS: i64 = 36 * SECS_PER_HOUR;

/// Majority-verdict arbitrator stipend (`50 BP`, capped `500 BP/wk`).
pub const ARBITRATOR_STIPEND_MBP: i64 = 50 * MBP_PER_BP;
pub const ARBITRATOR_WEEKLY_CAP_MBP: i64 = 500 * MBP_PER_BP;

/// Individual pledged share inside an escrowed request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPledge {
    pub contributor: MemberId,
    pub amount_mbp: i64,
    pub is_vanguard_at_pledge: bool,
    pub pledge_seq: u32,
}

/// Dispute metadata when a fulfillment enters `DISPUTED`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisputeRecord {
    pub dispute_id: String,
    pub disputer: MemberId,
    pub fulfiller: MemberId,
    pub opened_at: i64,
    // Persist the original hold across a dispute. For legacy records lacking
    // this information the hold resumes conservatively from dispute opening.
    #[serde(default)]
    pub hold_started_at: Option<i64>,
    #[serde(default)]
    pub pos_passed: u32,
    #[serde(default)]
    pub pos_total: u32,
    pub arbitrators: Vec<MemberId>,
    /// Votes: `true` = uphold dispute (reopen), `false` = reject dispute (settle).
    pub votes: BTreeMap<MemberId, bool>,
}

/// State machine states for a `SwarmRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RequestState {
    Open,
    PendingHold {
        fulfiller: MemberId,
        hold_started_at: i64,
        pos_passed: u32,
        pos_total: u32,
    },
    Settled {
        fulfiller: MemberId,
        settled_at: i64,
        pioneer_bonus_eligible: bool,
        leaderboard_eligible: bool,
    },
    Disputed(DisputeRecord),
    Reopened,
    Expired90d,
    Cancelled,
}

/// Candidate arbitrator descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbitratorCandidate {
    pub member_id: MemberId,
    pub rank: Rank,
    pub is_supernode: bool,
    pub subtree_anchor: MemberId,
    pub subnet: SubnetPrefix,
}

/// Outcome returned upon settling a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleOutcome {
    pub fulfiller: MemberId,
    pub payout_mbp: i64,
    pub burn_mbp: i64,
    pub self_filled: bool,
    pub pioneer_bonus_eligible: bool,
    pub leaderboard_eligible: bool,
}

/// Escrowed request entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmRequest {
    pub req_id: String,
    pub requester: MemberId,
    pub requester_subtree: MemberId,
    pub requester_subnet: SubnetPrefix,
    pub created_at: i64,
    pub pledges: Vec<RequestPledge>,
    pub state: RequestState,
}

impl SwarmRequest {
    /// Creates a new `OPEN` request and locks the requester's initial pledge.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        ledger: &mut Ledger,
        req_id: String,
        requester: MemberId,
        requester_subtree: MemberId,
        requester_subnet: SubnetPrefix,
        amount_mbp: i64,
        is_vanguard: bool,
        now: i64,
    ) -> Result<Self, EconError> {
        if amount_mbp < MIN_REQUEST_MBP {
            return Err(EconError::InvalidAmount(
                "initial request must be >= 1,000 BP",
            ));
        }
        if ledger.commit_req_lock(&req_id, &requester, 0, amount_mbp, now)?
            == CommitOutcome::Duplicate
        {
            return Err(EconError::InvalidRequestTransition(
                "request lock already exists",
            ));
        }
        Ok(Self {
            req_id,
            requester: requester.clone(),
            requester_subtree,
            requester_subnet,
            created_at: now,
            pledges: vec![RequestPledge {
                contributor: requester,
                amount_mbp,
                is_vanguard_at_pledge: is_vanguard,
                pledge_seq: 0,
            }],
            state: RequestState::Open,
        })
    }

    /// Adds a co-fund pledge (`>= 250 BP`). Vanguard `0%` applies strictly to that share.
    pub fn co_fund(
        &mut self,
        ledger: &mut Ledger,
        contributor: MemberId,
        amount_mbp: i64,
        is_vanguard: bool,
        now: i64,
    ) -> Result<(), EconError> {
        if !matches!(self.state, RequestState::Open | RequestState::Reopened) {
            return Err(EconError::InvalidRequestTransition(
                "co-fund requires OPEN/REOPENED",
            ));
        }
        if now.saturating_sub(self.created_at) >= REQUEST_EXPIRY_SECS {
            return Err(EconError::InvalidRequestTransition("request expired"));
        }
        if amount_mbp < MIN_COFUND_MBP {
            return Err(EconError::InvalidAmount("co-fund must be >= 250 BP"));
        }
        let seq = self.pledges.len() as u32;
        if ledger.commit_req_lock(&self.req_id, &contributor, seq, amount_mbp, now)?
            == CommitOutcome::Duplicate
        {
            return Err(EconError::InvalidRequestTransition(
                "pledge lock already exists",
            ));
        }
        self.pledges.push(RequestPledge {
            contributor,
            amount_mbp,
            is_vanguard_at_pledge: is_vanguard,
            pledge_seq: seq,
        });
        Ok(())
    }

    /// Moves `OPEN`/`REOPENED` -> `PENDING_HOLD` once mechanical `monarr-probe` contract passes.
    pub fn submit_fulfillment(
        &mut self,
        fulfiller: MemberId,
        probe_contract_passed: bool,
        now: i64,
    ) -> Result<(), EconError> {
        if !matches!(self.state, RequestState::Open | RequestState::Reopened) {
            return Err(EconError::InvalidRequestTransition(
                "request not open for fulfillment",
            ));
        }
        if now.saturating_sub(self.created_at) >= REQUEST_EXPIRY_SECS {
            return Err(EconError::InvalidRequestTransition("request expired"));
        }
        if !probe_contract_passed {
            return Err(EconError::InvalidRequestTransition(
                "probe contract verification failed",
            ));
        }
        self.state = RequestState::PendingHold {
            fulfiller,
            hold_started_at: now,
            pos_passed: 0,
            pos_total: 0,
        };
        Ok(())
    }

    /// Records a PoS verification sample during the `72h` Hold.
    pub fn record_pos_sample(&mut self, passed: bool) -> Result<(), EconError> {
        match &mut self.state {
            RequestState::PendingHold {
                pos_passed,
                pos_total,
                ..
            } => {
                *pos_total = pos_total.saturating_add(1);
                if passed {
                    *pos_passed = pos_passed.saturating_add(1);
                }
                Ok(())
            }
            _ => Err(EconError::InvalidRequestTransition(
                "request not in PENDING_HOLD",
            )),
        }
    }

    /// Settles after `>= 72h` Hold with `>= 95%` PoS pass rate; self-fill strips
    /// Pioneer Bonus and Seasonal Leaderboard credit.
    pub fn try_settle(
        &mut self,
        ledger: &mut Ledger,
        now: i64,
    ) -> Result<SettleOutcome, EconError> {
        let (fulfiller, hold_started_at, pos_passed, pos_total) = match &self.state {
            RequestState::PendingHold {
                fulfiller,
                hold_started_at,
                pos_passed,
                pos_total,
            } => (fulfiller.clone(), *hold_started_at, *pos_passed, *pos_total),
            _ => return Err(EconError::InvalidRequestTransition("not in PENDING_HOLD")),
        };
        if now.saturating_sub(hold_started_at) < REQUEST_HOLD_SECS {
            return Err(EconError::InvalidRequestTransition(
                "72h PoS hold not yet elapsed",
            ));
        }
        if pos_total == 0 || (pos_passed as u64) * 100 < (pos_total as u64) * 95 {
            self.state = RequestState::Reopened;
            return Err(EconError::InvalidRequestTransition(
                "PoS pass rate below 95%; request reopened",
            ));
        }
        self.finalize_settle(ledger, fulfiller, now)
    }

    /// Expires an unfilled request after `90d` (`0%` burn refund).
    pub fn expire_if_due(&mut self, ledger: &mut Ledger, now: i64) -> Result<bool, EconError> {
        if !matches!(self.state, RequestState::Open | RequestState::Reopened) {
            return Ok(false);
        }
        if now.saturating_sub(self.created_at) < REQUEST_EXPIRY_SECS {
            return Ok(false);
        }
        let refunds: Vec<(MemberId, i64)> = self
            .pledges
            .iter()
            .map(|p| (p.contributor.clone(), p.amount_mbp))
            .collect();
        ledger.commit_req_expire_90d(&self.req_id, &refunds, now)?;
        self.state = RequestState::Expired90d;
        Ok(true)
    }

    /// Cancels an open request (`95%` refunded, `5%` burned).
    pub fn cancel(&mut self, ledger: &mut Ledger, now: i64) -> Result<(), EconError> {
        if !matches!(self.state, RequestState::Open | RequestState::Reopened) {
            return Err(EconError::InvalidRequestTransition(
                "cannot cancel non-open request",
            ));
        }
        let contribs: Vec<(MemberId, i64)> = self
            .pledges
            .iter()
            .map(|p| (p.contributor.clone(), p.amount_mbp))
            .collect();
        ledger.commit_req_cancel(&self.req_id, &contribs, now)?;
        self.state = RequestState::Cancelled;
        Ok(())
    }

    /// Opens a dispute during `PENDING_HOLD`, locking `250 BP` and selecting `3`
    /// cross-subtree, cross-`/24`/`/48` arbitrators deterministically.
    #[allow(clippy::too_many_arguments)]
    pub fn open_dispute(
        &mut self,
        ledger: &mut Ledger,
        dispute_id: String,
        disputer: MemberId,
        fulfiller_subtree: &MemberId,
        fulfiller_subnet: &SubnetPrefix,
        pool: &[ArbitratorCandidate],
        now: i64,
    ) -> Result<Vec<MemberId>, EconError> {
        let (fulfiller, hold_started_at, pos_passed, pos_total) = match &self.state {
            RequestState::PendingHold {
                fulfiller,
                hold_started_at,
                pos_passed,
                pos_total,
            } => (fulfiller.clone(), *hold_started_at, *pos_passed, *pos_total),
            _ => {
                return Err(EconError::InvalidRequestTransition(
                    "dispute requires PENDING_HOLD",
                ))
            }
        };
        // A party's topology is already part of this request. A third party
        // must be present in the trusted roster even if ineligible to arbitrate.
        let third_party = disputer != self.requester && disputer != fulfiller;
        let arbitrators = select_arbitrators_excluding_disputer(
            &dispute_id,
            &self.requester_subtree,
            &self.requester_subnet,
            fulfiller_subtree,
            fulfiller_subnet,
            third_party.then_some(&disputer),
            pool,
        )?;
        if arbitrators.contains(&self.requester) || arbitrators.contains(&fulfiller) {
            return Err(EconError::InvalidRequestTransition(
                "arbitrator roster conflicts with request party topology",
            ));
        }
        if ledger.commit_dispute_lock(&dispute_id, &disputer, now)? == CommitOutcome::Duplicate {
            return Err(EconError::InvalidRequestTransition(
                "dispute lock already exists",
            ));
        }
        self.state = RequestState::Disputed(DisputeRecord {
            dispute_id,
            disputer,
            fulfiller,
            opened_at: now,
            hold_started_at: Some(hold_started_at),
            pos_passed,
            pos_total,
            arbitrators: arbitrators.clone(),
            votes: BTreeMap::new(),
        });
        Ok(arbitrators)
    }

    /// Records a `2-of-3` arbitration vote and resolves when majority is reached.
    /// Majority arbitrators receive `50 BP` stipend capped at `500 BP/wk`.
    pub fn vote_dispute(
        &mut self,
        ledger: &mut Ledger,
        arbitrator: &MemberId,
        uphold_dispute: bool,
        weekly_stipends_mbp: &mut BTreeMap<MemberId, i64>,
        now: i64,
    ) -> Result<Option<SettleOutcome>, EconError> {
        let RequestState::Disputed(rec) = &mut self.state else {
            return Err(EconError::InvalidRequestTransition("request not disputed"));
        };
        if !rec.arbitrators.contains(arbitrator) {
            return Err(EconError::NotPermitted("not assigned to this dispute"));
        }
        rec.votes.insert(arbitrator.clone(), uphold_dispute);
        if rec.votes.values().filter(|&&v| v == uphold_dispute).count() < 2 {
            return Ok(None);
        }
        if uphold_dispute {
            ledger.commit_dispute_upheld(&rec.dispute_id, &rec.disputer, now)?;
        } else {
            ledger.commit_dispute_rejected(&rec.dispute_id, &rec.fulfiller, now)?;
        }
        pay_majority_stipends(
            ledger,
            &rec.dispute_id,
            &rec.votes,
            uphold_dispute,
            weekly_stipends_mbp,
            now,
        )?;
        // Arbitration resolves only the dispute bond. The bounty must still
        // pass the original hold with all samples, including journal entries
        // received while voting. Only try_settle can release those funds.
        self.state = if uphold_dispute {
            RequestState::Reopened
        } else {
            RequestState::PendingHold {
                fulfiller: rec.fulfiller.clone(),
                hold_started_at: rec.hold_started_at.unwrap_or(rec.opened_at),
                pos_passed: rec.pos_passed,
                pos_total: rec.pos_total,
            }
        };
        Ok(None)
    }

    fn finalize_settle(
        &mut self,
        ledger: &mut Ledger,
        fulfiller: MemberId,
        now: i64,
    ) -> Result<SettleOutcome, EconError> {
        let pledge_tuples: Vec<(MemberId, i64, bool)> = self
            .pledges
            .iter()
            .map(|p| (p.contributor.clone(), p.amount_mbp, p.is_vanguard_at_pledge))
            .collect();
        let (_, payout_mbp, burn_mbp) =
            ledger.commit_req_settle(&self.req_id, &fulfiller, &pledge_tuples, now)?;
        let self_filled = self.pledges.iter().any(|p| p.contributor == fulfiller);
        let pioneer_bonus_eligible = !self_filled;
        let leaderboard_eligible = !self_filled;
        self.state = RequestState::Settled {
            fulfiller: fulfiller.clone(),
            settled_at: now,
            pioneer_bonus_eligible,
            leaderboard_eligible,
        };
        Ok(SettleOutcome {
            fulfiller,
            payout_mbp,
            burn_mbp,
            self_filled,
            pioneer_bonus_eligible,
            leaderboard_eligible,
        })
    }

    /// Reference check for the dispute bond constant exposed to callers.
    pub fn dispute_bond_mbp() -> i64 {
        DISPUTE_BOND_MBP
    }
}

/// Deterministically draws `3` cross-subtree and cross-`/24`/`/48` arbitrators
/// strictly excluding both requester and fulfiller subtrees/subnets.
pub fn select_arbitrators(
    seed: &str,
    req_subtree: &MemberId,
    req_subnet: &SubnetPrefix,
    fill_subtree: &MemberId,
    fill_subnet: &SubnetPrefix,
    pool: &[ArbitratorCandidate],
) -> Result<Vec<MemberId>, EconError> {
    select_arbitrators_excluding_disputer(
        seed,
        req_subtree,
        req_subnet,
        fill_subtree,
        fill_subnet,
        None,
        pool,
    )
}

/// Exclude the third-party disputer's entire subtree and subnet. The trusted
/// roster must identify each member exactly once, including the disputer.
#[allow(clippy::too_many_arguments)]
pub fn select_arbitrators_excluding_disputer(
    seed: &str,
    req_subtree: &MemberId,
    req_subnet: &SubnetPrefix,
    fill_subtree: &MemberId,
    fill_subnet: &SubnetPrefix,
    disputer_id: Option<&MemberId>,
    pool: &[ArbitratorCandidate],
) -> Result<Vec<MemberId>, EconError> {
    let mut identities = BTreeSet::new();
    if pool
        .iter()
        .any(|candidate| !identities.insert(&candidate.member_id))
    {
        return Err(EconError::InvalidRequestTransition(
            "duplicate arbitrator roster identity",
        ));
    }
    let disputer = disputer_id
        .map(|id| {
            pool.iter()
                .find(|candidate| &candidate.member_id == id)
                .ok_or(EconError::InvalidRequestTransition(
                    "missing disputer subtree and subnet",
                ))
        })
        .transpose()?;
    let mut ranked: Vec<([u8; 32], &ArbitratorCandidate)> = pool
        .iter()
        .filter(|c| c.rank.is_sentinel_or_above() || c.is_supernode)
        .filter(|c| {
            disputer.is_none_or(|d| c.subtree_anchor != d.subtree_anchor && c.subnet != d.subnet)
        })
        .filter(|c| {
            &c.subtree_anchor != req_subtree
                && &c.subtree_anchor != fill_subtree
                && &c.subnet != req_subnet
                && &c.subnet != fill_subnet
        })
        .map(|c| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"monarr.swarm.arbitrate.v1");
            hasher.update(seed.as_bytes());
            hasher.update(c.member_id.as_str().as_bytes());
            (*hasher.finalize().as_bytes(), c)
        })
        .collect();
    ranked.sort_by_key(|(hash, _)| *hash);

    let mut chosen: Vec<&ArbitratorCandidate> = Vec::new();
    for (_, cand) in ranked {
        if chosen
            .iter()
            .any(|c| c.subtree_anchor == cand.subtree_anchor || c.subnet == cand.subnet)
        {
            continue;
        }
        chosen.push(cand);
        if chosen.len() == 3 {
            break;
        }
    }
    if chosen.len() < 3 {
        return Err(EconError::InvalidRequestTransition(
            "insufficient cross-subtree/cross-subnet arbitrators",
        ));
    }
    Ok(chosen.into_iter().map(|c| c.member_id.clone()).collect())
}

fn pay_majority_stipends(
    ledger: &mut Ledger,
    dispute_id: &str,
    votes: &BTreeMap<MemberId, bool>,
    majority_vote: bool,
    weekly_stipends_mbp: &mut BTreeMap<MemberId, i64>,
    now: i64,
) -> Result<(), EconError> {
    for (arb, &vote) in votes {
        if vote != majority_vote {
            continue;
        }
        let used = weekly_stipends_mbp.get(arb).copied().unwrap_or(0);
        if used + ARBITRATOR_STIPEND_MBP > ARBITRATOR_WEEKLY_CAP_MBP {
            continue;
        }
        ledger.commit_reward_mint("arb", dispute_id, arb, ARBITRATOR_STIPEND_MBP, now)?;
        weekly_stipends_mbp.insert(arb.clone(), used + ARBITRATOR_STIPEND_MBP);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cand(id: &str, subtree: &str, oct: u8) -> ArbitratorCandidate {
        ArbitratorCandidate {
            member_id: MemberId::new(id),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: MemberId::new(subtree),
            subnet: SubnetPrefix::v4(10, oct, 1),
        }
    }

    #[test]
    fn select_arbitrators_excludes_disputer_alongside_requester_and_fulfiller() {
        let req_sub = MemberId::new("st_req");
        let req_net = SubnetPrefix::v4(10, 1, 1);
        let fill_sub = MemberId::new("st_fill");
        let fill_net = SubnetPrefix::v4(10, 2, 1);
        let disputer = MemberId::new("arb_disputer");
        let pool = vec![
            mk_cand("req_m", "st_req", 1),
            mk_cand("fill_m", "st_fill", 2),
            mk_cand("arb_disputer", "st_d", 3),
            mk_cand("same_subtree", "st_d", 7),
            mk_cand("same_subnet", "st_8", 3),
            mk_cand("arb_1", "st_1", 4),
            mk_cand("arb_2", "st_2", 5),
            mk_cand("arb_3", "st_3", 6),
        ];

        // Only three fully independent candidates remain.
        let chosen = select_arbitrators_excluding_disputer(
            "seed-disp-1",
            &req_sub,
            &req_net,
            &fill_sub,
            &fill_net,
            Some(&disputer),
            &pool,
        )
        .unwrap();
        assert_eq!(chosen.len(), 3);
        assert!(!chosen.contains(&disputer));
        assert!(!chosen.contains(&MemberId::new("req_m")));
        assert!(!chosen.contains(&MemberId::new("fill_m")));

        assert!(!chosen.contains(&MemberId::new("same_subtree")));
        assert!(!chosen.contains(&MemberId::new("same_subnet")));

        // Losing a single independent candidate must fail before locking funds.
        let tight_pool = &pool[..pool.len() - 1];
        assert!(select_arbitrators_excluding_disputer(
            "seed-disp-2",
            &req_sub,
            &req_net,
            &fill_sub,
            &fill_net,
            Some(&disputer),
            tight_pool,
        )
        .is_err());

        // An absent or ambiguous disputer cannot bypass the topology check.
        let mut ambiguous = pool.clone();
        ambiguous.push(mk_cand("arb_disputer", "other", 9));
        for roster in [&pool[3..], ambiguous.as_slice()] {
            assert!(select_arbitrators_excluding_disputer(
                "seed-disp-3",
                &req_sub,
                &req_net,
                &fill_sub,
                &fill_net,
                Some(&disputer),
                roster,
            )
            .is_err());
        }
        let mut ipv6_pool = pool[..pool.len() - 1].to_vec();
        for idx in [2, 4] {
            ipv6_pool[idx].subnet = SubnetPrefix::v6(0x2001, 0xdb8, 5);
        }
        assert!(select_arbitrators_excluding_disputer(
            "seed-disp-4",
            &req_sub,
            &req_net,
            &fill_sub,
            &fill_net,
            Some(&disputer),
            &ipv6_pool,
        )
        .is_err());

        // SwarmRequest::open_dispute also excludes disputer automatically.
        let mut ledger = Ledger::new();
        ledger
            .commit_reward_mint("init", "r", &MemberId::new("req_m"), 5_000 * MBP_PER_BP, 1)
            .unwrap();
        ledger
            .commit_reward_mint("init", "d", &disputer, 5_000 * MBP_PER_BP, 1)
            .unwrap();
        let mut req = SwarmRequest::create(
            &mut ledger,
            "req-x".into(),
            MemberId::new("req_m"),
            req_sub,
            req_net,
            1_000 * MBP_PER_BP,
            false,
            10,
        )
        .unwrap();
        req.submit_fulfillment(MemberId::new("fill_m"), true, 20)
            .unwrap();
        let arbs = req
            .open_dispute(
                &mut ledger,
                "disp-x".into(),
                disputer.clone(),
                &fill_sub,
                &fill_net,
                &pool,
                30,
            )
            .unwrap();
        assert_eq!(arbs.len(), 3);
        assert!(!arbs.contains(&disputer));
    }
}
