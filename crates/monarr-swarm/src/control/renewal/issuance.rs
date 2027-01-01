//! On-demand renewal from a local authorization and detached witness approvals.
//! Each participant loads its own protected policy on each request. The
//! coordinator proposes only a random lease ID and a timestamp. No remote
//! participant chooses an identity, subnet, standing, epoch, key or lifetime.
//! A policy is an operator authorization for one already enrolled member,
//! with a fixed inline schedule or an independent UTC document from the
//! same verified roster. Withdraw the policy when authorization changes.
//! Callers must reserve the request nonce durably and recheck every input
//! before releasing a signature or grant.

use super::governance::{Checkpoint, VerifiedRoster};
use super::*;
use membership::{SubnetAttestation, DOMAIN_SUBNET};
use monarr_swarm_crypto::{genesis::SwarmGenesis, SigEnvelope, CLOCK_SKEW_SECS, PROTO_EPOCH_V1};
use monarr_swarm_econ::SubnetPrefix;
use std::collections::BTreeMap;
use std::time::Instant;

#[cfg(test)]
mod tests;

const APPROVAL_DOMAIN: &str = "monarr.swarm.renewal.approval.v1";
const PROPOSAL_WINDOW: u64 = 10;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authorization {
    swarm_id: String,
    governance_generation: u64,
    #[serde(default)]
    governance: Vec<Checkpoint>,
    genesis: SigEnvelope<SwarmGenesis>,
    certificate: SwarmMemberCert,
    subnet: SubnetPrefix,
    epoch: SwarmOperationalEpochSummary,
    epoch_psk: SecretString,
    next_epoch: Option<NextEpoch>,
    valid_from: i64,
    valid_until: i64,
    lease_seconds: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NextEpoch {
    epoch: SwarmOperationalEpochSummary,
    epoch_psk: SecretString,
}

// This separate, strict wire type forbids combining a daily source with
// any inline key, including an explicit null or an ignored "next" slot.
// The role's policy alone carries membership and authorization. A dated
// document cannot change those fields, the roster or a lease duration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DailyAuthorization {
    epoch_source: EpochSource,
    swarm_id: String,
    governance_generation: u64,
    #[serde(default)]
    governance: Vec<Checkpoint>,
    genesis: SigEnvelope<SwarmGenesis>,
    certificate: SwarmMemberCert,
    subnet: SubnetPrefix,
    valid_from: i64,
    valid_until: i64,
    lease_seconds: i64,
}

#[derive(Deserialize)]
enum EpochSource {
    #[serde(rename = "daily")]
    Daily,
}

impl Authorization {
    fn read(policy: &[u8], external: Option<&[u8]>) -> Result<Self> {
        let Some(document) = external else {
            return serde_json::from_slice(policy).map_err(|_| invalid());
        };
        if policy.len().saturating_add(document.len()) > 256 * 1024 {
            return Err(invalid());
        }
        let DailyAuthorization {
            epoch_source: EpochSource::Daily,
            swarm_id,
            governance_generation,
            governance,
            genesis,
            certificate,
            subnet,
            valid_from,
            valid_until,
            lease_seconds,
        } = serde_json::from_slice(policy).map_err(|_| invalid())?;
        let NextEpoch { epoch, epoch_psk } =
            serde_json::from_slice(document).map_err(|_| invalid())?;
        Ok(Self {
            swarm_id,
            governance_generation,
            governance,
            genesis,
            certificate,
            subnet,
            valid_from,
            valid_until,
            lease_seconds,
            epoch,
            epoch_psk,
            next_epoch: None,
        })
    }

