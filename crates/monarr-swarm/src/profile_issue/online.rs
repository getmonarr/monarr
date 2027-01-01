//! A node requests a new profile grant after a successful quorum renewal.
//! The issuer alone supplies the mailbox, endpoint, profile key and scopes.
use super::*;
use monarr_swarm_crypto::{
    canonical_json_bytes,
    certs::{StandingState, SwarmMemberCert},
    genesis::SwarmGenesis,
    governance::DOMAIN_GOV_CHECKPOINT,
    verify_ed25519_b64,
};
use monarr_swarm_econ::SubnetPrefix;
use serde::Serialize;
use uuid::Uuid;

const REQUEST_DOMAIN: &str = "monarr.mycelium.profile-request.v1";
const MAX_POLICY_SECONDS: i64 = 31 * 86_400;
const REQUEST_SKEW_SECONDS: u64 = 60;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    payload: Payload,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    domain: String,
    swarm_id: String,
    member_id: String,
    governance_generation: u64,
    nonce: String,
    issued_at: i64,
    lease: String,
    membership: Membership,
}

// Only these public proofs may cross the boundary from the renewal result.
// Never serialize a caller's arbitrary JSON object into a profile request.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Membership {
    genesis: SigEnvelope<SwarmGenesis>,
    certificate: SwarmMemberCert,
    subnet_attestations: Vec<SigEnvelope<SubnetProof>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubnetProof {
    lease_id: Uuid,
    member_cert_id: Uuid,
    subnet: SubnetPrefix,
}

fn random_id(raw: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(raw).ok()?;
    (id.to_string() == raw
        && id.get_version() == Some(uuid::Version::Random)
        && id.get_variant() == uuid::Variant::RFC4122)
        .then_some(id)
}

impl Payload {
    fn standing(&self, node_key: &str, now: DateTime<Utc>) -> Option<SwarmStandingLease> {
        let day = now.timestamp().div_euclid(86_400);
        let lease = SwarmStandingLease::decode(&self.lease).ok()?;
        let cert = &self.membership.certificate;
        if self.domain != REQUEST_DOMAIN
            || self.issued_at.div_euclid(86_400) != day
            || self.issued_at.abs_diff(now.timestamp()) > REQUEST_SKEW_SECONDS
            || random_id(&self.member_id)? != cert.cert_id
            || cert.member_ed25519_pubkey_b64 != node_key
            || cert.cert_id != lease.member_cert_id
            || self.swarm_id != lease.swarm_id_hex
            || lease.issued_at.date_naive() != now.date_naive()
            || self.issued_at < lease.issued_at.timestamp()
            || self.issued_at >= lease.expires_at.timestamp()
            || lease.issued_at > now
            || lease.expires_at <= now
            || lease.operational_epoch_day != u64::try_from(day).ok()?
            || lease.standing_state != StandingState::Active
            || lease.sealed_epoch_psk_b64.is_some()
            || lease.encode().ok()? != self.lease
            || self.membership.subnet_attestations.is_empty()
            || self.membership.subnet_attestations.iter().any(|a| {
                a.payload.member_cert_id != cert.cert_id || a.payload.lease_id != lease.lease_id
            })
        {
            return None;
        }
        Some(lease)
    }
}

/// Sign only the renewed lease and its public enrollment proofs. The node
/// key stays local, as do the CAPMail credentials and the operational key.
pub fn sign_request(
    signer: &SwarmSigningKey,
    swarm: &str,
    member_id: &str,
    generation: u64,
    lease: &str,
    membership: &Value,
    now: DateTime<Utc>,
) -> Option<Value> {
    if lease.len() > monarr_swarm_crypto::MAX_ENVELOPE_BYTES {
        return None;
    }
    let proofs: Membership = serde_json::from_value(membership.clone()).ok()?;
    if serde_json::to_value(&proofs).ok()? != *membership
        || hex::encode(SwarmGenesis::verify_genesis_envelope(&proofs.genesis).ok()?) != swarm
    {
        return None;
    }
    let payload = Payload {
        domain: REQUEST_DOMAIN.into(),
        swarm_id: swarm.into(),
        member_id: member_id.into(),
        governance_generation: generation,
        nonce: Uuid::new_v4().to_string(),
        issued_at: now.timestamp(),
        lease: lease.into(),
        membership: proofs,
    };
    payload.standing(&signer.public_key_b64(), now)?;
    let bytes = Zeroizing::new(canonical_json_bytes(&payload).ok()?);
    if bytes.len() > PROFILE_LIMIT {
        return None;
    }
    let request = serde_json::to_value(Request {
        payload,
        signature: signer.sign_b64(&bytes),
    })
    .ok()?;
    let encoded = Zeroizing::new(serde_json::to_vec(&request).ok()?);
    (encoded.len() <= PROFILE_LIMIT).then_some(request)
}

