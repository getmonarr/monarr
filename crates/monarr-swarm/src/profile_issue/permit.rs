//! Profile issuer attestation for the *two* endpoints of an authenticated
//! TLS connection. Membership records and mailbox details never cross it.
//! Local CAPMail sessions and per-file exports are separate requirements.
type Result<T> = std::result::Result<T, &'static str>;
use chrono::{DateTime, Utc};
use monarr_swarm_crypto::{
    decode_ed25519_pubkey_b64, validate_hex32, verify_ed25519_b64, SwarmSigningKey,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_SECONDS: i64 = 3600;
const DAY: i64 = 86_400;
const HELD: &str = "transport_approval_required";
const DOMAIN: &str = "monarr.mycelium.pair-approval.v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permit {
    pub local_sha256: String,
    pub peer_sha256: String,
    pub governance_generation: u64,
    pub export: bool,
    pub receive: bool,
    approval: String,
    issued_at: i64,
    pub expires_at: i64,
    signature: String,
}

pub struct Pairing<'a> {
    pub local: &'a str,
    pub peer: &'a str,
    pub generation: u64,
    pub scopes: &'a [String],
}

fn approval(signature: &str) -> String {
    hex::encode(Sha256::digest(signature.as_bytes()))
}

pub(super) fn distinct_routes(local: &str, peer: &str, sender: &str, recipient: &str) -> bool {
    let pins = [local, peer, sender, recipient];
    pins.iter()
        .enumerate()
        .all(|(i, pin)| validate_hex32(pin, "route").is_ok() && !pins[..i].contains(pin))
}

fn next_day(at: i64) -> i64 {
    (at.div_euclid(DAY) + 1).saturating_mul(DAY)
}

impl Permit {
    fn message(&self, swarm: &str) -> Vec<u8> {
        serde_json::json!([
            DOMAIN,
            swarm,
            self.local_sha256,
            self.peer_sha256,
            self.governance_generation,
            self.export,
            self.receive,
            self.approval,
            self.issued_at,
            self.expires_at
        ])
        .to_string()
        .into_bytes()
    }

    pub fn issue(
        issuer: &SwarmSigningKey,
        swarm: &str,
        access_signature: &str,
        pair: Pairing<'_>,
        valid_until: DateTime<Utc>,
    ) -> Result<Self> {
        Self::issue_at(
            issuer,
            swarm,
            access_signature,
            pair,
            valid_until,
            Utc::now(),
        )
    }

    pub(super) fn issue_at(
        issuer: &SwarmSigningKey,
        swarm: &str,
        access_signature: &str,
        pair: Pairing<'_>,
        valid_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let issued_at = now.timestamp();
        let mut permit = Self {
            local_sha256: pair.local.into(),
            peer_sha256: pair.peer.into(),
            governance_generation: pair.generation,
            export: pair.scopes.iter().any(|s| s == "export"),
            receive: pair.scopes.iter().any(|s| s == "receive"),
            approval: approval(access_signature),
            issued_at,
            expires_at: valid_until
                .timestamp()
                .min(issued_at + MAX_SECONDS)
                .min(next_day(issued_at)),
            signature: String::new(),
        };
        permit.signature = issuer.sign_b64(&permit.message(swarm));
        permit.verify(&issuer.public_key_b64(), swarm)?;
        Ok(permit)
    }

    pub fn verify(&self, issuer: &str, swarm: &str) -> Result<()> {
        if self.local_sha256 == self.peer_sha256
            || (!self.export && !self.receive)
            || self.expires_at <= self.issued_at
            || self.expires_at.saturating_sub(self.issued_at) > MAX_SECONDS
        {
            return Err(HELD);
        }
        for pin in [&self.local_sha256, &self.peer_sha256, &self.approval] {
            validate_hex32(pin, "approval").map_err(|_| HELD)?;
        }
        let issuer = decode_ed25519_pubkey_b64(issuer).map_err(|_| HELD)?;
        verify_ed25519_b64(&issuer, &self.message(swarm), &self.signature).map_err(|_| HELD)
    }

    pub fn binds(
        &self,
        signature: &str,
        peer: Option<&str>,
        scopes: &[String],
        limit: DateTime<Utc>,
    ) -> bool {
        self.approval == approval(signature)
            && Some(self.peer_sha256.as_str()) == peer
            && self.export == scopes.iter().any(|s| s == "export")
            && self.receive == scopes.iter().any(|s| s == "receive")
            && self.expires_at <= limit.timestamp()
    }

    // The outgoing peer only sees its own signed transfer permit. The
    // commitment pins the original approval without disclosing its endpoints.
    fn handoff_commitment_input(&self) -> String {
        format!("monarr.mycelium.handoff.v1/{}", self.signature)
    }

    pub(super) fn issue_handoff(
        &self,
        issuer: &SwarmSigningKey,
        swarm: &str,
        route: &super::Handoff,
    ) -> Result<Self> {
        let permit = Self::issue_at(
            issuer,
            swarm,
            &self.handoff_commitment_input(),
            Pairing {
                local: &route.local_sha256,
                peer: &route.peer_sha256,
                generation: self.governance_generation,
                scopes: &["export".into()],
            },
            DateTime::from_timestamp(self.expires_at, 0).ok_or(HELD)?,
            DateTime::from_timestamp(self.issued_at, 0).ok_or(HELD)?,
        )?;
        if !permit.binds_handoff(self) {
            return Err(HELD);
        }
        Ok(permit)
    }

