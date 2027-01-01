//! One outbound measurement, run by a witness operator. No profile, control
//! socket, listener, broker, wallet, tracker or payload path is accepted here.
pub(crate) mod files;
pub(crate) mod report;
mod schedule;
mod snapshot;
use crate::{allocation::write_document, control, issuer::read};
use chrono::Utc;
use monarr_swarm::{
    peer_transport::DEFAULT_HANDSHAKE_TIMEOUT,
    renewal::governance::{Checkpoint, VerifiedRoster},
    rewards::{
        assignment::{verify_job, verify_reply, Job, Receipt, MAX_LIFETIME, RESULT_DOMAIN},
        Check,
    },
    SwarmCatalogDb, SwarmConfig, SwarmDb, SwarmPaths, SwarmPeerTransport, SwarmTransportIdentity,
};
use monarr_swarm_crypto::{
    certs::SwarmStandingLease, decode_ed25519_pubkey_b64, validate_hex32, SigEnvelope,
    SwarmSigningKey, MAX_ENVELOPE_BYTES,
};
pub use schedule::scheduled;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, io, net::SocketAddr, path::Path, time::Duration};

fn held() -> io::Error {
    io::Error::other("witness held")
}

pub fn init(dir: &Path, execute: bool, use_existing_signer: bool) -> io::Result<Value> {
    files::init(dir, execute, use_existing_signer)
}

// This file comes from the operator's current control plane, never from the
// peer, the job or discovery. A stale snapshot cannot schedule a measurement.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Trust {
    pub swarm_id: String,
    pub root_key: String,
    pub issuer_key: String,
    pub authority_key: String,
    pub endpoint: SocketAddr,
    pub target_id: String,
    pub target_key: String,
    pub membership: Value,
    pub governance_generation: u64,
    pub governance_digest: String,
    pub governance: Vec<Checkpoint>,
    pub revocation_delta_seq: u64,
    pub revoked: Vec<String>,
    pub epoch_day: u64,
    pub epoch_revision: u32,
    pub epoch_sha256: String,
    pub checked_at: i64,
    pub expires_at: i64,
}

struct Plan {
    identity: SwarmTransportIdentity,
    lease_start: chrono::DateTime<Utc>,
    pins: snapshot::Pins,
    witness: SwarmSigningKey,
    job: Job,
    job_digest: String,
    trust_digest: [u8; 32],
    metainfo: Vec<u8>,
}

