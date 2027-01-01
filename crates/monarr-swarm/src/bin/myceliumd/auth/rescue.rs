//! A response to a verified issuer assignment uses the member's reward
//! session. It grants neither general export nor a new transport pairing.
use super::*;
use monarr_swarm::{
    peer_transport::{SwarmTransportIdentity, DEFAULT_HANDSHAKE_TIMEOUT},
    rewards::assignment::Assignment,
};
use std::collections::BTreeSet;

const DENIED: &str = "rescue_authority_held";

// Only one measurement runs on this profile at a time. The session owns its
// pin so a failed refresh, expiry or replacement withdraws it immediately.
pub(super) struct Binding {
    job: blake3::Hash,
    delivery: Option<GovernanceDelivery>,
    epoch_day: u64,
}

impl Binding {
    pub(super) fn matches_delivery(&self, state: &State) -> bool {
        self.epoch_day == Utc::now().timestamp().div_euclid(86400) as u64
            && state
                .checkpoint()
                .is_ok_and(|delivery| delivery == self.delivery)
    }
}

impl Provision {
    /// Pin the same locally verified inputs as the last mailbox probe, even
    /// when an operator replaces the grant without changing the lease ID.
    pub(super) fn fingerprint(&self, bearer: &SecretString) -> Result<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        hash.update(&serde_json::to_vec(&self.cfg).map_err(|_| DENIED)?);
        hash.update(&self.key.public_key_bytes());
        if let Some(active) = &self.active {
            hash.update(
                blake3::hash(&Zeroizing::new(
                    serde_json::to_vec(&active.package).map_err(|_| DENIED)?,
                ))
                .as_bytes(),
            );
        }
        hash.update(blake3::hash(self.lease.expose_secret().as_bytes()).as_bytes());
        hash.update(blake3::hash(bearer.expose_secret().as_bytes()).as_bytes());
        if self.trust.local_gateway.is_some() {
            hash.update(self.trust.mail_pin(bearer)?.as_bytes());
        }
        Ok(hash.finalize())
    }
}

impl Session {
    // A repeat check of the exact same credentials can span a long broker
    // recheck. Neither a newly issued grant nor an expired session can.
    pub(super) fn same_rescue_authority(&self, old: &Self) -> bool {
        old.active()
            && self.active()
            && self.authenticated_source.is_some()
            && self.authenticated_source == old.authenticated_source
            && self.member == old.member
            && self.generation == old.generation
            && self.scopes == old.scopes
            && self.scopes.iter().any(|scope| scope == "reward")
            && self.peer == old.peer
            && self.permit == old.permit
    }

    fn permits_rescue(&self, a: &Assignment, generation: u64, source: blake3::Hash) -> bool {
        let target = &a.target;
        self.active()
            && self.authenticated_source == Some(source)
            && self.generation == generation
            && self.scopes.iter().any(|s| s == "reward")
            && self.member.swarm_id == target.swarm_id
            && self.member.member_id == target.member_id
            && self.member.member_key == target.member_key
            && self.member.issuer_key == target.issuer_key
            && self.member.lease_id == target.lease_id
            && self.member.profile_id == target.profile_id
            && (a.issued_at..a.expires_at).contains(&Utc::now().timestamp())
    }
}

fn job_digest(a: &Assignment) -> Result<blake3::Hash> {
    Ok(blake3::hash(&serde_json::to_vec(a).map_err(|_| DENIED)?))
}

