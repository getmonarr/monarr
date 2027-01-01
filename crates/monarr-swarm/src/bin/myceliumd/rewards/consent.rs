//! A private preview is tied to one authenticated session and exact terms.
//! Only explicit confirmation can publish a signature. Verification of a
//! receipt never posts a reward, starts a transfer, or grants service.
use super::{Auth, Policy, Result, Rewards, SettlementAccess};
use crate::{allocation::batch::publish_checked, control::valid_id, issuer::read, local};
use chrono::Utc;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::allocation::{
    funding::{Acceptance, Commitment, Offer, Quote},
    Trust,
};
use monarr_swarm_crypto::{canonical_json_bytes, SwarmSigningKey};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

mod inbox;

const HELD: &str = "reward_offer_held";
const AGAIN: &str = "reward_preview_required";
const MAX_PENDING: usize = 32;
const MAX_DOCUMENT: u64 = 32 * 1024;

pub(super) type Previews = Arc<Mutex<BTreeMap<String, Preview>>>;
pub(super) struct Preview {
    session: Arc<()>,
    inputs: String,
    confirmation: String,
    seen: i64,
    deadline: i64,
    started: Instant,
}
impl Preview {
    fn current(&self, session: &Arc<()>, now: i64) -> bool {
        // Wall clock changes cannot extend the review window.
        Arc::ptr_eq(session, &self.session)
            && (self.seen..self.deadline).contains(&now)
            && self.started.elapsed() < Duration::from_secs((self.deadline - self.seen) as u64)
    }
}

fn digest<T: Serialize>(v: &T) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        canonical_json_bytes(v).map_err(|_| HELD)?,
    )))
}
fn load<T: serde::de::DeserializeOwned>(dir: &Path, name: &str, limit: u64) -> Result<T> {
    let raw = read(dir, name, limit).map_err(|_| HELD)?;
    serde_json::from_slice(&raw).map_err(|_| HELD)
}
fn check_dir(dir: &Path) -> Result<()> {
    guard_legacy_path(dir).map_err(|_| HELD)?;
    if dir.canonicalize().map_err(|_| HELD)?.as_os_str() != dir.as_os_str() {
        return Err(HELD);
    }
    local::check_dir(dir, local::uid().map_err(|_| HELD)?, false).map_err(|_| HELD)
}

struct Inputs {
    trust: Trust,
    policy: Policy,
    offer: Offer,
}
impl Inputs {
    fn open(dir: &Path, id: &str) -> Result<Self> {
        check_dir(dir)?;
        let offer: Offer = load(dir, &format!("offer-{id}.json"), MAX_DOCUMENT)?;
        if offer.quote.grant.reservation_id != id {
            return Err(HELD);
        }
        let trust = load(dir, "reward-trust.json", 4096)?;
        let policy = load(dir, "rewards-policy.json", 16 * 1024)?;
        Ok(Self {
            trust,
            policy,
            offer,
        })
    }
    fn key(&self) -> Result<String> {
        digest(&(
            "monarr.mycelium.member-offer.v1",
            &self.trust,
            &self.policy,
            &self.offer,
        ))
    }
    fn check(&self, dir: &Path, key: &str) -> Result<i64> {
        let id = &self.offer.quote.grant.reservation_id;
        if Self::open(dir, id)?.key()? != key {
            return Err(AGAIN);
        }
        self.offer
            .preview(&self.trust, &self.policy, Utc::now().timestamp())
    }
    fn accepted(&self, dir: &Path, name: &str) -> Result<bool> {
        match fs::symlink_metadata(dir.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(HELD),
            Ok(_) => {}
        }
        let prior: Acceptance = load(dir, name, MAX_DOCUMENT)?;
        prior.verify()?;
        if digest(&prior.offer)? != digest(&self.offer)?
            || prior.scope_sha256 != Some(digest(&self.trust)?)
        {
            return Err(HELD);
        }
        Ok(true)
    }

