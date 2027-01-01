//! A receipt for an authenticated reward session is never a credential.
//! Settlement needs both a current session and evidence that this actor
//! had reward access by the opening observation, including before renewal.
use super::{digest, valid_hex, Award, Member, Result, DB};
use crate::SwarmDb;
use chrono::{DateTime, Utc};
use monarr_core::MonarrError;
use monarr_swarm_crypto::certs::SwarmMemberCert;
use rusqlite::{params, OptionalExtension, Transaction};

const HELD: &str = "reward_authority_held";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS swarm_rescue_sessions_v1(
    lease_id TEXT PRIMARY KEY NOT NULL,
    token_hash TEXT NOT NULL,
    actor_hash TEXT NOT NULL,
    started INTEGER NOT NULL,
    successor TEXT UNIQUE,
    retired_at TEXT,
    CHECK ((successor IS NULL) = (retired_at IS NULL))
) STRICT;";

impl Member {
    /// Stable within one profile, issuer and swarm, independent of the lease.
    pub fn reward_actor_digest(&self) -> Result<String> {
        digest(&(
            "monarr.mycelium.reward-actor.v1",
            &self.swarm_id,
            &self.member_id,
            &self.member_key,
            &self.profile_id,
            &self.issuer_key,
        ))
    }
}

fn db_error(_: rusqlite::Error) -> MonarrError {
    MonarrError::Database(DB.into())
}

impl SwarmDb {
    /// Call after mailbox, reward scope, issuer and standing verification.
    /// A refresh or restart cannot move an existing session's lower bound.
    /// Only fingerprints are stored. No credential can be recovered here.
    pub async fn record_reward_session(&self, m: &Member) -> Result<()> {
        let actor = m.reward_actor_digest()?;
        let m = m.clone();
        let confirmed = self.call_conn(move |db| {
            let tx = db.transaction().map_err(db_error)?;
            tx.execute_batch(SCHEMA).map_err(db_error)?;
            let token: Option<String> = tx.query_row(
                "SELECT l.raw_token FROM swarm_standing_leases l
                 JOIN swarm_identity i ON i.member_id=l.member_id
                 JOIN swarm_controls c USING(singleton)
                 JOIN swarm_tree_edges e ON e.member_id=i.member_id
                 WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3 AND l.lease_id=?4
                 AND c.cryo=0 AND l.revoked_at IS NULL AND l.standing='ACTIVE' AND e.standing='ACTIVE'
                 AND unixepoch(l.issued_at)<=unixepoch() AND unixepoch(l.expires_at)>unixepoch()
                 AND NOT EXISTS (SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN
                    (?2,?3,?4,?5,i.cluster_supernode_id,i.sponsor_cert_id))",
                params![m.swarm_id,m.member_id,m.member_key,m.lease_id,m.issuer_key],
                |r|r.get(0)
            ).optional().map_err(db_error)?;
            let Some(token) = token.filter(|v| valid_hex(v,64)) else { return Ok(false); };
            tx.execute("INSERT INTO swarm_rescue_sessions_v1(lease_id,token_hash,actor_hash,started)
                        VALUES(?1,?2,?3,unixepoch()) ON CONFLICT(lease_id) DO NOTHING",
                       params![m.lease_id,token,actor]).map_err(db_error)?;
            let matches: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_rescue_sessions_v1 WHERE lease_id=?1
                 AND token_hash=?2 AND actor_hash=?3 AND started<=unixepoch()
                 AND successor IS NULL AND retired_at IS NULL)",
                params![m.lease_id,token,actor],|r|r.get(0)
            ).map_err(db_error)?;
            if matches {
                tx.commit().map_err(db_error)?;
            }
            Ok(matches)
        }).await.map_err(|_| DB)?;
        confirmed.then_some(()).ok_or(HELD)
    }
}

