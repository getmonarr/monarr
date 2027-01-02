//! Mailbox authentication and signed swarm authorization have separate roles.
//! The bearer is used only at the pinned CAPMail origin. Swarm service is
//! attributed to a different key from the local content receipt signer.
use crate::journal::Result;
use crate::permit::Permit;
use chrono::{DateTime, Utc};
use monarr_swarm::{
    renewal::governance::{Checkpoint, VerifiedRoster},
    SwarmDb,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

mod consent;
mod gateway;
mod handoff;
mod rescue;
mod rotation;

pub(crate) use handoff::HandoffRoute;

// Compare permissions only. Keep the issuer's original order in every
// signed grant, permit commitment and saved credential fingerprint.
fn scope_set(scopes: &[String]) -> Option<BTreeSet<&str>> {
    if !(1..=3).contains(&scopes.len()) {
        return None;
    }
    let mut roles = BTreeSet::new();
    for role in scopes.iter().map(String::as_str) {
        if !matches!(role, "export" | "receive" | "reward") || !roles.insert(role) {
            return None;
        }
    }
    Some(roles)
}

fn same_scopes(left: &[String], right: &[String]) -> bool {
    scope_set(left).is_some_and(|roles| scope_set(right) == Some(roles))
}

#[derive(Clone, PartialEq, Eq)]
pub struct Member {
    pub profile_id: String,
    pub swarm_id: String,
    pub member_id: String,
    pub lease_id: String,
    pub issuer_key: String,
    pub member_key: String,
}

impl From<Member> for monarr_swarm::rewards::Member {
    fn from(m: Member) -> Self {
        Self {
            profile_id: m.profile_id,
            swarm_id: m.swarm_id,
            member_id: m.member_id,
            lease_id: m.lease_id,
            issuer_key: m.issuer_key,
            member_key: m.member_key,
        }
    }
}

struct Session {
    member: Member,
    // A stream must not survive an intervening denial, even when the
    // exact same valid permit is presented again after reauthentication.
    continuity: Arc<()>,
    // A transfer can span a planned rekey. An in-flight payment belongs
    // to the uninterrupted authorization that dispatched it.
    reward_session: Arc<()>,
    generation: u64,
    start: Instant,
    issued: DateTime<Utc>,
    expiry: DateTime<Utc>,
    renewal: rotation::Window,
    scopes: Vec<String>,
    peer: Option<String>,
    permit: Option<Permit>,
    authenticated_source: Option<blake3::Hash>,
    authenticated_mail: Option<blake3::Hash>,
    authenticated_delivery: Option<GovernanceDelivery>,
    rescue: Option<rescue::Binding>,
}

impl Session {
    fn continues_pair(&self, prior: &Self) -> bool {
        let (Some(a), Some(b)) = (&self.permit, &prior.permit) else {
            return false;
        };
        let now = Utc::now().timestamp();
        prior.active()
            && self.active()
            && now < a.effective_expiry().min(b.effective_expiry())
            && self.generation == prior.generation
            && same_scopes(&self.scopes, &prior.scopes)
            && self.peer == prior.peer
            && a.local_sha256 == b.local_sha256
            && a.peer_sha256 == b.peer_sha256
            && self.member.profile_id == prior.member.profile_id
            && self.member.swarm_id == prior.member.swarm_id
            && self.member.member_id == prior.member.member_id
            && self.member.member_key == prior.member.member_key
            && self.member.issuer_key == prior.member.issuer_key
            && self.authenticated_mail == prior.authenticated_mail
            && (self.authenticated_source == prior.authenticated_source
                || (self.member.lease_id != prior.member.lease_id && a != b))
    }

    fn active(&self) -> bool {
        let now = Utc::now();
        // A wall-clock correction must not extend a lease or certificate
        // that had less time left than the normal session lifetime.
        self.issued <= now
            && now < self.expiry
            && (self.expiry - self.issued)
                .to_std()
                .is_ok_and(|ttl| self.start.elapsed() < ttl.min(Duration::from_secs(90)))
    }
}

struct Verified {
    session: Session,
    state: &'static str,
    installed: bool,
    epoch: Option<(u64, u32)>,
}

struct State {
    handoff: bool,
    profile: PathBuf,
    signer: String,
    db: SwarmDb,
    session: RwLock<Option<Session>>,
    renew: tokio::sync::Mutex<()>,
    worker: rotation::Worker,
}

#[derive(Clone)]
pub struct Auth(Option<Arc<State>>);
impl Auth {
    pub async fn open(
        profile: &Path,
        signer: &str,
        enabled: bool,
        auto_renew: bool,
        handoff: bool,
        db: SwarmDb,
    ) -> io::Result<Self> {
        if !enabled {
            return Ok(Self(None));
        }
        let state = Arc::new(State {
            handoff,
            profile: profile.canonicalize()?,
            signer: signer.into(),
            db,
            session: RwLock::new(None),
            renew: tokio::sync::Mutex::new(()),
            worker: rotation::Worker::new(auto_renew),
        });
        let owner = Arc::downgrade(&state);
        let auth = Self(Some(state));
        let started = Instant::now();
        if let Err(reason) = auth.refresh_using(Trust::probe).await {
            // Keep retrying a previously enrolled profile through a temporary
            // outage. No privileged action is available without a live session.
            if !auto_renew {
                return Err(io::Error::other(reason));
            }
        }
        tokio::spawn(Self::run_checks(owner, started, auto_renew, async |auth| {
            let _ = auth.refresh_using(Trust::probe).await;
        }));
        Ok(auth)
    }

    async fn run_checks(
        owner: std::sync::Weak<State>,
        mut started: Instant,
        auto_renew: bool,
        check: impl AsyncFn(Self),
    ) {
        loop {
            let Some(state) = owner.upgrade() else { break };
            let window = state
                .session
                .read()
                .ok()
                .and_then(|s| s.as_ref().filter(|s| s.active()).map(|s| s.renewal));
            let delay = state.worker.delay(window, Utc::now(), started.elapsed());
            let changed = state.worker.changed.clone();
            drop(state);
            tokio::select! {
                biased;
                _ = tokio::time::sleep(delay) => {},
                _ = changed.notified(), if auto_renew => continue,
            }
            let Some(state) = owner.upgrade() else { break };
            started = Instant::now();
            check(Self(Some(state))).await;
        }
    }

    fn current<T>(&self, f: impl FnOnce(&Session) -> T) -> Result<T> {
        let state = self.0.as_ref().ok_or("membership_not_configured")?;
        let guard = state.session.read().map_err(|_| "membership_unavailable")?;
        let s = guard
            .as_ref()
            .filter(|s| s.active())
            .ok_or("authentication_required")?;
        Ok(f(s))
    }
    pub fn authorize(&self, scope: &str) -> Result<Member> {
        self.current(|s| {
            s.scopes
                .iter()
                .any(|a| a == scope)
                .then(|| s.member.clone())
        })?
        .ok_or("scope_denied")
    }
    pub fn transfer(&self, role: &str, local: &str, peer: &str) -> Result<(Member, Permit)> {
        self.stream_approval(role, local, peer)
            .map(|(member, permit, _)| (member, permit))
    }

    pub(crate) fn stream_approval(
        &self,
        role: &str,
        local: &str,
        peer: &str,
    ) -> Result<(Member, Permit, Arc<()>)> {
        self.current(|s| {
            let permit = Self::approved_permit(s, role, local, peer)?;
            Ok((s.member.clone(), permit.clone(), s.continuity.clone()))
        })?
    }

    fn approved_permit<'a>(
        s: &'a Session,
        role: &str,
        local: &str,
        peer: &str,
    ) -> Result<&'a Permit> {
        if !s.scopes.iter().any(|scope| scope == role) {
            return Err("scope_denied");
        }
        if s.peer.as_deref() != Some(peer) {
            return Err("unauthorized_peer");
        }
        s.permit
            .as_ref()
            .filter(|p| p.permits(role, local, peer, s.generation))
            .ok_or("transport_approval_required")
    }

    pub fn status(&self) -> Value {
        self.status_with_pair(None).0
    }

    /// Only the local session observation. Never renew or disclose mailbox
    /// scopes, credentials or membership identifiers on the reader channel.
    pub(crate) fn membership_active(&self) -> Option<bool> {
        self.0.as_ref().map(|_| self.current(|_| ()).is_ok())
    }

    pub(crate) fn handoff_worker_enabled(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| s.handoff && s.worker.enabled)
    }

    pub(crate) fn status_with_pair(&self, pins: Option<(&str, &str)>) -> (Value, bool, bool) {
        self.status_matching(pins, |_, _, _| true)
    }

    /// Sample CAPMail and both local permissions under a single session read.
    pub(crate) fn status_matching(
        &self,
        pins: Option<(&str, &str)>,
        allows: impl Fn(&str, &Member, &Permit) -> bool,
    ) -> (Value, bool, bool) {
        // Keep the guard through the renewal snapshot. A completed check
        // publishes its result under the same session lock.
        let guard = self.0.as_ref().and_then(|s| s.session.read().ok());
        let (mut result, receive, export) = guard
            .as_deref()
            .and_then(Option::as_ref)
            .filter(|s| s.active())
            .map(|s| {
                let approved = |role| {
                    pins.is_some_and(|(local, peer)| {
                        Self::approved_permit(s, role, local, peer)
                            .is_ok_and(|permit| allows(role, &s.member, permit))
                    })
                };
                let capmail = json!({"configured":true,"authenticated":true,
                    "expires_at":s.expiry,"scopes":s.scopes,"governance_generation":s.generation,
                    "transport_permit_expires_at":s.permit.as_ref().map(Permit::effective_expiry)});
                (capmail, approved("receive"), approved("export"))
            })
            .unwrap_or_else(|| {
                (
                    json!({"configured":self.0.is_some(),"authenticated":false}),
                    false,
                    false,
                )
            });
        if let Some(state) = self.0.as_ref().filter(|s| s.worker.enabled) {
            result["renewal"] = state.worker.status();
        }
        (result, receive, export)
    }
    pub async fn refresh(&self) -> Result<Value> {
        let result = self.refresh_using(Trust::probe).await;
        // A manual login can replace the lease with a shorter one while
        // the worker sleeps. Wake it to recompute the existing schedule.
        if let Some(state) = self.0.as_ref().filter(|s| s.worker.enabled) {
            state.worker.changed.notify_one();
        }
        result
    }

    async fn refresh_using(
        &self,
        probe: impl AsyncFnOnce(&Trust, &SecretString) -> Result<()>,
    ) -> Result<Value> {
        let state = self.0.as_ref().ok_or("membership_not_configured")?;
        let _renew = state.renew.lock().await;
        // Record UTC only once this pass can run. Manual and timer checks
        // share this start and the same signed deadlines.
        let started = Utc::now();
        // Suspend proof decisions during the probe. Taking the pin before
        // the first await also discards it if this future is cancelled.
        let pending = {
            let mut session = state
                .session
                .write()
                .map_err(|_| "membership_unavailable")?;
            if state.worker.enabled {
                state
                    .worker
                    .begin(started, session.as_ref().map(|s| s.renewal));
            }
            session.as_mut().and_then(|s| s.rescue.take())
        };
        let pending = pending.filter(|pin| pin.matches_delivery(state));
        let deadline = if state.worker.enabled { 26 } else { 6 };
        let result = tokio::time::timeout(Duration::from_secs(deadline), state.check_using(probe))
            .await
            .unwrap_or(Err("membership_check_timeout"));
        // Once a check fails, revoke the session before publishing a
        // denial. Do not delay withdrawal for a second delivery file read.
        let pending = pending.filter(|pin| result.is_ok() && pin.matches_delivery(state));
        let mut active = state
            .session
            .write()
            .map_err(|_| "membership_unavailable")?;
        let previous = active.take();
        let verified = match result {
            Err(reason) => {
                state.worker.report(reason, false, None);
                return Err(reason);
            }
            Ok(verified) => verified,
        };
        let mut next = verified.session;
        if let Some(old) = previous {
            let same_authority = next.same_rescue_authority(&old);
            let same_pair = next.continues_pair(&old);
            if same_authority && next.authenticated_delivery == old.authenticated_delivery {
                next.reward_session = old.reward_session;
                next.rescue = pending;
            }
            if same_pair {
                next.continuity = old.continuity;
            }
        }
        *active = Some(next);
        state
            .worker
            .report(verified.state, verified.installed, verified.epoch);
        drop(active);
        Ok(json!({"ok":true,"capmail":self.status()}))
    }
}
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_core::SecretString;
use monarr_swarm::capmail_bridge::verify_mailbox_access;
use monarr_swarm_crypto::{
    certs::{SwarmMemberCert, SwarmStandingLease},
    decode_ed25519_pubkey_b64,
    genesis::SwarmGenesis,
    validate_hex32, SigEnvelope, SwarmSigningKey,
};

