//! Separate witness and coordinator roles. The only inter-service message is a
//! signed member request plus the proposed lease ID and time. Both sides build
//! the grant independently from their own approved enrollment and daily epoch.
use super::{
    collect::Collector,
    files::Directory,
    service::{epoch, Config, Prepared},
};
use chrono::Utc;
use clap::ValueEnum;
use monarr_swarm::{profile_issue, renewal::issuance::Plan};
use monarr_swarm_crypto::SwarmSigningKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

const POLICY: &str = "policy.json";
const PEERS: &str = "witnesses.json";
const SIGNER: &str = "witness.der";
const ISSUER: &str = "issuer.pk8";
const ID: &str = "identity.json";
const LIMIT: usize = 256 * 1024;
pub(super) const PROFILE_LIMIT: usize = 128 * 1024;

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Role {
    /// Deliver only a previously issued package.
    Relay,
    /// Collect quorum approvals. This role has no signing key.
    Coordinator,
    /// Issue only this witness's partial approval.
    Witness,
    /// Issue profile access for one member using a dedicated online issuer key.
    ProfileIssuer,
}

impl Role {
    pub(super) fn route(self) -> &'static str {
        match self {
            Self::Witness => "/approve",
            Self::ProfileIssuer => "/profile",
            Self::Relay | Self::Coordinator => "/renew",
        }
    }
}

pub(super) enum Authority {
    Relay,
    Coordinator {
        peers: Box<Collector>,
        digest: blake3::Hash,
    },
    Witness {
        id: Uuid,
        identity: blake3::Hash,
        key: blake3::Hash,
    },
    ProfileIssuer {
        policy: blake3::Hash,
        key: blake3::Hash,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    request: Value,
    lease_id: Uuid,
    issued_at: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    id: Uuid,
}

pub(super) struct Pending {
    plan: Plan,
    proposal: Value,
    at: i64,
    policy_digest: blake3::Hash,
    daily: Option<epoch::Pin>,
    peers_digest: blake3::Hash,
}

fn unchanged(
    files: &Directory,
    path: &'static str,
    cap: usize,
    expected: blake3::Hash,
) -> Option<()> {
    (blake3::hash(&files.read(path, cap).ok()?) == expected).then_some(())
}

impl Authority {
    pub(super) fn open(role: Role, files: &Directory, cfg: &Config, token: &str) -> Option<Self> {
        match role {
            Role::Relay => Some(Self::Relay),
            Role::Coordinator => {
                let raw = files.read(PEERS, LIMIT).ok()?;
                let peers = Collector::open(&raw)?;
                if !peers.separate_from(token) {
                    return None;
                }
                Some(Self::Coordinator {
                    peers: Box::new(peers),
                    digest: blake3::hash(&raw),
                })
            }
            Role::Witness => {
                let raw = files.read(ID, 4096).ok()?;
                let identity: Identity = serde_json::from_slice(&raw).ok()?;
                let signer =
                    SwarmSigningKey::from_pkcs8_der(files.read(SIGNER, 4096).ok()?).ok()?;
                Some(Self::Witness {
                    id: identity.id,
                    identity: blake3::hash(&raw),
                    key: blake3::hash(signer.pkcs8_der()),
                })
            }
            Role::ProfileIssuer => {
                // Never discover a signing key from a profile or another role.
                let raw = files.read(POLICY, LIMIT).ok()?;
                let der = files.read(ISSUER, 1024).ok()?;
                let key = blake3::hash(&der);
                let signer = SwarmSigningKey::from_pkcs8_der(der).ok()?;
                profile_issue::validate_policy(
                    &raw,
                    &signer,
                    &cfg.swarm_id,
                    &cfg.node_pubkey_b64,
                    cfg.governance_generation,
                )
                .then_some(Self::ProfileIssuer {
                    policy: blake3::hash(&raw),
                    key,
                })
            }
        }
    }