impl Policy {
    fn online(
        policy_bytes: &[u8],
        signer: &SwarmSigningKey,
        swarm: &str,
        node_key: &str,
        generation: u64,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        let policy = Self::parse(policy_bytes, signer)?;
        let seconds = policy.expires_at?.checked_sub(now.timestamp())?;
        if !(1..=MAX_POLICY_SECONDS).contains(&seconds)
            || !valid_mailbox(policy.mailbox.as_deref()?)
            || policy.member_key != node_key
            || policy.swarm_id != swarm
            || policy.governance_generation != Some(generation)
            || generation > 64
        {
            return None;
        }
        let root = decode_ed25519_pubkey_b64(&policy.root_key).ok()?;
        for (i, checkpoint) in policy.governance.iter().enumerate() {
            let cp = &checkpoint.payload;
            if cp.generation != i as u64 + 1
                || cp.issued_at > now
                || cp.active_root_pubkey_b64 != policy.root_key
            {
                return None;
            }
            checkpoint
                .verify(&root, DOMAIN_GOV_CHECKPOINT, swarm)
                .ok()?;
        }
        Some(policy)
    }
}

/// Check local pins at startup. The issuer verifies genesis, governance
/// transitions, active roles and quorum with each request's enrollment.
pub fn validate_policy(
    policy_bytes: &[u8],
    signer: &SwarmSigningKey,
    swarm: &str,
    node_key: &str,
    generation: u64,
) -> bool {
    Policy::online(
        policy_bytes,
        signer,
        swarm,
        node_key,
        generation,
        Utc::now(),
    )
    .is_some()
}

fn authenticated_request(
    request: &[u8],
    swarm: &str,
    member_id: &str,
    node_key: &str,
    generation: u64,
) -> Option<(Uuid, Payload)> {
    if request.len() > PROFILE_LIMIT {
        return None;
    }
    let signed: Request = serde_json::from_slice(request).ok()?;
    // Typed parsers can normalize UUID and timestamp spellings. Require the
    // exact signed values even when more than one spelling would parse.
    if serde_json::to_value(&signed).ok()? != serde_json::from_slice::<Value>(request).ok()? {
        return None;
    }
    let Request { payload, signature } = signed;
    if payload.domain != REQUEST_DOMAIN
        || payload.swarm_id != swarm
        || payload.member_id != member_id
        || payload.governance_generation != generation
        || signature.len() != 86
    {
        return None;
    }
    let nonce = random_id(&payload.nonce)?;
    let key = decode_ed25519_pubkey_b64(node_key).ok()?;
    let bytes = Zeroizing::new(canonical_json_bytes(&payload).ok()?);
    verify_ed25519_b64(&key, &bytes, &signature).ok()?;
    Some((nonce, payload))
}

/// A member and coordinator can both be ahead of the profile issuer. Only
/// a signed request for the pinned member may occupy the brief wait. This
/// does not authorize a grant. The issuer must read its pins and call
/// `issue_request` with a fresh UTC sample after the wait.
pub async fn await_request_start(
    request: &[u8],
    swarm: &str,
    member_id: &str,
    node_key: &str,
    generation: u64,
) -> Option<()> {
    let (_, payload) = authenticated_request(request, swarm, member_id, node_key, generation)?;
    let lease = SwarmStandingLease::decode(&payload.lease).ok()?;
    if payload.issued_at < lease.issued_at.timestamp()
        || payload.issued_at >= lease.expires_at.timestamp()
        || lease.operational_epoch_day
            != u64::try_from(payload.issued_at.div_euclid(86_400)).ok()?
    {
        return None;
    }
    crate::live::timing::await_issue(lease.issued_at, lease.expires_at)
        .await
        .then_some(())
}

/// The caller must atomically consume the nonce and recheck its private
/// authorization before releasing these bytes to the authenticated client.
#[allow(clippy::too_many_arguments)]
pub fn issue_request(
    policy_bytes: &[u8],
    signer: &SwarmSigningKey,
    request: &[u8],
    swarm: &str,
    member_id: &str,
    node_key: &str,
    generation: u64,
    now: DateTime<Utc>,
) -> Option<(Uuid, Zeroizing<Vec<u8>>)> {
    let (nonce, payload) = authenticated_request(request, swarm, member_id, node_key, generation)?;
    let policy = Policy::online(policy_bytes, signer, swarm, node_key, generation, now)?;
    let lease = payload.standing(node_key, now)?;
    if lease.expires_at > DateTime::from_timestamp(policy.expires_at?, 0)?
        || nonce == lease.lease_id
        || nonce == lease.member_cert_id
    {
        return None;
    }
    let application = Application {
        mailbox: policy.mailbox.clone()?,
        membership: serde_json::to_value(payload.membership).ok()?,
    };
    let approval = policy.approve(signer, &application, &lease, now, true)?;
    Some((nonce, approval.config?))
}
