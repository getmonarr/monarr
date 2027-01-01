//! Profile-local standing and operational epoch renewal. This feature is
//! explicitly enabled by the operator, separate from CAPMail authentication.
//! Only a signed quorum response plus a matching issuer grant may be staged.
//! One atomic owner-only record survives a stop before the database commit.
use super::*;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::ProfileRenewalStage;
use std::io::Write;

const FILE: &str = "renewal-active.json";
const LIMIT: u64 = 768 * 1024;
const BAD: &str = "profile_renewal_held";

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Active {
    base: String,
    // If a stop separates publication and commit, the prior DB row still
    // identifies the enrolled node. This pin only allows requesting a
    // successor, even if the staged package expired while offline.
    pub(super) predecessor: String,
    pub(super) package: Value,
    history: Vec<Checkpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    config: Config,
    active: Active,
}

#[derive(Serialize, Default)]
struct Report {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    held_at: Option<ProfileRenewalStage>,
    checked_at: Option<i64>,
    last_installed: Option<i64>,
    epoch_day: Option<u64>,
    epoch_revision: Option<u32>,
    #[serde(skip)]
    pass: Option<Pass>,
    // Optional downstream permission must never throttle mandatory standing
    // or epoch refreshes. The monotonic clock also bounds manual retries.
    #[serde(skip)]
    handoff_retry: Option<(Instant, Duration)>,
}

#[derive(Clone, Copy)]
struct Pass {
    started: DateTime<Utc>,
    previous_wake: Option<DateTime<Utc>>,
}

pub(super) struct Worker {
    pub(super) enabled: bool,
    pub(super) changed: Arc<tokio::sync::Notify>,
    pub(super) handoff_route: RwLock<std::sync::Weak<HandoffRoute>>,
    status: RwLock<Report>,
}

impl Worker {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            changed: Arc::new(tokio::sync::Notify::new()),
            handoff_route: RwLock::default(),
            status: RwLock::new(Report {
                state: "not_started",
                ..Default::default()
            }),
        }
    }

    fn repair_handoff(&self, ready: bool, now: Instant) -> bool {
        let Ok(mut report) = self.status.write() else {
            return false;
        };
        if !self.enabled || ready {
            report.handoff_retry = None;
            return false;
        }
        let delay = match report.handoff_retry {
            Some((at, _)) if now < at => return false,
            Some((_, delay)) => (delay * 2).min(Duration::from_secs(900)),
            // A normal check starts every minute. Allow some scheduling
            // jitter without making the first retry wait a second minute.
            None => Duration::from_secs(45),
        };
        report.handoff_retry = Some((now + delay, delay));
        true
    }

    pub(super) fn status(&self) -> Value {
        self.status
            .read()
            .ok()
            .map(|r| json!(&*r))
            .unwrap_or(Value::Null)
    }

    pub(super) fn begin(&self, started: DateTime<Utc>, previous: Option<Window>) {
        if let Ok(mut status) = self.status.write() {
            status.state = "checking";
            status.checked_at = None;
            status.held_at = None;
            // A failed mailbox probe withdraws the session. Preserve only
            // its next timer through retries until a pass starts at or past
            // that deadline. An intervening session replaces the old timer.
            let previous_wake = previous
                .map(|w| w.at)
                .or_else(|| status.pass?.previous_wake)
                .filter(|at| *at > started);
            status.pass = Some(Pass {
                started,
                previous_wake,
            });
        }
    }

    pub(super) fn held_at(&self, stage: ProfileRenewalStage) {
        if let Ok(mut status) = self.status.write() {
            status.held_at = Some(stage);
        }
    }

    pub(super) fn delay(
        &self,
        window: Option<Window>,
        now: DateTime<Utc>,
        elapsed: Duration,
    ) -> Duration {
        let delay = next_check(self.enabled, window, now, elapsed);
        if !self.enabled {
            return delay;
        }
        let Some(pass) = self.status.read().ok().and_then(|r| r.pass) else {
            return delay;
        };
        // A slow check may install a grant whose midpoint has already
        // passed. Use the previous wake only if the session was withdrawn.
        // The next pass starts past the boundary and resumes normal backoff.
        let wake = window.map(|w| w.at).or(pass.previous_wake);
        if pass.started.date_naive() < now.date_naive()
            || wake.is_some_and(|at| pass.started < at && at <= now)
        {
            delay.min(Duration::from_secs(1))
        } else if let Some(at) = wake.filter(|at| *at > now) {
            // A withdrawal just before the deadline must not sleep past it.
            delay.min((at - now).to_std().unwrap_or(delay))
        } else {
            delay
        }
    }

    pub(super) fn report(&self, code: &'static str, installed: bool, epoch: Option<(u64, u32)>) {
        if let Ok(mut status) = self.status.write() {
            status.state = code;
            status.checked_at = Some(Utc::now().timestamp());
            if installed {
                status.last_installed = status.checked_at;
            }
            status.epoch_day = epoch.map(|(day, _)| day);
            status.epoch_revision = epoch.map(|(_, rev)| rev);
        }
    }
}