const INVALID: &str = "invalid_membership";
const DOMAIN: &str = "monarr.mycelium.profile-access.v1";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Grant {
    profile_id: String,
    member_id: String,
    member_key: String,
    lease_id: String,
    server: String,
    server_key: String,
    scopes: Vec<String>,
    peer_sha256: Option<String>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Config {
    mailbox: String,
    swarm_id: String,
    issuer_key: String,
    access: SigEnvelope<Grant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transport_permit: Option<Permit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff_permit: Option<Permit>,
    membership: Value,
}

/// Provisioned separately from issuer-delivered records. A signed renewal
/// cannot redirect an existing bearer or enroll this daemon into a new swarm.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Trust {
    server: String,
    server_key: String,
    mailbox: String,
    swarm_id: String,
    issuer_key: String,
    #[serde(
        default,
        deserialize_with = "gateway::read",
        skip_serializing_if = "Option::is_none"
    )]
    local_gateway: Option<gateway::Gateway>,
}

impl Trust {
    fn read(path: &Path) -> Result<Self> {
        let raw = private_read(path, "capmail-trust.json", 16384)?;
        if raw.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
            return Err(INVALID);
        }
        let trust: Self = serde_json::from_slice(&raw).map_err(|_| INVALID)?;
        if let Some(gateway) = &trust.local_gateway {
            gateway.validate(&trust.server)?;
        } else if raw.len() > 4096 {
            return Err(INVALID);
        }
        Ok(trust)
    }
    fn check(&self, cfg: &Config) -> Result<()> {
        if self.server != cfg.access.payload.server
            || self.server_key != cfg.access.payload.server_key
            || self.mailbox != cfg.mailbox
            || self.swarm_id != cfg.swarm_id
            || self.issuer_key != cfg.issuer_key
        {
            return Err("untrusted_access_bundle");
        }
        Ok(())
    }
    fn unchanged(&self, path: &Path, bearer: &SecretString) -> Result<()> {
        if self != &Self::read(path)? || bearer != &credential(path, "capmail.token", 513)? {
            return Err("credentials_changed");
        }
        Ok(())
    }

    async fn probe(&self, bearer: &SecretString) -> Result<()> {
        if let Some(gateway) = &self.local_gateway {
            return gateway.probe(self, bearer).await;
        }
        #[cfg(test)]
        if let Some(result) =
            crate::local::calendar_lab::probe(&self.server, &self.server_key, &self.mailbox, bearer)
                .await
        {
            return result;
        }
        verify_mailbox_access(&self.server, &self.server_key, &self.mailbox, bearer)
            .await
            .map_err(|_| "capmail_access_denied")
    }
}

