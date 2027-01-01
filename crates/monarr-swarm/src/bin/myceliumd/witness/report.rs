//! Read-only release of one completed observation. Only the original check
//! and signed receipt can leave the witness. No signing or transport identity
//! is needed to validate an archived result.
use super::{
    control, files, held, read, snapshot, verify_reply, Check, Job, Receipt, MAX_LIFETIME,
};
use chrono::{DateTime, Utc};
use monarr_swarm::renewal::governance::VerifiedRoster;
use monarr_swarm_crypto::{canonical_json_bytes, SigEnvelope, MAX_ENVELOPE_BYTES};
use monarr_swarm_econ::{SECS_PER_DAY as DAY, SECS_PER_HOUR as HOUR};
use serde::Deserialize;
use std::{
    fs::File,
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

type Bytes = Zeroizing<Vec<u8>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Public {
    observer_key: String,
    witness_key: String,
}

#[derive(PartialEq)]
struct Inputs {
    public: Bytes,
    snapshot: Bytes,
    job: Bytes,
    claim: Bytes,
    receipt: Bytes,
    check: Bytes,
}

impl Inputs {
    fn read(dir: &Path, id: &str) -> io::Result<Self> {
        Ok(Self {
            public: read(dir, "public.json", 1024)?,
            snapshot: read(dir, &snapshot::filename(id), snapshot::LIMIT)?,
            job: read(dir, &format!("job-{id}.json"), MAX_ENVELOPE_BYTES as u64)?,
            claim: read(dir, &format!("claim-{id}.sha256"), 64)?,
            receipt: read(
                dir,
                &format!("receipt-{id}.json"),
                MAX_ENVELOPE_BYTES as u64,
            )?,
            check: read(dir, &format!("check-{id}.json"), 96 * 1024)?,
        })
    }

    fn verify(&self, id: &str) -> io::Result<(i64, i64)> {
        let public: Public = serde_json::from_slice(&self.public).map_err(|_| held())?;
        let job = Job::from_bounded_json(&self.job).map_err(|_| held())?;
        let seal = SigEnvelope::<Receipt>::from_bounded_json(&self.receipt).map_err(|_| held())?;
        let check: Check = serde_json::from_slice(&self.check).map_err(|_| held())?;
        let at = check.observation.at;
        if at <= 0
            || at > Utc::now().timestamp()
            || job.payload.id != id
            || job.payload.manifest_sha256.is_none()
            || public.observer_key != job.payload.observer_key
            || public.witness_key != job.payload.witness_key
            || seal.to_bounded_json().map_err(|_| held())? != self.receipt.as_slice()
            || canonical_json_bytes(&check).map_err(|_| held())? != self.check.as_slice()
            // verify_reply binds this digest to the canonical job, exactly
            // as the worker did when claiming a potentially formatted input.
            || seal.payload.job_sha256.as_bytes() != self.claim.as_slice()
        {
            return Err(held());
        }
        let trust = snapshot::verify(&self.snapshot, &job, &seal.payload)?;
        // The signed measurement must have been authorized at the time it
        // occurred. Replaying a receipt never authorizes another observation.
        verify_reply(
            &job,
            &trust.swarm_id,
            &trust.issuer_key,
            &self.receipt,
            &self.check,
            at,
        )
        .map_err(|_| held())?;
        verify_pins(&trust, &job, at)?;
        let until = archive_until(
            at,
            job.payload.approval.payload.term_end,
            job.payload.policy.terms.expires_at,
        );
        Ok((at, until))
    }
}

// An individual report may be the opening sample. Collection permits at
// most one hour in the same service day and reviews within two days of
// closing. The collector enforces the exact closing time using both reports.
fn archive_until(at: i64, term_end: i64, policy_end: i64) -> i64 {
    let midnight = (at / DAY + 1) * DAY;
    let last_possible_close = (at + HOUR).min(midnight).min(term_end - 1);
    policy_end.min(last_possible_close + 2 * DAY)
}

pub(super) fn verify_pins(t: &snapshot::Pins, job: &Job, at: i64) -> io::Result<()> {
    let a = &job.payload;
    if !(t.checked_at..t.expires_at).contains(&at)
        || t.expires_at.saturating_sub(t.checked_at) > MAX_LIFETIME
        || a.expires_at > t.expires_at
        || a.endpoint != t.endpoint
        || a.target.member_id != t.target_id
        || a.target.member_key != t.target_key
        || a.policy.terms.authority_key != t.authority_key
        || a.revocation_delta_seq != t.revocation_delta_seq
        || a.governance_digest != t.governance_digest
        || t.epoch_day != (at / DAY) as u64
    {
        return Err(held());
    }
    // Samples have second resolution. The corresponding public certificate
    // and governance checkpoint can have subsecond timestamps.
    let sampled = DateTime::from_timestamp(at, 999_999_999)
        .ok_or_else(held)?
        .min(Utc::now());
    let genesis = &t.membership.genesis;
    let roster = VerifiedRoster::verify(
        genesis,
        &t.swarm_id,
        t.governance_generation,
        &t.governance,
        sampled,
    )
    .map_err(|_| held())?;
    let cert = &t.membership.certificate;
    if genesis.payload.root_pubkey_b64 != t.root_key
        || roster.digest() != t.governance_digest
        || cert.cert_id.to_string() != a.observer_id
        || cert.member_ed25519_pubkey_b64 != a.observer_key
        || cert.issued_at > sampled
        || cert.expires_at.timestamp() < a.expires_at
        || cert
            .expires_at
            .checked_add_signed(chrono::Duration::seconds(
                monarr_swarm_crypto::CLOCK_SKEW_SECS,
            ))
            .is_none()
        || cert.verify(&t.swarm_id, roster.roster(), sampled).is_err()
    {
        return Err(held());
    }
    let grant = &a.approval.payload;
    let revoked: std::collections::BTreeSet<_> =
        t.revoked.iter().map(|k| k.to_ascii_lowercase()).collect();
    let denied = |key: &str| revoked.contains(&key.to_ascii_lowercase());
    if [
        &t.target_id,
        &t.target_key,
        &a.target.lease_id,
        &a.target.profile_id,
        &a.observer_id,
        &a.observer_key,
        &a.observer_lease_id,
        &grant.edition_id,
        &grant.info_hash_v1,
        &grant.generation,
    ]
    .into_iter()
    .any(|key| denied(key))
        || grant
            .coverage_v1
            .as_ref()
            .is_some_and(|coverage| denied(&coverage.budget_id))
        || cert.lineage_path.iter().any(|id| denied(&id.to_string()))
        || roster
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
        if !roster.roster().iter().any(|sn| {
            sn.ed25519_pubkey_b64 == *role && sn.issued_at.timestamp() <= grant.accepted_at
        }) {
            return Err(held());
        }
    }
    Ok(())
}

