//! Settlement of independently witnessed service for an entire reviewed edition.
//!
//! The calling authority supplies the authenticated member. The member cannot
//! choose the issuer, verification keys, price, recipient or award amount. The
//! ledger actor commits evidence identity, caps and both legs together. This
//! module never creates an offer, a witness signature or a treasury allocation.
pub mod allocation;
pub mod assignment;
#[cfg(test)]
mod capped;
pub(crate) mod continuity;
pub mod correction;
mod coverage;
pub use coverage::{CoverageFile, EditionCoverage};
pub mod delivery;

use crate::peer_transport::DOMAIN_POS_WITNESS_ATTEST;
use crate::pos::{PosFileManifest, POS_BURST_BLOCK_COUNT};
use crate::renewal::governance::{Checkpoint, VerifiedRoster};
use crate::SwarmModule;
use chrono::{SecondsFormat, Utc};
use monarr_metainfo::merkle::{
    verify_merkle_proof_for_file, zero_hash_at_layer, MERKLE_BLOCK_SIZE,
};
use monarr_metainfo::metainfo::{MAX_PIECE_LENGTH, MAX_TORRENT_FILES, MAX_TORRENT_PIECES};
use monarr_swarm_crypto::certs::{SwarmMemberCert, SwarmSupernodeCert};
use monarr_swarm_crypto::{canonical_json_bytes, decode_ed25519_pubkey_b64, verify_ed25519_b64};
use monarr_swarm_crypto::{genesis::SwarmGenesis, SigEnvelope};
use monarr_swarm_econ::mint::{
    rescue_supplement_mbp_per_hour, DAILY_SUBNET_CAP_MBP, DAILY_USER_CAP_MBP, POS_BURST_MAX_MS,
    POS_WAKE_MAX_MS,
};
use monarr_swarm_econ::SubnetPrefix;
use monarr_swarm_econ::{SECS_PER_DAY as DAY, SECS_PER_HOUR as HOUR};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

type Result<T> = std::result::Result<T, &'static str>;
const DB: &str = "reward_ledger_unavailable";
const INVALID: &str = "invalid_service_evidence";
const DOMAIN_POLICY: &str = "monarr.mycelium.rescue-policy.v1";
const DOMAIN_CHECK: &str = "monarr.mycelium.service-observation.v2";
const DOMAIN_AWARD: &str = "monarr.mycelium.rescue-settlement.v1";
const REVIEW_WINDOW: i64 = 2 * DAY;

/// Passed only after current authenticated authorization for the reward scope.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub swarm_id: String,
    pub member_id: String,
    pub member_key: String,
    pub issuer_key: String,
    pub lease_id: String,
    pub profile_id: String,
}

/// Reauthorize the exact identity and reward scope at the decision point.
/// Run the synchronous action while the current session is pinned. Never
/// hold that lock across an actor wait or a mailbox request.
pub trait SettlementAccess: Send + 'static {
    fn with_session<T>(self, expected: &Member, action: impl FnOnce() -> Result<T>) -> Result<T>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyTerms {
    pub swarm_id: String,
    pub issuer_key: String,
    pub authority_key: String,
    pub witness_keys: Vec<String>,
    pub valid_from: i64,
    pub expires_at: i64,
    pub posting_allowed: bool,
    /// Only reviewed edition shares are eligible under this policy. This
    /// protects a grouped pilot against a fallback to standalone pricing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_coverage: bool,
    pub member_daily_mbp: i64,
    pub subnet_daily_mbp: i64,
    pub swarm_daily_mbp: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub terms: PolicyTerms,
    pub signature: String,
}

/// One complete episode in a hybrid torrent. The catalog numbers only real
/// files and sums their original lengths. Piece indices include alignment.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PackSelection {
    pub file_index: u32,
    pub first_piece: u32,
    pub file_count: u32,
    pub total_bytes: u64,
}

/// Whole edition coverage only. The authority maps aliases and alternative
/// pack layouts to the same edition ID. For packs, both info hashes identify
/// the torrent, while size_bytes and pieces_root identify the selected file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub reservation_id: String,
    pub policy_digest: String,
    pub member_id: String,
    pub member_key: String,
    pub swarm_id: String,
    pub edition_id: String,
    pub generation: String,
    pub info_hash_v1: String,
    pub pieces_root: String,
    pub size_bytes: u64,
    pub piece_bytes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<PackSelection>,
    /// Signed lifetime limit for this reservation, in milli-BP. Qualification
    /// can shorten the earning window without changing the accepted limit.
    /// Omitting it preserves existing signatures and the full hourly price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_limit_mbp: Option<i64>,
    /// Issuer-reviewed edition budget shared by separately proven files.
    /// Omission preserves all pre-coverage signatures and overlap rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_v1: Option<EditionCoverage>,
    pub audio_or_ebook: bool,
    pub verified_at_acceptance: u32,
    pub subnet_tag: String,
    pub accepted_at: i64,
    pub qualified_at: i64,
    pub term_end: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    /// Global torrent index, exactly as signed in the PoS transcript.
    pub piece: u32,
    pub leaf: String,
    pub siblings: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub challenge_id: String,
    pub witness_key: String,
    pub at: i64,
    pub wake_ms: u64,
    pub burst_ms: u64,
    pub deadline_ms: u64,
    pub samples: Vec<Sample>,
    pub pos_signature: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub observation: Observation,
    pub signature: String,
}