pub async fn check_mailbox(path: &Path) -> io::Result<Value> {
    crate::local::check_dir(path, crate::local::uid()?, false)?;
    let trust = Trust::read(path).map_err(io::Error::other)?;
    let bearer = credential(path, "capmail.token", 513).map_err(io::Error::other)?;
    trust.unchanged(path, &bearer).map_err(io::Error::other)?;
    trust.probe(&bearer).await.map_err(io::Error::other)?;
    trust.unchanged(path, &bearer).map_err(io::Error::other)?;
    Ok(json!({"ok":true,"mailbox_access":true,"membership_checked":false}))
}

fn private_read(dir: &Path, file: &str, limit: u64) -> Result<Zeroizing<Vec<u8>>> {
    // Use the same no-follow, single-link, owner-only checks as the issuer.
    // A daemon does not need write access to operator-provisioned secrets.
    crate::issuer::read(dir, file, limit).map_err(|_| INVALID)
}

fn credential(dir: &Path, file: &str, limit: u64) -> Result<SecretString> {
    let raw = private_read(dir, file, limit)?;
    let s = std::str::from_utf8(&raw).map_err(|_| INVALID)?.trim();
    if s.is_empty() {
        return Err(INVALID);
    }
    Ok(SecretString::new(s))
}

// A new lease and its signed profile grant have to switch together. An issuer
// may pre-stage the lease under its immutable ID, then replace capmail.json
// atomically. Legacy installations still use standing.scap if no slot exists.
fn standing(dir: &Path, cfg: &Config) -> Result<SecretString> {
    let id = &cfg.access.payload.lease_id;
    if !uuid::Uuid::parse_str(id).is_ok_and(|v| v.to_string() == *id) {
        return Err(INVALID);
    }
    let name = format!("standing-{id}.scap");
    match dir.join(&name).symlink_metadata() {
        Ok(_) => credential(dir, &name, 32768),
        Err(e) if e.kind() == io::ErrorKind::NotFound => credential(dir, "standing.scap", 32768),
        Err(_) => Err(INVALID),
    }
}

