//! An authenticated renewal carries an existing enrollment, a fresh lease,
//! subnet attestations and one quorum-approved epoch. CAPMail polling and a
//! member's own signing key cannot issue a renewal. This module never writes
//! either credential to the swarm database.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Duration;
use monarr_swarm_crypto::{
    canonical_json_bytes,
    certs::{
        adaptive_witness_quorum, StandingState, SwarmMemberCert, SwarmOperationalEpochSummary,
        SwarmStandingLease, SwarmSupernodeCert, WitnessSignature,
    },
    decode_ed25519_pubkey_b64, validate_hex32, verify_ed25519_b64, AlgId,
};
use rusqlite::Transaction;
use serde::Serialize;
use std::collections::BTreeSet;
use zeroize::Zeroizing;

const DOMAIN: &str = "monarr.swarm.renewal.v1";

pub mod governance;
pub mod issuance;
mod synchronization;

#[cfg(test)]
pub(crate) mod tests;

pub(crate) const POLL_DOMAIN: &str = "monarr.swarm.governance.request.v1";
pub(crate) const REQUEST_DOMAIN: &str = "monarr.swarm.renewal.request.v1";

/// Authenticate an exact, current request using a separately pinned member
/// key and governance generation. The caller must durably consume the returned
/// nonce before releasing a bundle, and check eligibility independently.
/// A signed request alone conveys no standing or rights.
pub fn verify_renewal_request(
    request: &Value,
    node_pubkey_b64: &str,
    expected_swarm: &str,
    expected_member: &str,
    generation: u64,
    now: DateTime<Utc>,
) -> Result<Uuid> {
    verify_request(
        request,
        node_pubkey_b64,
        expected_swarm,
        expected_member,
        generation,
        now,
        REQUEST_DOMAIN,
    )
}

/// A member can ask for a missing prefix without authorizing any signatures.
pub fn verify_governance_request(
    request: &Value,
    node_pubkey_b64: &str,
    expected_swarm: &str,
    expected_member: &str,
    generation: u64,
    now: DateTime<Utc>,
) -> Result<Uuid> {
    let claimed = request["payload"]["governance_generation"]
        .as_u64()
        .filter(|&n| n <= generation)
        .ok_or_else(|| policy("invalid governance poll"))?;
    verify_request(
        request,
        node_pubkey_b64,
        expected_swarm,
        expected_member,
        claimed,
        now,
        POLL_DOMAIN,
    )
}

fn verify_request(
    request: &Value,
    node_pubkey_b64: &str,
    expected_swarm: &str,
    expected_member: &str,
    generation: u64,
    now: DateTime<Utc>,
    domain: &str,
) -> Result<Uuid> {
    let bad = || policy("invalid renewal request");
    let parse_id = |s: &str| {
        let id = Uuid::parse_str(s).map_err(|_| bad())?;
        if id.to_string() != s
            || id.get_version() != Some(uuid::Version::Random)
            || id.get_variant() != uuid::Variant::RFC4122
        {
            return Err(bad());
        }
        Ok(id)
    };
    let payload = &request["payload"];
    let signature = request["signature"].as_str().ok_or_else(bad)?;
    let issued_at = payload["issued_at"].as_i64().ok_or_else(bad)?;
    let day = now.timestamp().div_euclid(86_400);
    if request.as_object().map(|m| m.len()) != Some(2)
        || payload.as_object().map(|m| m.len()) != Some(8)
        || payload["domain"] != domain
        || payload["swarm_id"].as_str() != Some(expected_swarm)
        || payload["member_id"].as_str() != Some(expected_member)
        || payload["governance_generation"].as_u64() != Some(generation)
        || payload["epoch_day"].as_i64() != Some(day)
        || issued_at.div_euclid(86_400) != day
        || now.timestamp().abs_diff(issued_at) > 60
        || signature.len() != 86
    {
        return Err(bad());
    }
    validate_hex32(expected_swarm, "swarm_id").map_err(|_| bad())?;
    parse_id(expected_member)?;
    match payload.get("previous_lease_id") {
        Some(Value::Null) => {}
        Some(Value::String(id)) => {
            parse_id(id)?;
        }
        _ => return Err(bad()),
    }
    let nonce = parse_id(payload["nonce"].as_str().ok_or_else(bad)?)?;
    let pk = decode_ed25519_pubkey_b64(node_pubkey_b64).map_err(|_| bad())?;
    let bytes = canonical_json_bytes(payload).map_err(|_| bad())?;
    verify_ed25519_b64(&pk, &bytes, signature).map_err(|_| bad())?;
    Ok(nonce)
}

