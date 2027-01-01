//! Automatic swarm-wide publication using the existing two-round exchange.
//! The publisher holds no supernode signing key. Each independently authorized
//! participant derives the key, then signs an additional confirmation binding
//! that secret to the exact roster and summary. Only the complete fixed panel
//! can publish. Member-specific issuance checks remain a separate decision.
use crate::{collect::Collector, files::Directory};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use monarr_core::SecretString;
use monarr_swarm::renewal::governance::{Checkpoint, VerifiedRoster};
use monarr_swarm_crypto::{
    canonical_json_bytes,
    certs::{
        adaptive_witness_quorum, PskEpochSession, PskRound1Commit as Commit, PskRound2Seal as Seal,
        SwarmOperationalEpochSummary as Summary, SwarmSupernodeCert as Cert, WitnessSignature,
    },
    decode_ed25519_pubkey_b64,
    genesis::SwarmGenesis,
    verify_ed25519_b64, SigEnvelope, SwarmSigningKey,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io;
use uuid::Uuid;
use zeroize::Zeroizing;

mod journal;
mod protocol;
mod publisher;
mod signer;
use journal::Journal;
pub(crate) use publisher::publish;
pub(crate) use signer::Signer;

#[cfg(test)]
mod tests;

const POLICY: &str = "epoch-policy.json";
const MAX: usize = 256 * 1024;
const DAY: i64 = 86_400;
const BODY: &str = "monarr.swarm.epoch.publication.v1";

fn pack<T: Serialize>(value: &T) -> Option<Zeroizing<Vec<u8>>> {
    Some(Zeroizing::new(serde_json::to_vec(value).ok()?))
}

fn digest(raw: &[u8]) -> String {
    blake3::hash(raw).to_hex().to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    swarm_id: String,
    genesis: SigEnvelope<SwarmGenesis>,
    governance_generation: u64,
    #[serde(default)]
    governance: Vec<Checkpoint>,
    participants: Vec<Uuid>,
    valid_from: i64,
    valid_until: i64,
    revision: u32,
}

struct Approved {
    raw: blake3::Hash,
    roster: VerifiedRoster,
    policy: Policy,
    now: i64,
}

// Immutable context shared by the panel. Local authorization windows may
// differ. The publisher cannot widen them or choose another participant.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    swarm_id: String,
    governance_digest: String,
    participants: Vec<Uuid>,
    day: u64,
    revision: u32,
    issued_at: i64,
}

impl Ticket {
    fn slot(&self) -> (u64, u32) {
        (self.day, self.revision)
    }
}

impl Approved {
    fn load(dir: &Directory, now: DateTime<Utc>) -> Option<Self> {
        let raw = dir.read(POLICY, MAX).ok()?;
        let policy: Policy = serde_json::from_slice(&raw).ok()?;
        let ids = &policy.participants;
        if !(3..=8).contains(&ids.len())
            || !ids.windows(2).all(|pair| pair[0] < pair[1])
            || !(policy.valid_from..policy.valid_until).contains(&now.timestamp())
            || policy.valid_until.checked_sub(policy.valid_from)? > 180 * DAY
        {
            return None;
        }
        let roster = VerifiedRoster::verify(
            &policy.genesis,
            &policy.swarm_id,
            policy.governance_generation,
            &policy.governance,
            now,
        )
        .ok()?;
        let head = Self {
            raw: blake3::hash(&raw),
            roster,
            policy,
            now: now.timestamp(),
        };
        let mut keys = std::collections::BTreeSet::new();
        if head.ids().len() < adaptive_witness_quorum(head.all().len()).ok()?.threshold {
            return None;
        }
        for id in head.ids() {
            let cert = head.cert(*id)?;
            if cert.issued_at > now
                || cert.expires_at <= now
                || !keys.insert(decode_ed25519_pubkey_b64(&cert.ed25519_pubkey_b64).ok()?)
            {
                return None;
            }
        }
        Some(head)
    }

    fn all(&self) -> &[Cert] {
        self.roster.roster()
    }

    fn ids(&self) -> &[Uuid] {
        &self.policy.participants
    }

    fn cert(&self, id: Uuid) -> Option<&Cert> {
        self.ids().binary_search(&id).ok()?;
        self.all()
            .iter()
            .find(|c| c.cert_id == id && c.tree_depth == 0)
    }

    fn ticket(&self, issued_at: i64) -> Option<Ticket> {
        let day = u64::try_from(self.now.div_euclid(DAY)).ok()?;
        let issued = DateTime::from_timestamp(issued_at, 0)?;
        if issued_at < self.policy.valid_from
            || issued_at > self.now
            || issued_at.div_euclid(DAY) != self.now.div_euclid(DAY)
            || issued < self.roster.effective_at()
            || issued < self.policy.genesis.payload.not_before_utc
            || self
                .ids()
                .iter()
                .any(|id| self.cert(*id).is_none_or(|c| c.issued_at > issued))
        {
            return None;
        }
        Some(Ticket {
            swarm_id: self.policy.swarm_id.clone(),
            governance_digest: self.roster.digest(),
            participants: self.ids().to_vec(),
            day,
            revision: self.policy.revision,
            issued_at,
        })
    }

    fn current(&self, dir: &Directory, ticket: &Ticket, now: DateTime<Utc>) -> Option<()> {
        let current = Self::load(dir, now)?;
        (current.raw == self.raw && current.ticket(ticket.issued_at)? == *ticket).then_some(())
    }
}
