//! Bad-upload flagging, anti-brigading `SoftQuarantine`, strike-free
//! `Self-Retract`, and C4-locked uploader-fee-funded Patrol accounting
//! (`HonestDefect` net collusion EV `== -50 BP`, `0 BP` minted).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::ledger::{Ledger, DEFECT_FEE_MBP, FLAG_BOND_MBP};
use crate::{
    EconError, MemberId, Rank, SubnetPrefix, ViolationKind, MBP_PER_BP, SECS_PER_DAY, SECS_PER_HOUR,
};

/// Minimum verified snatcher `SwapReceipt` fraction (`10% = 1,000 bps`).
pub const MIN_SWAP_RECEIPT_BPS: u32 = 1_000;

/// Upload publish preflight minimum wallet balance (`200 BP = 200_000 mBP`).
pub const UPLOAD_PREFLIGHT_MIN_MBP: i64 = DEFECT_FEE_MBP;

/// Rolling `30d` cap on `HonestDefect` / `DeceptiveFraud` Patrol rewards (`1,500 BP`).
pub const PATROL_CAP_30D_MBP: i64 = 1_500 * MBP_PER_BP;

/// Max concurrent open flags for a `0 BP`-exempt `Sentinel+`/Supernode.
pub const SENTINEL_MAX_OPEN_FLAGS: usize = 5;

/// Duration `Sentinel+` loses `0 BP` exemption after `2` rejected flags in `30d`.
pub const SENTINEL_EXEMPTION_SUSPEND_SECS: i64 = 60 * SECS_PER_DAY;

/// Rolling window for rejected-flag brigading detection (`30d`).
pub const REJECTED_FLAG_WINDOW_SECS: i64 = 30 * SECS_PER_DAY;

/// Rolling window for strike-free `Self-Retract` (`<= 2 / 90d`).
pub const SELF_RETRACT_WINDOW_SECS: i64 = 90 * SECS_PER_DAY;
pub const SELF_RETRACT_FREE_LIMIT_90D: usize = 2;

/// `Self-Retract` time bounds (`<= 24h` post-publish OR `<= 12h` post-1st-flag).
pub const SELF_RETRACT_PUBLISH_WINDOW_SECS: i64 = 24 * SECS_PER_HOUR;
pub const SELF_RETRACT_FIRST_FLAG_WINDOW_SECS: i64 = 12 * SECS_PER_HOUR;

/// Evidence attached to a bad-upload flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlagEvidence {
    Subjective,
    ManifestMismatchProof,
    MalwareProof,
}

/// Graduated `2-of-3` arbitration verdict for a flagged release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlagVerdict {
    HonestDefect,
    DeceptiveFraud,
    Malware,
    Rejected,
    ClosedBySelfRetract,
}

/// Lifecycle state of a catalog release under flagging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseFlagState {
    Active,
    SoftQuarantined {
        at: i64,
    },
    Tombstoned {
        at: i64,
        hnr_waived: bool,
        self_retracted: bool,
    },
}

/// Individual open or resolved flag record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlagRecord {
    pub flag_id: String,
    pub infohash: String,
    pub flagger: MemberId,
    pub flagger_subtree: MemberId,
    pub flagger_subnet: SubnetPrefix,
    pub flagger_is_sentinel_plus: bool,
    pub bond_mbp: i64,
    pub evidence: FlagEvidence,
    pub filed_at: i64,
    pub verdict: Option<FlagVerdict>,
}

/// Per-member rolling flagging/retract history for rate limits and strike triggers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemberFlagHistory {
    pub open_exempt_flags: usize,
    pub rejected_flags_at: Vec<i64>,
    pub exemption_suspended_until: Option<i64>,
    pub self_retracts_at: Vec<i64>,
    pub defect_offenses_at: Vec<i64>,
    pub patrol_earned_30d: Vec<(i64, i64)>,
}

impl MemberFlagHistory {
    pub fn is_exempt_active(&self, rank: Rank, is_supernode: bool, now: i64) -> bool {
        (rank.is_sentinel_or_above() || is_supernode)
            && self
                .exemption_suspended_until
                .is_none_or(|until| now >= until)
    }