impl Auth {
    /// The caller verifies the signed job and the separate epoch commitment.
    /// The peer must subsequently prove its exact observer key and active
    /// standing lease in the live handshake under the returned lease floor.
    pub(crate) async fn rescue_identity(
        &self,
        a: &Assignment,
        chain: &[Checkpoint],
        epoch_psk: [u8; 32],
        epoch_revision: u32,
        revoked: &[String],
    ) -> Result<(SwarmTransportIdentity, DateTime<Utc>)> {
        let state = self.0.as_ref().ok_or(DENIED)?;
        let _renew = state.renew.lock().await;
        let generation = chain.len() as u64;
        let provision = Provision::read(&state.profile)?;
        let bearer = credential(&state.profile, "capmail.token", 513)?;
        let source = provision.fingerprint(&bearer)?;
        {
            let mut guard = state.session.write().map_err(|_| DENIED)?;
            let session = guard.as_mut().ok_or(DENIED)?;
            session.rescue = None;
            if !session.permits_rescue(a, generation, source) {
                return Err(DENIED);
            }
        }
        let delivery = state.checkpoint()?;
        match &delivery {
            Some(GovernanceDelivery::Single(cp)) if chain.last() != Some(cp.as_ref()) => {
                return Err(DENIED)
            }
            Some(GovernanceDelivery::History(history)) if history != chain => return Err(DENIED),
            _ => {}
        }
        let cfg = &provision.cfg;
        let now = Utc::now();
        let token = provision.lease.expose_secret();
        let lease = SwarmStandingLease::decode(token).map_err(|_| DENIED)?;
        let genesis: SigEnvelope<SwarmGenesis> =
            serde_json::from_value(cfg.membership["genesis"].clone()).map_err(|_| DENIED)?;
        let cert = SwarmDb::verify_issue_enrollment_with_chain(
            &cfg.swarm_id,
            &genesis.payload.root_pubkey_b64,
            &cfg.issuer_key,
            &cfg.membership,
            &lease,
            now,
            generation,
            chain,
        )
        .map_err(|_| DENIED)?;
        let verified = VerifiedRoster::verify(&genesis, &cfg.swarm_id, generation, chain, now)
            .map_err(|_| DENIED)?;
        let m = &a.target;
        let g = &a.approval.payload;
        let p = &a.policy.terms;
        if verified.digest() != a.governance_digest
            || lease.lease_id.to_string() != m.lease_id
            || lease.issued_at.timestamp() > a.issued_at
            || a.expires_at > lease.expires_at.timestamp()
            || lease.operational_epoch_day != now.timestamp().div_euclid(86400) as u64
            || lease.operational_epoch_rev != epoch_revision
            || !provision.matches_epoch(&epoch_psk)
            || epoch_psk == [0; 32]
            || cert.cert_id.to_string() != m.member_id
            || cert.member_ed25519_pubkey_b64 != m.member_key
            || cert.issued_at.timestamp() > g.accepted_at
            || a.observer_id == m.member_id
            || a.observer_key == m.member_key
            || a.observer_lease_id == m.lease_id
            || revoked.iter().any(|id| id.is_empty() || id.trim() != id)
        {
            return Err(DENIED);
        }
        let denylist: BTreeSet<_> = revoked.iter().map(|id| id.to_ascii_lowercase()).collect();
        let blocked = |id: &str| denylist.contains(&id.to_ascii_lowercase());
        if [
            &m.member_id,
            &m.member_key,
            &m.profile_id,
            &m.lease_id,
            &a.observer_id,
            &a.observer_key,
            &a.observer_lease_id,
            &g.info_hash_v1,
            &g.generation,
            &g.edition_id,
            &g.pieces_root,
        ]
        .into_iter()
        .any(|id| blocked(id))
            || g.coverage_v1
                .as_ref()
                .is_some_and(|coverage| blocked(&coverage.budget_id))
            || cert
                .lineage_path
                .iter()
                .any(|id| blocked(&id.to_string()) || id.to_string() == a.observer_id)
            || verified.roster().iter().any(|sn| {
                blocked(&sn.cert_id.to_string())
                    || blocked(&sn.ed25519_pubkey_b64)
                    || sn.cert_id.to_string() == a.observer_id
                    || sn.ed25519_pubkey_b64 == a.observer_key
            })
        {
            return Err(DENIED);
        }
        for role in [&p.issuer_key, &p.authority_key]
            .into_iter()
            .chain(&p.witness_keys)
        {
            if !verified.roster().iter().any(|sn| {
                sn.ed25519_pubkey_b64 == *role
                    && sn.issued_at.timestamp() <= g.accepted_at
                    && sn.cert_id != cert.cluster_anchor_cert_id
                    && sn.cert_id != cert.parent_id
            }) {
                return Err(DENIED);
            }
        }
        let body = json!({"swarm_id":cfg.swarm_id,"membership":cfg.membership});
        let secret = SecretString::new(STANDARD.encode(provision.key.pkcs8_der()));
        state
            .db
            .preflight_session(&body, &provision.lease, &secret, &cfg.issuer_key)
            .await
            .map_err(|_| DENIED)?;
        state
            .db
            .check_rescue_profile(a, &genesis, chain, &provision.lease, revoked)
            .await
            .map_err(|_| DENIED)?;
        provision.unchanged(&state.profile, &bearer)?;
        if state.checkpoint()? != delivery {
            return Err(DENIED);
        }
        let identity = SwarmTransportIdentity {
            swarm_id: validate_hex32(&cfg.swarm_id, "swarm").map_err(|_| DENIED)?,
            member_id: m.member_id.clone(),
            local_signer: provision.key,
            standing_lease_b64: token.to_owned(),
            epoch_psk,
            prev_epoch_psk: None,
            epoch_day: lease.operational_epoch_day,
            witness_roster: verified.roster().to_vec(),
            revocation_delta_seq: a.revocation_delta_seq,
            sunset_policy: None,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            is_revoked: None,
        };
        let mut guard = state.session.write().map_err(|_| DENIED)?;
        let session = guard.as_mut().ok_or(DENIED)?;
        if !session.permits_rescue(a, generation, source) {
            return Err(DENIED);
        }
        session.rescue = Some(Binding {
            job: job_digest(a)?,
            delivery,
            epoch_day: identity.epoch_day,
        });
        Ok((identity, verified.effective_at()))
    }