/// Approved aggregate liabilities *before* this award, including other
/// system-funded rewards. A client cannot supply an unsigned remaining budget.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Award {
    pub id: String,
    pub lease_id: String,
    pub profile_id: String,
    pub prior_service_seconds: i64,
    pub authorized_mbp: i64,
    pub grant: Grant,
    pub opening: Check,
    pub closing: Check,
    pub approved_at: i64,
    pub valid_until: i64,
    pub continuously_authorized: bool,
    pub reviewed_full_edition: bool,
    pub service_confirmed: bool,
    pub member_used_mbp: i64,
    pub subnet_used_mbp: i64,
    pub swarm_used_mbp: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub award: Award,
    pub signature: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub id: String,
    pub posted: bool,
    pub replayed: bool,
    pub seconds: i64,
    pub supplement_mbp_per_hour: i64,
    pub amount_mbp: i64,
}

fn canonical(value: &impl Serialize) -> Result<Vec<u8>> {
    canonical_json_bytes(value).map_err(|_| INVALID)
}
fn digest(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(canonical(value)?)))
}
fn valid_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
fn hash(s: &str) -> Result<[u8; 32]> {
    if !valid_hex(s, 64) {
        return Err(INVALID);
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(s, &mut out).map_err(|_| INVALID)?;
    Ok(out)
}
fn key(encoded: &str) -> Result<[u8; 32]> {
    decode_ed25519_pubkey_b64(encoded).map_err(|_| "invalid_reward_key")
}
fn verify(k: &str, bytes: &[u8], sig: &str) -> Result<()> {
    verify_ed25519_b64(&key(k)?, bytes, sig).map_err(|_| "invalid_reward_signature")
}

impl PolicyTerms {
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        canonical(&(DOMAIN_POLICY, self))
    }
    pub fn commitment(&self) -> Result<String> {
        digest(&(DOMAIN_POLICY, self))
    }
}
impl Policy {
    pub(crate) fn verify(&self, m: &Member, post: bool, now: i64) -> Result<()> {
        let p = &self.terms;
        if p.issuer_key != m.issuer_key
            || p.swarm_id != m.swarm_id
            || !valid_hex(&m.swarm_id, 64)
            || p.valid_from <= 0
            || p.valid_from > now
            || p.expires_at <= now
            || p.expires_at - p.valid_from > 31 * DAY
            || !(2..=16).contains(&p.witness_keys.len())
            || !(1..=DAILY_USER_CAP_MBP).contains(&p.member_daily_mbp)
            || !(1..=DAILY_SUBNET_CAP_MBP).contains(&p.subnet_daily_mbp)
            || p.swarm_daily_mbp <= 0
        {
            return Err("invalid_reward_policy");
        }
        verify(&m.issuer_key, &p.signing_bytes()?, &self.signature)?;
        if post && !p.posting_allowed {
            return Err("reward_shadow_only");
        }
        let mut keys = BTreeSet::new();
        for k in [
            &p.issuer_key,
            &p.authority_key,
            &m.member_key,
            &m.profile_id,
        ]
        .into_iter()
        .chain(&p.witness_keys)
        {
            if !keys.insert(key(k)?) {
                return Err("reward_roles_overlap");
            }
        }
        Ok(())
    }
}
impl Observation {
    /// Reconstruct the existing signed PoS pass transcript exactly. A second
    /// signature below binds the measurement time and reviewed edition, both
    /// outside the scope of the transport's original witness attestation.
    pub fn pos_signing_bytes(&self, g: &Grant) -> Result<Vec<u8>> {
        let wid = hex::encode(&Sha256::digest(key(&self.witness_key)?)[..16]);
        let indices: Vec<u32> = self.samples.iter().map(|s| s.piece).collect();
        canonical(&(
            DOMAIN_POS_WITNESS_ATTEST,
            &g.swarm_id,
            &self.challenge_id,
            &g.info_hash_v1,
            &g.member_id,
            wid,
            self.at.div_euclid(DAY),
            indices,
            self.wake_ms,
            self.burst_ms,
            self.deadline_ms,
            "pass",
        ))
    }
    /// Pin the independently authorized wallet and the lease checked on
    /// the wire. Keep the grant stable across renewals so the slot's time
    /// and fractional credit carry forward, but require fresh measurements.
    pub fn signing_bytes(&self, g: &Grant, m: &Member) -> Result<Vec<u8>> {
        if g.swarm_id != m.swarm_id
            || g.member_id != m.member_id
            || g.member_key != m.member_key
            || !uuid::Uuid::parse_str(&m.lease_id).is_ok_and(|id| id.to_string() == m.lease_id)
        {
            return Err(INVALID);
        }
        key(&m.profile_id)?;
        canonical(&(DOMAIN_CHECK, g, &m.profile_id, &m.lease_id, self))
    }
}

impl PackSelection {
    // The allocator can check bounds from signed evidence alone. The wallet
    // additionally checks the exact real-file layout in the active catalog.
    fn validate(&self, g: &Grant, pieces: u64) -> Result<()> {
        let piece = u64::from(g.piece_bytes);
        let limit = MAX_TORRENT_PIECES as u64;
        if !(2..=MAX_TORRENT_FILES).contains(&(self.file_count as usize))
            || self.file_index >= self.file_count
            || piece == 0
            || piece > MAX_PIECE_LENGTH
            || self.total_bytes.div_ceil(piece) > limit
        {
            return Err(INVALID);
        }
        // Every other real file needs at least one byte and its own piece.
        // Leave that much space after the episode when bounding its offset.
        let before = u64::from(self.file_index);
        let after = u64::from(self.file_count - self.file_index - 1);
        let prefix_limit = self
            .total_bytes
            .checked_sub(g.size_bytes)
            .and_then(|bytes| bytes.checked_sub(after))
            .ok_or(INVALID)?;
        let first = u64::from(self.first_piece);
        if first < before
            || first > prefix_limit
            || first + pieces + after > limit
            || (self.file_index == 0 && first != 0)
            || first > prefix_limit.div_ceil(piece) + before.saturating_sub(1)
            || (after == 0 && first < prefix_limit.div_ceil(piece))
        {
            return Err(INVALID);
        }
        Ok(())
    }
}