    pub fn patrol_used_30d(&self, now: i64) -> i64 {
        let cutoff = now.saturating_sub(30 * SECS_PER_DAY);
        self.patrol_earned_30d
            .iter()
            .filter(|(t, _)| *t >= cutoff)
            .map(|(_, mbp)| *mbp)
            .sum()
    }
}

/// Outcome of submitting a flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitFlagOutcome {
    pub flag_id: String,
    pub bond_locked_mbp: i64,
    pub release_state: ReleaseFlagState,
}

/// Outcome of resolving a flag via `2-of-3` verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveFlagOutcome {
    pub verdict: FlagVerdict,
    pub release_state: ReleaseFlagState,
    pub hnr_waived: bool,
    pub uploader_strikes_added: Option<ViolationKind>,
    pub uploader_upload_rank_freeze_days: u32,
    pub flagger_strikes_added: Option<ViolationKind>,
    pub patrol_paid_mbp: i64,
    pub uploader_shortfall_debt_mbp: i64,
}

/// Outcome of an uploader `Self-Retract`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfRetractOutcome {
    pub release_state: ReleaseFlagState,
    pub hnr_waived: bool,
    pub bonds_refunded: usize,
    pub strike_added: Option<ViolationKind>,
}

/// Release flagging record tracked by [`FlaggingEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFlags {
    pub infohash: String,
    pub uploader: MemberId,
    pub published_at: i64,
    pub release_bp_earned_mbp: i64,
    pub state: ReleaseFlagState,
    pub flags: Vec<FlagRecord>,
}

/// Pure deterministic engine governing flagging, anti-brigading quarantine,
/// `Self-Retract`, and C4-locked Patrol rewards.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FlaggingEngine {
    pub releases: BTreeMap<String, ReleaseFlags>,
    pub member_history: BTreeMap<MemberId, MemberFlagHistory>,
}