fn stored(dir: &Path) -> Result<Option<Record>> {
    match dir.join(FILE).symlink_metadata() {
        Ok(_) => serde_json::from_slice(&private_read(dir, FILE, LIMIT)?)
            .map(Some)
            .map_err(|_| BAD),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(BAD),
    }
}

// Check that the true ordered history only extends the operator's signed
// checkpoint. Neither source can replace an already pinned prefix.
pub(super) fn merge(
    manual: Option<GovernanceDelivery>,
    chain: Vec<Checkpoint>,
) -> Result<Option<GovernanceDelivery>> {
    if chain.is_empty() {
        return Ok(manual);
    }
    match &manual {
        Some(GovernanceDelivery::History(old)) if old.starts_with(&chain) => return Ok(manual),
        Some(GovernanceDelivery::History(old)) if !chain.starts_with(old) => return Err(BAD),
        Some(GovernanceDelivery::Single(cp)) => {
            let index = cp.payload.generation.checked_sub(1).ok_or(BAD)? as usize;
            if index == chain.len() {
                return Ok(manual);
            }
            if chain.get(index) != Some(cp.as_ref()) {
                return Err(BAD);
            }
        }
        _ => {}
    }
    Ok(Some(GovernanceDelivery::History(chain)))
}

pub(super) fn history(dir: &Path) -> Result<Vec<Checkpoint>> {
    Ok(stored(dir)?.map(|r| r.active.history).unwrap_or_default())
}

impl Provision {
    fn base_pin(&self) -> Result<String> {
        if let Some(active) = &self.active {
            return Ok(active.base.clone());
        }
        let mut hash = blake3::Hasher::new();
        hash.update(b"monarr.mycelium.bootstrap.v1");
        hash.update(&serde_json::to_vec(&self.cfg).map_err(|_| BAD)?);
        hash.update(blake3::hash(self.lease.expose_secret().as_bytes()).as_bytes());
        hash.update(&self.key.public_key_bytes());
        Ok(hash.finalize().to_string())
    }

    pub(super) fn overlay(self, path: &Path) -> Result<Self> {
        let Some(record) = stored(path)? else {
            return Ok(self);
        };
        self.successor(record)
    }

