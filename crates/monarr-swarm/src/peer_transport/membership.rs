//! One immutable credential snapshot per Noise handshake. Replacing a snapshot
//! leaves the listener, peer directory, revocations and payload owners intact.
use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::DateTime;
use monarr_bt::swarm_noise::VerifiedSwarmPeer;
use monarr_swarm_crypto::certs::{
    LeaseValidity, StandingState, SwarmStandingLease, PARTITION_SEED_ONLY_FALLBACK_SECS,
};
use monarr_swarm_crypto::governance::ProtocolAccessMode;
use zeroize::Zeroize;

fn held() -> MonarrError {
    MonarrError::Policy("Mycelium peer membership unavailable or changed".into())
}

pub(super) struct Membership {
    current: Arc<Credentials>,
    held: bool,
}

// Deliberately not serializable. The status projection compares lease_id
// in memory and releases only timing, version and boolean evidence.
pub(crate) struct ManagedTransportVersion {
    pub(crate) day: u64,
    pub(crate) revision: u32,
    pub(crate) generation: u64,
    pub(crate) key_bound: bool,
    pub(crate) issued_at: DateTime<Utc>,
    pub(crate) expires_at: DateTime<Utc>,
    pub(crate) lease_id: Uuid,
}

pub(super) struct Credentials {
    pub(super) identity: SwarmTransportIdentity,
    pub(super) trust: DynamicTrustVerifier,
    // Existing callers can supply a static identity. The managed runtime
    // enables strict local validity checks before binding its listener.
    lease: Option<BoundLease>,
    governance: Option<GovernanceHead>,
    pub(super) retired: CancellationToken,
}

/// Identity of a committed governance row. Ordinary lease renewal can reuse
/// live sessions only while both the epoch and this trust boundary agree.
#[derive(PartialEq, Eq)]
struct GovernanceHead {
    generation: u64,
    fingerprint: String,
    lease_start: Option<DateTime<Utc>>,
    sunset: Option<DateTime<Utc>>,
}

impl GovernanceHead {
    async fn load(db: &SwarmDb, id: &SwarmTransportIdentity) -> Result<Self> {
        let swarm = id.swarm_id_hex();
        let roster = id.witness_roster.clone();
        db.call_conn(move |c| {
            // The installer has already verified the signed chain. The latest
            // checkpoint supplies the lease floor. A later announcement cannot
            // extend a protocol cutoff signed earlier in this history.
            let mut query = c
                .prepare(
                    "SELECT epoch_num, checkpoint_sha256, supernode_roster_json, signed_blob
                 FROM swarm_governance_epochs
                 WHERE EXISTS (SELECT 1 FROM swarm_identity WHERE singleton=1 AND swarm_id=?1)
                   AND (epoch_num=(SELECT MAX(epoch_num) FROM swarm_governance_epochs)
                        OR upgrade_sunset_at IS NOT NULL)
                 ORDER BY epoch_num DESC",
                )
                .map_err(db_err)?;
            let mut rows = query.query([swarm]).map_err(db_err)?;
            let now = Utc::now();
            let mut head: Option<Self> = None;
            while let Some(row) = rows.next().map_err(db_err)? {
                let generation = row.get::<_, u64>(0).map_err(db_err)?;
                let fingerprint = row.get::<_, String>(1).map_err(db_err)?;
                if head.is_none() {
                    let stored = row.get::<_, String>(2).map_err(db_err)?;
                    if serde_json::from_str::<Vec<SwarmSupernodeCert>>(&stored)
                        .map_err(|_| held())?
                        != roster
                    {
                        return Err(held());
                    }
                    head = Some(Self {
                        generation,
                        fingerprint: fingerprint.clone(),
                        lease_start: None,
                        sunset: None,
                    });
                }
                if generation == 0 {
                    continue;
                }
                let blob = row.get::<_, Vec<u8>>(3).map_err(db_err)?;
                let cp = crate::renewal::governance::Checkpoint::from_bounded_json(&blob)
                    .map_err(|_| held())?
                    .payload;
                if hex::encode(Sha256::digest(&blob)) != fingerprint
                    || cp.generation != generation
                    || cp.issued_at > now
                    || cp.access_mode_for("1.0.0", now) != ProtocolAccessMode::Full
                {
                    return Err(held());
                }
                let current = head.as_mut().ok_or_else(held)?;
                current.lease_start.get_or_insert(cp.issued_at);
                if let Some(at) = cp
                    .sunset_utc
                    .filter(|at| cp.access_mode_for("1.0.0", *at) != ProtocolAccessMode::Full)
                {
                    current.sunset = Some(at.min(current.sunset.unwrap_or(at)));
                }
            }
            head.ok_or_else(held)
        })
        .await
    }
}