/// Only a verified replacement can leave this edge. An adoption, revocation,
/// missing session or changed certificate/subnet breaks the chain. Call in
/// the enrollment transaction before overwriting the old controls.
pub(crate) fn retire(
    tx: &Transaction<'_>,
    swarm: &str,
    cert: &SwarmMemberCert,
    subnet: &str,
    successor: &str,
    stamp: &str,
) -> rusqlite::Result<()> {
    let registered: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='swarm_rescue_sessions_v1')",
        [], |r|r.get(0)
    )?;
    if !registered {
        return Ok(());
    }
    let previous: Option<String> = tx.query_row(
        "SELECT member_cert_json FROM swarm_controls WHERE singleton=1 AND cryo=0 AND subnet_json=?1",
        [subnet], |r|r.get(0)
    ).optional()?;
    let Some(prior) = previous.and_then(|s| serde_json::from_str::<SwarmMemberCert>(&s).ok())
    else {
        return Ok(());
    };
    let (Ok(old), Ok(new)) = (prior.signing_bytes(swarm), cert.signing_bytes(swarm)) else {
        return Ok(());
    };
    if old != new {
        return Ok(());
    }
    tx.execute(
        "UPDATE swarm_rescue_sessions_v1 AS s SET successor=?1,retired_at=?2
         WHERE s.successor IS NULL AND s.retired_at IS NULL AND EXISTS(
             SELECT 1 FROM swarm_standing_leases l JOIN swarm_tree_edges e ON e.member_id=l.member_id
             WHERE l.lease_id=s.lease_id AND l.member_id=?3 AND l.raw_token=s.token_hash
             AND l.standing='ACTIVE' AND l.revoked_at IS NULL AND e.standing='ACTIVE'
             AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id=l.lease_id))",
        params![successor, stamp, cert.cert_id.to_string()],
    )?;
    Ok(())
}

fn instant(value: String) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&value)
        .map(|d| d.to_utc())
        .map_err(|_| HELD)
}

/// Enrollment enforces strictly increasing issue times for this singleton.
/// Walk every installed lease in that range, including missing receipts.
/// A gap, a skipped link or any later revocation must fail closed.
pub(super) fn check(tx: &Transaction<'_>, current: &Member, award: &Award) -> Result<()> {
    let actor = current.reward_actor_digest()?;
    let mut statement = tx.prepare(
        "SELECT l.lease_id,l.issued_at,l.expires_at,l.revoked_at,s.started,s.successor,s.retired_at,
            l.standing='ACTIVE' AND s.actor_hash=?3 AND s.token_hash=l.raw_token
            AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id=l.lease_id)
         FROM swarm_standing_leases l LEFT JOIN swarm_rescue_sessions_v1 s USING(lease_id)
         WHERE l.member_id=?1 AND julianday(l.issued_at) >=
            (SELECT julianday(issued_at) FROM swarm_standing_leases WHERE lease_id=?2)
         ORDER BY julianday(l.issued_at)"
    ).map_err(|_| HELD)?;
    let mut rows = statement
        .query(params![current.member_id, award.lease_id, actor])
        .map_err(|_| DB)?;
    let mut expected = Some(award.lease_id.clone());
    let mut earliest = 0;
    while let Some(row) = rows.next().map_err(|_| DB)? {
        let id: String = row.get(0).map_err(|_| HELD)?;
        let issued = instant(row.get(1).map_err(|_| HELD)?)?;
        let expires = instant(row.get(2).map_err(|_| HELD)?)?;
        let revoked: Option<String> = row.get(3).map_err(|_| HELD)?;
        let started: i64 = row.get(4).map_err(|_| HELD)?;
        let successor: Option<String> = row.get(5).map_err(|_| HELD)?;
        let retired: Option<String> = row.get(6).map_err(|_| HELD)?;
        if expected.as_ref() != Some(&id)
            || !row.get::<_, bool>(7).map_err(|_| HELD)?
            || started < issued.timestamp().max(earliest)
            || started >= expires.timestamp()
            || started > Utc::now().timestamp()
            || revoked != retired
        {
            return Err(HELD);
        }
        if id == award.lease_id
            && (started > award.opening.observation.at
                || award.closing.observation.at >= expires.timestamp())
        {
            return Err(HELD);
        }
        if id == current.lease_id {
            if retired.is_some() || successor.is_some() {
                return Err(HELD);
            }
            expected = None;
            continue;
        }
        let at = instant(retired.ok_or(HELD)?)?.timestamp();
        if at < started
            || successor.is_none()
            || (id == award.lease_id && award.closing.observation.at >= at)
        {
            return Err(HELD);
        }
        earliest = at;
        expected = successor;
    }
    expected.is_none().then_some(()).ok_or(HELD)
}
