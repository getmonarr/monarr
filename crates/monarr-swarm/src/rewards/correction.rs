//! Correct a mistaken, acknowledged service award. This is separate from
//! misconduct, fees and strikes. An issuer reviews the exact posting, the
//! budget authority orders its full reversal, and only the original wallet
//! can confirm application. One subsequent appeal can restore that reversal.
//! All three signatures have distinct domains. No input supplies a price.
use super::*;
use allocation::Trust;
use delivery::{Acknowledgment, Posting};
use monarr_swarm_crypto::SwarmSigningKey;

mod journal;
pub(super) mod wallet;
pub(super) use journal::audit_structure;
pub use journal::Totals;

const HELD: &str = "reward_correction_held";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Reverse,
    Restore,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reverse => "reverse",
            Self::Restore => "restore",
        }
    }
}

/// A digest of a private reviewed accounting decision or its appeal. The
/// operator retains the underlying evidence. This is never a fault ruling.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub id: String,
    pub action: Action,
    pub reference: String,
    pub decided_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub decision: Decision,
    pub ack: Acknowledgment,
    pub claim_digest: String,
    issuer: String,
    authority: String,
    profile: String,
    previous: Option<String>,
    pub signature: String,
}

impl Review {
    fn message(&self) -> Result<Vec<u8>> {
        canonical(&(
            "monarr.mycelium.rescue-correction.review.v1",
            &self.decision,
            &self.ack,
            &self.claim_digest,
            &self.issuer,
            &self.authority,
            &self.profile,
            &self.previous,
        ))
    }

    fn check(&self, c: &Claim, issuer: &str, authority: &str) -> Result<()> {
        let a = &c.award;
        let d = &self.decision;
        let mut keys = BTreeSet::new();
        for public in [issuer, authority, &a.profile_id, &a.grant.member_key] {
            if !keys.insert(key(public)?) {
                return Err(HELD);
            }
        }
        if self.issuer != issuer
            || self.authority != authority
            || self.profile != a.profile_id
            || d.id != a.id
            || !valid_hex(&d.id, 32)
            || !valid_hex(&a.grant.swarm_id, 64)
            || !valid_hex(&d.reference, 64)
            || d.reference.bytes().all(|b| b == b'0')
            || self.claim_digest != digest(c)?
            || a.authorized_mbp < 0
            || a.approved_at <= 0
            || !(a.approved_at..=Utc::now().timestamp()).contains(&d.decided_at)
            || match (&d.action, &self.previous) {
                (Action::Reverse, None) => false,
                (Action::Restore, Some(hash)) => !valid_hex(hash, 64),
                _ => true,
            }
        {
            return Err(HELD);
        }
        verify(authority, &a.signing_bytes()?, &c.signature)?;
        Posting::new(c)?.verify(&self.ack)
    }

    fn verify(&self, c: &Claim, issuer: &str, authority: &str) -> Result<()> {
        self.check(c, issuer, authority)?;
        verify(issuer, &self.message()?, &self.signature)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub review: Review,
    pub signature: String,
}

impl Order {
    pub fn action(&self) -> Action {
        self.review.decision.action
    }
    pub fn prior(&self) -> Option<&str> {
        self.review.previous.as_deref()
    }
    pub fn authority(&self) -> &str {
        &self.review.authority
    }
    pub fn decided_at(&self) -> i64 {
        self.review.decision.decided_at
    }

    fn message(r: &Review) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.rescue-correction.order.v1", r))
    }

    fn verify(&self, c: &Claim, issuer: &str, authority: &str) -> Result<()> {
        self.review.verify(c, issuer, authority)?;
        verify(authority, &Self::message(&self.review)?, &self.signature)
    }
}

