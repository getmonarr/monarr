//! Issue a profile approval against an operator-pinned policy. Both callers
//! validate the same enrollment and issue the same access and pairing grants.
//! The online issuer additionally needs an explicit recipient and deadline.
//! Only its local policy can authorize a second, export-only handoff route.
mod online;
mod permit;
#[cfg(test)]
mod tests;
pub use online::{await_request_start, issue_request, sign_request, validate_policy};
pub use permit::{Pairing, Permit};

use crate::{renewal::governance::Checkpoint, SwarmDb};
use chrono::{DateTime, Utc};
use monarr_swarm_crypto::{
    certs::SwarmStandingLease, decode_ed25519_pubkey_b64, validate_hex32, SigEnvelope,
    SwarmSigningKey,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use zeroize::Zeroizing;

const DOMAIN: &str = "monarr.mycelium.profile-access.v1";
pub const POLICY_LIMIT: usize = 256 * 1024;
const PROFILE_LIMIT: usize = 128 * 1024;

// An absent field denotes the offline schema. An explicit null must not
// silently turn an incomplete online policy into an offline authorization.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    swarm_id: String,
    root_key: String,
    issuer_key: String,
    member_key: String,
    profile_id: String,
    server: String,
    server_key: String,
    scopes: Vec<String>,
    peer_sha256: Option<String>,
    local_sha256: Option<String>,
    governance_generation: Option<u64>,
    #[serde(default)]
    governance: Vec<Checkpoint>,
    #[serde(default, deserialize_with = "present")]
    mailbox: Option<String>,
    #[serde(default, deserialize_with = "present")]
    expires_at: Option<i64>,
    #[serde(default, deserialize_with = "handoff_route")]
    handoff: Option<Handoff>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    local_sha256: String,
    peer_sha256: String,
}