struct BoundLease {
    id: String,
    anchor: String,
    sponsor: Option<String>,
    issued: DateTime<Utc>,
    expires: DateTime<Utc>,
    deadline: Instant,
    revision: u32,
}

impl BoundLease {
    fn verify(id: &SwarmTransportIdentity, started: Instant, now: DateTime<Utc>) -> Result<Self> {
        let lease = SwarmStandingLease::decode(&id.standing_lease_b64).map_err(|_| held())?;
        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        if u64::try_from(now.timestamp().div_euclid(86_400)).ok() != Some(id.epoch_day)
            || id.epoch_psk == [0; 32]
            || (lease.operational_epoch_rev > 0 && id.prev_epoch_psk.is_some())
            || lease.member_cert_id.to_string() != id.member_id
            || lease.operational_epoch_day != id.epoch_day
            || lease.standing_state != StandingState::Active
            || lease.issued_at > now
            || lease.expires_at <= now
            || id.witness_roster.iter().any(|sn| {
                !ids.insert(sn.cert_id)
                    || !keys.insert(&sn.ed25519_pubkey_b64)
                    || sn.issued_at > now
                    || sn.expires_at <= now
                    || sn.validate(now).is_err()
            })
            || !id
                .witness_roster
                .iter()
                .any(|sn| sn.cert_id == lease.cluster_anchor_cert_id)
            || !matches!(
                lease.verify(&id.swarm_id_hex(), &id.witness_roster, now),
                Ok(LeaseValidity::Active)
            )
        {
            return Err(held());
        }
        let midnight = now
            .date_naive()
            .succ_opt()
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .ok_or_else(held)?
            .and_utc();
        let mut expires = id
            .witness_roster
            .iter()
            .fold(lease.expires_at.min(midnight), |end, sn| {
                end.min(sn.expires_at)
            });
        if let Some(policy) = id.sunset_policy {
            if policy.min_protocol_version > SWARM_NOISE_PROTOCOL_VERSION {
                expires = expires.min(policy.sunset_at);
            }
        }
        let ttl = (expires - now).to_std().map_err(|_| held())?;
        Ok(Self {
            id: lease.lease_id.to_string(),
            anchor: lease.cluster_anchor_cert_id.to_string(),
            sponsor: lease.sponsor_cert_id.map(|uuid| uuid.to_string()),
            issued: lease.issued_at,
            expires,
            deadline: started.checked_add(ttl).ok_or_else(held)?,
            revision: lease.operational_epoch_rev,
        })
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        self.identity.epoch_psk.zeroize();
        self.identity.prev_epoch_psk.zeroize();
        self.identity.standing_lease_b64.zeroize();
    }
}

impl Credentials {
    /// Either participant may sponsor a different member. Neither can
    /// independently observe its own lease or its direct counterparty.
    pub(super) fn independent_witness(&self, member: &str, lease: &str) -> bool {
        self.identity.member_id != member
            && self.lease.as_ref().is_some_and(|local| {
                local.id != lease
                    && local.anchor != member
                    && local.sponsor.as_deref() != Some(member)
            })
    }

    fn governance_matches(&self, conn: &rusqlite::Connection) -> Result<bool> {
        let Some(head) = &self.governance else {
            return Ok(true);
        };
        let current = conn
            .query_row(
                "SELECT epoch_num=?1 AND checkpoint_sha256=?2
             FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1",
                params![head.generation, head.fingerprint],
                |r| r.get::<_, bool>(0),
            )
            .optional()
            .map_err(db_err)?;
        Ok(current == Some(true))
    }

    pub(super) fn check_governance(&self, conn: &rusqlite::Connection) -> Result<()> {
        if !self.governance_matches(conn)? {
            // Cancel this generation only. A slower DB read must not retire
            // a new, already verified snapshot installed during the await.
            self.retired.cancel();
            return Err(held());
        }
        Ok(())
    }

