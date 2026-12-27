#![forbid(unsafe_code)]
//! Deterministic double-entry `mBP` ledger, recursive cluster tree risk math,
//! scarcity minting, escrowed requests, flagging anti-collusion, and Cohort
//! launch unit economics for Monarr Mycelium.
//!
//! Zero async, zero network, zero unsafe code, and zero shared state with
//! external tracker modules.

pub mod flagging;
pub mod ledger;
pub mod mint;
pub mod requests;
pub mod tree_risk;
pub mod vouchers;

#[cfg(test)]
mod sim;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Micro-bonus-points per whole Bonus Point (`1 BP = 1,000 mBP`).
pub const MBP_PER_BP: i64 = 1_000;

/// Maximum member depth below a Cluster Supernode (`depth = 0`).
/// Members live at `depth = 1..=4`; `depth == 4` hard-codes `can_invite = false`.
pub const MAX_TREE_DEPTH: u8 = 4;

/// Seconds in one hour.
pub const SECS_PER_HOUR: i64 = 3_600;

/// Seconds in one day.
pub const SECS_PER_DAY: i64 = 86_400;

/// Typed identifier for a swarm member (opaque, never sequential).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MemberId(pub String);

impl MemberId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MemberId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for MemberId {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl From<String> for MemberId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// Canonical `/24` IPv4 or `/48` IPv6 subnet prefix for Sybil collapsing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SubnetPrefix {
    V4([u8; 3]),
    V6([u16; 3]),
}

impl SubnetPrefix {
    /// Masks an IP address to its `/24` (IPv4) or `/48` (IPv6) prefix.
    /// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) normalize to `V4`.
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::from_v4(v4),
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    Self::from_v4(mapped)
                } else {
                    Self::from_v6(v6)
                }
            }
        }
    }

    pub fn from_v4(v4: Ipv4Addr) -> Self {
        let octets = v4.octets();
        Self::V4([octets[0], octets[1], octets[2]])
    }

    pub fn from_v6(v6: Ipv6Addr) -> Self {
        let segs = v6.segments();
        Self::V6([segs[0], segs[1], segs[2]])
    }

    pub fn v4(a: u8, b: u8, c: u8) -> Self {
        Self::V4([a, b, c])
    }

    pub fn v6(a: u16, b: u16, c: u16) -> Self {
        Self::V6([a, b, c])
    }
}

impl fmt::Display for SubnetPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4([a, b, c]) => write!(f, "{a}.{b}.{c}.0/24"),
            Self::V6([a, b, c]) => write!(f, "{a:x}:{b:x}:{c:x}::/48"),
        }
    }
}

/// Capability access mode derived from standing and active grace policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode {
    Full,
    CautionedThrottle,
    ProbationThrottle,
    SeedOnly,
}

/// Operational standing state for a swarm member.
///
/// Anti-death-spiral invariant: every variant preserves `can_seed() == true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Standing {
    Clean,
    Cautioned,
    Probation,
    Quarantined,
    RestrictedAccess,
}

impl Standing {
    /// Derives canonical standing from strike count (`0..=3`) and collateral restriction flag.
    pub fn from_strikes(strikes: u8, restricted: bool) -> Self {
        if strikes >= 3 {
            Self::Quarantined
        } else if restricted {
            Self::RestrictedAccess
        } else {
            match strikes {
                0 => Self::Clean,
                1 => Self::Cautioned,
                _ => Self::Probation,
            }
        }
    }

    /// Every standing state preserves seeding to prevent catalog death spirals.
    pub fn can_seed(self) -> bool {
        true
    }

    pub fn can_grab_new(self) -> bool {
        matches!(self, Self::Clean | Self::Cautioned | Self::Probation)
    }

    pub fn can_invite(self) -> bool {
        matches!(self, Self::Clean)
    }

    pub fn access_mode(self) -> AccessMode {
        match self {
            Self::Clean => AccessMode::Full,
            Self::Cautioned => AccessMode::CautionedThrottle,
            Self::Probation => AccessMode::ProbationThrottle,
            Self::Quarantined | Self::RestrictedAccess => AccessMode::SeedOnly,
        }
    }
}

/// Organic merit rank ladder (designated Cluster Supernode role is tracked separately).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Rank {
    Initiate,
    Seeder,
    Archivist,
    Sentinel,
    Vanguard,
}

impl Rank {
    /// Base concurrent active HnR obligation slot cap for this rank.
    pub fn base_hnr_slots(self) -> u32 {
        match self {
            Self::Initiate => 5,
            Self::Seeder => 15,
            Self::Archivist => 30,
            Self::Sentinel => 60,
            Self::Vanguard => 150,
        }
    }

    /// Effective HnR slot cap adjusted for current standing.
    pub fn effective_hnr_slots(self, standing: Standing) -> u32 {
        match standing {
            Standing::Clean => self.base_hnr_slots(),
            Standing::Cautioned => {
                let half = self.base_hnr_slots().div_ceil(2);
                half.max(2)
            }
            Standing::Probation => 2,
            Standing::Quarantined | Standing::RestrictedAccess => 0,
        }
    }

    pub fn is_sentinel_or_above(self) -> bool {
        self >= Self::Sentinel
    }