// A successful mailbox check applies to exactly one set of provisioned
// credentials. An atomic replacement during network or database I/O must
// force another refresh, even if the old and new lease IDs are identical.
struct Provision {
    cfg: Config,
    trust: Trust,
    lease: SecretString,
    key: SwarmSigningKey,
    active: Option<rotation::Active>,
}

impl Provision {
    fn read(path: &Path) -> Result<Self> {
        let cfg: Config = serde_json::from_slice(&private_read(path, "capmail.json", 131072)?)
            .map_err(|_| INVALID)?;
        // Only the renewal overlay can carry a bundled downstream approval.
        if cfg.handoff_permit.is_some() {
            return Err(INVALID);
        }
        let trust = Trust::read(path)?;
        trust.check(&cfg)?;
        let lease = standing(path, &cfg)?;
        let key = SwarmSigningKey::from_pkcs8_der(private_read(path, "member.pk8", 1024)?)
            .map_err(|_| INVALID)?;
        Self {
            cfg,
            trust,
            lease,
            key,
            active: None,
        }
        .overlay(path)
    }

    fn unchanged(&self, path: &Path, bearer: &SecretString) -> Result<()> {
        let current = Self::read(path)?;
        if current.cfg != self.cfg
            || current.active != self.active
            || current.lease != self.lease
            || current.key.public_key_bytes() != self.key.public_key_bytes()
        {
            return Err("credentials_changed");
        }
        self.trust.unchanged(path, bearer)
    }
}

// A single signed checkpoint advances an existing installation by one.
// Arrays always start at generation one and include the full signed history.
#[derive(PartialEq, Eq)]
enum GovernanceDelivery {
    Single(Box<Checkpoint>),
    History(Vec<Checkpoint>),
}

impl GovernanceDelivery {
    fn checkpoints(&self) -> &[Checkpoint] {
        match self {
            Self::Single(env) => std::slice::from_ref(env.as_ref()),
            Self::History(chain) => chain,
        }
    }
}

const HELD: &str = "governance_held";

impl State {
    fn checkpoint(&self) -> Result<Option<GovernanceDelivery>> {
        rotation::merge(self.manual_checkpoint()?, rotation::history(&self.profile)?)
    }

    fn manual_checkpoint(&self) -> Result<Option<GovernanceDelivery>> {
        match self.profile.join("governance.json").symlink_metadata() {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(HELD),
        }
        let bytes = private_read(&self.profile, "governance.json", 256 * 1024)?;
        if bytes.iter().find(|c| !c.is_ascii_whitespace()) == Some(&b'[') {
            let chain: Vec<Checkpoint> = serde_json::from_slice(&bytes).map_err(|_| HELD)?;
            if chain.is_empty() {
                return Err(HELD);
            }
            Ok(Some(GovernanceDelivery::History(chain)))
        } else {
            let env = Checkpoint::from_bounded_json(&bytes).map_err(|_| HELD)?;
            Ok(Some(GovernanceDelivery::Single(Box::new(env))))
        }
    }