    // Validate the entire schedule, then drop the unused secret before
    // constructing any vote, pin or grant. A summary signs the public beacon.
    // Independent approvals bind the selected PSK to this lease and roster.
    fn select_epoch(
        &mut self,
        verified: &VerifiedRoster,
        issued: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Zeroizing<[u8; 32]>> {
        let day = |t: DateTime<Utc>| u64::try_from(t.timestamp().div_euclid(86400)).ok();
        let verify = |epoch: &SwarmOperationalEpochSummary, psk: &SecretString| {
            let raw = psk.expose_secret();
            let mut key = Zeroizing::new([0u8; 32]);
            if day(epoch.issued_at) != Some(epoch.day)
                || epoch.issued_at < self.genesis.payload.not_before_utc
                || epoch.issued_at < verified.effective_at()
                || epoch
                    .committed_cert_ids
                    .iter()
                    .any(|id| !verified.roster().iter().any(|sn| sn.cert_id == *id))
                || raw.len() != 44
                || STANDARD.decode_slice(raw, &mut key[..]).ok() != Some(32)
                || *key == [0; 32]
            {
                return Err(invalid());
            }
            epoch
                .verify(&self.swarm_id, verified.roster())
                .map_err(|_| invalid())?;
            Ok(key)
        };
        let mut key = verify(&self.epoch, &self.epoch_psk)?;
        if let Some(next) = self.next_epoch.take() {
            if self.epoch.day.checked_add(1) != Some(next.epoch.day)
                || self.epoch_psk == next.epoch_psk
            {
                return Err(invalid());
            }
            let next_key = verify(&next.epoch, &next.epoch_psk)?;
            if day(now) == Some(next.epoch.day) {
                self.epoch = next.epoch;
                self.epoch_psk = next.epoch_psk;
                key = next_key;
            }
        }
        if day(issued) != Some(self.epoch.day)
            || self.epoch.issued_at > issued.min(now)
            || self.epoch.issued_at.date_naive() != now.date_naive()
        {
            return Err(invalid());
        }
        Ok(key)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    // Bind the receipt to the exact signed request and certificate. The three
    // individual proofs remain compatible with existing member verification.
    request_digest: String,
    certificate_digest: String,
    lease_signature: WitnessSignature,
    key_signature: WitnessSignature,
    subnet_attestation: SigEnvelope<SubnetAttestation>,
}

/// One in-flight issuance. It holds the private authorized epoch key, never
/// witness signing keys. No partial grant can be serialized from this type.
pub struct Plan {
    auth: Authorization,
    roster: Vec<SwarmSupernodeCert>,
    threshold: usize,
    nonce: Uuid,
    request_digest: String,
    certificate_digest: String,
    epoch_pin: EpochPin,
    head: Option<VerifiedRoster>,
    lease: SwarmStandingLease,
    subnet: SubnetAttestation,
    lease_bytes: Vec<u8>,
    key_bytes: Vec<u8>,
    approvals: BTreeMap<Uuid, Approval>,
    checked_at: DateTime<Utc>,
    started: Instant,
    request_time: i64,
}

/// Durable, non-secret record of which epoch this directory has accepted.
/// A new request cannot silently switch the directory to a different member.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EpochPin {
    member: Uuid,
    swarm: String,
    binding: Binding,
    #[serde(default)]
    history: Vec<String>,
}

impl EpochPin {
    pub fn accepts(&self, next: &Self) -> bool {
        let a = &self.binding;
        let b = &next.binding;
        self.member == next.member
            && self.swarm == next.swarm
            && next.history.starts_with(&self.history)
            && (a == b || ((b.day, b.rev) > (a.day, a.rev) && a.key_digest != b.key_digest))
    }
}

fn invalid() -> MonarrError {
    policy("renewal not authorized")
}

impl Plan {
    /// Verify the signed request and independently reconstruct all statements
    /// from a private authorization file. Times are Unix seconds in UTC.
    pub fn prepare(
        policy: &[u8],
        request: &Value,
        lease_id: Uuid,
        issued_at: i64,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        Self::prepare_with_epoch(policy, None, request, lease_id, issued_at, now)
    }