impl FlaggingEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Upload publish preflight check (C4 locked): requires `USER:{uploader} >= 200 BP`.
    pub fn check_upload_preflight(ledger: &Ledger, uploader: &MemberId) -> Result<(), EconError> {
        let bal = ledger.user_balance(uploader);
        if bal < UPLOAD_PREFLIGHT_MIN_MBP {
            return Err(EconError::InsufficientBalance {
                account: format!("USER:{uploader}"),
                needed_mbp: UPLOAD_PREFLIGHT_MIN_MBP,
                available_mbp: bal,
            });
        }
        Ok(())
    }

    /// Registers a newly published release after preflight balance check passes.
    pub fn register_release(
        &mut self,
        ledger: &Ledger,
        infohash: String,
        uploader: MemberId,
        published_at: i64,
    ) -> Result<(), EconError> {
        Self::check_upload_preflight(ledger, &uploader)?;
        self.releases.insert(
            infohash.clone(),
            ReleaseFlags {
                infohash,
                uploader,
                published_at,
                release_bp_earned_mbp: 0,
                state: ReleaseFlagState::Active,
                flags: Vec::new(),
            },
        );
        Ok(())
    }

    /// Submits a bad-upload flag, enforcing the `>= 10%` `SwapReceipt` floor,
    /// `Sentinel+` exemption caps, and cross-subtree/cross-subnet `SoftQuarantine`.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_flag(
        &mut self,
        ledger: &mut Ledger,
        flag_id: String,
        infohash: &str,
        flagger: MemberId,
        flagger_subtree: MemberId,
        flagger_subnet: SubnetPrefix,
        flagger_rank: Rank,
        flagger_is_supernode: bool,
        swap_receipt_bps: u32,
        evidence: FlagEvidence,
        now: i64,
    ) -> Result<SubmitFlagOutcome, EconError> {
        let is_exempt = self
            .member_history
            .get(&flagger)
            .map(|h| h.is_exempt_active(flagger_rank, flagger_is_supernode, now))
            .unwrap_or(flagger_rank.is_sentinel_or_above() || flagger_is_supernode);

        if !is_exempt && swap_receipt_bps < MIN_SWAP_RECEIPT_BPS {
            return Err(EconError::InsufficientSwapReceipt {
                actual_pct_bps: swap_receipt_bps,
            });
        }

        if is_exempt {
            let open = self
                .member_history
                .get(&flagger)
                .map(|h| h.open_exempt_flags)
                .unwrap_or(0);
            if open >= SENTINEL_MAX_OPEN_FLAGS {
                return Err(EconError::FlagRejected(
                    "max 5 concurrent exempt flags reached",
                ));
            }
        }

        let release = self
            .releases
            .get(infohash)
            .ok_or(EconError::FlagRejected("release not found"))?;
        if matches!(release.state, ReleaseFlagState::Tombstoned { .. }) {
            return Err(EconError::FlagRejected("release already tombstoned"));
        }

        let bond_mbp = if is_exempt { 0 } else { FLAG_BOND_MBP };
        if bond_mbp > 0 {
            ledger.commit_flag_lock(&flag_id, &flagger, bond_mbp, now)?;
        }

        if is_exempt {
            self.member_history
                .entry(flagger.clone())
                .or_default()
                .open_exempt_flags += 1;
        }

        let release_mut = self
            .releases
            .get_mut(infohash)
            .ok_or(EconError::FlagRejected("release not found"))?;
        release_mut.flags.push(FlagRecord {
            flag_id: flag_id.clone(),
            infohash: infohash.to_owned(),
            flagger,
            flagger_subtree,
            flagger_subnet,
            flagger_is_sentinel_plus: is_exempt,
            bond_mbp,
            evidence,
            filed_at: now,
            verdict: None,
        });

        let should_quarantine = matches!(
            evidence,
            FlagEvidence::ManifestMismatchProof | FlagEvidence::MalwareProof
        ) || has_cross_cluster_subjective_quorum(&release_mut.flags);

        if should_quarantine && matches!(release_mut.state, ReleaseFlagState::Active) {
            release_mut.state = ReleaseFlagState::SoftQuarantined { at: now };
        }

        Ok(SubmitFlagOutcome {
            flag_id,
            bond_locked_mbp: bond_mbp,
            release_state: release_mut.state.clone(),
        })
    }

    /// Uploader `Self-Retract`:
    /// - Hard-blocked once ANY `MalwareProof` or `Malware` verdict is attached.
    /// - Allowed `<= 24h` post-publish OR `<= 12h` post-1st-flag.
    /// - Refunds all open bonds with `0 BP` Patrol reward and waives snatcher HnRs.
    /// - `<= 2` strike-free per rolling `90d`; `3rd+` incurs `+1` `Tier1B` Strike.
    pub fn self_retract(
        &mut self,
        ledger: &mut Ledger,
        infohash: &str,
        uploader: &MemberId,
        now: i64,
    ) -> Result<SelfRetractOutcome, EconError> {
        let release = self
            .releases
            .get(infohash)
            .ok_or(EconError::FlagRejected("release not found"))?;
        if &release.uploader != uploader {
            return Err(EconError::NotPermitted("only uploader may self-retract"));
        }
        if matches!(release.state, ReleaseFlagState::Tombstoned { .. }) {
            return Err(EconError::FlagRejected("release already tombstoned"));
        }
        if release.flags.iter().any(|f| {
            f.evidence == FlagEvidence::MalwareProof || f.verdict == Some(FlagVerdict::Malware)
        }) {
            return Err(EconError::SelfRetractBlockedByMalware);
        }

        let within_publish =
            now.saturating_sub(release.published_at) <= SELF_RETRACT_PUBLISH_WINDOW_SECS;
        let first_flag_at = release.flags.iter().map(|f| f.filed_at).min();
        let within_first_flag = first_flag_at
            .is_some_and(|t| now.saturating_sub(t) <= SELF_RETRACT_FIRST_FLAG_WINDOW_SECS);
        if !within_publish && !within_first_flag {
            return Err(EconError::SelfRetractWindowExpired);
        }

        let mut refunded_count = 0usize;
        let release_mut = self
            .releases
            .get_mut(infohash)
            .ok_or(EconError::FlagRejected("release not found"))?;
        for flag in &mut release_mut.flags {
            if flag.verdict.is_some() {
                continue;
            }
            ledger.commit_flag_self_retract(&flag.flag_id, &flag.flagger, flag.bond_mbp, now)?;
            flag.verdict = Some(FlagVerdict::ClosedBySelfRetract);
            if flag.flagger_is_sentinel_plus {
                if let Some(h) = self.member_history.get_mut(&flag.flagger) {
                    h.open_exempt_flags = h.open_exempt_flags.saturating_sub(1);
                }
            }
            refunded_count += 1;
        }
        release_mut.state = ReleaseFlagState::Tombstoned {
            at: now,
            hnr_waived: true,
            self_retracted: true,
        };

        let hist = self.member_history.entry(uploader.clone()).or_default();
        let cutoff = now.saturating_sub(SELF_RETRACT_WINDOW_SECS);
        hist.self_retracts_at.retain(|&t| t >= cutoff);
        hist.self_retracts_at.push(now);
        let strike_added = if hist.self_retracts_at.len() > SELF_RETRACT_FREE_LIMIT_90D {
            Some(ViolationKind::SpamOrBadUpload)
        } else {
            None
        };

        Ok(SelfRetractOutcome {
            release_state: release_mut.state.clone(),
            hnr_waived: true,
            bonds_refunded: refunded_count,
            strike_added,
        })
    }

    /// Resolves a flag according to a `2-of-3` cross-subtree arbitration verdict.
    pub fn resolve_flag(
        &mut self,
        ledger: &mut Ledger,
        infohash: &str,
        flag_id: &str,
        verdict: FlagVerdict,
        now: i64,
    ) -> Result<ResolveFlagOutcome, EconError> {
        let release = self
            .releases
            .get(infohash)
            .ok_or(EconError::FlagRejected("release not found"))?;
        let flag_idx = release
            .flags
            .iter()
            .position(|f| f.flag_id == flag_id)
            .ok_or(EconError::FlagRejected("flag not found"))?;
        if release.flags[flag_idx].verdict.is_some() {
            return Err(EconError::FlagRejected("flag already resolved"));
        }

        let uploader = release.uploader.clone();
        let release_bp = release.release_bp_earned_mbp;
        let flag = release.flags[flag_idx].clone();

        if flag.flagger_is_sentinel_plus {
            if let Some(h) = self.member_history.get_mut(&flag.flagger) {
                h.open_exempt_flags = h.open_exempt_flags.saturating_sub(1);
            }
        }

        let patrol_remaining_mbp = self
            .member_history
            .get(&flag.flagger)
            .map(|h| (PATROL_CAP_30D_MBP - h.patrol_used_30d(now)).max(0))
            .unwrap_or(PATROL_CAP_30D_MBP);

        let mut uploader_strikes = None;
        let mut uploader_freeze_days = 0;
        let mut flagger_strikes = None;
        let mut patrol_paid_mbp = 0;
        let mut uploader_shortfall_debt_mbp = 0;
        let mut hnr_waived = false;

        let new_state = match verdict {
            FlagVerdict::HonestDefect => {
                let (_, paid, shortfall) = ledger.commit_flag_upheld_defect(
                    &flag.flag_id,
                    &flag.flagger,
                    &uploader,
                    flag.bond_mbp,
                    patrol_remaining_mbp,
                    now,
                )?;
                patrol_paid_mbp = paid;
                uploader_shortfall_debt_mbp = shortfall;
                if paid > 0 {
                    self.member_history
                        .entry(flag.flagger.clone())
                        .or_default()
                        .patrol_earned_30d
                        .push((now, paid));
                }
                let u_hist = self.member_history.entry(uploader.clone()).or_default();
                let cutoff = now.saturating_sub(SELF_RETRACT_WINDOW_SECS);
                u_hist.defect_offenses_at.retain(|&t| t >= cutoff);
                u_hist.defect_offenses_at.push(now);
                if u_hist.defect_offenses_at.len() >= 2 {
                    uploader_strikes = Some(ViolationKind::SpamOrBadUpload);
                }
                hnr_waived = true;
                ReleaseFlagState::Tombstoned {
                    at: now,
                    hnr_waived: true,
                    self_retracted: false,
                }
            }
            FlagVerdict::DeceptiveFraud => {
                let (_, paid, shortfall) = ledger.commit_flag_upheld_fraud(
                    &flag.flag_id,
                    &flag.flagger,
                    &uploader,
                    flag.bond_mbp,
                    release_bp,
                    patrol_remaining_mbp,
                    now,
                )?;
                patrol_paid_mbp = paid;
                uploader_shortfall_debt_mbp = shortfall;
                if paid > 0 {
                    self.member_history
                        .entry(flag.flagger.clone())
                        .or_default()
                        .patrol_earned_30d
                        .push((now, paid));
                }
                uploader_strikes = Some(ViolationKind::DeceptiveFraudUpload);
                uploader_freeze_days = 30;
                hnr_waived = true;
                ReleaseFlagState::Tombstoned {
                    at: now,
                    hnr_waived: true,
                    self_retracted: false,
                }
            }
            FlagVerdict::Malware => {
                ledger.commit_flag_upheld_malware(
                    &flag.flag_id,
                    &flag.flagger,
                    flag.bond_mbp,
                    now,
                )?;
                patrol_paid_mbp = crate::ledger::MALWARE_PATROL_MBP;
                uploader_strikes = Some(ViolationKind::MalwareUpload);
                hnr_waived = true;
                ReleaseFlagState::Tombstoned {
                    at: now,
                    hnr_waived: true,
                    self_retracted: false,
                }
            }
            FlagVerdict::ClosedBySelfRetract => {
                return Err(EconError::FlagRejected(
                    "ClosedBySelfRetract is internal to self_retract",
                ));
            }
            FlagVerdict::Rejected => {
                ledger.commit_flag_rejected(&flag.flag_id, &uploader, flag.bond_mbp, now)?;
                let f_hist = self.member_history.entry(flag.flagger.clone()).or_default();
                let cutoff = now.saturating_sub(REJECTED_FLAG_WINDOW_SECS);
                f_hist.rejected_flags_at.retain(|&t| t >= cutoff);
                f_hist.rejected_flags_at.push(now);
                if f_hist.rejected_flags_at.len() >= 2 {
                    flagger_strikes = Some(ViolationKind::FlagBrigading);
                    f_hist.exemption_suspended_until =
                        Some(now.saturating_add(SENTINEL_EXEMPTION_SUSPEND_SECS));
                }
                let release_mut = self
                    .releases
                    .get_mut(infohash)
                    .ok_or(EconError::FlagRejected("release not found"))?;
                release_mut.flags[flag_idx].verdict = Some(verdict);
                if matches!(release_mut.state, ReleaseFlagState::Tombstoned { .. }) {
                    // Tombstoned is terminal: rejecting a later flag must never revive the release.
                    release_mut.state.clone()
                } else {
                    let still_quarantined = release_mut.flags.iter().any(|f| {
                        f.verdict.is_none()
                            && matches!(
                                f.evidence,
                                FlagEvidence::ManifestMismatchProof | FlagEvidence::MalwareProof
                            )
                    }) || has_cross_cluster_subjective_quorum(
                        &release_mut
                            .flags
                            .iter()
                            .filter(|f| f.verdict.is_none())
                            .cloned()
                            .collect::<Vec<_>>(),
                    );
                    if still_quarantined {
                        release_mut.state.clone()
                    } else {
                        ReleaseFlagState::Active
                    }
                }
            }
        };

        let release_mut = self
            .releases
            .get_mut(infohash)
            .ok_or(EconError::FlagRejected("release not found"))?;
        release_mut.flags[flag_idx].verdict = Some(verdict);
        release_mut.state = new_state.clone();

        Ok(ResolveFlagOutcome {
            verdict,
            release_state: new_state,
            hnr_waived,
            uploader_strikes_added: uploader_strikes,
            uploader_upload_rank_freeze_days: uploader_freeze_days,
            flagger_strikes_added: flagger_strikes,
            patrol_paid_mbp,
            uploader_shortfall_debt_mbp,
        })
    }
}

/// Returns `true` iff open subjective flags span `>= 2` distinct sponsor subtrees
/// AND `>= 2` distinct `/24`/`/48` subnets.
fn has_cross_cluster_subjective_quorum(flags: &[FlagRecord]) -> bool {
    let mut subtrees = BTreeSet::new();
    let mut subnets = BTreeSet::new();
    let mut count = 0usize;
    for f in flags {
        if f.verdict.is_some() {
            continue;
        }
        count += 1;
        subtrees.insert(&f.flagger_subtree);
        subnets.insert(&f.flagger_subnet);
    }
    count >= 2 && subtrees.len() >= 2 && subnets.len() >= 2
}
