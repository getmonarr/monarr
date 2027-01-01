//! The reviewer holds only the issuer key. Keep the initial candidate and
//! its signed nomination available to check the final quote for the same slot.
use super::{check_directory, held, read, reviewer, valid_id, Bytes, Policy, Trust};
use chrono::Utc;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::allocation::funding::{Offer, Quote};
use monarr_swarm_crypto::{canonical_json_bytes, SwarmSigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io;
use std::path::Path;

const OFFER_LIMIT: u64 = 32 * 1024;

#[derive(PartialEq)]
struct Documents {
    trust: Bytes,
    policy: Bytes,
    quote: Bytes,
    nomination: Option<Bytes>,
    existing: Option<Bytes>,
    key: Option<Bytes>,
}

fn output_name(id: &str, nominate: bool) -> String {
    let kind = if nominate { "nomination" } else { "offer" };
    format!("{kind}-{id}.json")
}

impl Documents {
    fn load(
        dir: &Path,
        handle: &File,
        id: &str,
        nominate: bool,
        execute: bool,
    ) -> io::Result<Self> {
        check_directory(dir, handle)?;
        let optional = |name: &str| match dir.join(name).symlink_metadata() {
            Ok(_) => read(dir, name, OFFER_LIMIT).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(held()),
        };
        let input = if nominate { "candidate" } else { "quote" };
        Ok(Self {
            trust: read(dir, "reward-trust.json", 4096)?,
            policy: read(dir, "rewards-policy.json", 16 * 1024)?,
            quote: read(dir, &format!("{input}-{id}.json"), OFFER_LIMIT)?,
            nomination: if nominate {
                None
            } else {
                optional(&output_name(id, true))?
            },
            existing: optional(&output_name(id, nominate))?,
            key: execute.then(|| read(dir, "issuer.pk8", 1024)).transpose()?,
        })
    }
}

fn require_signed(bytes: &[u8], expected: &Quote) -> io::Result<()> {
    let signed: Offer = serde_json::from_slice(bytes)?;
    if canonical_json_bytes(&signed.quote).map_err(|_| held())?
        != canonical_json_bytes(expected).map_err(|_| held())?
    {
        return Err(held());
    }
    signed.verify().map_err(|_| held())
}

// A private partial document can survive process loss. Retry only the
// identical signed bytes for that slot and leave unrelated requests usable.
pub(super) fn publish(
    dir: &Path,
    handle: &File,
    name: &str,
    data: &[u8],
    recheck: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let stage = format!("pending-{name}");
    guard_legacy_path(dir.join(name))?;
    super::write_document(dir, &stage, data, true)?;
    // Includes an interrupted write that had reached the desired length
    // but had not yet been synced. Never promote torn or stale evidence.
    crate::local::private_reader(&dir.join(&stage))?.sync_all()?;
    if read(dir, &stage, OFFER_LIMIT)?.as_slice() != data {
        return Err(held());
    }
    recheck()?;
    crate::witness::files::publish_new(handle, std::ffi::OsStr::new(&stage), handle, name)?;
    handle.sync_all()
}

pub(crate) fn run(
    dir: &Path,
    id: &str,
    nominate: bool,
    execute: bool,
    confirm: Option<&str>,
) -> io::Result<Value> {
    if !valid_id(id) || execute != confirm.is_some() {
        return Err(held());
    }
    let handle = reviewer(dir)?;
    let load = || Documents::load(dir, &handle, id, nominate, execute);
    let documents = load()?;
    let trust: Trust = serde_json::from_slice(&documents.trust)?;
    let policy: Policy = serde_json::from_slice(&documents.policy)?;
    let quote: Quote = serde_json::from_slice(&documents.quote)?;
    let grant = &quote.grant;
    let planned = quote.batch_plan_sha256.is_some();
    if grant.reservation_id != id
        || trust.funded_mbp.is_none()
        || trust.batch_only != (nominate || planned)
        || (nominate && planned)
        || planned != documents.nomination.is_some()
    {
        return Err(held());
    }
    let now = Utc::now().timestamp();
    let maximum = quote.preview(&trust, &policy, now).map_err(|_| held())?;
    if let Some(prior) = &documents.nomination {
        // The allocation can impose a smaller lifetime maximum. It cannot
        // change the actor, eligibility, price, time, episode or other terms.
        let mut original = quote.clone();
        original.grant.bonus_limit_mbp = None;
        original.batch_plan_sha256 = None;
        require_signed(prior, &original)?;
    }
    if let Some(previous) = &documents.existing {
        require_signed(previous, &quote)?;
    }
    let confirmation = hex::encode(Sha256::digest(
        canonical_json_bytes(&(
            "monarr.mycelium.issue-rescue-offer.v1",
            nominate,
            &trust,
            &policy,
            &quote,
        ))
        .map_err(|_| held())?,
    ));
    let recheck = || {
        if load()? != documents
            || !(now..quote.valid_until.min(grant.term_end)).contains(&Utc::now().timestamp())
        {
            return Err(held());
        }
        Ok(())
    };
    if let Some(digest) = confirm {
        if digest != confirmation {
            return Err(held());
        }
        let signer = SwarmSigningKey::from_pkcs8_der(documents.key.clone().ok_or_else(held)?)
            .map_err(|_| held())?;
        recheck()?;
        let signed = quote.clone().issue(&signer).map_err(|_| held())?;
        let data = serde_json::to_vec(&signed)?;
        if data.len() as u64 > OFFER_LIMIT {
            return Err(held());
        }
        recheck()?;
        match &documents.existing {
            None => publish(dir, &handle, &output_name(id, nominate), &data, recheck)?,
            Some(previous) if previous.as_slice() == data => (),
            Some(_) => return Err(held()),
        }
    } else {
        recheck()?;
    }
    Ok(json!({
        "ok":true, "preview":!execute, "signed":execute, "nomination":nominate,
        "replayed":documents.existing.is_some(), "confirmation_sha256":confirmation,
        "rate_mbp_per_hour":quote.rate_mbp_per_hour, "maximum_mbp":maximum,
        "valid_until":quote.valid_until, "size_bytes":grant.size_bytes,
        "verified_at_acceptance":grant.verified_at_acceptance,"accepted_at":grant.accepted_at,
        "qualified_at":grant.qualified_at, "latest_qualification":quote.latest_qualification,
        "term_end":grant.term_end,"batch":trust.batch_only,"limited":grant.bonus_limit_mbp.is_some()
    }))
}