    fn decide(
        &self,
        dir: &Path,
        previews: &Previews,
        confirm: Option<String>,
        signer: &SwarmSigningKey,
        session: Arc<()>,
    ) -> Result<Value> {
        let q = &self.offer.quote;
        let id = &q.grant.reservation_id;
        let name = format!("acceptance-{id}.json");
        let key = self.key()?;
        let mut pending = previews.lock().map_err(|_| HELD)?;
        let maximum = self.check(dir, &key)?;
        let existing = self.accepted(dir, &name)?;
        let now = Utc::now().timestamp();
        let deadline = q.valid_until.min(q.grant.term_end);
        if !(q.grant.accepted_at..deadline).contains(&now) {
            return Err("reward_expired");
        }
        pending.retain(|_, prior| prior.current(&session, now));
        if let Some(token) = confirm {
            let preview = pending
                .get(id)
                .filter(|p| p.inputs == key && p.confirmation == token)
                .ok_or(AGAIN)?;
            if !existing {
                let acceptance =
                    self.offer
                        .clone()
                        .accept_for(signer, &self.trust, &self.policy)?;
                if serde_json::to_vec(&acceptance).map_err(|_| HELD)?.len() > MAX_DOCUMENT as usize
                {
                    return Err(HELD);
                }
                // Stage only the small signed document. Recheck the live inputs
                // after fsync and immediately before publishing it privately.
                publish_checked(dir, &name, &acceptance, || {
                    self.check(dir, &key).map_err(io::Error::other)?;
                    if !preview.current(&session, Utc::now().timestamp()) {
                        return Err(io::Error::other(AGAIN));
                    }
                    Ok(())
                })
                .map_err(|_| HELD)?;
            }
            return Ok(report(q, maximum, true, None, existing));
        }

        let mut reply = report(q, maximum, existing, None, existing);
        if !existing {
            if !pending.contains_key(id) && pending.len() >= MAX_PENDING {
                if let Some(oldest) = pending
                    .iter()
                    .min_by_key(|(_, v)| v.started)
                    .map(|(k, _)| k.clone())
                {
                    pending.remove(&oldest);
                }
            }
            let confirmation = digest(&(
                "monarr.mycelium.member-confirm.v1",
                &key,
                uuid::Uuid::new_v4().to_string(),
            ))?;
            pending.insert(
                id.clone(),
                Preview {
                    session,
                    inputs: key,
                    confirmation: confirmation.clone(),
                    seen: now,
                    deadline,
                    started: Instant::now(),
                },
            );
            reply["offer"]["confirmation_sha256"] = json!(confirmation);
        }
        Ok(reply)
    }
}

fn report(
    q: &Quote,
    maximum: i64,
    accepted: bool,
    committed: Option<i64>,
    replayed: bool,
) -> Value {
    let g = &q.grant;
    let now = Utc::now().timestamp();
    json!({
        "ok":true,"accepted":accepted,"replayed":replayed,"committed":committed.is_some(),"committed_at":committed,
        "expired":now>=q.valid_until.min(g.term_end),"term_ended":now>=g.term_end,"posted":false,"transfer_started":false,
        "offer":{"id":g.reservation_id,"edition_id":g.edition_id,"info_hash_v1":g.info_hash_v1,"size_bytes":g.size_bytes,
            "files":g.coverage_v1.as_ref().map_or(1,|m|m.files.len()),"file_index":g.pack.map(|p|p.file_index),
            "verified_at_acceptance":g.verified_at_acceptance,"qualified_at":g.qualified_at,
            "latest_qualification":q.latest_qualification,"valid_until":q.valid_until,"term_end":g.term_end,
            "rate_mbp_per_hour":q.rate_mbp_per_hour,"maximum_mbp":maximum,"limited":g.bonus_limit_mbp.is_some(),
            "batch":q.batch_plan_sha256.is_some()}
    })
}

impl Rewards {
    pub(super) async fn consent(
        &self,
        auth: &Auth,
        id: String,
        confirm: Option<String>,
    ) -> Result<Value> {
        if !valid_id(&id) || confirm.as_ref().is_some_and(|s| s.len() != 64) {
            return Err(HELD);
        }
        let dir = self.profile.clone();
        let previews = Arc::clone(&self.previews);
        let inputs = Inputs::open(&dir, &id)?;
        inputs
            .offer
            .preview(&inputs.trust, &inputs.policy, Utc::now().timestamp())?;
        let q = inputs.offer.quote.clone();
        let policy = inputs.policy.clone();
        auth.with_reward_signer(&q.target, &q.grant, &policy, move |signer, session| {
            inputs.decide(&dir, &previews, confirm, signer, session)
        })
        .await
    }

    /// A renewed lease can read the historical promise for this same member.
    pub(super) fn commitment(&self, auth: &Auth, id: &str) -> Result<Value> {
        if !valid_id(id) {
            return Err(HELD);
        }
        let (member, access) = auth.reward_access()?;
        let dir = &self.profile;
        check_dir(dir)?;
        let trust: Trust = load(dir, "reward-trust.json", 4096)?;
        trust.validate()?;
        let accepted: Acceptance = load(dir, &format!("acceptance-{id}.json"), MAX_DOCUMENT)?;
        let receipt: Commitment = load(dir, &format!("commitment-{id}.json"), 4096)?;
        let q = &accepted.offer.quote;
        let mut actor = q.target.clone();
        actor.lease_id = member.lease_id.clone();
        if actor != member
            || q.grant.reservation_id != id
            || trust.issuer_key != actor.issuer_key
            || trust.swarm_id != actor.swarm_id
            || trust.funded_mbp.is_none()
            || q.batch_plan_sha256.is_some() != trust.batch_only
            || receipt.scope_sha256 != digest(&trust)?
            || accepted.scope_sha256.as_ref() != Some(&receipt.scope_sha256)
        {
            return Err(HELD);
        }
        receipt.verify(&trust.authority_key, &accepted)?;
        access.with_session(&member, || {
            if receipt.committed_at > Utc::now().timestamp() {
                return Err(HELD);
            }
            Ok(report(
                q,
                receipt.maximum_mbp,
                true,
                Some(receipt.committed_at),
                false,
            ))
        })
    }
}