    pub(super) fn prepare(&self, cfg: &Config, files: &Directory, body: &[u8]) -> Option<Prepared> {
        let now = Utc::now();
        let proposal: Proposal = match self {
            Self::Relay => return None,
            Self::ProfileIssuer { policy, key } => {
                if body.is_empty() || body.len() > PROFILE_LIMIT {
                    return None;
                }
                let raw = files.read(POLICY, LIMIT).ok()?;
                let der = files.read(ISSUER, 1024).ok()?;
                if blake3::hash(&raw) != *policy || blake3::hash(&der) != *key {
                    return None;
                }
                let signer = SwarmSigningKey::from_pkcs8_der(der).ok()?;
                let (nonce, grant) = profile_issue::issue_request(
                    &raw,
                    &signer,
                    body,
                    &cfg.swarm_id,
                    &cfg.member_id,
                    &cfg.node_pubkey_b64,
                    cfg.governance_generation,
                    now,
                )?;
                if grant.is_empty() || grant.len() > PROFILE_LIMIT {
                    return None;
                }
                // Do not release a signature until the nonce is durable.
                // Key or policy rotation requires an explicit restart.
                files.reserve(nonce, now.timestamp()).ok()?;
                unchanged(files, ISSUER, 1024, *key)?;
                unchanged(files, POLICY, LIMIT, *policy)?;
                return Some(Prepared::Profile(grant));
            }
            Self::Coordinator { digest, .. } => {
                unchanged(files, PEERS, LIMIT, *digest)?;
                Proposal {
                    request: serde_json::from_slice(body).ok()?,
                    lease_id: Uuid::new_v4(),
                    issued_at: now.timestamp(),
                }
            }
            Self::Witness { .. } => serde_json::from_slice(body).ok()?,
        };
        let policy = files.read(POLICY, LIMIT).ok()?;
        let external = epoch::read(files, &policy, now).ok()?;
        let daily = external.as_ref().map(epoch::Daily::pin);
        let plan = Plan::prepare_with_epoch(
            &policy,
            external.as_ref().map(|slot| slot.document.as_slice()),
            &proposal.request,
            proposal.lease_id,
            proposal.issued_at,
            now,
        )
        .ok()?;
        drop(external);
        if !plan.matches(
            &cfg.swarm_id,
            &cfg.member_id,
            &cfg.node_pubkey_b64,
            cfg.governance_generation,
        ) {
            return None;
        }
        let policy_digest = blake3::hash(&policy);
        files
            .reserve_at(plan.nonce(), now.timestamp(), Some(plan.epoch_pin()))
            .ok()?;
        match self {
            Self::Relay | Self::ProfileIssuer { .. } => None,
            Self::Coordinator { digest, .. } => Some(Prepared::Issue(Box::new(Pending {
                plan,
                at: proposal.issued_at,
                proposal: serde_json::to_value(proposal).ok()?,
                policy_digest,
                daily,
                peers_digest: *digest,
            }))),
            Self::Witness { id, identity, key } => {
                unchanged(files, ID, 4096, *identity)?;
                let der = files.read(SIGNER, 4096).ok()?;
                if blake3::hash(&der) != *key {
                    return None;
                }
                let signer = SwarmSigningKey::from_pkcs8_der(der).ok()?;
                let share = plan.approve(*id, &signer).ok()?;
                unchanged(files, ID, 4096, *identity)?;
                unchanged(files, SIGNER, 4096, *key)?;
                unchanged(files, POLICY, LIMIT, policy_digest)?;
                if let Some(pin) = daily {
                    pin.check(files, Utc::now())?;
                }
                let bytes = serde_json::to_vec(&share).ok()?;
                (bytes.len() <= 8192).then_some(Prepared::Reply(bytes))
            }
        }
    }

    pub(super) async fn collect(&self, job: &mut Pending) -> Option<()> {
        let Self::Coordinator { peers, .. } = self else {
            return None;
        };
        peers.collect(&mut job.plan, &job.proposal).await
    }
}

impl Pending {
    pub(super) fn finish(self, files: &Directory) -> Option<Vec<u8>> {
        // Withdrawing the operator's policy or changing the roster while a
        // witness is in flight must stop release even with a complete quorum.
        let now = Utc::now().timestamp();
        if !(0..=7).contains(&(now - self.at)) || now.div_euclid(86400) != self.at.div_euclid(86400)
        {
            return None;
        }
        unchanged(files, PEERS, LIMIT, self.peers_digest)?;
        unchanged(files, POLICY, LIMIT, self.policy_digest)?;
        if let Some(pin) = self.daily {
            pin.check(files, Utc::now())?;
        }
        let grant = self.plan.finish().ok()?;
        let bytes = serde_json::to_vec(&grant).ok()?;
        (bytes.len() <= LIMIT).then_some(bytes)
    }
}