    /// The optional document is read by this authority from its own private
    /// directory. A peer can never supply an epoch or choose its filename.
    pub fn prepare_with_epoch(
        policy: &[u8],
        external: Option<&[u8]>,
        request: &Value,
        lease_id: Uuid,
        issued_at: i64,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let started = Instant::now();
        if policy.len() > 256 * 1024
            || lease_id.get_version() != Some(uuid::Version::Random)
            || lease_id.get_variant() != uuid::Variant::RFC4122
            || now.timestamp().abs_diff(issued_at) > PROPOSAL_WINDOW
            || now.timestamp().div_euclid(86400) != issued_at.div_euclid(86400)
        {
            return Err(invalid());
        }
        let mut auth = Authorization::read(policy, external)?;
        let cert = &auth.certificate;
        let swarm = &auth.swarm_id;
        let nonce = verify_renewal_request(
            request,
            &cert.member_ed25519_pubkey_b64,
            swarm,
            &cert.cert_id.to_string(),
            auth.governance_generation,
            now,
        )?;
        let request_time = request["payload"]["issued_at"]
            .as_i64()
            .ok_or_else(invalid)?;
        let genesis = &auth.genesis.payload;
        let issued = DateTime::from_timestamp(issued_at, 0).ok_or_else(invalid)?;
        if nonce == lease_id
            || request["payload"]["previous_lease_id"] == lease_id.to_string()
            || auth.valid_from > issued_at.min(now.timestamp())
            || auth.valid_until <= now.timestamp()
            || genesis.not_before_utc > now
            || genesis.not_before_utc > cert.issued_at
            || genesis.root_pubkey_b64 == cert.member_ed25519_pubkey_b64
            || auth.genesis.to_bounded_json().is_err()
            || hex::encode(
                SwarmGenesis::verify_genesis_envelope(&auth.genesis).map_err(|_| invalid())?,
            ) != *swarm
        {
            return Err(invalid());
        }
        let verified = VerifiedRoster::verify(
            &auth.genesis,
            swarm,
            auth.governance_generation,
            &auth.governance,
            now,
        )?;
        if issued < verified.effective_at() {
            return Err(invalid());
        }
        let key = auth.select_epoch(&verified, issued, now)?;
        let genesis = &auth.genesis.payload;
        let cert = &auth.certificate;
        let swarm = &auth.swarm_id;
        let epoch = &auth.epoch;
        let history = verified.history();
        let roster = verified.roster().to_vec();
        let head = (auth.governance_generation > 0).then_some(verified);
        let quorum = adaptive_witness_quorum(roster.len()).map_err(|_| invalid())?;
        if quorum.degraded_seed_only_strikes_paused
            || !(1..=quorum.lease_ttl_secs).contains(&auth.lease_seconds)
        {
            return Err(invalid());
        }
        let expiry = issued
            .checked_add_signed(Duration::seconds(auth.lease_seconds))
            .ok_or_else(invalid)?;
        if expiry <= now
            || expiry.timestamp() > auth.valid_until
            || cert.issued_at > issued.min(now)
            || cert.expires_at < expiry
            || cert
                .expires_at
                .checked_add_signed(Duration::seconds(CLOCK_SKEW_SECS))
                .is_none()
            || !roster
                .iter()
                .any(|sn| sn.cert_id == cert.cluster_anchor_cert_id)
            || roster.iter().any(|sn| sn.expires_at < expiry)
            || genesis.supernodes.iter().any(|sn| {
                sn.cert_id == cert.cert_id
                    || sn.ed25519_pubkey_b64 == cert.member_ed25519_pubkey_b64
            })
        {
            return Err(invalid());
        }
        cert.verify(swarm, &roster, now).map_err(|_| invalid())?;
        let subnet = SubnetAttestation {
            lease_id,
            member_cert_id: cert.cert_id,
            subnet: auth.subnet.clone(),
        };
        if !subnet.is_public() {
            return Err(invalid());
        }
        let lease = SwarmStandingLease {
            proto_epoch: PROTO_EPOCH_V1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: swarm.clone(),
            lease_id,
            member_cert_id: cert.cert_id,
            cluster_anchor_cert_id: cert.cluster_anchor_cert_id,
            sponsor_cert_id: Some(cert.parent_id),
            standing_state: StandingState::Active,
            issued_at: issued,
            expires_at: expiry,
            operational_epoch_day: epoch.day,
            operational_epoch_rev: epoch.rev,
            sealed_epoch_psk_b64: None,
            witness_sigs: Vec::new(),
        };
        let binding = Binding::for_roster(epoch, &key, head.as_ref())?;
        let key_bytes = binding.signing_bytes(&lease)?;
        Ok(Self {
            head,
            nonce,
            epoch_pin: EpochPin {
                member: cert.cert_id,
                swarm: swarm.clone(),
                binding,
                history,
            },
            checked_at: now,
            started,
            request_time,
            threshold: quorum.threshold,
            request_digest: digest(&canonical_json_bytes(request).map_err(|_| invalid())?),
            certificate_digest: digest(&cert.signing_bytes(swarm).map_err(|_| invalid())?),
            lease_bytes: lease.signing_bytes().map_err(|_| invalid())?,
            key_bytes,
            approvals: BTreeMap::new(),
            subnet,
            lease,
            roster,
            auth,
        })
    }

    pub fn matches(&self, swarm: &str, member: &str, pubkey: &str, generation: u64) -> bool {
        self.auth.swarm_id == swarm
            && self.auth.certificate.cert_id.to_string() == member
            && self.auth.certificate.member_ed25519_pubkey_b64 == pubkey
            && self.auth.governance_generation == generation
    }

    pub fn nonce(&self) -> Uuid {
        self.nonce
    }

    /// Persist together with the nonce before voting or collecting approvals.
    pub fn epoch_pin(&self) -> EpochPin {
        self.epoch_pin.clone()
    }

    pub fn threshold(&self) -> usize {
        self.threshold
    }

    fn witness(&self, id: Uuid) -> Option<&SwarmSupernodeCert> {
        self.roster.iter().find(|sn| {
            sn.cert_id == id
                && id != self.lease.cluster_anchor_cert_id
                && Some(id) != self.lease.sponsor_cert_id
        })
    }

    pub fn eligible(&self, id: Uuid) -> bool {
        self.witness(id).is_some()
    }