    // A new lease changes its ID. Everything that defines the actor,
    // permissions, server and paired TLS endpoints must stay the same.
    fn successor(&self, record: Record) -> Result<Self> {
        let Record { config, active } = record;
        self.trust.check(&config)?;
        let old = &self.cfg;
        let old_access = &old.access.payload;
        let next = &config.access.payload;
        let issuer = decode_ed25519_pubkey_b64(&old.issuer_key).map_err(|_| BAD)?;
        old.access
            .verify(&issuer, DOMAIN, &old.swarm_id)
            .map_err(|_| BAD)?;
        config
            .access
            .verify(&issuer, DOMAIN, &old.swarm_id)
            .map_err(|_| BAD)?;
        let package = &active.package;
        let lease = package["lease"].as_str().ok_or(BAD)?;
        let standing = SwarmStandingLease::decode(lease).map_err(|_| BAD)?;
        let previous = SwarmStandingLease::decode(self.lease.expose_secret()).map_err(|_| BAD)?;
        if active.base != self.base_pin()?
            || old_access.member_key != self.key.public_key_b64()
            || previous.lease_id.to_string() != old_access.lease_id
            || next.lease_id == old_access.lease_id
            || next.lease_id != standing.lease_id.to_string()
            || standing.issued_at <= previous.issued_at
            || old_access.profile_id != next.profile_id
            || old_access.member_key != next.member_key
            || old_access.member_id != next.member_id
            || !same_scopes(&old_access.scopes, &next.scopes)
            || old_access.peer_sha256 != next.peer_sha256
            || package["swarm_id"] != config.swarm_id
            || package["membership"] != config.membership
            || config.membership["genesis"] != old.membership["genesis"]
            || self
                .active
                .as_ref()
                .is_some_and(|a| !active.history.starts_with(&a.history))
        {
            return Err(BAD);
        }
        match (&old.transport_permit, &config.transport_permit) {
            (None, None) if next.scopes.iter().all(|s| s == "reward") => {}
            (Some(a), Some(b))
                if a.local_sha256 == b.local_sha256
                    && a.peer_sha256 == b.peer_sha256
                    && a.export == b.export
                    && a.receive == b.receive
                    && a.governance_generation <= b.governance_generation
                    && b.governance_generation == active.history.len() as u64 =>
            {
                a.verify(&old.issuer_key, &old.swarm_id)?;
                b.verify(&old.issuer_key, &old.swarm_id)?;
                if !a.binds(
                    &old.access.signature_b64,
                    old_access.peer_sha256.as_deref(),
                    &old_access.scopes,
                    previous.expires_at,
                ) {
                    return Err(BAD);
                }
            }
            _ => return Err(BAD),
        }
        Ok(Self {
            cfg: config,
            lease: SecretString::new(lease),
            key: SwarmSigningKey::from_pkcs8_der(Zeroizing::new(self.key.pkcs8_der().to_vec()))
                .map_err(|_| BAD)?,
            trust: self.trust.clone(),
            active: Some(active),
        })
    }

    pub(super) fn matches_epoch(&self, key: &[u8; 32]) -> bool {
        self.active.as_ref().is_none_or(|a| {
            let mut bytes = Zeroizing::new([0u8; 32]);
            a.package["epoch_psk"].as_str().is_some_and(|raw| {
                STANDARD.decode_slice(raw, &mut bytes[..]).ok() == Some(32) && &*bytes == key
            })
        })
    }

    fn due(&self, now: DateTime<Utc>) -> Result<bool> {
        let lease = SwarmStandingLease::decode(self.lease.expose_secret()).map_err(|_| BAD)?;
        // A manual login and a routine mailbox poll must use the same
        // midpoint as the timer, even when the permit lasts under five minutes.
        let window = Window::new(
            lease.issued_at,
            lease.expires_at,
            self.cfg
                .transport_permit
                .as_ref()
                .and_then(Permit::early_renewal_limit),
        );
        Ok(self.active.is_none()
            || now.timestamp().div_euclid(86400) as u64 != lease.operational_epoch_day
            || window.due(now))
    }

    pub(super) async fn install_epoch(
        &self,
        state: &State,
        secret: &SecretString,
        dry: bool,
    ) -> Result<()> {
        if let Some(active) = &self.active {
            state
                .db
                .install_renewal(&active.package, secret, Utc::now(), dry)
                .await
                .map_err(|_| BAD)?;
        }
        Ok(())
    }
}