impl Check {
    /// Validate one boundary against an independently authenticated policy
    /// and member mapping. This check alone authorizes no payment.
    pub fn verify(&self, policy: &PolicyTerms, g: &Grant, m: &Member) -> Result<()> {
        let o = &self.observation;
        if policy.issuer_key != m.issuer_key
            || policy.swarm_id != m.swarm_id
            || g.policy_digest != policy.commitment()?
            || (policy.require_coverage && g.coverage_v1.is_none())
            || !policy.witness_keys.contains(&o.witness_key)
            || o.samples.len() != POS_BURST_BLOCK_COUNT
            || o.wake_ms > POS_WAKE_MAX_MS
            || o.burst_ms > o.deadline_ms
            || !(500..=POS_BURST_MAX_MS).contains(&o.deadline_ms)
            || !uuid::Uuid::parse_str(&o.challenge_id).is_ok_and(|id| {
                id.get_version() == Some(uuid::Version::Random) && id.to_string() == o.challenge_id
            })
        {
            return Err(INVALID);
        }
        verify(&o.witness_key, &o.pos_signing_bytes(g)?, &o.pos_signature)?;
        verify(&o.witness_key, &o.signing_bytes(g, m)?, &self.signature)?;
        let manifest = PosFileManifest {
            info_hash: hash(&g.generation)?,
            file_index: g.pack.map_or(0, |p| p.file_index),
            file_length: g.size_bytes,
            piece_length: g.piece_bytes,
            pieces_root: hash(&g.pieces_root)?,
        };
        let (leaves, per_piece, pieces) = manifest.validate().map_err(|_| INVALID)?;
        let first_piece = if let Some(pack) = g.pack {
            pack.validate(g, pieces)?;
            pack.first_piece
        } else {
            0
        };
        g.validate_coverage()?;
        let mut unique = BTreeSet::new();
        for s in &o.samples {
            // Only the BEP-52 proof is file-relative. The two signatures above
            // must still cover the original global challenge indices.
            let local = s.piece.checked_sub(first_piece).ok_or(INVALID)?;
            if u64::from(local) >= pieces || !unique.insert(s.piece) || s.siblings.len() > 32 {
                return Err(INVALID);
            }
            let index = u32::try_from(u64::from(local) * per_piece).map_err(|_| INVALID)?;
            let leaf = hash(&s.leaf)?;
            let proof = s
                .siblings
                .iter()
                .map(|p| hash(p))
                .collect::<Result<Vec<_>>>()?;
            if !verify_merkle_proof_for_file(
                &manifest.pieces_root,
                g.size_bytes,
                0,
                index,
                &[leaf],
                &proof,
            ) {
                return Err("invalid_reward_proof");
            }
            for (layer, h) in proof.iter().enumerate() {
                let sibling = ((u64::from(index) >> layer) ^ 1) << layer;
                if sibling >= leaves && *h != zero_hash_at_layer(layer) {
                    return Err("invalid_reward_proof");
                }
            }
        }
        Ok(())
    }
}
impl Award {
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        canonical(&(DOMAIN_AWARD, self))
    }
}
impl Claim {
    fn verify(&self, m: &Member, p: &PolicyTerms, now: i64) -> Result<i64> {
        verify(
            &p.authority_key,
            &self.award.signing_bytes()?,
            &self.signature,
        )?;
        self.award.verify_evidence(m, p, now)
    }
}
impl Grant {
    // Shared interval and identity rules before any decision or pricing.
    // Callers independently verify both signed observations and their proofs.
    fn verify_interval(
        &self,
        m: &Member,
        p: &PolicyTerms,
        first: &Observation,
        last: &Observation,
        now: i64,
    ) -> Result<()> {
        let g = self;
        let (start, end) = (first.at, last.at);
        if g.swarm_id != m.swarm_id
            || g.member_id != m.member_id
            || g.member_key != m.member_key
            || !uuid::Uuid::parse_str(&m.member_id).is_ok_and(|id| id.to_string() == m.member_id)
            || g.policy_digest != p.commitment()?
            || !valid_hex(&g.reservation_id, 32)
            || !valid_hex(&g.edition_id, 64)
            || !valid_hex(&g.info_hash_v1, 40)
            || !valid_hex(&g.subnet_tag, 64)
            || g.size_bytes > 2 * 1024 * 1024 * 1024 * 1024
            || g.piece_bytes < MERKLE_BLOCK_SIZE
            || g.accepted_at < p.valid_from
            || g.qualified_at < g.accepted_at
            || g.qualified_at > now
            || g.qualified_at - g.accepted_at > 72 * HOUR
            || g.term_end <= g.qualified_at
            || g.term_end - g.qualified_at > 7 * DAY
            || g.term_end > p.expires_at
            || start < g.qualified_at
            || end <= start
            || end > g.term_end
            || end > now
            || end - start > HOUR
            || start / DAY != (end - 1) / DAY
            || now - end >= REVIEW_WINDOW
            || first.witness_key == last.witness_key
            || first.challenge_id == last.challenge_id
        {
            return Err(INVALID);
        }
        Ok(())
    }
}
impl Award {
    fn verify_evidence(&self, m: &Member, p: &PolicyTerms, now: i64) -> Result<i64> {
        let a = self;
        let g = &a.grant;
        let end = a.closing.observation.at;
        g.verify_interval(m, p, &a.opening.observation, &a.closing.observation, now)?;
        if a.lease_id != m.lease_id
            || a.profile_id != m.profile_id
            || !valid_hex(&a.id, 32)
            || a.approved_at < end
            || a.approved_at > now
            || a.valid_until <= now
            || a.valid_until - end > REVIEW_WINDOW
            || !a.continuously_authorized
            || !a.reviewed_full_edition
            || !a.service_confirmed
            || a.swarm_used_mbp < a.member_used_mbp.max(a.subnet_used_mbp)
        {
            return Err(INVALID);
        }
        a.opening.verify(p, g, m)?;
        a.closing.verify(p, g, m)?;
        let rate = g.supplement_mbp_per_hour()?;
        if rate == 0 {
            return Err("no_rescue_supplement");
        }
        Ok(rate)
    }
}