    // Reject a slow or suspended round even when it started before a boundary.
    fn current(&self) -> Result<DateTime<Utc>> {
        let elapsed = Duration::from_std(self.started.elapsed()).map_err(|_| invalid())?;
        let now = self
            .checked_at
            .checked_add_signed(elapsed)
            .ok_or_else(invalid)?;
        if now.timestamp().abs_diff(self.lease.issued_at.timestamp()) > PROPOSAL_WINDOW
            || now.timestamp().abs_diff(self.request_time) > 60
            || now.date_naive() != self.checked_at.date_naive()
            || now >= self.lease.expires_at
        {
            return Err(invalid());
        }
        Ok(now)
    }

    /// The witness supplies only its own local signing key. The response has
    /// no bearer, member private key, epoch key or operator authorization.
    pub fn approve(&self, witness_id: Uuid, signer: &SwarmSigningKey) -> Result<Value> {
        self.current()?;
        let sn = self.witness(witness_id).ok_or_else(invalid)?;
        if sn.ed25519_pubkey_b64 != signer.public_key_b64() {
            return Err(invalid());
        }
        let signature = |bytes| WitnessSignature {
            signer_cert_id: witness_id,
            alg: AlgId::Ed25519V1,
            signature_b64: signer.sign_b64(bytes),
        };
        let swarm = &self.auth.swarm_id;
        let approval = Approval {
            request_digest: self.request_digest.clone(),
            certificate_digest: self.certificate_digest.clone(),
            lease_signature: signature(&self.lease_bytes),
            key_signature: signature(&self.key_bytes),
            subnet_attestation: SigEnvelope::sign(
                signer,
                DOMAIN_SUBNET,
                swarm,
                self.subnet.clone(),
            )
            .map_err(|_| invalid())?,
        };
        let envelope =
            SigEnvelope::sign(signer, APPROVAL_DOMAIN, swarm, approval).map_err(|_| invalid())?;
        self.current()?;
        serde_json::to_value(envelope).map_err(|_| invalid())
    }

    /// Accept one complete, independent response. Invalid responses never
    /// reserve a slot or mix a lease from one signer with another's proof.
    pub fn add(&mut self, witness_id: Uuid, response: &Value) -> Result<()> {
        self.current()?;
        let sn = self.witness(witness_id).ok_or_else(invalid)?;
        if self.approvals.contains_key(&witness_id) {
            return Err(invalid());
        }
        let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64).map_err(|_| invalid())?;
        let envelope: SigEnvelope<Approval> =
            serde_json::from_value(response.clone()).map_err(|_| invalid())?;
        let swarm = &self.auth.swarm_id;
        envelope
            .verify(&pk, APPROVAL_DOMAIN, swarm)
            .map_err(|_| invalid())?;
        let a = envelope.payload;
        if a.request_digest != self.request_digest
            || a.certificate_digest != self.certificate_digest
            || a.subnet_attestation.payload != self.subnet
            || a.subnet_attestation
                .verify(&pk, DOMAIN_SUBNET, swarm)
                .is_err()
        {
            return Err(invalid());
        }
        for (signature, bytes) in [
            (&a.lease_signature, &self.lease_bytes),
            (&a.key_signature, &self.key_bytes),
        ] {
            if signature.signer_cert_id != witness_id
                || signature.alg != AlgId::Ed25519V1
                || verify_ed25519_b64(&pk, bytes, &signature.signature_b64).is_err()
            {
                return Err(invalid());
            }
        }
        self.approvals.insert(witness_id, a);
        Ok(())
    }

    /// Consume the collected approvals and verify the resulting package using
    /// the enrollment and renewal checks that members also apply on receipt.
    pub fn finish(mut self) -> Result<Value> {
        let now = self.current()?;
        if self.approvals.len() < self.threshold || self.lease.issued_at > now {
            return Err(invalid());
        }
        let mut keys = Vec::new();
        let mut attestations = Vec::new();
        for approval in std::mem::take(&mut self.approvals).into_values() {
            self.lease.witness_sigs.push(approval.lease_signature);
            keys.push(approval.key_signature);
            attestations.push(approval.subnet_attestation);
        }
        let membership = json!({
            "genesis":self.auth.genesis,
            "certificate":self.auth.certificate,
            "subnet_attestations":attestations
        });
        SwarmDb::verify_issue_enrollment_with_chain(
            &self.auth.swarm_id,
            &self.auth.genesis.payload.root_pubkey_b64,
            &attestations[0].signer_pubkey_b64,
            &membership,
            &self.lease,
            now,
            self.auth.governance_generation,
            &self.auth.governance,
        )?;
        let body = json!({
            "swarm_id":self.auth.swarm_id, "membership":membership,
            "lease":self.lease.encode().map_err(|_| invalid())?,
            "epoch":self.auth.epoch, "epoch_psk":self.auth.epoch_psk.expose_secret(),
            "key_signatures":keys
        });
        Renewal::verify(
            &body,
            &self.lease,
            &self.auth.certificate,
            &self.roster,
            now,
            self.head.as_ref(),
        )?;
        self.current()?;
        Ok(body)
    }
}