    fn check_local(&self) -> Result<()> {
        if self.retired.is_cancelled() {
            return Err(held());
        }
        if let Some(lease) = &self.lease {
            let now = Utc::now();
            let id = &self.identity;
            if now < lease.issued
                || now >= lease.expires
                || Instant::now() >= lease.deadline
                || self
                    .trust
                    .check_revocation(&id.member_id, &lease.id, id.revocation_delta_seq)
                    != PeerRevocationState::NotRevoked
            {
                return Err(held());
            }
            let revoked = self.trust.revoked_ids.read().map_err(|_| held())?;
            if !revoked.is_empty()
                && (revoked.contains(&lease.anchor)
                    || lease.sponsor.as_ref().is_some_and(|s| revoked.contains(s))
                    || revoked.contains(&id.local_signer.public_key_b64().to_ascii_lowercase())
                    || id.witness_roster.iter().any(|sn| {
                        revoked.contains(&sn.cert_id.to_string())
                            || revoked.contains(&sn.ed25519_pubkey_b64.to_ascii_lowercase())
                    }))
            {
                return Err(held());
            }
        }
        Ok(())
    }

    pub(super) fn check_peer(&self, peer: &VerifiedSwarmPeer) -> Result<()> {
        self.check_local()?;
        if let Some(epoch) = self.trust.required_operational_epoch() {
            let since_expiry = Utc::now() - peer.lease_expires_at;
            // Full sessions reauthenticate on expiry. Existing seed-only
            // uploads retain the protocol's bounded partition grace.
            if epoch != (peer.operational_epoch_day, peer.operational_epoch_rev)
                || since_expiry > chrono::Duration::seconds(PARTITION_SEED_ONLY_FALLBACK_SECS)
                || (since_expiry >= chrono::Duration::zero()
                    && peer.standing.can_serve_download_to_peer())
            {
                return Err(held());
            }
        }
        if self
            .trust
            .check_revocation(&peer.member_id, &peer.lease_id, peer.revocation_delta_seq)
            != PeerRevocationState::NotRevoked
            || self.trust.expected_node_pubkey(&peer.member_id) != Some(peer.node_pubkey)
        {
            return Err(held());
        }
        let revoked = self.trust.revoked_ids.read().map_err(|_| held())?;
        if !revoked.is_empty()
            && (revoked.contains(&peer.cluster_anchor_cert_id)
                || peer
                    .sponsor_cert_id
                    .as_ref()
                    .is_some_and(|s| revoked.contains(s))
                || revoked.contains(
                    &URL_SAFE_NO_PAD
                        .encode(peer.node_pubkey)
                        .to_ascii_lowercase(),
                ))
        {
            return Err(held());
        }
        Ok(())
    }
}

impl Membership {
    pub(super) fn new(identity: SwarmTransportIdentity, trust: DynamicTrustVerifier) -> Self {
        Self {
            current: Arc::new(Credentials {
                identity,
                trust,
                lease: None,
                governance: None,
                retired: CancellationToken::new(),
            }),
            held: false,
        }
    }
}

impl SwarmPeerTransport {
    /// Activate the configured standing lease on a standalone witness.
    /// The caller independently authenticates the swarm, member key, roster
    /// and epoch secret before constructing this transport. This operation
    /// cannot change those pins or replace a managed profile's governance.
    pub fn activate_witness_membership(
        &self,
        identity: SwarmTransportIdentity,
        lease_start: DateTime<Utc>,
        revoked: &[String],
    ) -> Result<()> {
        let snapshot = self.for_handshake()?;
        let prior = &snapshot.identity;
        if snapshot.governance.is_some()
            || prior.standing_lease_b64 != identity.standing_lease_b64
            || prior.epoch_psk != identity.epoch_psk
            || prior.prev_epoch_psk != identity.prev_epoch_psk
            || prior.epoch_day != identity.epoch_day
            || prior.revocation_delta_seq != identity.revocation_delta_seq
            || prior.sunset_policy != identity.sunset_policy
            || prior.witness_roster != identity.witness_roster
            || !same_revocation_source(prior, &identity)
        {
            return Err(held());
        }
        if revoked.iter().any(|id| id.is_empty() || id.trim() != id) {
            return Err(held());
        }
        // Cover assets, sponsors and roster roles as well as member/lease IDs.
        snapshot
            .trust
            .merge_revoked(revoked.iter().map(|id| id.to_ascii_lowercase()).collect())?;
        self.install_membership(identity, None, Some(lease_start))
    }