// Keep the supplement's replay facts and both wallet legs on the same actor.
// Shadow transactions always roll back, including first-use table creation.
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS swarm_rescue_issued_v1(
 id TEXT PRIMARY KEY, digest TEXT NOT NULL, swarm TEXT NOT NULL, member TEXT NOT NULL,
 issuer TEXT NOT NULL, slot TEXT NOT NULL, grant_hash TEXT NOT NULL,
 edition TEXT NOT NULL, generation TEXT NOT NULL, root TEXT NOT NULL, ih TEXT NOT NULL,
 subnet TEXT NOT NULL, day INTEGER NOT NULL, qualified INTEGER NOT NULL, term_end INTEGER NOT NULL,
 start INTEGER NOT NULL, finish INTEGER NOT NULL, amount INTEGER NOT NULL CHECK(amount>=0),
 ledger_id TEXT UNIQUE REFERENCES swarm_ledger_tx(tx_id));
CREATE INDEX IF NOT EXISTS rescue_day_v1 ON swarm_rescue_issued_v1(day);
CREATE INDEX IF NOT EXISTS rescue_member_term_v1 ON swarm_rescue_issued_v1(member,term_end);
CREATE INDEX IF NOT EXISTS rescue_slot_v1 ON swarm_rescue_issued_v1(slot);
CREATE TABLE IF NOT EXISTS swarm_rescue_checks_v1(challenge TEXT PRIMARY KEY, digest TEXT NOT NULL);";

fn ceiling(local: i64, prior: i64, delta: i64, limit: i64) -> Result<()> {
    // A sub-milli-point interval records service time without any wallet
    // legs. An unrelated later payment may already have advanced the totals.
    // Both totals must still be in bounds and slot order is always checked.
    if !(0..=limit).contains(&local)
        || prior < 0
        || delta < 0
        || (delta > 0 && prior < local)
        || prior.checked_add(delta).is_none_or(|v| v > limit)
    {
        return Err("reward_budget_held");
    }
    Ok(())
}

/// Private coordination tag, never exported as public identity or statistics.
pub fn prefix_commitment(swarm: &str, prefix: &SubnetPrefix) -> Result<String> {
    digest(&("monarr.mycelium.rescue-subnet.v1", swarm, prefix))
}

// The mailbox session gate predates dispatch onto the DB actor. Repeat the
// standing, roster, release and issuer checks while the ledger write is locked.
fn eligible(tx: &rusqlite::Transaction<'_>, m: &Member, p: &PolicyTerms, c: &Claim) -> Result<()> {
    // Standing can predate the first authenticated reward login. Even on
    // the same lease, require a receipt covering the observed service.
    continuity::check(tx, m, &c.award)?;
    let issued_by = if c.award.lease_id == m.lease_id {
        c.award.opening.observation.at
    } else {
        Utc::now().timestamp()
    };
    eligible_grant(tx, m, p, &c.award.grant, issued_by).map(|_| ())
}