impl Plan {
    fn load(dir: &Path, id: &str) -> io::Result<Self> {
        if !control::valid_id(id) {
            return Err(held());
        }
        let (observer, witness) = files::keys(dir)?;
        let raw = read(dir, "trust.json", 384 * 1024)?;
        let t: Trust = serde_json::from_slice(&raw)?;
        let now = Utc::now();
        if !(t.checked_at..t.expires_at).contains(&now.timestamp())
            || t.expires_at.saturating_sub(t.checked_at) > MAX_LIFETIME
        {
            return Err(held());
        }
        let job = Job::from_bounded_json(&read(
            dir,
            &format!("job-{id}.json"),
            MAX_ENVELOPE_BYTES as u64,
        )?)
        .map_err(|_| held())?;
        let job_digest =
            verify_job(&job, &t.swarm_id, &t.issuer_key, now.timestamp()).map_err(|_| held())?;
        let a = &job.payload;
        if a.id != id
            || a.endpoint != t.endpoint
            || a.witness_key != witness.public_key_b64()
            || a.observer_key != observer.public_key_b64()
            || a.target.member_id != t.target_id
            || a.target.member_key != t.target_key
            || a.policy.terms.authority_key != t.authority_key
            || a.revocation_delta_seq != t.revocation_delta_seq
            || a.governance_digest != t.governance_digest
            || a.expires_at > t.expires_at
        {
            return Err(held());
        }
        let token = read(dir, "standing.scap", 32768)?;
        let token = std::str::from_utf8(&token).map_err(|_| held())?.trim();
        let lease = SwarmStandingLease::decode(token).map_err(|_| held())?;
        let cert = SwarmDb::verify_issue_enrollment_with_chain(
            &t.swarm_id,
            &t.root_key,
            &t.issuer_key,
            &t.membership,
            &lease,
            now,
            t.governance_generation,
            &t.governance,
        )
        .map_err(|_| held())?;
        let genesis = serde_json::from_value(t.membership["genesis"].clone())?;
        let verified = VerifiedRoster::verify(
            &genesis,
            &t.swarm_id,
            t.governance_generation,
            &t.governance,
            now,
        )
        .map_err(|_| held())?;
        let epoch = read(dir, "epoch.key", 32)?;
        if verified.digest() != t.governance_digest
            || cert.cert_id.to_string() != a.observer_id
            || cert.member_ed25519_pubkey_b64 != a.observer_key
            || lease.lease_id.to_string() != a.observer_lease_id
            || lease.operational_epoch_day != t.epoch_day
            || lease.operational_epoch_rev != t.epoch_revision
            || hex::encode(Sha256::digest(epoch.as_slice())) != t.epoch_sha256
            || a.expires_at > lease.expires_at.timestamp()
        {
            return Err(held());
        }
        let revoked: BTreeSet<_> = t.revoked.iter().map(|x| x.to_ascii_lowercase()).collect();
        let denied = |x: &str| revoked.contains(&x.to_ascii_lowercase());
        if [
            &t.target_id,
            &t.target_key,
            &a.target.lease_id,
            &a.target.profile_id,
            &a.observer_id,
            &a.observer_key,
            &a.observer_lease_id,
        ]
        .into_iter()
        .any(|key| denied(key))
            || cert.lineage_path.iter().any(|id| denied(&id.to_string()))
            || verified
                .roster()
                .iter()
                .any(|sn| denied(&sn.cert_id.to_string()) || denied(&sn.ed25519_pubkey_b64))
        {
            return Err(held());
        }
        for role in [&t.issuer_key, &t.authority_key]
            .into_iter()
            .chain(&a.policy.terms.witness_keys)
        {
            if !verified.roster().iter().any(|sn| {
                sn.ed25519_pubkey_b64 == *role
                    && sn.issued_at.timestamp() <= a.approval.payload.accepted_at
            }) {
                return Err(held());
            }
        }
        let metainfo = read(
            dir,
            "metainfo.torrent",
            monarr_metainfo::metainfo::MAX_TORRENT_BYTES as u64,
        )?;
        if hex::encode(Sha256::digest(metainfo.as_slice())) != a.metainfo_sha256 {
            return Err(held());
        }
        let identity = SwarmTransportIdentity {
            swarm_id: validate_hex32(&t.swarm_id, "swarm").map_err(|_| held())?,
            member_id: a.observer_id.clone(),
            local_signer: observer,
            standing_lease_b64: token.into(),
            epoch_psk: epoch.as_slice().try_into().map_err(|_| held())?,
            prev_epoch_psk: None,
            epoch_day: t.epoch_day,
            witness_roster: verified.roster().to_vec(),
            revocation_delta_seq: t.revocation_delta_seq,
            sunset_policy: None,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            is_revoked: None,
        };
        Ok(Self {
            identity,
            lease_start: verified.effective_at(),
            pins: snapshot::Pins::capture(t, genesis, cert),
            witness,
            job,
            job_digest,
            trust_digest: Sha256::digest(raw.as_slice()).into(),
            metainfo: metainfo.to_vec(),
        })
    }

    fn unchanged(&self, dir: &Path) -> io::Result<()> {
        let current = Self::load(dir, &self.job.payload.id)?;
        if current.job_digest != self.job_digest
            || current.trust_digest != self.trust_digest
            || current.identity.standing_lease_b64 != self.identity.standing_lease_b64
        {
            return Err(held());
        }
        Ok(())
    }

    async fn transport(&self, root: &Path) -> io::Result<SwarmPeerTransport> {
        // Isolated, throwaway protocol metadata. No module startup, ingest,
        // discovery, or opening the member's service databases.
        let paths = SwarmPaths::new(root.to_path_buf());
        let client = SwarmPeerTransport::new(
            self.identity.clone(),
            paths.clone(),
            &SwarmConfig {
                data_dir: root.to_path_buf(),
                auto_ingest: false,
                ..Default::default()
            },
            SwarmDb::open(&paths.swarm_db_path()).map_err(|_| held())?,
            SwarmCatalogDb::open(&paths.catalog_db_path()).map_err(|_| held())?,
        )
        .map_err(|_| held())?;
        client
            .activate_witness_membership(
                self.identity.clone(),
                self.lease_start,
                &self.pins.revoked,
            )
            .map_err(|_| held())?;
        let target = &self.job.payload.target;
        let key = decode_ed25519_pubkey_b64(&target.member_key).map_err(|_| held())?;
        client
            .register_peer_pubkey(&target.member_id, key)
            .await
            .map_err(|_| held())?;
        client
            .validate_rescue_observation(&self.metainfo, &self.job.payload.probe(), &self.witness)
            .map_err(|_| held())?;
        Ok(client)
    }
}

