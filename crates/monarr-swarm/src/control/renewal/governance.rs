//! Validate the same signed removal history at each witness and issuer.
//! A checkpoint carries certificate IDs only. All key material in this path
//! must therefore come from the already pinned and signed genesis.
use super::{
    canonical_json_bytes, digest, membership, policy, DateTime, Duration, Result,
    SwarmSupernodeCert, Utc,
};
use monarr_swarm_crypto::{
    certs::SUPERNODE_TTL_DAYS,
    genesis::SwarmGenesis,
    governance::{
        parse_semver, GovernanceEpochCheckpoint, ProtocolAccessMode, RootState,
        POST_SUNSET_SEED_ONLY_GRACE_DAYS,
    },
    SigEnvelope, MIN_GENESIS_SUPERNODES,
};
use std::collections::BTreeSet;

#[cfg(test)]
mod tests;

pub type Checkpoint = SigEnvelope<GovernanceEpochCheckpoint>;

const DOMAIN: &str = "monarr.swarm.governance.history.v1";
const PROTOCOL: &str = "1.0.0";
pub(in crate::control) const MAX_CHECKPOINTS: usize = 64;
const MAX_BYTES: usize = 256 * 1024;

/// Apply identical transition rules to offline history and the local store.
/// A valid but past sunset must still be persisted by the store.
pub(in crate::control) fn apply_checkpoint(
    state: &mut RootState,
    env: &Checkpoint,
    roster: &[SwarmSupernodeCert],
    now: DateTime<Utc>,
) -> Result<()> {
    let cp = &env.payload;
    if Some(cp.generation) != state.generation.checked_add(1)
        || cp.issued_at > now
        || cp.sunset_utc.is_some_and(|s| {
            s.checked_add_signed(Duration::days(POST_SUNSET_SEED_ONLY_GRACE_DAYS))
                .is_none()
        })
        || parse_semver(&cp.min_protocol_version) < parse_semver(&state.min_protocol_version)
        || cp
            .previous_min_protocol_version
            .as_ref()
            .is_some_and(|v| v != &state.min_protocol_version)
        || (cp.sunset_utc.is_none()
            && parse_semver(&cp.min_protocol_version) > parse_semver(PROTOCOL))
    {
        return Err(policy("invalid governance transition"));
    }
    // RootState validates time monotonicity, root continuity, protocol
    // notices and any urgent cosignatures against the preceding roster.
    state
        .apply_checkpoint(env, roster, now)
        .map_err(|_| policy("governance checkpoint verification failed"))?;
    Ok(())
}

/// An offline issuer must receive its expected generation independently.
/// The returned history includes genesis at index zero. Persist its verified
/// head to reject a different prefix after restart, even at a higher generation.
pub struct VerifiedRoster {
    roster: Vec<SwarmSupernodeCert>,
    effective_at: DateTime<Utc>,
    history: Vec<String>,
}

impl VerifiedRoster {
    pub fn verify(
        genesis: &SigEnvelope<SwarmGenesis>,
        swarm: &str,
        generation: u64,
        chain: &[Checkpoint],
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let verified = Self::verify_for_sync(genesis, swarm, generation, chain, now)?;
        if chain
            .iter()
            .any(|env| env.payload.access_mode_for(PROTOCOL, now) != ProtocolAccessMode::Full)
        {
            return Err(policy("issuer protocol upgrade required"));
        }
        Ok(verified)
    }

    /// Validate for persistence only. An expired protocol sunset still needs
    /// to be pinned so removing a response cannot re-enable an old client.
    pub(in crate::control) fn verify_for_sync(
        genesis: &SigEnvelope<SwarmGenesis>,
        swarm: &str,
        generation: u64,
        chain: &[Checkpoint],
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let invalid = || policy("invalid signed governance history");
        let g = &genesis.payload;
        if chain.len() > MAX_CHECKPOINTS
            || chain.len() as u64 != generation
            || g.not_before_utc > now
            || g.not_before_utc
                .checked_add_signed(Duration::days(SUPERNODE_TTL_DAYS))
                .is_none()
        {
            return Err(invalid());
        }
        let mut size = genesis.to_bounded_json().map_err(|_| invalid())?.len();
        if size > MAX_BYTES
            || hex::encode(SwarmGenesis::verify_genesis_envelope(genesis).map_err(|_| invalid())?)
                != swarm
        {
            return Err(invalid());
        }
        let mut state = RootState::from_genesis(g, swarm, PROTOCOL.to_owned(), g.not_before_utc)
            .map_err(|_| invalid())?;
        let mut roster = membership::roster_from_genesis(g);
        membership::validate_supernode_roster(&roster, now)?;
        let first = canonical_json_bytes(&(DOMAIN, "", genesis)).map_err(|_| invalid())?;
        let mut history = vec![digest(&first)];
        for env in chain {
            let cp = &env.payload;
            size += env.to_bounded_json().map_err(|_| invalid())?.len();
            if size > MAX_BYTES {
                return Err(invalid());
            }
            apply_checkpoint(&mut state, env, &roster, now)?;
            let ids: BTreeSet<_> = cp.active_supernode_cert_ids.iter().copied().collect();
            roster.retain(|sn| ids.contains(&sn.cert_id));
            if ids.len() != cp.active_supernode_cert_ids.len()
                || roster.len() != ids.len()
                || roster.len() < MIN_GENESIS_SUPERNODES
            {
                return Err(invalid());
            }
            let previous = history.last().ok_or_else(invalid)?;
            let signed = canonical_json_bytes(&(DOMAIN, previous, env)).map_err(|_| invalid())?;
            history.push(digest(&signed));
        }
        Ok(Self {
            roster,
            effective_at: state.last_checkpoint_utc,
            history,
        })
    }

    pub fn roster(&self) -> &[SwarmSupernodeCert] {
        &self.roster
    }

    pub fn effective_at(&self) -> DateTime<Utc> {
        self.effective_at
    }

    pub fn digest(&self) -> String {
        self.history[self.history.len() - 1].clone()
    }

    pub fn history(&self) -> Vec<String> {
        self.history.clone()
    }
}