// Consent and settlement must apply the same local issuer, standing, release
// and network rules. Only settlement can follow a retired service lease.
fn eligible_grant(
    tx: &rusqlite::Transaction<'_>,
    m: &Member,
    p: &PolicyTerms,
    g: &Grant,
    issued_by: i64,
) -> Result<Vec<SwarmSupernodeCert>> {
    const DENY: &str = "reward_authority_held";
    let now = Utc::now();
    let (cert,net,roster):(String,String,String)=tx.query_row(
        "SELECT s.member_cert_json,s.subnet_json,
          (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1)
        FROM swarm_identity i
        JOIN swarm_controls s USING(singleton)
        JOIN swarm_tree_edges e ON e.member_id=i.member_id
        JOIN swarm_standing_leases l ON l.member_id=i.member_id
        WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3 AND l.lease_id=?4
        AND s.cryo=0 AND l.revoked_at IS NULL AND l.standing='ACTIVE' AND e.standing='ACTIVE'
        AND unixepoch(l.issued_at)<=?5 AND unixepoch(l.expires_at)>unixepoch()
        AND NOT EXISTS (SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN
         (?2,?3,?4,?6,?7,?8,?9,?10,i.cluster_supernode_id,i.sponsor_cert_id))
        AND NOT EXISTS (SELECT 1 FROM swarm_flags WHERE info_hash_v1=?6 AND
            (status!='resolved' OR COALESCE(ruling,'')!='rejected'))
        AND NOT EXISTS (SELECT 1 FROM swarm_member_state WHERE member_id=?2 AND unpaid_clawback_debt_mbp>0)",
         params![m.swarm_id,m.member_id,m.member_key,m.lease_id,issued_by,
             g.info_hash_v1,g.generation,g.edition_id,m.profile_id,g.pieces_root],
         |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))
    ).map_err(|_|DENY)?;
    // A first preview must not create the settlement tables.
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='swarm_rescue_issued_v1')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|_| DB)?
        && tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_rescue_issued_v1 WHERE swarm!=?1 OR member!=?2)",
                params![m.swarm_id, m.member_id],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|_| DB)?
    {
        return Err(DENY);
    }
    if let Some(coverage) = &g.coverage_v1 {
        if tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id=?1)",
                [&coverage.budget_id],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|_| DENY)?
        {
            return Err(DENY);
        }
    }
    let cert: SwarmMemberCert = serde_json::from_str(&cert).map_err(|_| DENY)?;
    let net: SubnetPrefix = serde_json::from_str(&net).map_err(|_| DENY)?;
    let roster: Vec<SwarmSupernodeCert> = serde_json::from_str(&roster).map_err(|_| DENY)?;
    if cert.cert_id.to_string() != m.member_id
        || cert.member_ed25519_pubkey_b64 != m.member_key
        || cert.issued_at.timestamp() > g.accepted_at
        || cert.expires_at <= now
        || cert.verify(&m.swarm_id, &roster, now).is_err()
        || prefix_commitment(&m.swarm_id, &net)? != g.subnet_tag
    {
        return Err(DENY);
    }
    for id in &cert.lineage_path {
        if tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id=?1)",
                [id.to_string()],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|_| DB)?
        {
            return Err(DENY);
        }
    }
    let mut ids = BTreeSet::new();
    for k in [&p.issuer_key, &p.authority_key]
        .into_iter()
        .chain(&p.witness_keys)
    {
        let sn = roster
            .iter()
            .find(|sn| &sn.ed25519_pubkey_b64 == k)
            .ok_or(DENY)?;
        if !ids.insert(sn.cert_id) || sn.validate(now).is_err() || sn.expires_at<=now
            || sn.issued_at.timestamp()>g.accepted_at
            || sn.cert_id==cert.cluster_anchor_cert_id || sn.cert_id==cert.parent_id
            || tx.query_row("SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN (?1,?2))",
                params![sn.cert_id.to_string(),k],|r|r.get::<_,bool>(0)).map_err(|_|DB)? {
            return Err(DENY);
        }
    }
    Ok(roster)
}

impl crate::SwarmDb {
    /// Run short synchronous metadata work at the same writer boundary as
    /// revocations and lease retirement. Never open a wallet or mint points.
    /// The caller pins a live mailbox session, verifies the offer itself and
    /// checks the returned signed history against its local delivery files.
    pub async fn with_reward_consent<T: Send + 'static>(
        &self,
        member: &Member,
        grant: &Grant,
        policy: &Policy,
        lease_hash: String,
        generation: u64,
        action: impl FnOnce(&[Checkpoint]) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        const DENY: &str = "reward_authority_held";
        let (m, g, p) = (member.clone(), grant.clone(), policy.clone());
        self.call_conn(move |conn| {
            let check = || {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| DB)?;
                let now = Utc::now();
                p.verify(&m, true, now.timestamp())?;
                if g.swarm_id != m.swarm_id
                    || g.member_id != m.member_id
                    || g.member_key != m.member_key
                    || g.policy_digest != p.terms.commitment()?
                    || g.accepted_at < p.terms.valid_from
                    || !(g.accepted_at..g.term_end).contains(&now.timestamp())
                    || (p.terms.require_coverage && g.coverage_v1.is_none())
                {
                    return Err(DENY);
                }
                let active: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM swarm_rescue_sessions_v1 s
                     JOIN swarm_standing_leases l USING(lease_id)
                     WHERE s.lease_id=?1 AND s.actor_hash=?2 AND s.token_hash=?3
                     AND s.token_hash=l.raw_token AND s.started<=unixepoch()
                     AND s.successor IS NULL AND s.retired_at IS NULL
                     AND (SELECT MAX(epoch_num) FROM swarm_governance_epochs)=?4
                     AND NOT EXISTS (
                         SELECT 1 FROM swarm_governance_epochs e, json_each(e.supernode_roster_json) sn
                         JOIN swarm_revocation_deltas d ON d.target_id IN
                             (json_extract(sn.value,'$.cert_id'),json_extract(sn.value,'$.ed25519_pubkey_b64'))
                         WHERE e.epoch_num=?4))",
                        params![m.lease_id, m.reward_actor_digest()?, lease_hash, generation],
                        |r| r.get(0),
                    )
                    .map_err(|_| DENY)?;
                if !active {
                    return Err(DENY);
                }
                let roster = eligible_grant(&tx, &m, &p.terms, &g, g.accepted_at)?;
                let mut query = tx
                    .prepare("SELECT epoch_num, signed_blob FROM swarm_governance_epochs ORDER BY epoch_num")
                    .map_err(|_| DB)?;
                let mut rows = query.query([]).map_err(|_| DB)?;
                let mut next = |expected: usize| -> Result<Option<Vec<u8>>> {
                    let Some(row) = rows.next().map_err(|_| DB)? else {
                        return Ok(None);
                    };
                    if row.get::<_, usize>(0).map_err(|_| DB)? != expected {
                        return Err(DENY);
                    }
                    row.get(1).map(Some).map_err(|_| DB)
                };
                let genesis =
                    SigEnvelope::<SwarmGenesis>::from_bounded_json(&next(0)?.ok_or(DENY)?)
                        .map_err(|_| DENY)?;
                let mut history = Vec::new();
                while let Some(blob) = next(history.len() + 1)? {
                    history.push(Checkpoint::from_bounded_json(&blob).map_err(|_| DENY)?);
                }
                let verified = VerifiedRoster::verify(
                    &genesis,
                    &m.swarm_id,
                    generation,
                    &history,
                    now,
                )
                .map_err(|_| DENY)?;
                if verified.roster() != roster.as_slice() {
                    return Err(DENY);
                }
                action(&history)
            };
            Ok(check())
        })
        .await
        .map_err(|_| DB)?
    }
}