    pub fn is_vanguard(self) -> bool {
        self == Self::Vanguard
    }
}

/// Accountability violation severity tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Tier {
    Tier0Amber,
    Tier1A,
    Tier1B,
    Tier1C,
    Tier2,
    Tier3,
}

impl Tier {
    pub fn strike_delta(self) -> u8 {
        match self {
            Self::Tier0Amber => 0,
            Self::Tier1A | Self::Tier1B | Self::Tier1C => 1,
            Self::Tier2 => 2,
            Self::Tier3 => 3,
        }
    }

    pub fn severity(self) -> f64 {
        match self {
            Self::Tier0Amber => 0.0,
            Self::Tier1A | Self::Tier1B | Self::Tier1C => 1.0,
            Self::Tier2 => 2.0,
            Self::Tier3 => 3.0,
        }
    }

    pub fn is_tier3(self) -> bool {
        matches!(self, Self::Tier3)
    }
}

/// Concrete rule violation mapping deterministically to a [`Tier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ViolationKind {
    HnrDefault,
    SpamOrBadUpload,
    PersistentPosFailure,
    WashOrPosCollusion,
    SelectiveServiceTampering,
    FlagBrigading,
    DeceptiveFraudUpload,
    CredentialOrTokenLeak,
    PublicSwarmBridge,
    MalwareUpload,
}

impl ViolationKind {
    pub fn tier(self) -> Tier {
        match self {
            Self::HnrDefault => Tier::Tier1A,
            Self::SpamOrBadUpload => Tier::Tier1B,
            Self::PersistentPosFailure => Tier::Tier1C,
            Self::WashOrPosCollusion
            | Self::SelectiveServiceTampering
            | Self::FlagBrigading
            | Self::DeceptiveFraudUpload => Tier::Tier2,
            Self::CredentialOrTokenLeak | Self::PublicSwarmBridge | Self::MalwareUpload => {
                Tier::Tier3
            }
        }
    }

    pub fn severity(self) -> f64 {
        self.tier().severity()
    }

    pub fn is_tier3(self) -> bool {
        self.tier().is_tier3()
    }
}

/// Invites-only freeze lifecycle state for a descendant branch.
///
/// Locked invariant: `SubtreeFreezeOrder` freezes **new invite minting ONLY**
/// and never downgrades existing `S == 0` users' grabs or seeding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtreeFreezeState {
    Active {
        order_id: String,
        target: MemberId,
        cluster_supernode: MemberId,
        started_at: i64,
        expires_at: i64,
        witness_renewed: bool,
        webauthn_verified: bool,
        amber_or_audit_justified: bool,
    },
    Expired {
        order_id: String,
        target: MemberId,
        expired_at: i64,
    },
    Released {
        order_id: String,
        target: MemberId,
        released_at: i64,
    },
}

/// Unified deterministic error type across `monarr-swarm-econ`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EconError {
    #[error("invalid idempotency key")]
    EmptyIdempotencyKey,
    #[error("ledger transaction must contain at least 2 legs, got {0}")]
    InsufficientLegs(usize),
    #[error("ledger transaction is unbalanced: residual = {0} mBP")]
    UnbalancedTransaction(i64),
    #[error("checked integer overflow in {0}")]
    ArithmeticOverflow(&'static str),
    #[error("insufficient balance on {account}: need {needed_mbp} mBP, have {available_mbp} mBP")]
    InsufficientBalance {
        account: String,
        needed_mbp: i64,
        available_mbp: i64,
    },
    #[error("negative escrow balance forbidden on {0}")]
    NegativeEscrow(String),
    #[error("invalid amount: {0}")]
    InvalidAmount(&'static str),
    #[error("member not found: {0}")]
    MemberNotFound(MemberId),
    #[error("duplicate member: {0}")]
    DuplicateMember(MemberId),
    #[error("tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH}) or violates lineage")]
    InvalidTreeDepth { depth: u8 },
    #[error("member at depth {MAX_TREE_DEPTH} cannot mint invites")]
    MaxTreeDepthInviteForbidden,
    #[error("lineage invariant violated: {0}")]
    LineageViolation(&'static str),
    #[error("member is not permitted to perform this action: {0}")]
    NotPermitted(&'static str),
    #[error("subtree freeze rejected: {0}")]
    FreezeRejected(&'static str),
    #[error("adoption rejected: {0}")]
    AdoptionRejected(&'static str),
    #[error("cryo-freeze rejected: {0}")]
    CryoFreezeRejected(&'static str),
    #[error("direct BP-to-strike buyout is forbidden")]
    DirectBuyoutForbidden,
    #[error("request error: {0}")]
    InvalidRequestTransition(&'static str),
    #[error("flagging error: {0}")]
    FlagRejected(&'static str),
    #[error("snatcher swap receipt {actual_pct_bps} bps below minimum 1000 bps (10%)")]
    InsufficientSwapReceipt { actual_pct_bps: u32 },
    #[error("self-retract blocked: malware proof or verdict is attached")]
    SelfRetractBlockedByMalware,
    #[error("self-retract window expired")]
    SelfRetractWindowExpired,
    #[error("activation proof already claimed for this member")]
    ActivationProofAlreadyClaimed,
    #[error("voucher ineligible: {0}")]
    VoucherIneligible(&'static str),
}