// Serde also accepts positional arrays for structs. Require named pins
// and preserve duplicate field detection on this authorization boundary.
fn handoff_route<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Handoff>, D::Error> {
    struct Route;
    impl<'de> serde::de::Visitor<'de> for Route {
        type Value = Handoff;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a handoff object with local_sha256 and peer_sha256")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Handoff, A::Error> {
            Handoff::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Route).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Application {
    mailbox: String,
    membership: Value,
}

fn valid_mailbox(mailbox: &str) -> bool {
    let Some((name, domain)) = mailbox.split_once('@') else {
        return false;
    };
    mailbox.len() <= 254
        && !mailbox.chars().any(|c| c.is_control() || c.is_whitespace())
        && !name.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && mailbox == mailbox.to_ascii_lowercase()
}

impl Policy {
    fn parse(bytes: &[u8], signer: &SwarmSigningKey) -> Option<Self> {
        if bytes.len() > POLICY_LIMIT {
            return None;
        }
        let policy: Self = serde_json::from_slice(bytes).ok()?;
        if signer.public_key_b64() != policy.issuer_key {
            return None;
        }
        policy.validate()?;
        Some(policy)
    }

    fn validate(&self) -> Option<()> {
        let mut keys = BTreeSet::new();
        for public in [
            &self.root_key,
            &self.issuer_key,
            &self.member_key,
            &self.profile_id,
            &self.server_key,
        ] {
            let key = decode_ed25519_pubkey_b64(public).ok()?;
            if !keys.insert(key) {
                return None;
            }
        }
        let site = url::Url::parse(&self.server).ok()?;
        let mut scopes = BTreeSet::new();
        if site.scheme() != "https"
            || !site.username().is_empty()
            || site.password().is_some()
            || site
                .domain()
                .is_none_or(monarr_capmail::is_restricted_hostname)
            || site.query().is_some()
            || site.fragment().is_some()
            || self
                .server
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
            || validate_hex32(&self.swarm_id, "swarm").is_err()
            || self.governance_generation.unwrap_or(0) != self.governance.len() as u64
            || self.scopes.is_empty()
            || self.scopes.len() > 3
            || self.scopes.iter().any(|s| {
                !matches!(s.as_str(), "export" | "receive" | "reward") || !scopes.insert(s)
            })
            || self
                .peer_sha256
                .as_ref()
                .is_some_and(|p| validate_hex32(p, "peer").is_err())
            || (self.scopes.iter().any(|s| s != "reward")
                && (self.peer_sha256.is_none()
                    || self.governance_generation.is_none()
                    || self
                        .local_sha256
                        .as_ref()
                        .is_none_or(|pin| validate_hex32(pin, "local").is_err())
                    || self.local_sha256 == self.peer_sha256))
        {
            return None;
        }
        if let Some(route) = &self.handoff {
            if !self.scopes.iter().any(|s| s == "receive")
                || self.scopes.iter().any(|s| s == "export")
                || !permit::distinct_routes(
                    self.local_sha256.as_deref()?,
                    self.peer_sha256.as_deref()?,
                    &route.local_sha256,
                    &route.peer_sha256,
                )
            {
                return None;
            }
        }
        Some(())
    }

    fn approve(
        &self,
        issuer: &SwarmSigningKey,
        application: &Application,
        lease: &SwarmStandingLease,
        now: DateTime<Utc>,
        execute: bool,
    ) -> Option<Approval> {
        if self.scopes.iter().any(|scope| scope != "reward") && !Permit::standing_today(lease, now)
        {
            return None;
        }
        let cert = SwarmDb::verify_issue_enrollment_with_chain(
            &self.swarm_id,
            &self.root_key,
            &self.issuer_key,
            &application.membership,
            lease,
            now,
            self.governance_generation.unwrap_or(0),
            &self.governance,
        )
        .ok()?;
        let mailbox = &application.mailbox;
        if cert.member_ed25519_pubkey_b64 != self.member_key
            || cert.capmail_commitment != blake3::hash(mailbox.as_bytes()).to_hex().as_str()
            || !valid_mailbox(mailbox)
        {
            return None;
        }
        let mut approval = Approval {
            scopes: self.scopes.clone(),
            peer_pinned: self.peer_sha256.is_some(),
            config: None,
        };
        if !execute {
            return Some(approval);
        }
        let payload = json!({
            "profile_id":self.profile_id, "member_id":cert.cert_id.to_string(),
            "member_key":self.member_key, "lease_id":lease.lease_id.to_string(),
            "server":self.server, "server_key":self.server_key, "scopes":self.scopes,
            "peer_sha256":self.peer_sha256
        });
        let envelope = SigEnvelope::sign(issuer, DOMAIN, &self.swarm_id, payload).ok()?;
        envelope
            .verify(&issuer.public_key_bytes(), DOMAIN, &self.swarm_id)
            .ok()?;
        let permit = if self.scopes.iter().any(|s| s != "reward") {
            Some(
                Permit::issue_at(
                    issuer,
                    &self.swarm_id,
                    &envelope.signature_b64,
                    Pairing {
                        local: self.local_sha256.as_deref()?,
                        peer: self.peer_sha256.as_deref()?,
                        generation: self.governance_generation?,
                        scopes: &self.scopes,
                    },
                    cert.expires_at.min(lease.expires_at),
                    now,
                )
                .ok()?,
            )
        } else {
            None
        };
        let mut config = json!({
            "mailbox":mailbox, "swarm_id":self.swarm_id, "issuer_key":self.issuer_key,
            "access":envelope, "membership":application.membership, "transport_permit":permit
        });
        if let Some(route) = &self.handoff {
            let extra = permit
                .as_ref()?
                .issue_handoff(issuer, &self.swarm_id, route)
                .ok()?;
            config["handoff_permit"] = serde_json::to_value(extra).ok()?;
        }
        let config = Zeroizing::new(serde_json::to_vec(&config).ok()?);
        if config.len() > PROFILE_LIMIT {
            return None;
        }
        approval.config = Some(config);
        Some(approval)
    }
}

pub struct Approval {
    pub scopes: Vec<String>,
    pub peer_pinned: bool,
    pub config: Option<Zeroizing<Vec<u8>>>,
}

/// Preview verifies the application and signer without creating a grant.
/// Online-only policy fields are never accepted by this operator command.
pub fn issue_offline(
    policy_bytes: &[u8],
    signer: &SwarmSigningKey,
    request: &[u8],
    lease: &str,
    now: DateTime<Utc>,
    execute: bool,
) -> Option<Approval> {
    let policy = Policy::parse(policy_bytes, signer)?;
    if request.len() > 120 * 1024
        || policy.mailbox.is_some()
        || policy.expires_at.is_some()
        || policy.handoff.is_some()
    {
        return None;
    }
    let application: Application = serde_json::from_slice(request).ok()?;
    let standing = SwarmStandingLease::decode(lease).ok()?;
    policy.approve(signer, &application, &standing, now, execute)
}