// Shared by the independent allocation journal and the member wallet. A single
// coverage interval cannot be priced again through another profile or alias.
fn interval_amount(
    tx: &rusqlite::Transaction<'_>,
    a: &Award,
    rate: i64,
    grant_hash: &str,
) -> Result<i64> {
    let g = &a.grant;
    let start = a.opening.observation.at;
    coverage::check_overlap(tx, a, grant_hash)?;
    for check in [&a.opening, &a.closing] {
        let changed = tx
            .execute(
                "INSERT INTO swarm_rescue_checks_v1 VALUES(?1,?2)
           ON CONFLICT(challenge) DO UPDATE SET digest=excluded.digest
           WHERE swarm_rescue_checks_v1.digest=excluded.digest",
                params![check.observation.challenge_id, digest(check)?],
            )
            .map_err(|_| DB)?;
        if changed != 1 {
            return Err("reward_check_reused");
        }
    }
    let (prior_seconds, last_end, prior_paid): (i64, i64, i64) = tx
        .query_row(
            "SELECT COALESCE(SUM(finish-start),0),COALESCE(MAX(finish),0),COALESCE(SUM(amount),0)
         FROM swarm_rescue_issued_v1 WHERE slot=?1",
            [&g.reservation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| DB)?;
    if last_end > start {
        return Err("reward_order_held");
    }
    if prior_paid != cumulative_bonus_mbp(rate, prior_seconds, g.bonus_limit_mbp)? {
        return Err("reward_allocation_mismatch");
    }
    checked_price(a, rate, prior_seconds)
}

// The accepted ceiling survives a later qualification or earlier recovery.
// The final term can earn less, but never more than seven days at this rate.
fn validate_bonus_limit(rate: i64, limit: Option<i64>) -> Result<()> {
    if let Some(limit) = limit {
        if limit <= 0 || limit > rate.checked_mul(7 * DAY / HOUR).ok_or(INVALID)? {
            return Err(INVALID);
        }
    }
    Ok(())
}

fn cumulative_bonus_mbp(rate: i64, seconds: i64, limit: Option<i64>) -> Result<i64> {
    validate_bonus_limit(rate, limit)?;
    if !(0..=7 * DAY).contains(&seconds) {
        return Err("reward_order_held");
    }
    let earned = seconds.checked_mul(rate).ok_or(INVALID)? / HOUR;
    Ok(earned.min(limit.unwrap_or(i64::MAX)))
}

// Both reviewers and allocators price the same verified interval. Only the
// allocator can confirm the prior service total against the durable journal.
fn checked_price(a: &Award, rate: i64, prior_seconds: i64) -> Result<i64> {
    let delta = a
        .closing
        .observation
        .at
        .checked_sub(a.opening.observation.at)
        .ok_or(INVALID)?;
    if !(1..=HOUR).contains(&delta) || !(0..=7 * DAY - delta).contains(&prior_seconds) {
        return Err("reward_order_held");
    }
    // Cap both cumulative totals before differencing. This retains fractional
    // milli-BP across midnight and makes all intervals after exhaustion free.
    let limit = a.grant.bonus_limit_mbp;
    let amount = cumulative_bonus_mbp(rate, prior_seconds + delta, limit)?
        - cumulative_bonus_mbp(rate, prior_seconds, limit)?;
    if a.prior_service_seconds != prior_seconds || a.authorized_mbp != amount {
        return Err("reward_allocation_mismatch");
    }
    Ok(amount)
}

fn daily_usage(tx: &rusqlite::Transaction<'_>, g: &Grant, day: i64) -> Result<(i64, i64, i64)> {
    tx.query_row(
        "SELECT COALESCE(SUM(CASE WHEN member=?1 THEN amount ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN subnet=?2 THEN amount ELSE 0 END),0),
                COALESCE(SUM(amount),0) FROM swarm_rescue_issued_v1 WHERE day=?3",
        params![g.member_id, g.subnet_tag, day],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(|_| DB)
}

fn record_interval(
    tx: &rusqlite::Transaction<'_>,
    a: &Award,
    issuer: &str,
    evidence_hash: &str,
    ledger_id: Option<&str>,
) -> Result<()> {
    let g = &a.grant;
    let start = a.opening.observation.at;
    let end = a.closing.observation.at;
    let day = start / DAY;
    let amount = a.authorized_mbp;
    let grant_hash = g.journal_key()?;
    coverage::save(tx, g, &grant_hash)?;
    tx.execute(
        "INSERT INTO swarm_rescue_issued_v1
        (id,digest,swarm,member,issuer,slot,grant_hash,edition,generation,root,ih,subnet,
         day,qualified,term_end,start,finish,amount,ledger_id)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
        params![
            a.id,
            evidence_hash,
            g.swarm_id,
            g.member_id,
            issuer,
            g.reservation_id,
            grant_hash,
            g.edition_id,
            g.generation,
            g.pieces_root,
            g.info_hash_v1,
            g.subnet_tag,
            day,
            g.qualified_at,
            g.term_end,
            start,
            end,
            amount,
            ledger_id
        ],
    )
    .map_err(|_| DB)?;

    Ok(())
}

fn settle(
    db: &mut Connection,
    m: &Member,
    p: &PolicyTerms,
    c: &Claim,
    rate: i64,
    post: bool,
    access: impl SettlementAccess,
) -> Result<Receipt> {
    let a = &c.award;
    let g = &a.grant;
    let start = a.opening.observation.at;
    let end = a.closing.observation.at;
    let day = start / DAY;
    let delta = end - start;
    let evidence_hash = digest(c)?;
    let grant_hash = g.journal_key()?;
    let out = |amount, posted, replayed| Receipt {
        id: a.id.clone(),
        posted,
        replayed,
        seconds: delta,
        supplement_mbp_per_hour: rate,
        amount_mbp: amount,
    };
    // The catalog actor, ledger queue and writer lock may outlive the
    // originating mailbox session. Recheck even for previews and replays.
    // A denied commit drops the transaction, including checks and both legs.
    let finish = |tx: rusqlite::Transaction<'_>, receipt: Receipt| {
        access.with_session(m, || {
            let now = Utc::now().timestamp();
            if now < p.valid_from
                || now >= p.expires_at
                || now < a.approved_at
                || now >= a.valid_until
            {
                return Err("reward_expired");
            }
            if receipt.posted && !receipt.replayed {
                tx.commit().map_err(|_| DB)?;
            }
            Ok(receipt)
        })
    };
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB)?;
    tx.execute_batch(SCHEMA).map_err(|_| DB)?;
    eligible(&tx, m, p, c)?;
    // The catalog read and an SQLite writer lock can both delay an approval.
    let now = Utc::now().timestamp();
    if now >= p.expires_at || now >= a.valid_until || now < a.approved_at {
        return Err("reward_expired");
    }
    let prior = tx
        .query_row(
            "SELECT digest,amount FROM swarm_rescue_issued_v1 WHERE id=?1",
            [&a.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|_| DB)?;
    correction::wallet::current_posting(&tx, c, m)?;
    if let Some((hash, amount)) = prior {
        if hash != evidence_hash {
            return Err("reward_id_conflict");
        }
        delivery::check_wallet(&tx, c, &m.issuer_key)?;
        return finish(tx, out(amount, true, true));
    }
    let amount = interval_amount(&tx, a, rate, &grant_hash)?;
    let (member, subnet, total) = daily_usage(&tx, g, day)?;
    // Existing issuance with no subnet facts is ambiguous. Do not mix the
    // pilot with another local mint until that authority can reconcile it.
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx AS t
        JOIN swarm_ledger_legs AS l ON t.tx_id=l.tx_id
        LEFT JOIN swarm_rescue_issued_v1 AS r ON t.tx_id=r.ledger_id
        WHERE l.account_id='SYS:TREASURY_MINT' AND l.delta_mbp<0 AND t.epoch_day=?1 AND r.id IS NULL)",
        [day], |r| r.get::<_,bool>(0)).map_err(|_|DB)?{
        return Err("reward_unreconciled_mint");
    }
    ceiling(member, a.member_used_mbp, amount, p.member_daily_mbp)?;
    ceiling(subnet, a.subnet_used_mbp, amount, p.subnet_daily_mbp)?;
    ceiling(total, a.swarm_used_mbp, amount, p.swarm_daily_mbp)?;
    // Member credit has a single wallet in this pilot. Importing a later
    // grant first would permanently block its predecessor. Other members'
    // subnet and swarm settlements may legitimately be on other machines.
    if member < a.member_used_mbp {
        return Err("reward_order_held");
    }
    if !post {
        return finish(tx, out(amount, false, false));
    }
    let ledger_id = (amount > 0).then(|| format!("rescue:v1:{}", a.id));
    if let Some(id) = &ledger_id {
        let sigs =
            serde_json::to_string(&[&c.signature, &a.opening.signature, &a.closing.signature])
                .map_err(|_| INVALID)?;
        let wallet = format!("USER:{}", g.member_id);
        let bal = tx
            .query_row(
                "SELECT COALESCE(SUM(delta_mbp),0) FROM swarm_ledger_legs WHERE account_id=?1",
                [&wallet],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|_| DB)?;
        if bal < 0 || bal.checked_add(amount).is_none() {
            return Err("reward_balance_held");
        }
        tx.execute(
            "INSERT INTO swarm_ledger_tx(tx_id,idem_key,epoch_day,kind,ref_id,quorum_sigs_json,created_at)
             VALUES(?1,?1,?2,'rescue_supplement_v1',?3,?4,?5)",
            params![id,day,evidence_hash,sigs,Utc::now().to_rfc3339_opts(SecondsFormat::Secs,true)]
        ).map_err(|_|DB)?;
        tx.execute(
            "INSERT INTO swarm_ledger_legs(tx_id,leg_idx,account_id,delta_mbp)
             VALUES(?1,0,'SYS:TREASURY_MINT',-?2),(?1,1,?3,?2)",
            params![id, amount, wallet],
        )
        .map_err(|_| DB)?;
    }
    record_interval(&tx, a, &m.issuer_key, &evidence_hash, ledger_id.as_deref())?;
    delivery::check_wallet(&tx, c, &m.issuer_key)?;
    finish(tx, out(amount, true, false))
}