    async fn governance(
        &self,
        cfg: &Config,
        token: &SecretString,
        delivery: Option<&GovernanceDelivery>,
    ) -> Result<Option<u64>> {
        let env = delivery.and_then(|delivery| delivery.checkpoints().last());
        if let Some(update) = env {
            // Withdraw cached grants before installing a changed roster, even
            // if the replacement needs a different lease or the mailbox is down.
            let mut active = self.session.write().map_err(|_| HELD)?;
            if active
                .as_ref()
                .is_some_and(|s| s.generation != update.payload.generation)
            {
                *active = None;
            }
        }
        if let Some(GovernanceDelivery::History(chain)) = delivery {
            let now = Utc::now();
            let enrolled = self
                .db
                .sync_profile_governance(&cfg.swarm_id, None, now)
                .await
                .map_err(|_| HELD)?;
            if enrolled.is_some() {
                // Persist removals even when the new roster invalidates this
                // grant. Never allow a later file deletion to undo a removal.
                self.db
                    .sync_renewal_history(&cfg.swarm_id, chain, now)
                    .await
                    .map_err(|_| HELD)?;
            }
            // Trust pins the swarm ID (a digest of genesis) and issuer before
            // this point. Check the entire enrollment against the final roster
            // even on a cold profile, before contacting the mailbox.
            let root = cfg.membership["genesis"]["payload"]["root_pubkey_b64"]
                .as_str()
                .ok_or(HELD)?;
            let lease = SwarmStandingLease::decode(token.expose_secret()).map_err(|_| HELD)?;
            let generation = chain.len() as u64;
            SwarmDb::verify_issue_enrollment_with_chain(
                &cfg.swarm_id,
                root,
                &cfg.issuer_key,
                &cfg.membership,
                &lease,
                now,
                generation,
                chain,
            )
            .map_err(|_| HELD)?;
            if cfg
                .transport_permit
                .as_ref()
                .is_some_and(|p| p.governance_generation != generation)
            {
                return Err(HELD);
            }
            return Ok(enrolled.map(|_| generation));
        }
        let result = self
            .db
            .sync_profile_governance(&cfg.swarm_id, env, Utc::now())
            .await
            .map_err(|_| HELD)?;
        if let (None, Some(update)) = (result, env) {
            // The first mailbox check precedes durable enrollment. Authenticate
            // the staged checkpoint against pinned genesis before using the bearer.
            let genesis: SigEnvelope<SwarmGenesis> =
                serde_json::from_value(cfg.membership["genesis"].clone()).map_err(|_| HELD)?;
            let verified = VerifiedRoster::verify(
                &genesis,
                &cfg.swarm_id,
                1,
                std::slice::from_ref(update),
                Utc::now(),
            )
            .map_err(|_| HELD)?;
            if !verified
                .roster()
                .iter()
                .any(|sn| sn.ed25519_pubkey_b64 == cfg.issuer_key)
            {
                return Err(HELD);
            }
        }
        // A missing history file or interrupted first enrollment must not
        // let a later grant use a roster that still predates its approval.
        // Older transport approvals remain unusable via Permit::permits.
        let head = result
            .or_else(|| env.map(|update| update.payload.generation))
            .unwrap_or(0);
        if cfg
            .transport_permit
            .as_ref()
            .is_some_and(|permit| permit.governance_generation > head)
        {
            return Err(HELD);
        }
        Ok(result)
    }

    #[cfg(test)]
    async fn verify(&self) -> Result<Session> {
        self.verify_using(Trust::probe).await
    }

    #[cfg(test)]
    async fn verify_using(
        &self,
        probe: impl AsyncFnOnce(&Trust, &SecretString) -> Result<()>,
    ) -> Result<Session> {
        self.check_using(probe).await.map(|v| v.session)
    }

