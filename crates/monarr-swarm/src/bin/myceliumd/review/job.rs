//! Issue one observation job without opening a transport or a wallet.
//! The private operator supplies the route and independently reviewed live
//! standing. Member consent and budget commitment cannot change those pins.
use super::{check_directory, held, offer, read, reviewer, valid_id, Bytes, Policy, Trust};
use chrono::Utc;
use monarr_swarm::rewards::{
    allocation::funding::{Acceptance, Commitment},
    assignment::{verify_job, Draft, Job},
};
use monarr_swarm_crypto::{canonical_json_bytes, SwarmSigningKey, MAX_ENVELOPE_BYTES};
use serde_json::{json, Value};
use std::{fs::File, io, path::Path};

#[derive(PartialEq)]
struct Inputs {
    trust: Bytes,
    policy: Bytes,
    request: Bytes,
    acceptance: Bytes,
    commitment: Bytes,
    previous: Option<Bytes>,
    key: Option<Bytes>,
}

impl Inputs {
    fn read(dir: &Path, handle: &File, id: &str, execute: bool) -> io::Result<Self> {
        check_directory(dir, handle)?;
        let request = read(dir, &format!("draft-{id}.json"), MAX_ENVELOPE_BYTES as u64)?;
        let draft: Draft = serde_json::from_slice(&request)?;
        let slot = &draft.approval.reservation_id;
        if draft.id != id || !valid_id(slot) {
            return Err(held());
        }
        let output = format!("job-{id}.json");
        let previous = match dir.join(&output).symlink_metadata() {
            Ok(_) => Some(read(dir, &output, MAX_ENVELOPE_BYTES as u64)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(held()),
        };
        Ok(Self {
            trust: read(dir, "reward-trust.json", 4096)?,
            policy: read(dir, "rewards-policy.json", 16 * 1024)?,
            request,
            acceptance: read(dir, &format!("acceptance-{slot}.json"), 32 * 1024)?,
            commitment: read(dir, &format!("commitment-{slot}.json"), 4096)?,
            previous,
            key: execute.then(|| read(dir, "issuer.pk8", 1024)).transpose()?,
        })
    }
}

pub(crate) fn run(dir: &Path, id: &str, execute: bool, confirm: Option<&str>) -> io::Result<Value> {
    if !valid_id(id) || execute != confirm.is_some() {
        return Err(held());
    }
    let handle = reviewer(dir)?;
    let load = || Inputs::read(dir, &handle, id, execute);
    let inputs = load()?;
    let trust: Trust = serde_json::from_slice(&inputs.trust)?;
    let policy: Policy = serde_json::from_slice(&inputs.policy)?;
    let acceptance: Acceptance = serde_json::from_slice(&inputs.acceptance)?;
    let commitment: Commitment = serde_json::from_slice(&inputs.commitment)?;
    let draft: Draft = serde_json::from_slice(&inputs.request)?;
    let now = Utc::now().timestamp();
    let digest = draft
        .confirm_funding(&trust, &policy, &acceptance, &commitment, now)
        .map_err(|_| held())?;
    let lease_changed = draft.target.lease_id != acceptance.offer.quote.target.lease_id;
    let expires = draft.expires_at;
    if let Some(raw) = &inputs.previous {
        let job = Job::from_bounded_json(raw).map_err(|_| held())?;
        verify_job(&job, &trust.swarm_id, &trust.issuer_key, now).map_err(|_| held())?;
        if canonical_json_bytes(&job.payload.into_draft()).map_err(|_| held())?
            != canonical_json_bytes(&draft).map_err(|_| held())?
        {
            return Err(held());
        }
    }
    let recheck = || {
        if inputs != load()? || !(now..expires).contains(&Utc::now().timestamp()) {
            return Err(held());
        }
        Ok(())
    };
    if let Some(expected) = confirm {
        if expected != digest {
            return Err(held());
        }
        let issuer = SwarmSigningKey::from_pkcs8_der(inputs.key.clone().ok_or_else(held)?)
            .map_err(|_| held())?;
        if issuer.public_key_b64() != trust.issuer_key {
            return Err(held());
        }
        recheck()?;
        if inputs.previous.is_none() {
            let job = draft
                .issue_confirmed(&trust, &policy, &acceptance, &commitment, &issuer, expected)
                .map_err(|_| held())?;
            let raw = job.to_bounded_json().map_err(|_| held())?;
            recheck()?;
            offer::publish(dir, &handle, &format!("job-{id}.json"), &raw, recheck)?;
        }
    } else {
        recheck()?;
    }
    Ok(json!({
        "ok":true, "preview":!execute, "signed":execute,
        "replayed":inputs.previous.is_some(), "confirmation_sha256":digest,
        "expires_at":expires, "lease_changed":lease_changed,
        "maximum_mbp":commitment.maximum_mbp, "posted":false,
    }))
}