pub async fn observe(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    let dir = files::directory(dir)?;
    let plan = Plan::load(&dir, id)?;
    run(&dir, plan, execute, None).await
}

async fn run(
    dir: &Path,
    plan: Plan,
    execute: bool,
    ready: Option<&schedule::Ready>,
) -> io::Result<Value> {
    let a = &plan.job.payload;
    let id = &a.id;
    let scratch = tempfile::Builder::new()
        .prefix(".transport-")
        .tempdir_in(dir)?;
    let client = plan.transport(scratch.path()).await?;
    if !execute {
        return Ok(json!({"ok":true,"preview":true,"observed":false,"replayed":false}));
    }
    let output = format!("check-{id}.json");
    let seal = format!("receipt-{id}.json");
    let archive = snapshot::filename(id);
    let recheck = |before_dial| -> io::Result<()> {
        plan.unchanged(dir)?;
        if let Some(ready) = ready {
            ready.check(dir, &plan.job_digest, before_dial)?;
        }
        Ok(())
    };
    recheck(true)?;
    let replayed = !files::claim(dir, id, &plan.job_digest)?;
    if replayed {
        // A claim without its committed result is deliberately terminal.
        let bytes = read(dir, &output, 96 * 1024)?;
        let receipt = read(dir, &seal, MAX_ENVELOPE_BYTES as u64)?;
        let check = verify_reply(
            &plan.job,
            &a.target.swarm_id,
            &a.target.issuer_key,
            &receipt,
            &bytes,
            Utc::now().timestamp(),
        )
        .map_err(|_| held())?;
        let signed = SigEnvelope::<Receipt>::from_bounded_json(&receipt).map_err(|_| held())?;
        let original = read(dir, &archive, snapshot::LIMIT)?;
        let pins = snapshot::verify(&original, &plan.job, &signed.payload)?;
        report::verify_pins(&pins, &plan.job, check.observation.at)?;
        recheck(false)?;
        if *read(dir, &archive, snapshot::LIMIT)? != *original {
            return Err(held());
        }
    } else {
        for name in [&output, &seal, &archive] {
            if !dir
                .join(name)
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                return Err(held());
            }
        }
        recheck(true)?;
        let end = chrono::DateTime::from_timestamp(a.expires_at, 0).ok_or_else(held)?;
        let remaining = (end - Utc::now()).to_std().map_err(|_| held())?;
        if remaining.is_zero() {
            return Err(held());
        }
        let check: Check = tokio::time::timeout(
            remaining.min(Duration::from_secs(15)),
            client.observe_rescue_service(a.endpoint, &plan.metainfo, a.probe(), &plan.witness),
        )
        .await
        .map_err(|_| held())?
        .map_err(|_| held())?;
        recheck(false)?;
        a.verify_result(&check, Utc::now().timestamp())
            .map_err(|_| held())?;
        let bytes = monarr_swarm_crypto::canonical_json_bytes(&check).map_err(|_| held())?;
        let receipt = Receipt {
            job_sha256: plan.job_digest.clone(),
            check_sha256: hex::encode(Sha256::digest(&bytes)),
        };
        report::verify_pins(&plan.pins, &plan.job, check.observation.at)?;
        let archived = plan.pins.seal(&plan.witness, &receipt)?;
        let signed = SigEnvelope::sign(&plan.witness, RESULT_DOMAIN, &a.target.swarm_id, receipt)
            .map_err(|_| held())?;
        if let Some(ready) = ready {
            ready.check(dir, &plan.job_digest, false)?;
        }
        let sealed = signed.to_bounded_json().map_err(|_| held())?;
        write_document(dir, &archive, &archived, false)?;
        write_document(dir, &seal, &sealed, false)?;
        files::commit_check(dir, scratch.path(), id, &bytes, || {
            if read(dir, &seal, MAX_ENVELOPE_BYTES as u64)?.as_slice() != sealed
                || read(dir, &archive, snapshot::LIMIT)?.as_slice() != archived
                || read(dir, &format!("claim-{id}.sha256"), 64)?.as_slice()
                    != plan.job_digest.as_bytes()
            {
                return Err(held());
            }
            recheck(false)
        })?;
    }
    Ok(json!({"ok":true,"preview":false,"observed":true,"replayed":replayed}))
}