    async fn check_using(
        &self,
        probe: impl AsyncFnOnce(&Trust, &SecretString) -> Result<()>,
    ) -> Result<Verified> {
        let base = Provision::read(&self.profile)?;
        let (offer, status) = if self.worker.enabled {
            let mut stage = monarr_swarm::ProfileRenewalStage::Enrollment;
            match tokio::time::timeout(Duration::from_secs(18), self.offer(&base, &mut stage)).await
            {
                Ok(Ok(Some(o))) => (Some(o), "renewed"),
                Ok(Ok(None)) => (
                    None,
                    if base.active.is_some() {
                        "current"
                    } else {
                        "enrolling"
                    },
                ),
                _ => {
                    self.worker.held_at(stage);
                    (None, "renewal_unavailable")
                }
            }
        } else {
            (None, "disabled")
        };
        let provision = offer.as_ref().map(|o| &o.next).unwrap_or(&base);
        let Provision {
            cfg,
            trust,
            lease,
            key,
            ..
        } = provision;
        let mut candidate = self.candidate(cfg, lease, key)?;
        if provision.active.is_some() || candidate.scopes.iter().any(|s| s != "reward") {
            let midnight = candidate
                .issued
                .date_naive()
                .succ_opt()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .ok_or(INVALID)?;
            candidate.expiry = candidate.expiry.min(midnight.and_utc());
        }
        let staged = self.checkpoint()?;
        let delivery = offer
            .as_ref()
            .map(|o| o.history.as_ref())
            .unwrap_or(staged.as_ref());
        let enrolled = self.governance(cfg, lease, delivery).await?.is_some();
        let bootstrap = delivery
            .filter(|_| !enrolled)
            .map(GovernanceDelivery::checkpoints);
        let body = json!({"swarm_id":cfg.swarm_id,"membership":cfg.membership});
        let secret = SecretString::new(STANDARD.encode(key.pkcs8_der()));
        provision.install_epoch(self, &secret, true).await?;
        if let Some(history) = bootstrap {
            self.db
                .bootstrap_profile_session(&body, lease, &secret, &cfg.issuer_key, history, true)
                .await
        } else {
            self.db
                .preflight_session(&body, lease, &secret, &cfg.issuer_key)
                .await
        }
        .map_err(|_| "standing_denied")?;
        let bearer = credential(&self.profile, "capmail.token", 513)?;
        if offer.as_ref().is_some_and(|o| o.bearer != bearer) {
            return Err("credentials_changed");
        }
        base.unchanged(&self.profile, &bearer)?;
        tokio::time::timeout(Duration::from_secs(6), probe(trust, &bearer))
            .await
            .map_err(|_| "capmail_timeout")??;
        base.unchanged(&self.profile, &bearer)?;
        // A first enrollment must not pin an obsolete roster if the
        // operator changed its delivery while the mailbox was being checked.
        if !enrolled && self.checkpoint()? != staged {
            return Err("credentials_changed");
        }
        if let Some(o) = &offer {
            o.publish(self, &base, &bearer)?;
        }
        provision.unchanged(&self.profile, &bearer)?;
        provision.install_epoch(self, &secret, false).await?;
        let mut session = if let Some(history) = bootstrap {
            // Commit the verified roster and its lease together. A quorum
            // valid after a removal may be insufficient at genesis.
            self.db
                .bootstrap_profile_session(&body, lease, &secret, &cfg.issuer_key, history, false)
                .await
                .map_err(|_| "standing_denied")?;
            candidate
        } else {
            self.activate(cfg, lease, key, candidate).await?
        };
        session.authenticated_delivery = self.checkpoint()?;
        session.generation = self
            .governance(cfg, lease, session.authenticated_delivery.as_ref())
            .await?
            .ok_or("governance_held")?;
        self.db
            .preflight_session(&body, lease, &secret, &cfg.issuer_key)
            .await
            .map_err(|_| "standing_denied")?;
        provision.unchanged(&self.profile, &bearer)?;
        if !session.active() {
            return Err("expired_session");
        }
        if session.scopes.iter().any(|scope| scope == "reward") {
            self.db
                .record_reward_session(&session.member.clone().into())
                .await?;
            provision.unchanged(&self.profile, &bearer)?;
            if !session.active() {
                return Err("expired_session");
            }
        }
        session.authenticated_source = Some(provision.fingerprint(&bearer)?);
        session.authenticated_mail = Some(trust.mail_pin(&bearer)?);
        if self.handoff {
            self.apply_handoff(provision, &mut session);
        }
        let epoch = provision.active.as_ref().and_then(|a| {
            let epoch = &a.package["epoch"];
            Some((
                epoch["day"].as_u64()?,
                u32::try_from(epoch["rev"].as_u64()?).ok()?,
            ))
        });
        Ok(Verified {
            session,
            state: status,
            installed: offer.is_some(),
            epoch,
        })
    }

    fn candidate(
        &self,
        cfg: &Config,
        token: &SecretString,
        key: &SwarmSigningKey,
    ) -> Result<Session> {
        self.candidate_at(cfg, token, key, Utc::now())
    }

