//! Local lifetime of the two issuer-signed transport approvals on a stream.
use crate::journal::Result;
use chrono::{DateTime, Utc};
#[cfg(test)]
pub use monarr_swarm::profile_issue::Pairing;
pub use monarr_swarm::profile_issue::Permit;
#[cfg(test)]
use monarr_swarm_crypto::SwarmSigningKey;
use std::sync::Arc;
use std::time::Instant;

const HELD: &str = "transport_approval_required";

/// A verified exchange belongs only to its mutually authenticated stream.
/// Never carry permission across a reconnect or a changed local approval.
pub struct Exchange {
    pub(crate) continuity: Arc<()>,
    local: Permit,
    remote: Permit,
    deadline: Instant,
}

impl Exchange {
    pub fn new(
        local: Permit,
        remote: Permit,
        continuity: Arc<()>,
        role: &str,
        issuer: &str,
        swarm: &str,
    ) -> Result<Self> {
        remote.verify(issuer, swarm)?;
        let start = Instant::now();
        let until = local.effective_expiry().min(remote.effective_expiry());
        let ttl = DateTime::from_timestamp(until, 0)
            .ok_or(HELD)?
            .signed_duration_since(Utc::now())
            .to_std()
            .map_err(|_| HELD)?;
        let result = Self {
            continuity,
            local,
            remote,
            deadline: start.checked_add(ttl).ok_or(HELD)?,
        };
        result.check(&result.local, role)?;
        Ok(result)
    }

    pub fn replaced(&self, active: &Permit) -> bool {
        active != &self.local
    }

    pub fn check(&self, active: &Permit, role: &str) -> Result<()> {
        let opposite = match role {
            "export" => "receive",
            "receive" => "export",
            _ => return Err(HELD),
        };
        if active != &self.local
            || Instant::now() >= self.deadline
            || !self.local.permits(
                role,
                &active.local_sha256,
                &active.peer_sha256,
                active.governance_generation,
            )
            || !self.remote.permits(
                opposite,
                &active.peer_sha256,
                &active.local_sha256,
                active.governance_generation,
            )
        {
            return Err(HELD);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_approvals_must_have_one_authority_generation_and_reciprocal_roles() {
        let signer = SwarmSigningKey::generate().unwrap();
        let other = SwarmSigningKey::generate().unwrap();
        let (swarm, a, b) = ("01".repeat(32), "02".repeat(32), "03".repeat(32));
        let expires = Utc::now() + chrono::Duration::minutes(10);
        let issue = |issuer, swarm: &str, local: &str, peer: &str, generation, role: &str| {
            Permit::issue(
                issuer,
                swarm,
                "approval",
                Pairing {
                    local,
                    peer,
                    generation,
                    scopes: &[role.to_owned()],
                },
                expires,
            )
            .unwrap()
        };
        let local = issue(&signer, &swarm, &a, &b, 1, "export");
        let remote = issue(&signer, &swarm, &b, &a, 1, "receive");
        let accept = |p| {
            Exchange::new(
                local.clone(),
                p,
                Arc::new(()),
                "export",
                &signer.public_key_b64(),
                &swarm,
            )
        };
        for invalid in [
            issue(&other, &swarm, &b, &a, 1, "receive"),
            issue(&signer, &"04".repeat(32), &b, &a, 1, "receive"),
            issue(&signer, &swarm, &b, &a, 0, "receive"),
            issue(&signer, &swarm, &b, &a, 1, "export"),
            issue(&signer, &swarm, &a, &b, 1, "receive"),
            issue(&signer, &swarm, &b, &"05".repeat(32), 1, "receive"),
        ] {
            assert!(accept(invalid).is_err());
        }
        let mut exchange = accept(remote).unwrap();
        exchange.check(&local, "export").unwrap();
        assert!(exchange.check(&local, "receive").is_err());
        assert!(exchange
            .check(&issue(&signer, &swarm, &a, &b, 2, "export"), "export")
            .is_err());
        exchange.deadline = Instant::now();
        assert!(exchange.check(&local, "export").is_err());
    }

    #[test]
    fn approval_expires_with_lease_and_cannot_be_substituted() {
        let signer = SwarmSigningKey::generate().unwrap();
        let swarm = "01".repeat(32);
        let (local, peer) = ("02".repeat(32), "03".repeat(32));
        let scopes = vec!["receive".to_string()];
        let limit = Utc::now() + chrono::Duration::minutes(10);
        let mut p = Permit::issue(
            &signer,
            &swarm,
            "first",
            Pairing {
                local: &local,
                peer: &peer,
                generation: 1,
                scopes: &scopes,
            },
            limit,
        )
        .unwrap();
        assert_eq!(
            p.expires_at,
            limit.timestamp().min(
                Utc::now()
                    .date_naive()
                    .succ_opt()
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp()
            )
        );
        assert!(p.binds("first", Some(&peer), &scopes, limit));
        assert!(!p.binds("second", Some(&peer), &scopes, limit));
        assert!(!p.binds(
            "first",
            Some(&peer),
            &scopes,
            DateTime::from_timestamp(p.expires_at - 1, 0).unwrap()
        ));
        assert!(p.permits("receive", &local, &peer, 1));
        p.expires_at = Utc::now().timestamp();
        assert!(!p.permits("receive", &local, &peer, 1));
    }
}