    /// A legacy static transport may also measure service. Give its probe
    /// a strict, short-lived snapshot without changing unrelated sessions.
    pub(super) fn for_witness(&self) -> Result<Arc<Credentials>> {
        let snapshot = self.for_handshake()?;
        if snapshot.lease.is_some() {
            return Ok(snapshot);
        }
        let lease = BoundLease::verify(&snapshot.identity, Instant::now(), Utc::now())?;
        let mut trust = snapshot.trust.clone();
        trust.epoch = Some((snapshot.identity.epoch_day, lease.revision));
        let probe = Arc::new(Credentials {
            identity: snapshot.identity.clone(),
            trust,
            lease: Some(lease),
            governance: None,
            retired: snapshot.retired.clone(),
        });
        probe.check_local()?;
        Ok(probe)
    }

    /// Stop new sessions without disabling the listener or upgrading an
    /// existing session's permissions. A verified update clears the hold.
    pub(crate) fn hold_membership(&self) {
        if let Ok(mut state) = self.membership.write() {
            state.held = true;
        }
    }

    /// The caller validates the pinned genesis, member/subnet certificates,
    /// epoch summary, validity interval and secret binding before activation.
    pub(crate) async fn update_live_membership(
        &self,
        identity: SwarmTransportIdentity,
        checked_generation: i64,
    ) -> Result<()> {
        let head = GovernanceHead::load(&self.swarm_db, &identity).await?;
        // A same-roster update can still supersede the verified key binding.
        if u64::try_from(checked_generation).ok() != Some(head.generation) {
            return Err(held());
        }
        self.replace_membership(identity, Some(head))
    }

    fn replace_membership(
        &self,
        identity: SwarmTransportIdentity,
        governance: Option<GovernanceHead>,
    ) -> Result<()> {
        let floor = governance.as_ref().and_then(|head| head.lease_start);
        self.install_membership(identity, governance, floor)
    }

    fn install_membership(
        &self,
        identity: SwarmTransportIdentity,
        governance: Option<GovernanceHead>,
        lease_start: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let started = Instant::now();
        let now = Utc::now();
        let mut lease = BoundLease::verify(&identity, started, now)?;
        if lease_start.is_some_and(|start| lease.issued < start) {
            return Err(held());
        }
        if let Some(sunset) = governance.as_ref().and_then(|head| head.sunset) {
            lease.expires = lease.expires.min(sunset);
            let ttl = (lease.expires - now).to_std().map_err(|_| held())?;
            lease.deadline = started.checked_add(ttl).ok_or_else(held)?;
        }
        let mut state = self.membership.write().map_err(|_| held())?;
        let old = &state.current;
        let prior = &old.identity;
        // Check under the write lock too. A concurrent live activation
        // between witness preflight and installation must always win.
        if (governance.is_none()
            && (old.governance.is_some()
                || (lease_start.is_some() && (state.held || old.trust.lease_start > lease_start))))
            || prior.swarm_id != identity.swarm_id
            || prior.member_id != identity.member_id
            || prior.local_signer.public_key_bytes() != identity.local_signer.public_key_bytes()
            || prior.revocation_delta_seq > identity.revocation_delta_seq
            || prior.epoch_day > identity.epoch_day
        {
            return Err(held());
        }
        let mut compatible = false;
        if let Some(previous) = &old.lease {
            let same_epoch =
                (prior.epoch_day, previous.revision) == (identity.epoch_day, lease.revision);
            let same_key = prior.epoch_psk == identity.epoch_psk;
            if prior.epoch_day == identity.epoch_day && previous.revision > lease.revision
                || same_epoch != same_key
                || previous.anchor != lease.anchor
                || previous.id != lease.id && previous.issued >= lease.issued
            {
                return Err(held());
            }
            if previous.id == lease.id {
                if prior.standing_lease_b64 != identity.standing_lease_b64 {
                    return Err(held());
                }
                // Re-reading the same grant cannot reset its monotonic clock.
                lease.deadline = lease.deadline.min(previous.deadline);
            }
            compatible = same_epoch
                && old.governance == governance
                && old.trust.lease_start == lease_start
                && !old.retired.is_cancelled()
                && same_revocation_source(prior, &identity)
                && previous.sponsor == lease.sponsor
                && prior.prev_epoch_psk == identity.prev_epoch_psk
                && prior.sunset_policy == identity.sunset_policy
                && prior.witness_roster == identity.witness_roster
                && prior.revocation_delta_seq == identity.revocation_delta_seq;
        }
        let trust = DynamicTrustVerifier {
            epoch: Some((identity.epoch_day, lease.revision)),
            lease_start,
            active_supernodes: identity.witness_roster.clone(),
            is_revoked: identity.is_revoked.clone(),
            member_pubkeys: old.trust.member_pubkeys.clone(),
            revoked_ids: old.trust.revoked_ids.clone(),
        };
        let next = Credentials {
            identity,
            trust,
            lease: Some(lease),
            governance,
            retired: if compatible {
                old.retired.clone()
            } else {
                CancellationToken::new()
            },
        };
        next.check_local()?;
        // An ordinary renewal keeps existing sessions on their own deadline.
        // Changes to the trust boundary retire every previous snapshot.
        if !compatible {
            old.retired.cancel();
        }
        state.current = Arc::new(next);
        state.held = false;
        Ok(())
    }