    fn candidate_at(
        &self,
        cfg: &Config,
        token: &SecretString,
        key: &SwarmSigningKey,
        now: DateTime<Utc>,
    ) -> Result<Session> {
        let cert: SwarmMemberCert =
            serde_json::from_value(cfg.membership["certificate"].clone()).map_err(|_| INVALID)?;
        let lease = SwarmStandingLease::decode(token.expose_secret()).map_err(|_| INVALID)?;
        let issuer = decode_ed25519_pubkey_b64(&cfg.issuer_key).map_err(|_| INVALID)?;
        cfg.access
            .verify(&issuer, DOMAIN, &cfg.swarm_id)
            .map_err(|_| INVALID)?;
        let a = &cfg.access.payload;
        if let Some(permit) = &cfg.transport_permit {
            permit.verify(&cfg.issuer_key, &cfg.swarm_id)?;
            if !permit.binds(
                &cfg.access.signature_b64,
                a.peer_sha256.as_deref(),
                &a.scopes,
                cert.expires_at.min(lease.expires_at),
            ) {
                return Err(INVALID);
            }
        }
        if let Some(extra) = &cfg.handoff_permit {
            extra.verify(&cfg.issuer_key, &cfg.swarm_id)?;
            let incoming = cfg.transport_permit.as_ref().ok_or(INVALID)?;
            if !extra.binds_handoff(incoming) {
                return Err(INVALID);
            }
        }
        if a.profile_id != self.signer
            || a.member_key == self.signer
            || a.member_id != cert.cert_id.to_string()
            || a.member_key != cert.member_ed25519_pubkey_b64
            || a.member_key != key.public_key_b64()
            || a.lease_id != lease.lease_id.to_string()
            || lease.member_cert_id != cert.cert_id
            || lease.swarm_id_hex != cfg.swarm_id
            || lease.issued_at > now
            || lease.expires_at <= now
            || cert.capmail_commitment != blake3::hash(cfg.mailbox.as_bytes()).to_hex().as_str()
            || scope_set(&a.scopes).is_none()
            || a.peer_sha256
                .as_ref()
                .is_some_and(|p| validate_hex32(p, "peer").is_err())
            || (a.scopes.iter().any(|s| s != "reward") && a.peer_sha256.is_none())
        {
            return Err(INVALID);
        }
        // A signed mixed grant carries one day boundary for all its scopes.
        // Dropping the optional permit must not revive reward access. Allow
        // mailbox enrollment to finish so a stale profile can still renew.
        let paired = a.scopes.iter().any(|s| s != "reward");
        let current = !paired || Permit::standing_today(&lease, now);
        let expiry = lease
            .expires_at
            .min(cert.expires_at)
            .min(now + chrono::Duration::seconds(90));
        Ok(Session {
            continuity: Arc::new(()),
            reward_session: Arc::new(()),
            generation: 0,
            member: Member {
                profile_id: a.profile_id.clone(),
                swarm_id: cfg.swarm_id.clone(),
                member_id: a.member_id.clone(),
                lease_id: a.lease_id.clone(),
                issuer_key: cfg.issuer_key.clone(),
                member_key: a.member_key.clone(),
            },
            start: Instant::now(),
            issued: now,
            expiry,
            renewal: rotation::Window::new(
                lease.issued_at,
                lease.expires_at,
                cfg.transport_permit
                    .as_ref()
                    .and_then(Permit::early_renewal_limit),
            ),
            scopes: if current {
                a.scopes.clone()
            } else {
                Vec::new()
            },
            peer: a.peer_sha256.clone(),
            // A valid mailbox session can bootstrap renewal. A permit from
            // another operational day must never authorize its paired stream.
            permit: cfg
                .transport_permit
                .as_ref()
                .filter(|p| p.matches_standing(&lease, now))
                .cloned(),
            authenticated_source: None,
            authenticated_mail: None,
            authenticated_delivery: None,
            rescue: None,
        })
    }

    async fn activate(
        &self,
        cfg: &Config,
        token: &SecretString,
        key: &SwarmSigningKey,
        candidate: Session,
    ) -> Result<Session> {
        let body = json!({"swarm_id":cfg.swarm_id,"membership":cfg.membership});
        self.db
            .activate_session(
                &body,
                token,
                &SecretString::new(STANDARD.encode(key.pkcs8_der())),
                &cfg.issuer_key,
            )
            .await
            .map_err(|_| "standing_denied")?;
        if !candidate.active() {
            return Err("expired_session");
        }
        Ok(candidate)
    }
}

#[derive(Clone)]
pub(crate) struct RewardAccess {
    auth: Auth,
    session: Arc<()>,
}

impl Auth {
    /// Capture the member and authorization together, before any wallet
    /// work is queued. A new login can retry a claim, never revive a request.
    pub(crate) fn reward_access(&self) -> Result<(monarr_swarm::rewards::Member, RewardAccess)> {
        self.current(|s| {
            if !s.scopes.iter().any(|scope| scope == "reward") {
                return Err("scope_denied");
            }
            Ok((
                s.member.clone().into(),
                RewardAccess {
                    auth: self.clone(),
                    session: Arc::clone(&s.reward_session),
                },
            ))
        })?
    }
}

impl monarr_swarm::rewards::SettlementAccess for RewardAccess {
    fn with_session<T>(
        self,
        expected: &monarr_swarm::rewards::Member,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.auth.current(|session| {
            let member = &session.member;
            if !Arc::ptr_eq(&session.reward_session, &self.session)
                || !session.scopes.iter().any(|scope| scope == "reward")
                || member.lease_id != expected.lease_id
                || member.profile_id != expected.profile_id
                || member.member_id != expected.member_id
                || member.member_key != expected.member_key
                || member.issuer_key != expected.issuer_key
                || member.swarm_id != expected.swarm_id
            {
                return Err("reward_authority_held");
            }
            action()
        })?
    }
}

#[cfg(test)]
#[path = "auth_fixture.rs"]
mod testing;
#[cfg(test)]
pub use testing::{
    consent_fixture_for_profile, fixture_for_profile, fixture_from_issued, fixture_with_peer,
    prepare_received, service_enrollment, ServiceEnrollment,
};