fn digest(raw: &[u8]) -> String {
    blake3::hash(raw).to_hex().to_string()
}

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    day: u64,
    rev: u32,
    epoch_digest: String,
    key_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    governance_digest: Option<String>,
}

impl Binding {
    fn new(epoch: &SwarmOperationalEpochSummary, key: &[u8; 32]) -> Result<Self> {
        let mut unsigned = epoch.clone();
        unsigned.quorum_sigs.clear();
        Ok(Self {
            day: epoch.day,
            rev: epoch.rev,
            epoch_digest: digest(
                &canonical_json_bytes(&unsigned).map_err(|_| policy("invalid renewal epoch"))?,
            ),
            key_digest: digest(key),
            governance_digest: None,
        })
    }

    fn for_roster(
        epoch: &SwarmOperationalEpochSummary,
        key: &[u8; 32],
        head: Option<&governance::VerifiedRoster>,
    ) -> Result<Self> {
        let mut binding = Self::new(epoch, key)?;
        binding.governance_digest = head.map(|chain| chain.digest());
        Ok(binding)
    }
    fn signing_bytes(&self, lease: &SwarmStandingLease) -> Result<Vec<u8>> {
        let transcript = lease
            .signing_bytes()
            .map_err(|_| policy("invalid renewal lease"))?;
        canonical_json_bytes(&(DOMAIN, &lease.swarm_id_hex, digest(&transcript), self))
            .map_err(|_| policy("invalid renewal transcript"))
    }
}

/// For genesis (generation zero), witnesses sign canonical JSON of the array
/// `["monarr.swarm.renewal.v1", swarm_id_hex, lease_digest, binding]`.
/// All digests are lowercase BLAKE3 hex. The lease digest covers the canonical
/// lease signing bytes. Binding has keys `day`, `rev`, `epoch_digest` (canonical
/// epoch JSON with `quorum_sigs` set to []), and `key_digest` (32 decoded PSK
/// bytes). The epoch summary alone signs a public beacon, never the secret key.
pub fn renewal_signing_bytes(
    lease: &SwarmStandingLease,
    epoch: &SwarmOperationalEpochSummary,
    epoch_psk: &[u8; 32],
) -> Result<Vec<u8>> {
    Binding::new(epoch, epoch_psk)?.signing_bytes(lease)
}

impl SwarmDb {
    /// Verify and atomically install the renewal for this enrolled member only.
    /// The caller stages credentials privately before committing and checks the
    /// active lease fingerprint and key binding before promoting them in Vault.
    /// An exact retry is allowed only while the identical grant remains current.
    pub async fn install_renewal(
        &self,
        body: &Value,
        node_key: &SecretString,
        now: DateTime<Utc>,
        dry: bool,
    ) -> Result<Value> {
        let swarm = required(body, "swarm_id")?;
        let generation = self
            .sync_profile_governance(swarm, None, now)
            .await?
            .and_then(|n| i64::try_from(n).ok())
            .ok_or_else(|| policy("renewal requires existing enrollment"))?;
        let raw = body["lease"]
            .as_str()
            .ok_or_else(|| policy("missing renewal lease"))?;
        self.install_member_record(body, raw, Some(node_key), now, dry, Some(generation))
            .await
    }
}

