//! Apply the separately approved downstream transport only to a live member.
//! The original enrollment and any renewed profile remain authoritative.
//! The offline grant pins the intended recipient. Each automatic renewal
//! requires a fresh export permit bound to this lease's receive permit.
use super::*;

// Only the opened pair owns this registration. Starting authentication,
// failing to open a listener or dropping the pair cannot enable early repair.
pub(crate) struct HandoffRoute {
    local: String,
    peer: String,
    subject: String,
}

impl Auth {
    pub(crate) fn register_handoff(
        &self,
        local: &str,
        peer: &str,
        subject: &str,
    ) -> io::Result<Arc<HandoffRoute>> {
        let state = self.0.as_ref().ok_or_else(|| io::Error::other(INVALID))?;
        let mut current = state
            .worker
            .handoff_route
            .write()
            .map_err(|_| io::Error::other(INVALID))?;
        if !self.handoff_worker_enabled() || current.upgrade().is_some() {
            return Err(io::Error::other(INVALID));
        }
        let route = Arc::new(HandoffRoute {
            local: local.to_owned(),
            peer: peer.to_owned(),
            subject: subject.to_owned(),
        });
        *current = Arc::downgrade(&route);
        Ok(route)
    }

    #[cfg(test)]
    pub(crate) fn handoff_matches(&self, local: &str, peer: &str, subject: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| s.handoff_matches(local, peer, subject))
    }
}

impl Member {
    pub(crate) fn transport_subject(&self) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(
            json!([
                self.issuer_key,
                self.swarm_id,
                self.member_id,
                self.member_key
            ])
            .to_string(),
        ))
    }
}

impl State {
    fn handoff_matches(&self, local: &str, peer: &str, subject: &str) -> bool {
        self.worker
            .handoff_route
            .read()
            .ok()
            .and_then(|current| current.upgrade())
            .is_some_and(|route| {
                route.local == local && route.peer == peer && route.subject == subject
            })
    }

    fn handoff_anchor(&self, provision: &Provision, primary: &Session) -> Result<Config> {
        let cfg: Config =
            serde_json::from_slice(&private_read(&self.profile, "handoff.json", 131072)?)
                .map_err(|_| INVALID)?;
        provision.trust.check(&cfg)?;
        if cfg.handoff_permit.is_some() || !primary.scopes.iter().any(|s| s == "receive") {
            return Err(INVALID);
        }
        Ok(cfg)
    }

    // Only a valid operator enrollment may trigger an extra renewal. This
    // check never activates a session or treats the anchor as a live permit.
    pub(super) fn handoff_ready(&self, provision: &Provision, generation: u64) -> Result<bool> {
        if !self.handoff || !self.worker.enabled || provision.active.is_none() {
            return Err(INVALID);
        }
        let mut primary = self.candidate(&provision.cfg, &provision.lease, &provision.key)?;
        primary.generation = generation;
        let anchor = self.handoff_anchor(provision, &primary)?;
        let ready = check_enrollment(&anchor, &provision.cfg, &primary)?;
        let prior = anchor.transport_permit.as_ref().ok_or(INVALID)?;
        if !self.handoff_matches(
            &prior.local_sha256,
            &prior.peer_sha256,
            &primary.member.transport_subject(),
        ) {
            return Err(INVALID);
        }
        Ok(ready)
    }

    fn downstream(&self, provision: &Provision, primary: &Session) -> Result<Permit> {
        let cfg = self.handoff_anchor(provision, primary)?;
        if provision.active.is_some() {
            // A missing renewed permit must never revive the bootstrap permit.
            if self.worker.enabled && check_enrollment(&cfg, &provision.cfg, primary)? {
                return provision.cfg.handoff_permit.clone().ok_or(INVALID);
            }
            return Err(INVALID);
        }
        if provision.cfg.handoff_permit.is_some() || cfg.membership != provision.cfg.membership {
            return Err(INVALID);
        }
        let extra = self.candidate(&cfg, &provision.lease, &provision.key)?;
        let permit = extra.permit.ok_or(INVALID)?;
        if extra.member != primary.member
            || permit.receive
            || !permit.permits(
                "export",
                &permit.local_sha256,
                &permit.peer_sha256,
                primary.generation,
            )
            || !extra.scopes.iter().any(|s| s == "export")
            || extra
                .scopes
                .iter()
                .any(|s| s != "export" && !primary.scopes.contains(s))
        {
            return Err(INVALID);
        }
        Ok(permit)
    }

    pub(super) fn apply_handoff(&self, provision: &Provision, session: &mut Session) {
        // A missing, stale or revoked supplement may never fall back to the
        // bootstrap transfer grant. Keep the login and renewal worker usable.
        let downstream = self.downstream(provision, session).ok();
        session.scopes.retain(|scope| scope == "reward");
        session.peer = downstream.as_ref().map(|p| p.peer_sha256.clone());
        session.permit = downstream;
        if session.permit.is_some() {
            session.scopes.push("export".to_owned());
        }
    }
}

// Both fresh signatures and their common deadline were verified in
// candidate_at. Independently pin the route to the offline issuer's decision.
// A new server policy alone cannot name a different peer or enable exports.
fn check_enrollment(anchor: &Config, current: &Config, primary: &Session) -> Result<bool> {
    let prior = anchor.transport_permit.as_ref().ok_or(INVALID)?;
    let incoming = primary.permit.as_ref().ok_or(INVALID)?;
    let issuer = decode_ed25519_pubkey_b64(&current.issuer_key).map_err(|_| INVALID)?;
    anchor
        .access
        .verify(&issuer, DOMAIN, &current.swarm_id)
        .map_err(|_| INVALID)?;
    prior.verify(&current.issuer_key, &current.swarm_id)?;
    let a = &anchor.access.payload;
    let grant = &current.access.payload;
    let cert: SwarmMemberCert =
        serde_json::from_value(current.membership["certificate"].clone()).map_err(|_| INVALID)?;
    if a.profile_id != grant.profile_id
        || a.member_id != grant.member_id
        || a.member_key != grant.member_key
        || anchor.membership["certificate"] != current.membership["certificate"]
        || anchor.membership["genesis"] != current.membership["genesis"]
        || !scope_set(&a.scopes).is_some_and(|roles| roles.contains("export"))
        || a.scopes
            .iter()
            .any(|s| s != "export" && (s != "reward" || !primary.scopes.contains(s)))
        || prior.receive
        || !prior.export
        || !prior.binds(
            &anchor.access.signature_b64,
            a.peer_sha256.as_deref(),
            &a.scopes,
            cert.expires_at,
        )
        || prior.governance_generation > primary.generation
        || !incoming.receive
        || incoming.export
        || incoming.governance_generation != primary.generation
    {
        return Err(INVALID);
    }
    Ok(current.handoff_permit.as_ref().is_some_and(|renewed| {
        renewed.binds_handoff(incoming)
            && renewed.permits(
                "export",
                &prior.local_sha256,
                &prior.peer_sha256,
                primary.generation,
            )
    }))
}