#[cfg(test)]
pub(crate) async fn reward_consent_fixture(
    profile: &Path,
    db: SwarmDb,
    profile_id: String,
) -> (Auth, SwarmSigningKey, Vec<SwarmSigningKey>, SwarmSigningKey) {
    use monarr_swarm_crypto::{
        certs::{StandingState, SwarmSupernodeCert},
        generate_x25519_pubkey_b64,
        genesis::GenesisSupernode,
        AlgId,
    };
    let mailbox = "fixture@mail.example.test";
    let now = Utc::now() - chrono::Duration::minutes(125);
    let start = DateTime::from_timestamp(now.timestamp() / 3600 * 3600, 0).unwrap();
    let root = SwarmSigningKey::generate().unwrap();
    let mut roster = Vec::new();
    let mut seeds = Vec::new();
    for _ in 0..6 {
        let sk = SwarmSigningKey::generate().unwrap();
        let sn = GenesisSupernode {
            cert_id: uuid::Uuid::new_v4(),
            ed25519_pubkey_b64: sk.public_key_b64(),
            x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
            capmail_commitment: "ab".repeat(32),
            invite_quota: 5,
        };
        roster.push((
            sk,
            SwarmSupernodeCert::new_uniform(
                sn.cert_id,
                sn.ed25519_pubkey_b64.clone(),
                sn.x25519_pubkey_b64.clone(),
                sn.capmail_commitment.clone(),
                5,
                start,
            ),
        ));
        seeds.push(sn);
    }
    let genesis =
        SwarmGenesis::new(root.public_key_b64(), "cd".repeat(32), start, seeds, vec![]).unwrap();
    let swarm_id = genesis.swarm_id_hex().unwrap();
    let anchor = roster[0].1.cert_id;
    let node = SwarmSigningKey::generate().unwrap();
    let member_id = uuid::Uuid::new_v4();
    let mut cert = SwarmMemberCert {
        cert_id: member_id,
        tree_depth: 1,
        cluster_anchor_cert_id: anchor,
        parent_id: anchor,
        lineage_path: vec![anchor],
        member_ed25519_pubkey_b64: node.public_key_b64(),
        capmail_commitment: blake3::hash(mailbox.as_bytes()).to_hex().to_string(),
        can_invite: false,
        invite_quota: 0,
        issued_at: now,
        expires_at: now + chrono::Duration::days(30),
        witness_sigs: vec![],
    };
    cert.sign_witnesses(&swarm_id, &roster[1..4]).unwrap();
    let mut lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: swarm_id.clone(),
        lease_id: uuid::Uuid::new_v4(),
        member_cert_id: member_id,
        cluster_anchor_cert_id: anchor,
        sponsor_cert_id: Some(anchor),
        standing_state: StandingState::Active,
        issued_at: now,
        expires_at: now + chrono::Duration::hours(3),
        operational_epoch_day: (now.timestamp() / 86400) as u64,
        operational_epoch_rev: 0,
        sealed_epoch_psk_b64: None,
        witness_sigs: vec![],
    };
    lease
        .sign_witnesses(&[&roster[1], &roster[2], &roster[3]])
        .unwrap();
    let proof: Vec<_> = roster[1..4]
        .iter()
        .map(|(sk, _)| {
            SigEnvelope::sign(
                sk,
                "monarr.swarm.subnet_attestation.v1",
                &swarm_id,
                json!({"member_cert_id":member_id,"lease_id":lease.lease_id,"subnet":{"V4":[8,8,8]}}),
            )
            .unwrap()
        })
        .collect();
    let membership = json!({
        "genesis": genesis.sign_genesis(&root).unwrap(),
        "certificate": cert,
        "subnet_attestations": proof,
    });
    let issuer = roster[5].0.clone();
    let terms = Grant {
        profile_id: profile_id.clone(),
        member_id: member_id.to_string(),
        member_key: node.public_key_b64(),
        lease_id: lease.lease_id.to_string(),
        server: "https://mail.example.test".into(),
        server_key: root.public_key_b64(),
        scopes: vec!["reward".into()],
        peer_sha256: None,
    };
    let config = Config {
        mailbox: mailbox.into(),
        swarm_id: swarm_id.clone(),
        issuer_key: issuer.public_key_b64(),
        transport_permit: None,
        handoff_permit: None,
        access: SigEnvelope::sign(&issuer, DOMAIN, &swarm_id, terms).unwrap(),
        membership,
    };
    let token = SecretString::new(lease.encode().unwrap());
    let state = Arc::new(State {
        handoff: false,
        profile: profile.canonicalize().unwrap(),
        signer: profile_id,
        db,
        session: RwLock::new(None),
        renew: tokio::sync::Mutex::new(()),
        worker: rotation::Worker::new(false),
    });
    let candidate = state.candidate(&config, &token, &node).unwrap();
    let session = state
        .activate(&config, &token, &node, candidate)
        .await
        .unwrap();
    *state.session.write().unwrap() = Some(session);
    let others = roster[1..5].iter().map(|(k, _)| k.clone()).collect();
    (Auth(Some(state)), issuer, others, node)
}