pub(super) struct Renewal {
    pub(super) binding: Binding,
    epoch: SwarmOperationalEpochSummary,
    starts_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

impl Renewal {
    pub(super) fn verify(
        body: &Value,
        lease: &SwarmStandingLease,
        cert: &SwarmMemberCert,
        roster: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
        head: Option<&governance::VerifiedRoster>,
    ) -> Result<Self> {
        membership::validate_supernode_roster(roster, now)?;
        let quorum =
            adaptive_witness_quorum(roster.len()).map_err(|_| policy("no renewal quorum"))?;
        if quorum.degraded_seed_only_strikes_paused
            || lease.standing_state != StandingState::Active
            || cert.issued_at > lease.issued_at
            || cert.expires_at <= now
            || cert.expires_at < lease.expires_at
            || roster.iter().any(|sn| {
                sn.ed25519_pubkey_b64 == cert.member_ed25519_pubkey_b64
                    || sn.issued_at > now
                    || sn.expires_at <= now
            })
        {
            return Err(policy("inactive renewal member or roster"));
        }

        let epoch: SwarmOperationalEpochSummary = serde_json::from_value(body["epoch"].clone())
            .map_err(|_| policy("invalid renewal summary"))?;
        let day = now.timestamp().div_euclid(86_400);
        let starts_at = DateTime::from_timestamp(day * 86_400, 0)
            .ok_or_else(|| policy("invalid renewal day"))?;
        let expires_at = starts_at
            .checked_add_signed(Duration::days(1))
            .ok_or_else(|| policy("invalid renewal expiry"))?;
        if u64::try_from(day).ok() != Some(epoch.day)
            || epoch.issued_at < starts_at
            || epoch.issued_at > lease.issued_at
            || epoch.day != lease.operational_epoch_day
            || epoch.rev != lease.operational_epoch_rev
            || epoch
                .committed_cert_ids
                .iter()
                .any(|id| !roster.iter().any(|sn| sn.cert_id == *id))
        {
            return Err(policy("epoch does not match the current UTC day and lease"));
        }
        epoch
            .verify(&lease.swarm_id_hex, roster)
            .map_err(|_| policy("unverified renewal summary"))?;
        let raw = body["epoch_psk"]
            .as_str()
            .ok_or_else(|| policy("missing renewal PSK"))?;
        let mut key = Zeroizing::new([0u8; 32]);
        if raw.len() != 44
            || STANDARD.decode_slice(raw, &mut key[..]).ok() != Some(32)
            || *key == [0; 32]
        {
            return Err(policy("invalid renewal PSK"));
        }
        if head.is_some_and(|chain| {
            epoch.issued_at < chain.effective_at() || lease.issued_at < chain.effective_at()
        }) {
            return Err(policy("renewal predates active governance"));
        }
        let binding = Binding::for_roster(&epoch, &key, head)?;
        let bytes = binding.signing_bytes(lease)?;
        let sigs: Vec<WitnessSignature> = serde_json::from_value(body["key_signatures"].clone())
            .map_err(|_| policy("invalid renewal signatures"))?;
        if sigs.len() < quorum.threshold || sigs.len() > roster.len() {
            return Err(policy("insufficient or excessive renewal signatures"));
        }
        let mut seen = BTreeSet::new();
        for sig in sigs {
            let id = sig.signer_cert_id;
            let sn = roster
                .iter()
                .find(|sn| sn.cert_id == id)
                .ok_or_else(|| policy("unknown renewal witness"))?;
            let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)
                .map_err(|_| policy("invalid renewal witness"))?;
            if !seen.insert(pk)
                || sig.alg != AlgId::Ed25519V1
                || id == cert.cluster_anchor_cert_id
                || id == cert.parent_id
                || verify_ed25519_b64(&pk, &bytes, &sig.signature_b64).is_err()
            {
                return Err(policy("invalid or duplicate renewal witness"));
            }
        }
        Ok(Self {
            binding,
            epoch,
            starts_at,
            expires_at,
        })
    }