/// Only an uncovered legacy single can rely on signed review alone. Match
/// every known identity and check its entire layout in the same snapshot.
fn reward_catalog_matches(conn: &mut Connection, g: &Grant) -> rusqlite::Result<bool> {
    let tx = conn.transaction()?;
    if g.pack.is_none() && g.coverage_v1.is_none() {
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM catalog_releases
                           WHERE info_hash_v1=?1 OR info_hash_v2=?2 OR raw_info_sha256=?2)
                 OR EXISTS(SELECT 1 FROM catalog_release_files WHERE info_hash_v1=?1)",
            params![g.info_hash_v1, g.generation],
            |r| r.get(0),
        )?;
        if !known {
            return Ok(true);
        }
    }
    let layout = g.pack.unwrap_or(PackSelection {
        file_index: 0,
        first_piece: 0,
        file_count: 1,
        total_bytes: g.size_bytes,
    });
    pack_catalog_matches(&tx, g, layout)
}

/// A pack award needs positive catalog evidence for the entire layout. A
/// missing earlier file could shift every global piece in the selected file.
fn pack_catalog_matches(
    conn: &Connection,
    g: &Grant,
    pack: PackSelection,
) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare(
        "SELECT f.file_index,f.length_bytes,f.pieces_root_hex,f.rel_path
         FROM catalog_releases r JOIN catalog_release_files f USING(info_hash_v1)
         WHERE r.info_hash_v1=?1 AND r.info_hash_v2=?2 AND r.raw_info_sha256=?2
           AND r.quarantined_state='active' AND r.total_bytes=?3
           AND r.piece_length=?4 AND r.file_count=?5
         ORDER BY f.file_index LIMIT ?6",
    )?;
    let mut rows = statement.query(params![
        g.info_hash_v1,
        g.generation,
        pack.total_bytes,
        g.piece_bytes,
        pack.file_count,
        u64::from(pack.file_count) + 1,
    ])?;
    let mut paths = BTreeSet::new();
    let mut count = 0u32;
    let mut bytes = 0u64;
    let mut pieces = 0u64;
    while let Some(row) = rows.next()? {
        let index: i64 = row.get(0)?;
        let Ok(length) = u64::try_from(row.get::<_, i64>(1)?) else {
            return Ok(false);
        };
        let root: String = row.get(2)?;
        let path: String = row.get(3)?;
        if index != i64::from(count)
            || count >= pack.file_count
            || length == 0
            || length > pack.total_bytes - bytes
            || !valid_hex(&root, 64)
            || crate::ingest::validate_safe_seed_rel_path(std::path::Path::new(&path)).is_err()
            || !paths.insert(path)
        {
            return Ok(false);
        }
        if let Some(map) = g.coverage_v1.as_ref().filter(|_| g.pack.is_some()) {
            if !map
                .files
                .get(count as usize)
                .is_some_and(|f| f.pieces_root == root && f.size_bytes == length)
            {
                return Ok(false);
            }
        }
        if count == pack.file_index
            && (pieces != u64::from(pack.first_piece)
                || length != g.size_bytes
                || root != g.pieces_root)
        {
            return Ok(false);
        }
        count += 1;
        bytes += length;
        // Each non-padding file starts at a piece boundary. Round each file
        // separately so short tails do not shift the next episode's proof.
        pieces += length.div_ceil(u64::from(g.piece_bytes));
        if pieces > MAX_TORRENT_PIECES as u64 {
            return Ok(false);
        }
    }
    Ok(count == pack.file_count && bytes == pack.total_bytes)
}