    // Wait for any pending mailbox decision before checking the owning
    // profile. Serialize just this check and synchronous metadata work with
    // refresh, never a broker recheck, listener wait or peer exchange.
    pub(crate) async fn with_current_rescue<T>(
        &self,
        a: &Assignment,
        chain: &[Checkpoint],
        revoked: &[String],
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let state = self.0.as_ref().ok_or(DENIED)?;
        let _renew = state.renew.lock().await;
        let provision = Provision::read(&state.profile)?;
        let genesis = serde_json::from_value(provision.cfg.membership["genesis"].clone())
            .map_err(|_| DENIED)?;
        tokio::time::timeout(
            Duration::from_secs(2),
            state
                .db
                .check_rescue_profile(a, &genesis, chain, &provision.lease, revoked),
        )
        .await
        .map_err(|_| DENIED)?
        .map_err(|_| DENIED)?;
        if !self.rescue_current(a, chain.len() as u64) {
            return Err(DENIED);
        }
        action()
    }

    /// A suspended job has no authority until a matching probe succeeds.
    pub(super) fn rescue_current(&self, a: &Assignment, generation: u64) -> bool {
        let Some(state) = &self.0 else { return false };
        let Ok(provision) = Provision::read(&state.profile) else {
            return false;
        };
        let Ok(bearer) = credential(&state.profile, "capmail.token", 513) else {
            return false;
        };
        let Ok(source) = provision.fingerprint(&bearer) else {
            return false;
        };
        let Ok(delivery) = state.checkpoint() else {
            return false;
        };
        let Ok(job) = job_digest(a) else { return false };
        self.current(|s| {
            s.permits_rescue(a, generation, source)
                && s.rescue.as_ref().is_some_and(|binding| {
                    binding.job == job
                        && binding.delivery == delivery
                        && binding.epoch_day == Utc::now().timestamp().div_euclid(86400) as u64
                })
        })
        .unwrap_or(false)
    }
}