pub(super) struct Offer {
    pub(super) next: Provision,
    pub(super) bearer: SecretString,
    source: SecretString,
    prior: Option<GovernanceDelivery>,
    pub(super) history: Option<GovernanceDelivery>,
}

fn endpoint(dir: &Path) -> Result<SecretString> {
    credential(dir, "renewal.json", 65536)
}

impl Auth {
    /// Rescue accepts the authenticated operational key in memory. Legacy
    /// profiles still need an operator-provided key for the specific job.
    pub(crate) fn rescue_epoch(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let state = self.0.as_ref().ok_or(BAD)?;
        self.authorize("reward")?;
        let provision = Provision::read(&state.profile)?;
        let Some(active) = &provision.active else {
            return Ok(None);
        };
        let source = provision.fingerprint(&credential(&state.profile, "capmail.token", 513)?)?;
        if !self.current(|s| s.authenticated_source == Some(source))? {
            return Err(BAD);
        }
        let raw = active.package["epoch_psk"].as_str().ok_or(BAD)?;
        let key = Zeroizing::new(STANDARD.decode(raw).map_err(|_| BAD)?);
        if key.len() != 32 || key.iter().all(|&b| b == 0) {
            return Err(BAD);
        }
        Ok(Some(key))
    }
}

impl State {
    pub(super) async fn offer(
        &self,
        base: &Provision,
        stage: &mut ProfileRenewalStage,
    ) -> Result<Option<Offer>> {
        let cfg = &base.cfg;
        let Some(generation) = self
            .db
            .sync_profile_governance(&cfg.swarm_id, None, Utc::now())
            .await
            .map_err(|_| BAD)?
        else {
            return Ok(None);
        };
        let prior = self.checkpoint()?;
        let staged = prior
            .as_ref()
            .and_then(|d| d.checkpoints().last())
            .map_or(0, |p| p.payload.generation);
        let due = base.due(Utc::now())? || staged != generation;
        // A missing or misdirected downstream permit need not wait for a
        // new operational key or the primary lease midpoint. The same
        // coordinator, witnesses, issuer and mailbox checks remain mandatory.
        let repair = !due
            && self
                .handoff_ready(base, generation)
                .is_ok_and(|ready| self.worker.repair_handoff(ready, Instant::now()));
        let withdraw = || {
            if let Ok(mut active) = self.session.write() {
                *active = None;
            }
        };
        if staged > generation {
            withdraw();
        }
        *stage = ProfileRenewalStage::Configuration;
        let source = endpoint(&self.profile)?;
        *stage = ProfileRenewalStage::Enrollment;
        let issuer = decode_ed25519_pubkey_b64(&cfg.issuer_key).map_err(|_| BAD)?;
        cfg.access
            .verify(&issuer, DOMAIN, &cfg.swarm_id)
            .map_err(|_| BAD)?;
        let actor = &cfg.access.payload;
        if actor.profile_id != self.signer || actor.member_key != base.key.public_key_b64() {
            return Err(BAD);
        }
        let predecessor = self
            .db
            .check_profile_renewal_source(
                &cfg.swarm_id,
                &actor.member_id,
                &actor.member_key,
                &cfg.issuer_key,
                &base.lease,
                base.active.as_ref().map(|a| a.predecessor.as_str()),
            )
            .await
            .map_err(|_| BAD)?;
        let bearer = credential(&self.profile, "capmail.token", 513)?;
        let secret = SecretString::new(STANDARD.encode(base.key.pkcs8_der()));
        let psk = base
            .active
            .as_ref()
            .and_then(|a| a.package["epoch_psk"].as_str())
            .map(SecretString::new);
        let Some((response, approval, chain)) = self
            .db
            .fetch_profile_successor_observed(
                &source,
                &secret,
                &bearer,
                (&base.lease, psk.as_ref()),
                due || repair,
                (withdraw, stage),
            )
            .await
            .map_err(|_| BAD)?
        else {
            return Ok(None);
        };
        let config: Config = serde_json::from_str(approval.expose_secret()).map_err(|_| BAD)?;
        let active = Active {
            base: base.base_pin()?,
            predecessor,
            package: serde_json::from_str(response.expose_secret()).map_err(|_| BAD)?,
            history: chain.clone(),
        };
        let next = base.successor(Record { config, active })?;
        // The issuer can have a different clock from the quorum. The
        // main and downstream permits must have identical signed times.
        if let Some(permit) = &next.cfg.transport_permit {
            if !permit.await_issue().await {
                return Err(BAD);
            }
        }
        self.candidate(&next.cfg, &next.lease, &next.key)?;
        if next.cfg.transport_permit.as_ref().is_some_and(|p| {
            !p.permits(
                if p.export { "export" } else { "receive" },
                &p.local_sha256,
                &p.peer_sha256,
                p.governance_generation,
            )
        }) {
            return Err(BAD);
        }
        *stage = ProfileRenewalStage::GovernanceCheck;
        let history = merge(self.manual_checkpoint()?, chain)?;
        // An optional retry that still cannot authorize this exact route
        // must not rotate a healthy reward lease. A new epoch, governance
        // change or ordinary renewal always takes priority over handoff.
        if repair && !base.due(Utc::now())? {
            let previous = &base.active.as_ref().ok_or(BAD)?.package["epoch"];
            let fresh = next.active.as_ref().ok_or(BAD)?;
            let epoch = &fresh.package["epoch"];
            if generation == fresh.history.len() as u64
                && previous["day"] == epoch["day"]
                && previous["rev"] == epoch["rev"]
                && !self.handoff_ready(&next, generation).unwrap_or(false)
            {
                return Ok(None);
            }
        }
        Ok(Some(Offer {
            next,
            bearer,
            source,
            prior,
            history,
        }))
    }
}

