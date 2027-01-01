//! A witness retains public verification material for an already observed job.
//! The original live enrollment and session secrets stay out of this record.
//! Only the check and its original receipt may leave the witness.
use super::{held, Job, Receipt, Trust};
use monarr_swarm::renewal::governance::Checkpoint;
use monarr_swarm_crypto::{
    canonical_json_bytes, certs::SwarmMemberCert, decode_ed25519_pubkey_b64, genesis::SwarmGenesis,
    SigEnvelope, SwarmSigningKey, MAX_ENVELOPE_BYTES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io, net::SocketAddr};

const DOMAIN: &str = "monarr.mycelium.witness-snapshot.v1";
pub(super) const LIMIT: u64 = (384 * 1024 + MAX_ENVELOPE_BYTES) as u64;

pub(super) fn filename(id: &str) -> String {
    format!("snapshot-{id}.json")
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    pub genesis: SigEnvelope<SwarmGenesis>,
    pub certificate: SwarmMemberCert,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pins {
    pub swarm_id: String,
    pub root_key: String,
    pub issuer_key: String,
    pub authority_key: String,
    pub endpoint: SocketAddr,
    pub target_id: String,
    pub target_key: String,
    pub membership: Enrollment,
    pub governance_generation: u64,
    pub governance_digest: String,
    pub governance: Vec<Checkpoint>,
    pub revocation_delta_seq: u64,
    pub revoked: Vec<String>,
    pub epoch_day: u64,
    pub epoch_revision: u32,
    pub checked_at: i64,
    pub expires_at: i64,
}

impl Pins {
    // Whitelist verified fields. In particular membership also includes subnet
    // attestations and must never be copied wholesale into a report archive.
    pub(super) fn capture(
        t: Trust,
        genesis: SigEnvelope<SwarmGenesis>,
        certificate: SwarmMemberCert,
    ) -> Self {
        Self {
            swarm_id: t.swarm_id,
            root_key: t.root_key,
            issuer_key: t.issuer_key,
            authority_key: t.authority_key,
            endpoint: t.endpoint,
            target_id: t.target_id,
            target_key: t.target_key,
            membership: Enrollment {
                genesis,
                certificate,
            },
            governance_generation: t.governance_generation,
            governance_digest: t.governance_digest,
            governance: t.governance,
            revocation_delta_seq: t.revocation_delta_seq,
            revoked: t.revoked,
            epoch_day: t.epoch_day,
            epoch_revision: t.epoch_revision,
            checked_at: t.checked_at,
            expires_at: t.expires_at,
        }
    }

    fn commitment(&self, receipt: &Receipt) -> io::Result<Commitment> {
        let bytes = canonical_json_bytes(self).map_err(|_| held())?;
        if bytes.len() > 384 * 1024 {
            return Err(held());
        }
        Ok(Commitment {
            job_sha256: receipt.job_sha256.clone(),
            check_sha256: receipt.check_sha256.clone(),
            trust_sha256: hex::encode(Sha256::digest(bytes)),
        })
    }

    pub(super) fn seal(&self, signer: &SwarmSigningKey, receipt: &Receipt) -> io::Result<Vec<u8>> {
        let seal = SigEnvelope::sign(signer, DOMAIN, &self.swarm_id, self.commitment(receipt)?)
            .map_err(|_| held())?;
        let bytes = canonical_json_bytes(&Snapshot { trust: self, seal }).map_err(|_| held())?;
        if bytes.len() as u64 > LIMIT {
            return Err(held());
        }
        Ok(bytes)
    }
}

// Bound the signed envelope independently from the checkpoint chain. The
// collector's receipt wire format and the original claim are unchanged.
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Commitment {
    job_sha256: String,
    check_sha256: String,
    trust_sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot<T> {
    trust: T,
    seal: SigEnvelope<Commitment>,
}

pub(super) fn verify(bytes: &[u8], job: &Job, receipt: &Receipt) -> io::Result<Pins> {
    if bytes.len() as u64 > LIMIT {
        return Err(held());
    }
    let record: Snapshot<Pins> = serde_json::from_slice(bytes).map_err(|_| held())?;
    let witness = decode_ed25519_pubkey_b64(&job.payload.witness_key).map_err(|_| held())?;
    record
        .seal
        .verify(&witness, DOMAIN, &job.payload.target.swarm_id)
        .map_err(|_| held())?;
    if canonical_json_bytes(&record).map_err(|_| held())? != bytes
        || record.trust.swarm_id != job.payload.target.swarm_id
        || record.trust.issuer_key != job.payload.target.issuer_key
        || record.seal.payload != record.trust.commitment(receipt)?
    {
        return Err(held());
    }
    Ok(record.trust)
}