pub(crate) struct Report {
    dir: PathBuf,
    directory: File,
    id: String,
    inputs: Inputs,
    window: std::ops::Range<i64>,
}

impl Report {
    pub(crate) fn load(state: &Path, id: &str) -> io::Result<Self> {
        if !control::valid_id(id) {
            return Err(held());
        }
        let dir = files::directory(state)?;
        let directory = File::options()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY).bits() as _,
            )
            .open(&dir)?;
        let inputs = Inputs::read(&dir, id)?;
        let (at, until) = inputs.verify(id)?;
        let report = Self {
            dir,
            directory,
            id: id.into(),
            inputs,
            window: at..until,
        };
        report.unchanged()?;
        Ok(report)
    }

    fn current(&self) -> io::Result<()> {
        files::directory(&self.dir)?;
        let pinned = self.directory.metadata()?;
        let current = self.dir.symlink_metadata()?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
            return Err(held());
        }
        Ok(())
    }

    pub(crate) fn unchanged(&self) -> io::Result<()> {
        self.current()?;
        // Re-read every input, including the claim and operator pins. Only
        // the immutable, signature-verified bytes are ever returned.
        if Inputs::read(&self.dir, &self.id)? != self.inputs {
            return Err(held());
        }
        self.current()?;
        if !self.window.contains(&Utc::now().timestamp()) {
            return Err(held());
        }
        Ok(())
    }

    pub(crate) fn receipt(&self) -> &[u8] {
        &self.inputs.receipt
    }

    pub(crate) fn check(&self) -> &[u8] {
        &self.inputs.check
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_opening_allows_the_closing_hour_but_stops_at_collection_limits() {
        let sample = DAY + HOUR;
        let policy_end = 10 * DAY;
        assert_eq!(
            archive_until(sample, 3 * DAY, policy_end),
            sample + HOUR + 2 * DAY
        );
        assert_eq!(archive_until(2 * DAY - 1, 3 * DAY, policy_end), 4 * DAY);
        assert_eq!(
            archive_until(sample, sample + 10, policy_end),
            sample + 9 + 2 * DAY
        );
        assert_eq!(archive_until(sample, 2 * DAY, 3 * DAY), 3 * DAY);
    }
}