impl SwarmModule {
    /// Settle only a grant for the caller's currently authorized account.
    /// The default operator command passes post=false on every invocation.
    pub async fn settle_rescue(
        &self,
        m: Member,
        policy: Policy,
        c: Claim,
        post: bool,
        access: impl SettlementAccess,
    ) -> Result<Receipt> {
        let (db, catalog) = self
            .state
            .read()
            .await
            .as_ref()
            .map(|s| (s.swarm_db.clone(), s.catalog_db.clone()))
            .ok_or(DB)?;
        let now = Utc::now().timestamp();
        policy.verify(&m, post, now)?;
        // The witnesses signed the lease in force when the service occurred.
        // Keep the live member untouched for all ledger and session checks.
        // A different service lease also requires a verified succession path
        // inside the same writer transaction as the wallet decision.
        let observed = Member {
            lease_id: c.award.lease_id.clone(),
            ..m.clone()
        };
        let rate = c.verify(&observed, &policy.terms, now)?;
        // Pending and adverse flag decisions are checked again by the ledger.
        let grant = c.award.grant.clone();
        let matches = catalog
            .call_conn(move |conn| {
                reward_catalog_matches(conn, &grant)
                    .map_err(|_| monarr_core::MonarrError::Database(DB.into()))
            })
            .await
            .map_err(|_| DB)?;
        if !matches {
            return Err("reward_release_held");
        }
        db.call_conn(move |conn| {
            let now = Utc::now().timestamp();
            if policy.terms.expires_at <= now
                || c.award.valid_until <= now
                || c.award.approved_at > now
            {
                return Ok(Err("reward_expired"));
            }
            Ok(settle(conn, &m, &policy.terms, &c, rate, post, access))
        })
        .await
        .map_err(|_| DB)?
    }
}