impl Offer {
    // fsync the replacement before the metadata transaction. A crash at
    // either boundary re-enters the full mailbox and quorum verifiers.
    pub(super) fn publish(
        &self,
        state: &State,
        base: &Provision,
        bearer: &SecretString,
    ) -> Result<()> {
        let dir = &state.profile;
        let output = dir.join(FILE);
        guard_legacy_path(&output).map_err(|_| BAD)?;
        #[derive(Serialize)]
        struct Candidate<'a> {
            config: &'a Config,
            active: &'a Active,
        }
        let record = Candidate {
            config: &self.next.cfg,
            active: self.next.active.as_ref().ok_or(BAD)?,
        };
        let raw = Zeroizing::new(serde_json::to_vec(&record).map_err(|_| BAD)?);
        if raw.len() as u64 > LIMIT {
            return Err(BAD);
        }
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| BAD)?;
        file.write_all(&raw).map_err(|_| BAD)?;
        file.as_file().sync_all().map_err(|_| BAD)?;
        base.unchanged(dir, bearer)?;
        if state.checkpoint()? != self.prior || endpoint(dir)? != self.source {
            return Err(BAD);
        }
        file.persist(&output).map_err(|_| BAD)?;
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| BAD)?;
        Ok(())
    }
}

// Keep the signed renewal window separate from the short mailbox session.
// Refreshing CAPMail alone must never push a lease midpoint into the future.
#[derive(Clone, Copy)]
pub(super) struct Window {
    at: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Window {
    pub(super) fn new(issued: DateTime<Utc>, expiry: DateTime<Utc>, permit: Option<i64>) -> Self {
        let permit = permit.and_then(|t| DateTime::from_timestamp(t, 0));
        let until = permit.map_or(expiry, |end| end.min(expiry));
        let half = issued + (expiry - issued) / 2;
        // Don't poll continuously when a short permit qualifies for early
        // renewal at issuance. Use its midpoint in that case.
        let at = permit.map_or(half, |end| {
            let lead = chrono::Duration::seconds(300).min((end - issued) / 2);
            half.min(end - lead)
        });
        Self { at, until }
    }

    fn due(self, now: DateTime<Utc>) -> bool {
        now >= self.at
    }

    fn delay(self, now: DateTime<Utc>) -> Duration {
        if !self.due(now) {
            return (self.at - now).to_std().unwrap_or_default();
        }
        let retry = Duration::from_secs(15);
        // A failed offer can leave a valid but almost expired session.
        // Retry before its last useful second without busy-looping.
        let remaining = (self.until - now).to_std().unwrap_or_default();
        if remaining.is_zero() {
            retry
        } else {
            retry.min((remaining / 2).max(Duration::from_secs(1)))
        }
    }
}

// Anchor the schedule to the start of the previous pass. A six-second
// mailbox probe and a slow successor request must not consume the 90s
// session between successful checks. Wake at the UTC cutover as well.
pub(super) fn next_check(
    enabled: bool,
    window: Option<Window>,
    now: DateTime<Utc>,
    elapsed: Duration,
) -> Duration {
    let normal = Duration::from_secs(60);
    if !enabled {
        return normal;
    }
    let midnight =
        Duration::from_millis(86_400_000 - now.timestamp_millis().rem_euclid(86_400_000) as u64);
    let delay = if let Some(window) = window {
        normal
            .saturating_sub(elapsed)
            .max(Duration::from_secs(1))
            .min(window.delay(now))
    } else {
        Duration::from_secs(15)
    };
    delay.min(midnight)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_retries_back_off_independently_of_membership_checks() {
        let worker = Worker::new(true);
        let mut now = Instant::now();
        assert!(!Worker::new(false).repair_handoff(false, now));
        assert!(!worker.repair_handoff(true, now));
        for seconds in [45, 90, 180, 360, 720, 900, 900] {
            assert!(worker.repair_handoff(false, now));
            assert!(!worker.repair_handoff(false, now));
            now += Duration::from_secs(seconds);
            assert!(!worker.repair_handoff(false, now - Duration::from_secs(1)));
        }
        assert!(!worker.repair_handoff(true, now));
        assert!(worker.repair_handoff(false, now));
        assert!(worker.repair_handoff(false, now + Duration::from_secs(45)));
        assert!(worker.status().get("handoff_retry").is_none());
    }

    #[test]
    fn offer_diagnostic_survives_fallback_and_clears_on_the_next_pass() {
        let worker = Worker::new(true);
        for (stage, label) in [
            (ProfileRenewalStage::Configuration, "configuration"),
            (ProfileRenewalStage::Enrollment, "enrollment"),
            (ProfileRenewalStage::GovernanceRequest, "governance_request"),
            (ProfileRenewalStage::GovernanceCheck, "governance_check"),
            (ProfileRenewalStage::QuorumRequest, "quorum_request"),
            (ProfileRenewalStage::QuorumCheck, "quorum_check"),
            (ProfileRenewalStage::IssuerRequest, "issuer_request"),
            (ProfileRenewalStage::IssuerCheck, "issuer_check"),
        ] {
            worker.begin(Utc::now(), None);
            assert!(worker.status().get("held_at").is_none());
            worker.held_at(stage);
            worker.report("renewal_unavailable", false, None);
            assert_eq!(worker.status()["held_at"], label);
            worker.report("expired_session", false, None);
            assert_eq!(worker.status()["held_at"], label);
            assert!(worker.status()["last_installed"].is_null());
        }
        worker.begin(Utc::now(), None);
        worker.report("current", false, None);
        assert!(worker.status().get("held_at").is_none());
    }

    #[test]
    fn slow_refresh_catches_a_new_midpoint_once_and_respects_replacement() {
        let t = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let worker = Worker::new(true);
        let short = Some(Window::new(t(0), t(42), None));
        let normal = Some(Window::new(t(0), t(21600), None));
        worker.begin(t(-1), normal);
        assert_eq!(
            worker.delay(short, t(22), Duration::from_secs(23)),
            Duration::from_secs(1)
        );
        // A failed follow-up with the same grant resumes the ordinary retry.
        worker.begin(t(23), short);
        assert_eq!(
            worker.delay(short, t(24), Duration::from_secs(1)),
            Duration::from_secs(9)
        );
        // Installing a longer grant supersedes a crossed old midpoint.
        worker.begin(t(20), short);
        assert_eq!(
            worker.delay(normal, t(24), Duration::from_secs(4)),
            Duration::from_secs(56)
        );
        assert!(worker.status().get("pass").is_none());
    }

    #[test]
    fn permit_wake_survives_withdrawal_but_an_already_due_attempt_backs_off() {
        let t = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let worker = Worker::new(true);
        let grant = Some(Window::new(t(0), t(21600), Some(t(3600).timestamp())));
        let elapsed = Duration::from_secs(2);
        worker.begin(t(3299), grant);
        for current in [grant, None] {
            assert_eq!(
                worker.delay(current, t(3301), elapsed),
                Duration::from_secs(1)
            );
        }
        worker.begin(t(3300), grant);
        assert_eq!(
            worker.delay(grant, t(3302), elapsed),
            Duration::from_secs(15)
        );
        worker.begin(t(3302), None);
        assert_eq!(
            worker.delay(None, t(3304), elapsed),
            Duration::from_secs(15)
        );
    }

    #[test]
    fn withdrawn_session_keeps_the_next_signed_wake_even_before_it_is_due() {
        let t = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let worker = Worker::new(true);
        let elapsed = Duration::from_secs(1);
        // A manual CAPMail check fails one second before a short permit's
        // midpoint. A full 15 second retry would miss even its expiry.
        let permit = Some(Window::new(t(0), t(21600), Some(t(20).timestamp())));
        worker.begin(t(8), permit);
        worker.report("capmail_access_denied", false, None);
        assert_eq!(worker.delay(None, t(9), elapsed), Duration::from_secs(1));
        // At the deadline a further denial uses the ordinary retry interval.
        worker.begin(t(10), None);
        worker.report("capmail_access_denied", false, None);
        assert_eq!(worker.delay(None, t(11), elapsed), Duration::from_secs(15));

        // A 42 second lease renews at second 21. A second outage check
        // starts with no authenticated session, but still has that deadline.
        let lease = Some(Window::new(t(0), t(42), None));
        worker.begin(t(1), lease);
        worker.report("capmail_timeout", false, None);
        assert_eq!(worker.delay(None, t(2), elapsed), Duration::from_secs(15));
        worker.begin(t(17), None);
        worker.report("capmail_timeout", false, None);
        assert_eq!(worker.delay(None, t(18), elapsed), Duration::from_secs(3));
        // A verified replacement immediately supersedes the old timer.
        let new = Some(Window::new(t(17), t(217), None));
        assert_eq!(worker.delay(new, t(18), elapsed), Duration::from_secs(59));
    }

    #[test]
    fn failed_midnight_pass_retries_once_only_for_automatic_renewal() {
        let t = |s: i64| DateTime::from_timestamp(86400 + s, 0).unwrap();
        let elapsed = Duration::from_secs(4);
        for (enabled, first, second) in [(true, 1, 15), (false, 60, 60)] {
            let worker = Worker::new(enabled);
            worker.begin(t(-2), None);
            worker.report("capmail_timeout", false, None);
            assert_eq!(
                worker.delay(None, t(2), elapsed),
                Duration::from_secs(first)
            );
            worker.begin(t(3), None);
            worker.report("capmail_timeout", false, None);
            assert_eq!(
                worker.delay(None, t(7), elapsed),
                Duration::from_secs(second)
            );
        }
    }

    #[tokio::test]
    async fn manual_failure_notifies_worker_and_replaces_last_pass_start() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(State {
            handoff: false,
            profile: tmp.path().to_owned(),
            signer: String::new(),
            db: SwarmDb::open(&tmp.path().join("swarm.db")).unwrap(),
            session: RwLock::new(None),
            renew: tokio::sync::Mutex::new(()),
            worker: Worker::new(true),
        });
        let auth = Auth(Some(state.clone()));
        let worker = &state.worker;
        let before = Utc::now();
        worker.begin(before - chrono::Duration::days(1), None);
        let changed = worker.changed.notified();
        // No provision exists. Even this early failure must reset the
        // missed-midnight schedule and wake the sleeping timer.
        assert!(auth.refresh().await.is_err());
        tokio::time::timeout(Duration::from_secs(1), changed)
            .await
            .unwrap();
        let start = worker.status.read().unwrap().pass.unwrap().started;
        assert!(start >= before);
        assert_eq!(
            worker.delay(None, start, Duration::ZERO),
            next_check(true, None, start, Duration::ZERO)
        );
    }