    pub(super) fn current_credentials(&self) -> Result<Arc<Credentials>> {
        Ok(self.membership.read().map_err(|_| held())?.current.clone())
    }

    pub(super) fn for_handshake(&self) -> Result<Arc<Credentials>> {
        let creds = {
            let state = self.membership.read().map_err(|_| held())?;
            if state.held {
                return Err(held());
            }
            state.current.clone()
        };
        creds.check_local()?;
        Ok(creds)
    }

    /// Public coordinates of one usable managed handshake. Reading status
    /// must not retire a session, update trust or export a key fingerprint.
    pub(crate) async fn managed_transport_version(&self) -> Option<ManagedTransportVersion> {
        let creds = self.for_handshake().ok()?;
        let head = creds.governance.as_ref()?;
        let (day, revision) = creds.trust.required_operational_epoch()?;
        let id = &creds.identity;
        let lease = SwarmStandingLease::decode(&id.standing_lease_b64).ok()?;
        let (generation, key_bound) = self
            .swarm_db
            .check_live_authority(
                &lease,
                &id.standing_lease_b64,
                &id.epoch_psk,
                &id.witness_roster,
            )
            .await
            .ok()?;
        let snapshot = creds.clone();
        if u64::try_from(generation).ok()? != head.generation
            || !self
                .swarm_db
                .call_conn(move |conn| snapshot.governance_matches(conn))
                .await
                .ok()?
            || !Arc::ptr_eq(&creds, &self.for_handshake().ok()?)
        {
            return None;
        }
        Some(ManagedTransportVersion {
            day,
            revision,
            generation: head.generation,
            key_bound,
            issued_at: lease.issued_at,
            expires_at: lease.expires_at,
            lease_id: lease.lease_id,
        })
    }

    pub(super) fn check_access(&self, creds: &Credentials, peer: &VerifiedSwarmPeer) -> Result<()> {
        // A hold or a trust change while the network was waiting must win.
        self.for_handshake()?;
        creds.check_peer(peer)
    }

    /// One-use rescue jobs cannot carry over to a replacement lease. Check
    /// both local clocks and both participants on every resumed write. A
    /// static witness has a verified private snapshot (see for_witness).
    pub(super) fn check_rescue_access(
        &self,
        creds: &Arc<Credentials>,
        peer: &VerifiedSwarmPeer,
    ) -> Result<()> {
        let active = self.for_handshake()?;
        if creds.lease.is_none()
            || (active.lease.is_some() && !Arc::ptr_eq(&active, creds))
            || peer.lease_expires_at <= Utc::now()
        {
            return Err(held());
        }
        creds.check_peer(peer)
    }