    /// Check the relationship between two permits. The caller must verify
    /// both signatures, the primary access grant and current authorization
    /// for the exact configured downstream endpoints separately.
    pub fn binds_handoff(&self, primary: &Permit) -> bool {
        primary.receive
            && !primary.export
            && self.export
            && !self.receive
            && self.governance_generation == primary.governance_generation
            && self.issued_at == primary.issued_at
            && self.expires_at == primary.expires_at
            && self.expires_at <= next_day(self.issued_at)
            && distinct_routes(
                &primary.local_sha256,
                &primary.peer_sha256,
                &self.local_sha256,
                &self.peer_sha256,
            )
            && self.approval == approval(&primary.handoff_commitment_input())
    }

    /// Also constrain older, correctly signed permits which span midnight.
    /// Their signatures still need to verify when renewing the predecessor.
    pub fn effective_expiry(&self) -> i64 {
        self.expires_at.min(next_day(self.issued_at))
    }

    /// For a newly returned, signature-checked permit only. This waits
    /// for the local clock and conveys no authority to use the permit.
    pub async fn await_issue(&self) -> bool {
        let (Some(start), Some(end)) = (
            DateTime::from_timestamp(self.issued_at, 0),
            DateTime::from_timestamp(self.effective_expiry(), 0),
        ) else {
            return false;
        };
        crate::live::timing::await_issue(start, end).await
    }

    /// A successor for tomorrow cannot be obtained before the UTC cutover.
    /// The worker schedules that boundary independently of early renewal.
    pub fn early_renewal_limit(&self) -> Option<i64> {
        (self.expires_at < next_day(self.issued_at)).then_some(self.expires_at)
    }

    pub fn standing_today(
        lease: &monarr_swarm_crypto::certs::SwarmStandingLease,
        now: DateTime<Utc>,
    ) -> bool {
        lease.issued_at.date_naive() == now.date_naive()
            && u64::try_from(now.timestamp().div_euclid(DAY)) == Ok(lease.operational_epoch_day)
    }

    pub fn matches_standing(
        &self,
        lease: &monarr_swarm_crypto::certs::SwarmStandingLease,
        now: DateTime<Utc>,
    ) -> bool {
        self.issued_at.div_euclid(DAY) == now.timestamp().div_euclid(DAY)
            && Self::standing_today(lease, now)
    }

    fn current_at(&self, now: i64) -> bool {
        self.issued_at <= now && now < self.effective_expiry()
    }

    pub fn permits(&self, role: &str, local: &str, peer: &str, generation: u64) -> bool {
        self.current_at(Utc::now().timestamp())
            && self.governance_generation == generation
            && self.local_sha256 == local
            && self.peer_sha256 == peer
            && match role {
                "export" => self.export,
                "receive" => self.receive,
                _ => false,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fast_issuer_permit_is_held_until_the_signed_second() {
        let issuer = SwarmSigningKey::generate().unwrap();
        let swarm = "42".repeat(32);
        let local = "aa".repeat(32);
        let peer = "bb".repeat(32);
        let now = Utc::now().timestamp();
        let left = next_day(now) - now;
        if left < 6 {
            tokio::time::sleep(std::time::Duration::from_secs(left as u64 + 1)).await;
        }
        let issue = |start| {
            Permit::issue_at(
                &issuer,
                &swarm,
                "approval",
                Pairing {
                    local: &local,
                    peer: &peer,
                    generation: 1,
                    scopes: &["receive".into()],
                },
                DateTime::from_timestamp(start + 120, 0).unwrap(),
                DateTime::from_timestamp(start, 0).unwrap(),
            )
            .unwrap()
        };
        let now = Utc::now().timestamp();
        assert!(!issue(now + 90).await_issue().await);
        assert!(!issue(now - 120).await_issue().await);
        let permit = issue(now + 2);
        assert!(!permit.permits("receive", &local, &peer, 1));
        assert!(permit.await_issue().await);
        assert!(permit.permits("receive", &local, &peer, 1));
        assert!(!permit.permits("export", &local, &peer, 1));
        assert!(!permit.permits("receive", &local, &peer, 2));
    }

    #[test]
    fn new_and_legacy_pairings_stop_at_midnight_without_an_early_renewal_loop() {
        let issuer = SwarmSigningKey::generate().unwrap();
        let swarm = "42".repeat(32);
        let midnight = 21_001 * DAY;
        let issue = |at, end| {
            Permit::issue_at(
                &issuer,
                &swarm,
                "approval",
                Pairing {
                    local: &"ab".repeat(32),
                    peer: &"cd".repeat(32),
                    generation: 1,
                    scopes: &["export".into()],
                },
                DateTime::from_timestamp(end, 0).unwrap(),
                DateTime::from_timestamp(at, 0).unwrap(),
            )
            .unwrap()
        };
        let mut previous = issue(midnight - 90, midnight + 120);
        assert_eq!(previous.expires_at, midnight);
        assert!(previous.current_at(midnight - 1));
        assert!(!previous.current_at(midnight));
        assert_eq!(previous.early_renewal_limit(), None);
        // Simulate the former issuer's signed expiry. This is still a valid
        // predecessor for renewal, never a valid stream on the following day.
        previous.expires_at = midnight + 120;
        previous.signature = issuer.sign_b64(&previous.message(&swarm));
        previous.verify(&issuer.public_key_b64(), &swarm).unwrap();
        assert_eq!(previous.effective_expiry(), midnight);
        assert!(previous.current_at(midnight - 1));
        assert!(!previous.current_at(midnight));
        assert_eq!(previous.early_renewal_limit(), None);
        let today = issue(midnight, midnight + 21_600);
        assert!(!today.current_at(midnight - 1));
        assert!(today.current_at(midnight));
        assert_eq!(today.early_renewal_limit(), Some(midnight + MAX_SECONDS));
        let short = issue(midnight - 90, midnight - 10);
        assert_eq!(short.early_renewal_limit(), Some(midnight - 10));
        assert!(!short.current_at(midnight - 10));
    }
}