    #[test]
    fn cadence_reserves_time_for_a_full_probe_and_retries_at_utc_rollover() {
        let noon = DateTime::from_timestamp(43200, 0).unwrap();
        let late = DateTime::from_timestamp(86399, 500_000_000).unwrap();
        let slow = Duration::from_secs(25);
        let active = Some(Window::new(noon, noon + chrono::Duration::days(2), None));
        assert_eq!(
            next_check(true, active, noon, slow),
            Duration::from_secs(35)
        );
        assert_eq!(next_check(true, None, noon, slow), Duration::from_secs(15));
        assert_eq!(
            next_check(true, active, late, slow),
            Duration::from_millis(500)
        );
        assert_eq!(
            next_check(true, None, late, slow),
            Duration::from_millis(500)
        );
        assert_eq!(
            next_check(false, active, late, slow),
            Duration::from_secs(60)
        );
        assert_eq!(
            next_check(true, active, noon, Duration::from_secs(100)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn short_lease_refresh_uses_issuance_time_and_shortens_retries() {
        let time = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let lease = Some(Window::new(time(0), time(42), None));
        let wake = |at| next_check(true, lease, time(at), Duration::from_secs(2));
        assert_eq!(wake(2), Duration::from_secs(19));
        assert_eq!(wake(20), Duration::from_secs(1));
        assert_eq!(wake(30), Duration::from_secs(6));
        assert_eq!(wake(41), Duration::from_secs(1));
        assert_eq!(
            next_check(false, lease, time(41), Duration::ZERO),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn short_lease_and_matching_permit_are_not_due_on_each_mailbox_poll() {
        let t = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let window = Window::new(t(0), t(240), Some(t(240).timestamp()));
        for seconds in [0, 1, 60, 119] {
            assert!(!window.due(t(seconds)));
        }
        assert_eq!(window.delay(t(60)), Duration::from_secs(60));
        assert!(window.due(t(120)));
    }

    #[test]
    fn short_permit_on_long_lease_is_due_at_the_permit_midpoint() {
        let t = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let window = Window::new(t(0), t(21600), Some(t(40).timestamp()));
        assert!(!window.due(t(19)));
        assert_eq!(window.delay(t(19)), Duration::from_secs(1));
        assert!(window.due(t(20)));
    }

    #[test]
    fn shorter_permit_can_advance_renewal_but_never_prolong_the_lease() {
        let t = |s: i64| DateTime::from_timestamp(43200 + s, 0).unwrap();
        let delay = |lease, permit, now| {
            next_check(
                true,
                Some(Window::new(t(0), t(lease), Some(t(permit).timestamp()))),
                t(now),
                Duration::ZERO,
            )
        };
        assert_eq!(delay(21600, 3600, 3280), Duration::from_secs(20));
        assert_eq!(delay(21600, 40, 4), Duration::from_secs(16));
        assert_eq!(delay(240, 240, 2), Duration::from_secs(60));
        assert_eq!(delay(40, 3600, 4), Duration::from_secs(16));
    }
}