    /// An installed checkpoint may have changed during a network wait or disk
    /// read. Static users retain the existing handshake and refresh behavior.
    pub(super) async fn recheck_after_io(&self, creds: &Credentials) -> Result<()> {
        if creds.governance.is_some() {
            self.refresh_revocations().await?;
        }
        Ok(())
    }

    pub(super) async fn check_after_io(
        &self,
        creds: &Credentials,
        peer: &VerifiedSwarmPeer,
    ) -> Result<()> {
        self.recheck_after_io(creds).await?;
        self.check_access(creds, peer)
    }
}

fn same_revocation_source(a: &SwarmTransportIdentity, b: &SwarmTransportIdentity) -> bool {
    match (&a.is_revoked, &b.is_revoked) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod witness_tests {
    use super::*;
    use crate::rewards::{Grant, Member, Policy, PolicyTerms};
    use monarr_bt::swarm_noise::PeerStandingAccess;
    use monarr_swarm_crypto::{generate_x25519_pubkey_b64, AlgId, SigEnvelope};

    type Roster = Vec<(SwarmSigningKey, SwarmSupernodeCert)>;

    fn identity() -> (SwarmTransportIdentity, Roster) {
        let now = Utc::now();
        let roster: Roster = (1..=5u8)
            .map(|n| {
                let key = SwarmSigningKey::generate().unwrap();
                let cert = SwarmSupernodeCert::new_uniform(
                    Uuid::new_v4(),
                    key.public_key_b64(),
                    generate_x25519_pubkey_b64().unwrap(),
                    hex::encode([n; 32]),
                    1,
                    now - chrono::Duration::days(1),
                );
                (key, cert)
            })
            .collect();
        let mut lease = SwarmStandingLease {
            proto_epoch: 1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: hex::encode([42; 32]),
            lease_id: Uuid::new_v4(),
            member_cert_id: Uuid::new_v4(),
            cluster_anchor_cert_id: roster[0].1.cert_id,
            sponsor_cert_id: None,
            standing_state: StandingState::Active,
            issued_at: now,
            expires_at: now + chrono::Duration::hours(1),
            operational_epoch_day: now.timestamp().div_euclid(86400) as u64,
            operational_epoch_rev: 1,
            sealed_epoch_psk_b64: None,
            witness_sigs: vec![],
        };
        lease
            .sign_witnesses(&[&roster[1], &roster[2], &roster[3]])
            .unwrap();
        let id = SwarmTransportIdentity {
            swarm_id: [42; 32],
            member_id: lease.member_cert_id.to_string(),
            local_signer: SwarmSigningKey::generate().unwrap(),
            standing_lease_b64: lease.encode().unwrap(),
            epoch_psk: [5; 32],
            prev_epoch_psk: None,
            epoch_day: lease.operational_epoch_day,
            witness_roster: roster.iter().map(|(_, cert)| cert.clone()).collect(),
            revocation_delta_seq: 0,
            sunset_policy: None,
            handshake_timeout: Duration::from_secs(2),
            is_revoked: None,
        };
        (id, roster)
    }

    fn transport(id: &SwarmTransportIdentity) -> (tempfile::TempDir, SwarmPeerTransport) {
        let dir = tempfile::tempdir().unwrap();
        let paths = SwarmPaths::new(dir.path().join("witness"));
        paths.ensure_dirs_0700().unwrap();
        let db = SwarmDb::open(&paths.swarm_db_path()).unwrap();
        let catalog = SwarmCatalogDb::open(&paths.catalog_db_path()).unwrap();
        let t = SwarmPeerTransport::new(id.clone(), paths, &SwarmConfig::default(), db, catalog)
            .unwrap();
        (dir, t)
    }

    #[tokio::test]
    async fn witness_activation_verifies_standing_and_cannot_remove_live_governance() {
        let (id, roster) = identity();
        let mut expired = id.clone();
        let mut lease = SwarmStandingLease::decode(&id.standing_lease_b64).unwrap();
        lease.issued_at -= chrono::Duration::minutes(20);
        lease.expires_at = Utc::now() - chrono::Duration::seconds(1);
        lease.witness_sigs.clear();
        lease
            .sign_witnesses(&[&roster[1], &roster[2], &roster[3]])
            .unwrap();
        expired.standing_lease_b64 = lease.encode().unwrap();
        let (_dir, stale) = transport(&expired);
        assert!(stale
            .activate_witness_membership(expired, chrono::DateTime::UNIX_EPOCH, &[])
            .is_err());
        assert!(stale.for_witness().is_err());

        let (_dir, t) = transport(&id);
        let mut switched = id.clone();
        switched.is_revoked = Some(Arc::new(|_, _| false));
        assert!(t
            .activate_witness_membership(switched, chrono::DateTime::UNIX_EPOCH, &[])
            .is_err());
        t.activate_witness_membership(id.clone(), chrono::DateTime::UNIX_EPOCH, &[])
            .unwrap();
        // A later governance checkpoint invalidates an older lease even if
        // the authority list and operational epoch have not changed.
        assert!(t
            .activate_witness_membership(id.clone(), Utc::now() + chrono::Duration::minutes(1), &[])
            .is_err());
        let active = t.for_handshake().unwrap();
        assert_eq!(
            active.trust.required_lease_start(),
            Some(chrono::DateTime::UNIX_EPOCH)
        );
        assert_eq!(
            active.trust.required_operational_epoch(),
            Some((id.epoch_day, 1))
        );
        let head = GovernanceHead {
            generation: 1,
            fingerprint: "55".repeat(32),
            lease_start: Some(lease.issued_at),
            sunset: None,
        };
        t.replace_membership(id.clone(), Some(head)).unwrap();
        assert!(active.retired.is_cancelled());
        let managed = t.for_handshake().unwrap();
        assert!(t
            .activate_witness_membership(id.clone(), chrono::DateTime::UNIX_EPOCH, &[])
            .is_err());
        assert!(t.replace_membership(id.clone(), None).is_err());
        assert!(Arc::ptr_eq(&managed, &t.for_handshake().unwrap()));
        t.hold_membership();
        assert!(t
            .activate_witness_membership(id, chrono::DateTime::UNIX_EPOCH, &[])
            .is_err());
        assert!(t.for_witness().is_err());
    }

    #[tokio::test]
    async fn witness_preview_checks_pins_and_roles_before_contact_and_rechecks_peer_expiry() {
        let (id, roster) = identity();
        let (_dir, t) = transport(&id);
        let witness = &roster[1].0;
        let issuer = &roster[3].0;
        let target = SwarmSigningKey::generate().unwrap();
        let m = Member {
            swarm_id: id.swarm_id_hex(),
            member_id: Uuid::new_v4().to_string(),
            member_key: target.public_key_b64(),
            lease_id: Uuid::new_v4().to_string(),
            profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
            issuer_key: issuer.public_key_b64(),
        };
        let now = Utc::now().timestamp();
        let terms = PolicyTerms {
            swarm_id: m.swarm_id.clone(),
            issuer_key: m.issuer_key.clone(),
            authority_key: roster[4].0.public_key_b64(),
            witness_keys: vec![witness.public_key_b64(), roster[2].0.public_key_b64()],
            valid_from: now - 60,
            expires_at: now + 300,
            posting_allowed: false,
            require_coverage: false,
            member_daily_mbp: 5000,
            subnet_daily_mbp: 10000,
            swarm_daily_mbp: 20000,
        };
        let policy = Policy {
            signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        };
        let make = |pieces: usize| {
            let (bytes, meta, generation) = crate::catalog::build_test_swarm_torrent(
                "episode.mkv",
                &vec![7u8; pieces * 16384],
                "MONARR-SWARM:2a2a2a2a2a2a2a2a",
                1,
            );
            let grant = Grant {
                reservation_id: "11".repeat(16),
                policy_digest: policy.terms.commitment().unwrap(),
                member_id: m.member_id.clone(),
                member_key: m.member_key.clone(),
                swarm_id: m.swarm_id.clone(),
                edition_id: "22".repeat(32),
                generation,
                info_hash_v1: meta.info_hash_v1_hex,
                pieces_root: hex::encode(meta.files[0].pieces_root.unwrap()),
                size_bytes: meta.total_size,
                piece_bytes: meta.piece_length as u32,
                pack: None,
                audio_or_ebook: false,
                bonus_limit_mbp: None,
                coverage_v1: None,
                verified_at_acceptance: 1,
                subnet_tag: "33".repeat(32),
                accepted_at: now,
                qualified_at: now,
                term_end: now + 180,
            };
            (
                bytes,
                SigEnvelope::sign(issuer, DOMAIN_RESCUE_PROBE, &m.swarm_id, grant).unwrap(),
            )
        };
        let (bytes, approval) = make(8);
        let probe = RescueProbe {
            member: &m,
            policy: &policy,
            approval: &approval,
            deadline_ms: 1200,
        };
        let preview = || t.validate_rescue_observation(&bytes, &probe, witness);
        assert!(preview().is_err());
        t.register_peer_pubkey(&m.member_id, target.public_key_bytes())
            .await
            .unwrap();
        preview().unwrap();
        assert!(t.for_handshake().unwrap().lease.is_none());
        t.activate_witness_membership(id.clone(), chrono::DateTime::UNIX_EPOCH, &[])
            .unwrap();
        preview().unwrap();
        assert!(t.local_addr().is_none());
        assert_eq!(t.active_peer_count(), 0);
        assert!(t
            .validate_rescue_observation(&bytes, &probe, issuer)
            .is_err());
        let overlap = Member {
            profile_id: id.local_signer.public_key_b64(),
            ..m.clone()
        };
        assert!(t
            .validate_rescue_observation(
                &bytes,
                &RescueProbe {
                    member: &overlap,
                    ..probe
                },
                witness
            )
            .is_err());
        let reused = Member {
            lease_id: t.for_witness().unwrap().lease.as_ref().unwrap().id.clone(),
            ..m.clone()
        };
        assert!(t
            .validate_rescue_observation(
                &bytes,
                &RescueProbe {
                    member: &reused,
                    ..probe
                },
                witness
            )
            .is_err());
        let (short, insufficient) = make(7);
        assert!(t
            .validate_rescue_observation(
                &short,
                &RescueProbe {
                    approval: &insufficient,
                    ..probe
                },
                witness
            )
            .is_err());
        let mut peer = VerifiedSwarmPeer {
            member_id: m.member_id.clone(),
            node_pubkey: target.public_key_bytes(),
            protocol_version: SWARM_NOISE_PROTOCOL_VERSION,
            lease_id: m.lease_id.clone(),
            lease_expires_at: Utc::now() + chrono::Duration::minutes(5),
            operational_epoch_day: id.epoch_day,
            operational_epoch_rev: 1,
            cluster_anchor_cert_id: roster[0].1.cert_id.to_string(),
            sponsor_cert_id: None,
            revocation_delta_seq: 0,
            standing: PeerStandingAccess::Full,
            pre_sunset_warning: false,
            upgrade_reason_code: None,
            handshake_hash: [0; 32],
            used_prev_psk: false,
        };
        let creds = t.for_witness().unwrap();
        t.check_rescue_access(&creds, &peer).unwrap();
        let live = |p: &VerifiedSwarmPeer| creds.check_probe_peer(&probe, p, witness);
        live(&peer).unwrap();
        peer.sponsor_cert_id = Some(roster[1].1.cert_id.to_string());
        assert!(live(&peer).is_err());
        let removed = Uuid::new_v4().to_string();
        peer.sponsor_cert_id = Some(removed.clone());
        live(&peer).unwrap();
        t.activate_witness_membership(id.clone(), chrono::DateTime::UNIX_EPOCH, &[removed])
            .unwrap();
        assert!(live(&peer).is_err());
        peer.sponsor_cert_id = None;
        live(&peer).unwrap();
        // Compatible refresh keeps normal sessions alive. A blocked job
        // cannot continue to send under the previous snapshot.
        t.check_access(&creds, &peer).unwrap();
        assert!(t.check_rescue_access(&creds, &peer).is_err());
        let next = t.for_witness().unwrap();
        t.check_rescue_access(&next, &peer).unwrap();
        peer.lease_expires_at = Utc::now() - chrono::Duration::seconds(1);
        assert!(t.check_rescue_access(&next, &peer).is_err());
        assert!(live(&peer).is_err());
        creds
            .trust
            .merge_revoked(BTreeSet::from([m.lease_id.clone()]))
            .unwrap();
        assert!(preview().is_err());
    }
}
