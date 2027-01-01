//! Member consent signs only as the provisioned swarm member. Transfer
//! permits, the local receipt key and possession of an offer confer no scope.
use super::*;
use monarr_swarm::rewards::{Grant as RescueGrant, Member as Recipient, Policy, SettlementAccess};

const DENIED: &str = "reward_authority_held";

impl Auth {
    /// Capture authorization before waiting for renewal or the database. Keep
    /// the synchronous session read guard only for the final local operation.
    /// Never await user confirmation here. Preview and accept each re-enter.
    pub(crate) async fn with_reward_signer<T: Send + 'static>(
        &self,
        expected: &Recipient,
        grant: &RescueGrant,
        policy: &Policy,
        action: impl FnOnce(&SwarmSigningKey, Arc<()>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let state = self.0.as_ref().ok_or(DENIED)?;
        let (member, access) = self.reward_access()?;
        if &member != expected {
            return Err(DENIED);
        }
        let session = Arc::clone(&access.session);
        let _renew = state.renew.lock().await;
        let provision = Provision::read(&state.profile)?;
        let bearer = credential(&state.profile, "capmail.token", 513)?;
        let source = provision.fingerprint(&bearer)?;
        let delivery = state.checkpoint()?;
        let generation = self
            .current(|current| {
                (Arc::ptr_eq(&session, &current.reward_session)
                    && current.authenticated_source == Some(source)
                    && current.authenticated_delivery == delivery)
                    .then_some(current.generation)
            })?
            .ok_or(DENIED)?;
        let token = provision.lease.expose_secret();
        let lease = SwarmStandingLease::decode(token).map_err(|_| DENIED)?;
        if lease.lease_id.to_string() != member.lease_id
            || provision.key.public_key_b64() != member.member_key
        {
            return Err(DENIED);
        }
        let lease_hash = blake3::hash(token.as_bytes()).to_hex().to_string();
        // Revalidate the signed standing lease and its witnessed network
        // prefix. The writer then compares the quote with this installation.
        let cfg = &provision.cfg;
        let body = json!({"swarm_id":cfg.swarm_id,"membership":cfg.membership});
        let key = SecretString::new(STANDARD.encode(provision.key.pkcs8_der()));
        state
            .db
            .preflight_session(&body, &provision.lease, &key, &cfg.issuer_key)
            .await
            .map_err(|_| DENIED)?;
        let local = Arc::clone(state);
        let runtime = tokio::runtime::Handle::current();
        // A cancelled request must not release the renewal lock and leave
        // an unstarted signing callback behind on the SQLite actor.
        let pending = Arc::new(());
        let request = Arc::downgrade(&pending);
        state
            .db
            .with_reward_consent(
                expected,
                grant,
                policy,
                lease_hash,
                generation,
                move |chain| {
                    // File ownership checks use the current Tokio runtime.
                    let _runtime = runtime.enter();
                    provision.unchanged(&local.profile, &bearer)?;
                    if local.checkpoint()? != delivery {
                        return Err(DENIED);
                    }
                    match &delivery {
                        Some(GovernanceDelivery::Single(cp))
                            if chain.last() != Some(cp.as_ref()) =>
                        {
                            return Err(DENIED)
                        }
                        Some(GovernanceDelivery::History(history))
                            if chain != history.as_slice() =>
                        {
                            return Err(DENIED)
                        }
                        _ => {}
                    }
                    access.with_session(&member, || {
                        let _active = request.upgrade().ok_or(DENIED)?;
                        action(&provision.key, session)
                    })
                },
            )
            .await
    }
}