impl Trust {
    fn expected_review(
        &self,
        c: &Claim,
        ack: &Acknowledgment,
        d: &Decision,
        previous: Option<&Order>,
    ) -> Result<Review> {
        self.validate()?;
        if self.swarm_id != c.award.grant.swarm_id {
            return Err(HELD);
        }
        let prior = match (d.action, previous) {
            (Action::Reverse, None) => None,
            (Action::Restore, Some(order)) => {
                order.verify(c, &self.issuer_key, &self.authority_key)?;
                if order.action() != Action::Reverse
                    || order.review.ack != *ack
                    || order.decided_at() > d.decided_at
                    || order.review.decision.reference == d.reference
                {
                    return Err(HELD);
                }
                Some(digest(order)?)
            }
            _ => return Err(HELD),
        };
        let review = Review {
            decision: d.clone(),
            ack: ack.clone(),
            claim_digest: digest(c)?,
            profile: c.award.profile_id.clone(),
            issuer: self.issuer_key.clone(),
            authority: self.authority_key.clone(),
            previous: prior,
            signature: String::new(),
        };
        review.check(c, &self.issuer_key, &self.authority_key)?;
        Ok(review)
    }

    /// The reviewer holds neither a settlement key nor a user profile key.
    pub fn review_correction(
        &self,
        c: &Claim,
        ack: &Acknowledgment,
        d: &Decision,
        previous: Option<&Order>,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<Option<Review>> {
        let mut review = self.expected_review(c, ack, d, previous)?;
        let Some(key) = signer else { return Ok(None) };
        if key.public_key_b64() != self.issuer_key {
            return Err(HELD);
        }
        review.signature = key.sign_b64(&review.message()?);
        Ok(Some(review))
    }

    pub fn verify_correction_review(
        &self,
        c: &Claim,
        ack: &Acknowledgment,
        d: &Decision,
        previous: Option<&Order>,
        review: &Review,
    ) -> Result<()> {
        let mut expected = self.expected_review(c, ack, d, previous)?;
        expected.signature.clone_from(&review.signature);
        if &expected != review {
            return Err(HELD);
        }
        review.verify(c, &self.issuer_key, &self.authority_key)
    }
}

/// Can only be constructed after the wallet's own audit. A preview or
/// a shortfall cannot be turned into a successful accounting receipt.
#[derive(Debug, Serialize)]
pub struct Adjustment {
    pub id: String,
    pub action: Action,
    pub posted: bool,
    pub replayed: bool,
    pub amount_mbp: i64,
    pub shortfall_mbp: i64,
    #[serde(skip)]
    confirmation: Option<(String, Confirmation)>,
}

impl Adjustment {
    fn new(order: &Order, posted: bool, replayed: bool, shortfall_mbp: i64) -> Result<Self> {
        let amount_mbp = order.review.ack.amount_mbp;
        if !(0..=amount_mbp).contains(&shortfall_mbp)
            || (shortfall_mbp != 0 && posted)
            || (replayed && !posted)
        {
            return Err(HELD);
        }
        let confirmation = if posted {
            Some((order.review.profile.clone(), Confirmation::new(order)?))
        } else {
            None
        };
        Ok(Self {
            id: order.review.decision.id.clone(),
            action: order.action(),
            posted,
            replayed,
            shortfall_mbp,
            amount_mbp,
            confirmation,
        })
    }

    pub fn acknowledge(&self, signer: &SwarmSigningKey) -> Result<Confirmation> {
        let (profile, mut ack) = self.confirmation.clone().ok_or(HELD)?;
        if signer.public_key_b64() != profile {
            return Err(HELD);
        }
        ack.signature = signer.sign_b64(&ack.message()?);
        Ok(ack)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Confirmation {
    pub id: String,
    pub action: Action,
    pub amount_mbp: i64,
    pub order_digest: String,
    pub signature: String,
}

impl Confirmation {
    fn new(order: &Order) -> Result<Self> {
        Ok(Self {
            id: order.review.decision.id.clone(),
            action: order.action(),
            amount_mbp: order.review.ack.amount_mbp,
            order_digest: digest(order)?,
            signature: String::new(),
        })
    }
    fn message(&self) -> Result<Vec<u8>> {
        canonical(&(
            "monarr.mycelium.rescue-correction.confirm.v1",
            &self.id,
            self.action,
            self.amount_mbp,
            &self.order_digest,
        ))
    }
    fn verify(&self, order: &Order) -> Result<()> {
        let mut expected = Self::new(order)?;
        expected.signature.clone_from(&self.signature);
        if *self != expected {
            return Err(HELD);
        }
        verify(&order.review.profile, &self.message()?, &self.signature)
    }
}