    // True means that an exact earlier install can be used without changes.
    // The transaction's caller commits the epoch and lease together.
    pub(super) fn stage(
        &self,
        tx: &Transaction<'_>,
        cert: &SwarmMemberCert,
        lease: &SwarmStandingLease,
        capabilities: &str,
        fingerprint: &str,
        dry: bool,
    ) -> Result<bool> {
        let member = cert.cert_id.to_string();
        let lease_id = lease.lease_id.to_string();
        let current: String = tx
            .query_row(
                "WITH roster AS (
                SELECT value FROM json_each((SELECT supernode_roster_json
                    FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1))
             )
             SELECT c.member_cert_json FROM swarm_identity i JOIN swarm_controls c USING(singleton)
             WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3
               AND i.cluster_supernode_id=?4 AND i.sponsor_cert_id=?5 AND i.tree_depth=?6
               AND c.cryo=0 AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas
                 WHERE target_id IN (?2,?3,?4,?5,?7) OR target_id IN (
                   SELECT json_extract(value,'$.cert_id') FROM roster
                   UNION SELECT json_extract(value,'$.ed25519_pubkey_b64') FROM roster))",
                params![
                    lease.swarm_id_hex,
                    member,
                    cert.member_ed25519_pubkey_b64,
                    cert.cluster_anchor_cert_id.to_string(),
                    cert.parent_id.to_string(),
                    cert.tree_depth,
                    lease_id
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| policy("inactive, revoked or mismatched renewal identity"))?;
        // A fresh lease must not resurrect an older member certificate with
        // broader rights. New witness signatures for the same statement are OK.
        let prior: SwarmMemberCert = serde_json::from_str(&current)
            .map_err(|_| policy("invalid current renewal certificate"))?;
        let statement = |c: &SwarmMemberCert| {
            c.signing_bytes(&lease.swarm_id_hex)
                .map_err(|_| policy("invalid renewal certificate"))
        };
        if cert.capmail_commitment != prior.capmail_commitment
            || cert.issued_at < prior.issued_at
            || (cert.issued_at == prior.issued_at && statement(cert)? != statement(&prior)?)
        {
            return Err(policy("mismatched or stale renewal certificate"));
        }
        let retry: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_standing_leases l, swarm_controls c
               WHERE l.lease_id=?1 AND l.member_id=?2 AND l.raw_token=?3 AND l.revoked_at IS NULL
                AND l.standing='ACTIVE' AND l.capabilities_json=?4 AND c.member_cert_json=?5
                AND NOT EXISTS(SELECT 1 FROM swarm_standing_leases WHERE lease_id<>?1
                   AND julianday(issued_at)>=julianday(l.issued_at)))",
                params![
                    lease_id,
                    member,
                    fingerprint,
                    capabilities,
                    json!(cert).to_string()
                ],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT json_extract(capabilities_json,'$.renewal') FROM swarm_standing_leases
             WHERE json_type(capabilities_json,'$.renewal') IS NOT NULL
             ORDER BY julianday(issued_at) DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let previous: Option<Binding> = previous
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|_| policy("invalid prior renewal binding"))?;
        let latest: Option<(u64,String)> = tx.query_row(
            "SELECT epoch_day,epoch_beacon_hex FROM swarm_operational_epochs ORDER BY epoch_day DESC LIMIT 1",
            [], |r| Ok((r.get(0)?,r.get(1)?))
        ).optional().map_err(db_err)?;
        let b = &self.binding;
        let same_revision = previous
            .as_ref()
            .is_some_and(|p| (p.day, p.rev) == (b.day, b.rev));
        if latest.as_ref().is_some_and(|(day, _)| *day > b.day)
            || previous
                .as_ref()
                .is_some_and(|p| (p.day, p.rev) > (b.day, b.rev))
        {
            return Err(policy("operational epoch rollback"));
        }
        if same_revision {
            if previous.as_ref() != Some(b)
                || latest.as_ref().is_none_or(|(day, beacon)| {
                    *day != b.day || *beacon != self.epoch.epoch_beacon_hex
                })
            {
                return Err(policy("conflicting operational epoch revision"));
            }
            return Ok(retry);
        }
        // A pre-upgrade row has no durable revision or key fingerprint.
        // Never replace a different beacon for that day by guessing its revision.
        let legacy = latest.as_ref().is_some_and(|(day, _)| *day == b.day)
            && previous.as_ref().is_none_or(|p| p.day != b.day);
        if retry
            || (legacy
                && latest
                    .as_ref()
                    .is_some_and(|(_, beacon)| *beacon != self.epoch.epoch_beacon_hex))
        {
            return Err(policy("ambiguous operational epoch"));
        }
        let reused: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_standing_leases WHERE
                 json_extract(capabilities_json,'$.renewal.key_digest')=?1)",
                [&b.key_digest],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if reused {
            return Err(policy("epoch change requires a fresh key"));
        }
        if !dry {
            tx.execute(
                "INSERT INTO swarm_operational_epochs(epoch_day,epoch_beacon_hex,psk_vault_ref,
                    active_witness_ids_json,quorum_sigs_json,starts_at,expires_at)
                 VALUES(?1,?2,'swarm.epoch_psk',?3,?4,?5,?6)
                 ON CONFLICT(epoch_day) DO UPDATE SET epoch_beacon_hex=excluded.epoch_beacon_hex,
                    psk_vault_ref=excluded.psk_vault_ref,active_witness_ids_json=excluded.active_witness_ids_json,
                    quorum_sigs_json=excluded.quorum_sigs_json,starts_at=excluded.starts_at,expires_at=excluded.expires_at",
                params![b.day,self.epoch.epoch_beacon_hex,json!(self.epoch.revealed_cert_ids).to_string(),
                    json!(self.epoch.quorum_sigs).to_string(),self.starts_at.to_rfc3339(),self.expires_at.to_rfc3339()]
            ).map_err(db_err)?;
        }
        Ok(false)
    }
}
