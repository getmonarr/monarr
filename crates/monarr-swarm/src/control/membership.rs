use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Duration;
use monarr_swarm_crypto::{
    actions::{SubtreeFreezeOrder, SwarmAdoptionCert, SwarmInviteToken, DOMAIN_INVITE_TOKEN},
    certs::{
        adaptive_witness_quorum, LeaseValidity, SwarmMemberCert, SwarmOperationalEpochSummary,
        SwarmStandingLease, SwarmSupernodeCert,
    },
    decode_ed25519_pubkey_b64,
    genesis::SwarmGenesis,
    governance::{GovernanceEpochCheckpoint, ProtocolAccessMode, RootState, DOMAIN_GOV_CHECKPOINT},
    SigEnvelope,
};
use monarr_swarm_econ::SubnetPrefix;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use zeroize::Zeroizing;

pub(super) struct Member {
    pub id: String,
    pub swarm: String,
    pub cluster: String,
    pub subnet: SubnetPrefix,
    pub lease_id: Option<Uuid>,
    pub cert_json: String,
    pub subnet_json: String,
    pub active: bool,
    pub cryo: bool,
    cert: SwarmMemberCert,
    roster: Vec<SwarmSupernodeCert>,
}

fn signing_key(key: Option<&SecretString>, expected: &str) -> Result<SwarmSigningKey> {
    let key = key.ok_or_else(|| policy("set the local node PKCS#8 vault entry first"))?;
    let der = STANDARD
        .decode(key.expose_secret())
        .map_err(|_| policy("expected base64 PKCS#8 node key"))?;
    let signer = SwarmSigningKey::from_pkcs8_der(Zeroizing::new(der))
        .map_err(|_| policy("invalid node key"))?;
    if signer.public_key_b64() != expected {
        return Err(policy("node key does not match membership"));
    }
    Ok(signer)
}

impl Member {
    pub(super) fn authorizes_fill(&self, original: &Self) -> bool {
        self.active
            && !self.cryo
            && self.lease_id.is_some()
            && self.lease_id == original.lease_id
            && self.cert == original.cert
            && self.cert_json == original.cert_json
            && self.subnet == original.subnet
            && self.subnet_json == original.subnet_json
            && self.swarm == original.swarm
    }

    pub(super) fn signer(&self, key: Option<&SecretString>) -> Result<SwarmSigningKey> {
        signing_key(key, &self.cert.member_ed25519_pubkey_b64)
    }
    pub(super) fn roster(&self) -> &[SwarmSupernodeCert] {
        &self.roster
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    genesis: SigEnvelope<SwarmGenesis>,
    certificate: SwarmMemberCert,
    subnet_attestations: Vec<SigEnvelope<SubnetAttestation>>,
}

pub(super) const DOMAIN_SUBNET: &str = "monarr.swarm.subnet_attestation.v1";

#[derive(Clone, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct SubnetAttestation {
    pub(super) lease_id: Uuid,
    pub(super) member_cert_id: Uuid,
    pub(super) subnet: SubnetPrefix,
}

impl SubnetAttestation {
    pub(super) fn is_public(&self) -> bool {
        let network = match self.subnet {
            SubnetPrefix::V4([a, b, c]) => std::net::Ipv4Addr::new(a, b, c, 0).into(),
            SubnetPrefix::V6([a, b, c]) => std::net::Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0).into(),
        };
        !monarr_core::net::is_non_public_ip(network)
    }
}

pub(super) fn validate_supernode_roster(
    roster: &[SwarmSupernodeCert],
    now: DateTime<Utc>,
) -> Result<()> {
    adaptive_witness_quorum(roster.len()).map_err(|_| policy("insufficient supernode roster"))?;
    let mut ids = BTreeSet::new();
    let mut pks = BTreeSet::new();
    let mut encryption_keys = BTreeSet::new();
    for sn in roster {
        if sn.tree_depth != 0
            || sn.issued_at > now
            || sn.expires_at <= now
            || sn
                .expires_at
                .checked_add_signed(Duration::seconds(monarr_swarm_crypto::CLOCK_SKEW_SECS))
                .is_none()
            || sn.validate(now).is_err()
            || !ids.insert(sn.cert_id)
            || !pks.insert(sn.ed25519_pubkey_b64.as_str())
            || !encryption_keys.insert(sn.sn_x25519_pubkey_b64.as_str())
        {
            return Err(policy("invalid, duplicate, or expired supernode roster"));
        }
    }
    Ok(())
}

// Bind the anti-collusion prefix to one lease. No host address is accepted or stored.
fn verified_subnet(
    swarm: &str,
    roster: &[SwarmSupernodeCert],
    cert: &SwarmMemberCert,
    lease_id: Uuid,
    attestations: &[SigEnvelope<SubnetAttestation>],
) -> Result<SubnetPrefix> {
    let threshold = adaptive_witness_quorum(roster.len())
        .map_err(|_| policy("insufficient subnet witnesses"))?
        .threshold;
    if attestations.len() < threshold || attestations.len() > roster.len() {
        return Err(policy("invalid subnet witness count"));
    }
    let expected = &attestations[0].payload;
    if expected.lease_id != lease_id
        || expected.member_cert_id != cert.cert_id
        || !expected.is_public()
    {
        return Err(policy(
            "subnet attestation does not match a public membership",
        ));
    }
    let mut signers = BTreeSet::new();
    for env in attestations {
        let signer = roster
            .iter()
            .find(|sn| sn.ed25519_pubkey_b64 == env.signer_pubkey_b64)
            .ok_or_else(|| policy("unknown subnet witness"))?;
        let pk = decode_ed25519_pubkey_b64(&signer.ed25519_pubkey_b64)
            .map_err(|_| policy("invalid subnet witness key"))?;
        if signer.cert_id == cert.cluster_anchor_cert_id
            || signer.cert_id == cert.parent_id
            || !signers.insert(pk)
            || &env.payload != expected
            || env.verify(&pk, DOMAIN_SUBNET, swarm).is_err()
        {
            return Err(policy("invalid or duplicate subnet attestation"));
        }
    }
    Ok(expected.subnet.clone())
}

pub(super) fn roster_from_genesis(g: &SwarmGenesis) -> Vec<SwarmSupernodeCert> {
    g.supernodes
        .iter()
        .map(|n| {
            SwarmSupernodeCert::new_uniform(
                n.cert_id,
                n.ed25519_pubkey_b64.clone(),
                n.x25519_pubkey_b64.clone(),
                n.capmail_commitment.clone(),
                n.invite_quota,
                g.not_before_utc,
            )
        })
        .collect()
}

impl SwarmDb {
    /// Read-only final check for a separately authenticated rescue responder.
    /// Never advance governance from a job or open a second SQLite connection.
    /// Compare every signed row, since a matching generation alone cannot rule
    /// out a fork. The handshake deny-list must include every local revocation.
    pub async fn check_rescue_profile(
        &self,
        assignment: &crate::rewards::assignment::Assignment,
        genesis: &SigEnvelope<SwarmGenesis>,
        chain: &[renewal::governance::Checkpoint],
        lease: &SecretString,
        revoked: &[String],
    ) -> Result<()> {
        let held = || policy("rescue profile changed or unavailable");
        if chain.len() > renewal::governance::MAX_CHECKPOINTS {
            return Err(held());
        }
        let mut history = vec![genesis.to_bounded_json().map_err(|_| held())?];
        for checkpoint in chain {
            history.push(checkpoint.to_bounded_json().map_err(|_| held())?);
        }
        let m = assignment.target.clone();
        let grant = &assignment.approval.payload;
        let info_hash = grant.info_hash_v1.clone();
        let subnet = grant.subnet_tag.clone();
        let seq = assignment.revocation_delta_seq;
        let fingerprint = blake3::hash(lease.expose_secret().as_bytes())
            .to_hex()
            .to_string();
        let denied: BTreeSet<_> = revoked.iter().map(|id| id.to_ascii_lowercase()).collect();
        self.call_conn(move |c| {
            let local: String = c
                .query_row(
                    "SELECT s.subnet_json FROM swarm_identity i
                JOIN swarm_controls s USING(singleton)
                JOIN swarm_tree_edges e ON e.member_id=i.member_id
                JOIN swarm_standing_leases l ON l.member_id=i.member_id
                WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3
                  AND l.lease_id=?4 AND l.raw_token=?5 AND l.revoked_at IS NULL
                  AND l.standing='ACTIVE' AND e.standing='ACTIVE' AND s.cryo=0
                  AND unixepoch(l.issued_at)<=unixepoch() AND unixepoch(l.expires_at)>unixepoch()
                  AND (SELECT COALESCE(MAX(seq),0) FROM swarm_revocation_deltas)=?6
                  AND NOT EXISTS (SELECT 1 FROM swarm_flags WHERE info_hash_v1=?7
                    AND (status!='resolved' OR COALESCE(ruling,'')!='rejected'))",
                    params![
                        m.swarm_id,
                        m.member_id,
                        m.member_key,
                        m.lease_id,
                        fingerprint,
                        seq,
                        info_hash
                    ],
                    |row| row.get(0),
                )
                .map_err(|_| held())?;
            let prefix: SubnetPrefix = serde_json::from_str(&local).map_err(|_| held())?;
            if crate::rewards::prefix_commitment(&m.swarm_id, &prefix).map_err(|_| held())?
                != subnet
            {
                return Err(held());
            }
            let mut query = c
                .prepare(
                    "SELECT epoch_num,signed_blob FROM swarm_governance_epochs ORDER BY epoch_num",
                )
                .map_err(db_err)?;
            let mut rows = query.query([]).map_err(db_err)?;
            for (i, expected) in history.iter().enumerate() {
                let row = rows.next().map_err(db_err)?.ok_or_else(held)?;
                if row.get::<_, usize>(0).map_err(db_err)? != i
                    || row.get::<_, Vec<u8>>(1).map_err(db_err)? != *expected
                {
                    return Err(held());
                }
            }
            if rows.next().map_err(db_err)?.is_some() {
                return Err(held());
            }
            let mut query = c
                .prepare("SELECT target_id FROM swarm_revocation_deltas")
                .map_err(db_err)?;
            for target in query
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?
            {
                if !denied.contains(&target.map_err(db_err)?.trim().to_ascii_lowercase()) {
                    return Err(held());
                }
            }
            Ok(())
        })
        .await
    }

    /// Validate an offline access application against an externally pinned
    /// genesis and issuer. No member secret or database is opened here.
    /// Activation still checks the installation's current governance and
    /// standing records before granting any operational authority.
    pub fn verify_issue_enrollment(
        swarm: &str,
        root_key: &str,
        issuer_key: &str,
        membership: &Value,
        lease: &SwarmStandingLease,
        now: DateTime<Utc>,
    ) -> Result<SwarmMemberCert> {
        Self::verify_issue_enrollment_with_chain(
            swarm,
            root_key,
            issuer_key,
            membership,
            lease,
            now,
            0,
            &[],
        )
    }

    /// Validate against the independently configured generation. Signatures
    /// from removed witnesses do not contribute towards a current quorum.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_issue_enrollment_with_chain(
        swarm: &str,
        root_key: &str,
        issuer_key: &str,
        membership: &Value,
        lease: &SwarmStandingLease,
        now: DateTime<Utc>,
        generation: u64,
        chain: &[renewal::governance::Checkpoint],
    ) -> Result<SwarmMemberCert> {
        let enrollment: Enrollment = serde_json::from_value(membership.clone())
            .map_err(|_| policy("invalid access enrollment"))?;
        let genesis = &enrollment.genesis.payload;
        if genesis.root_pubkey_b64 != root_key {
            return Err(policy("genesis root pin mismatch"));
        }
        let verified = renewal::governance::VerifiedRoster::verify(
            &enrollment.genesis,
            swarm,
            generation,
            chain,
            now,
        )?;
        let roster = verified.roster();
        let cert = enrollment.certificate;
        if !roster.iter().any(|sn| sn.ed25519_pubkey_b64 == issuer_key)
            || root_key == cert.member_ed25519_pubkey_b64
            || genesis.supernodes.iter().any(|sn| {
                sn.cert_id == cert.cert_id
                    || sn.ed25519_pubkey_b64 == cert.member_ed25519_pubkey_b64
            })
            || !roster
                .iter()
                .any(|sn| sn.cert_id == cert.cluster_anchor_cert_id)
            || cert.issued_at < genesis.not_before_utc
            || cert.issued_at > now
            || cert.expires_at <= now
            || cert
                .expires_at
                .checked_add_signed(Duration::seconds(monarr_swarm_crypto::CLOCK_SKEW_SECS))
                .is_none()
            || cert.verify(swarm, roster, now).is_err()
            || lease.member_cert_id != cert.cert_id
            || lease.cluster_anchor_cert_id != cert.cluster_anchor_cert_id
            || lease.sponsor_cert_id != Some(cert.parent_id)
            || lease.issued_at < cert.issued_at
            || lease.issued_at < verified.effective_at()
            || lease.issued_at > now
            || lease.expires_at <= now
            || lease.expires_at > cert.expires_at
            || roster.iter().any(|sn| lease.expires_at > sn.expires_at)
            || lease.standing_state != monarr_swarm_crypto::certs::StandingState::Active
            || !matches!(lease.verify(swarm, roster, now), Ok(LeaseValidity::Active))
        {
            return Err(policy("unapproved access issuer or standing"));
        }
        verified_subnet(
            swarm,
            roster,
            &cert,
            lease.lease_id,
            &enrollment.subnet_attestations,
        )?;
        Ok(cert)
    }
}

fn load_latest_governance_epoch(
    conn: &rusqlite::Connection,
) -> Result<Option<(i64, String, String, String)>> {
    conn.query_row(
        "SELECT epoch_num, root_pubkey_b64, min_protocol_version, supernode_roster_json \
         FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .optional()
    .map_err(db_err)
}

struct RootStateRow {
    root_generation: i64,
    active_root_pk_b64: String,
    recovery_root_pk_hash: String,
    last_checkpoint_utc: String,
    revoked_root_pks_json: String,
    min_protocol_version: String,
}

fn load_root_state_row(conn: &rusqlite::Connection) -> Result<Option<RootStateRow>> {
    conn.query_row(
        "SELECT root_generation, active_root_pk_b64, recovery_root_pk_hash, \
                last_checkpoint_utc, revoked_root_pks_json, min_protocol_version \
         FROM swarm_root_state WHERE singleton=1",
        [],
        |r| {
            Ok(RootStateRow {
                root_generation: r.get(0)?,
                active_root_pk_b64: r.get(1)?,
                recovery_root_pk_hash: r.get(2)?,
                last_checkpoint_utc: r.get(3)?,
                revoked_root_pks_json: r.get(4)?,
                min_protocol_version: r.get(5)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

fn valid_psk_vault_ref(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw == raw.trim()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

enum EnrollmentMode<'a> {
    Ordinary,
    Renewal(i64),
    FirstProfile {
        issuer_key: &'a str,
        history: &'a [renewal::governance::Checkpoint],
    },
}

// The caller verifies the root signature, transition and roster before
// appending. Cold profiles append all checkpoints in the lease transaction.
fn insert_checkpoint(
    tx: &rusqlite::Transaction<'_>,
    env: &renewal::governance::Checkpoint,
    roster: &[SwarmSupernodeCert],
    stamp: &str,
) -> Result<()> {
    let blob = env
        .to_bounded_json()
        .map_err(|_| policy("governance checkpoint exceeds limit"))?;
    let checkpoint_sha256 = hex::encode(Sha256::digest(&blob));
    let roster_json = serde_json::to_string(roster).map_err(|_| policy("invalid roster"))?;
    tx.execute(
        "INSERT INTO swarm_governance_epochs(epoch_num,checkpoint_sha256,root_pubkey_b64,min_protocol_version,upgrade_sunset_at,supernode_roster_json,signed_blob,verified_at) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            env.payload.generation,
            checkpoint_sha256,
            env.payload.active_root_pubkey_b64,
            env.payload.min_protocol_version,
            env.payload.sunset_utc.map(|dt| dt.to_rfc3339()),
            roster_json,
            blob,
            stamp,
        ],
    )
    .map_err(db_err)?;
    Ok(())
}

impl SwarmDb {
    /// First enrollment of a standalone profile with a separately delivered
    /// signed history. The caller pins the swarm and issuer, verifies its
    /// access grant, then authenticates the mailbox between preflight and
    /// commit. Reject all writes if any profile was already installed.
    pub async fn bootstrap_profile_session(
        &self,
        body: &Value,
        token: &SecretString,
        node_key: &SecretString,
        issuer_key: &str,
        history: &[renewal::governance::Checkpoint],
        preflight: bool,
    ) -> Result<()> {
        self.install_record(
            body,
            token.expose_secret(),
            Some(node_key),
            Utc::now(),
            preflight,
            EnrollmentMode::FirstProfile {
                issuer_key,
                history,
            },
        )
        .await?;
        Ok(())
    }

    /// Activate a verified standing document, or recheck the identical active
    /// lease after restart. Never reinstall a retired or superseded lease.
    /// The caller authenticates the mailbox and pins the policy issuer first.
    pub async fn activate_session(
        &self,
        body: &Value,
        token: &SecretString,
        node_key: &SecretString,
        issuer_key: &str,
    ) -> Result<()> {
        self.check_membership(body, token, node_key, issuer_key, false)
            .await
    }

    /// Validate the complete chain and any pinned database state before a
    /// service makes a credentialed request. This never installs a lease.
    pub async fn preflight_session(
        &self,
        body: &Value,
        token: &SecretString,
        node_key: &SecretString,
        issuer_key: &str,
    ) -> Result<()> {
        self.check_membership(body, token, node_key, issuer_key, true)
            .await
    }

    async fn check_membership(
        &self,
        body: &Value,
        token: &SecretString,
        node_key: &SecretString,
        issuer_key: &str,
        preflight: bool,
    ) -> Result<()> {
        let now = Utc::now();
        let raw = token.expose_secret();
        let lease = SwarmStandingLease::decode(raw).map_err(|_| policy("invalid session lease"))?;
        let enrollment: Enrollment = serde_json::from_value(body["membership"].clone())
            .map_err(|_| policy("invalid session enrollment"))?;
        let cert = &enrollment.certificate;
        let swarm = required(body, "swarm_id")?;
        let id = lease.lease_id.to_string();
        let fingerprint = blake3::hash(raw.as_bytes()).to_hex().to_string();
        let current = self
            .call_conn(move |c| {
                c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_standing_leases
                WHERE lease_id=?1 AND raw_token=?2 AND revoked_at IS NULL)",
                    params![id, fingerprint],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db_err)
            })
            .await?;
        if lease.standing_state != monarr_swarm_crypto::certs::StandingState::Active
            || lease.issued_at > now
            || lease.expires_at <= now
            || cert.issued_at > now
            || cert.expires_at <= now
            || lease.issued_at < cert.issued_at
            || cert.member_ed25519_pubkey_b64 == issuer_key
            || cert.cert_id != lease.member_cert_id
            || lease.swarm_id_hex != swarm
        {
            return Err(policy("inactive session"));
        }
        signing_key(Some(node_key), &cert.member_ed25519_pubkey_b64)?;
        let roster = self
            .call_conn(|c| Ok(load_latest_governance_epoch(c)?.map(|(_, _, _, r)| r)))
            .await?;
        let roster: Vec<SwarmSupernodeCert> = match roster {
            Some(r) => serde_json::from_str(&r).map_err(|_| policy("invalid active roster"))?,
            None => roster_from_genesis(&enrollment.genesis.payload),
        };
        validate_supernode_roster(&roster, now)?;
        let issuer = roster
            .iter()
            .find(|sn| sn.ed25519_pubkey_b64 == issuer_key)
            .ok_or_else(|| policy("inactive session issuer"))?;
        if roster.len() < 4
            || roster
                .iter()
                .any(|sn| sn.ed25519_pubkey_b64 == cert.member_ed25519_pubkey_b64)
        {
            return Err(policy("inactive session issuer"));
        }
        // A revocation delta can take effect before the next roster checkpoint.
        // Repeat this check on both sides of the mailbox round trip and on
        // same-lease restarts, where enrollment would otherwise be skipped.
        let issuer_id = issuer.cert_id.to_string();
        let issuer_pk = issuer.ed25519_pubkey_b64.clone();
        let member_pk = cert.member_ed25519_pubkey_b64.clone();
        let sponsor = cert.parent_id.to_string();
        let revoked = self
            .call_conn(move |c| {
                c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas
                     WHERE target_id IN (?1,?2,?3,?4))",
                    params![issuer_id, issuer_pk, member_pk, sponsor],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db_err)
            })
            .await?;
        if revoked {
            return Err(policy("revoked session identity"));
        }
        if !current {
            self.install_lease(body, raw, Some(node_key), now, preflight)
                .await?;
            if preflight {
                return Ok(());
            }
        }
        let member = self
            .member()
            .await?
            .ok_or_else(|| policy("missing session membership"))?;
        if !member.active
            || member.cryo
            || member.swarm != swarm
            || member.cert != *cert
            || member.roster != roster
            || member.lease_id != Some(lease.lease_id)
            || !matches!(lease.verify(swarm, &roster, now), Ok(LeaseValidity::Active))
        {
            return Err(policy("invalid session standing"));
        }
        Ok(())
    }

    /// Synchronize a standalone profile with an operator-delivered root checkpoint.
    /// Checkpoints sign certificate IDs, not key bytes. Only retain previously
    /// pinned certificates here. New keys require separate certification.
    /// None means the first authenticated enrollment has yet to pin genesis.
    pub async fn sync_profile_governance(
        &self,
        swarm: &str,
        checkpoint: Option<&SigEnvelope<GovernanceEpochCheckpoint>>,
        now: DateTime<Utc>,
    ) -> Result<Option<u64>> {
        let current = self
            .call_conn(|c| {
                c.query_row(
                    "SELECT epoch_num, root_pubkey_b64, supernode_roster_json, signed_blob,
                          (SELECT swarm_id FROM swarm_identity WHERE singleton=1)
                        FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, u64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Vec<u8>>(3)?,
                            r.get::<_, String>(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        let Some((generation, root, roster, blob, installed_swarm)) = current else {
            return Ok(None);
        };
        if installed_swarm != swarm {
            return Err(policy("profile governance swarm mismatch"));
        }
        let bad = || policy("invalid profile governance checkpoint");
        let pk = decode_ed25519_pubkey_b64(&root).map_err(|_| bad())?;
        let stored = if generation == 0 {
            None
        } else {
            let env = SigEnvelope::<GovernanceEpochCheckpoint>::from_bounded_json(&blob)
                .map_err(|_| bad())?;
            env.verify(&pk, DOMAIN_GOV_CHECKPOINT, swarm)
                .map_err(|_| bad())?;
            if env.payload.generation != generation || env.payload.active_root_pubkey_b64 != root {
                return Err(bad());
            }
            Some(env)
        };
        let Some(env) = checkpoint.or(stored.as_ref()) else {
            return Ok(Some(0));
        };
        if stored.as_ref() != Some(env) {
            if generation.checked_add(1) != Some(env.payload.generation)
                || stored
                    .as_ref()
                    .is_some_and(|previous| previous.payload.issued_at >= env.payload.issued_at)
                || env.payload.issued_at > now
            {
                return Err(bad());
            }
            let mut pinned: Vec<SwarmSupernodeCert> =
                serde_json::from_str(&roster).map_err(|_| bad())?;
            pinned.retain(|sn| env.payload.active_supernode_cert_ids.contains(&sn.cert_id));
            self.install_governance_checkpoint(env, &pinned, now)
                .await?;
        }
        // Persist an authorized sunset even when the running protocol is too old.
        // Removing the delivery file cannot undo it. The standalone service grants
        // no new operations in seed-only mode. Existing BT readers are independent.
        if env.payload.access_mode_for("1.0.0", now) != ProtocolAccessMode::Full {
            return Err(policy("profile protocol upgrade required"));
        }
        Ok(Some(env.payload.generation))
    }

    /// Persist a verified, strictly monotonic governance epoch checkpoint and active roster.
    /// Only a trusted operator may supply separately certified, entirely new IDs.
    /// For signed checkpoint delivery use `sync_profile_governance` instead.
    pub async fn install_governance_checkpoint(
        &self,
        env: &SigEnvelope<GovernanceEpochCheckpoint>,
        new_roster: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<()> {
        validate_supernode_roster(new_roster, now)?;
        let expected_ids: BTreeSet<Uuid> = env
            .payload
            .active_supernode_cert_ids
            .iter()
            .copied()
            .collect();
        let roster_ids: BTreeSet<Uuid> = new_roster.iter().map(|sn| sn.cert_id).collect();
        if expected_ids.len() != env.payload.active_supernode_cert_ids.len()
            || expected_ids != roster_ids
        {
            return Err(policy(
                "checkpoint active_supernode_cert_ids must match new_roster",
            ));
        }
        let env = env.clone();
        let new_roster = new_roster.to_vec();
        env.to_bounded_json()
            .map_err(|_| policy("governance checkpoint exceeds limit"))?;
        let stamp = now.to_rfc3339();
        let target_epoch = i64::try_from(env.payload.generation)
            .map_err(|_| policy("checkpoint generation overflow"))?;
        if target_epoch <= 0 {
            return Err(policy("governance checkpoint generation must be > 0"));
        }
        let sunset_rfc = env.payload.sunset_utc.map(|dt| dt.to_rfc3339());
        let urgent_cve = env.payload.urgent_cve;

        self.call_conn(move |c| {
            let tx = c.transaction().map_err(db_err)?;
            let swarm_id: String = tx
                .query_row(
                    "SELECT swarm_id FROM swarm_identity WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| policy("enrollment required before governance checkpoint"))?;
            let (latest_epoch, latest_root_pk, latest_min_ver, latest_roster_json) =
                load_latest_governance_epoch(&tx)?
                    .ok_or_else(|| policy("genesis epoch 0 missing"))?;
            if latest_epoch.checked_add(1) != Some(target_epoch) {
                return Err(policy("nonconsecutive governance checkpoint epoch"));
            }
            let current_roster: Vec<SwarmSupernodeCert> = serde_json::from_str(&latest_roster_json)
                .map_err(|_| policy("invalid stored governance roster"))?;
            // The root signs IDs only. This endpoint cannot authorize key
            // replacement, extension of a certificate or reuse of retired keys.
            for sn in &new_roster {
                if let Some(old) = current_roster.iter().find(|old| old.cert_id == sn.cert_id) {
                    if old != sn {
                        return Err(policy("governance certificate does not match pin"));
                    }
                } else if sn.ed25519_pubkey_b64 == latest_root_pk
                    || tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM swarm_governance_epochs AS e,
                     json_each(e.supernode_roster_json) AS n
                     WHERE json_extract(n.value,'$.cert_id')=?1
                        OR json_extract(n.value,'$.ed25519_pubkey_b64')=?2
                        OR json_extract(n.value,'$.sn_x25519_pubkey_b64')=?3)",
                            params![
                                sn.cert_id.to_string(),
                                sn.ed25519_pubkey_b64,
                                sn.sn_x25519_pubkey_b64
                            ],
                            |row| row.get::<_, bool>(0),
                        )
                        .map_err(db_err)?
                {
                    return Err(policy("governance certificate reuses an existing identity"));
                }
            }

            let epoch0_blob: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT signed_blob FROM swarm_governance_epochs WHERE epoch_num=0",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;

            let root_row = load_root_state_row(&tx)?;
            let has_root_row = root_row.is_some();
            let mut root_state = if let Some(rs) = root_row {
                let last_checkpoint_utc = DateTime::parse_from_rfc3339(&rs.last_checkpoint_utc)
                    .map(|dt| dt.with_timezone(&Utc))
                    .map_err(|_| policy("invalid root_state last_checkpoint_utc"))?;
                let revoked_root_pks: BTreeSet<String> =
                    serde_json::from_str(&rs.revoked_root_pks_json)
                        .map_err(|_| policy("invalid root_state revoked_root_pks_json"))?;
                RootState {
                    swarm_id_hex: swarm_id,
                    generation: u64::try_from(rs.root_generation.max(0))
                        .map_err(|_| policy("invalid root_generation"))?,
                    current_root_pubkey_b64: rs.active_root_pk_b64,
                    recovery_root_pk_hash: rs.recovery_root_pk_hash,
                    last_checkpoint_utc,
                    revoked_root_pks,
                    demoted_supernodes: BTreeSet::new(),
                    pending_contest: None,
                    min_protocol_version: rs.min_protocol_version,
                }
            } else {
                let raw_genesis = epoch0_blob.ok_or_else(|| policy("genesis epoch 0 missing"))?;
                let genesis_env = SigEnvelope::<SwarmGenesis>::from_bounded_json(&raw_genesis)
                    .map_err(|_| policy("invalid stored genesis envelope"))?;
                let mut rs = RootState::from_genesis(
                    &genesis_env.payload,
                    &swarm_id,
                    latest_min_ver,
                    genesis_env.payload.not_before_utc,
                )
                .map_err(|_| policy("invalid genesis root state"))?;
                rs.generation = u64::try_from(latest_epoch.max(0))
                    .map_err(|_| policy("invalid governance epoch"))?;
                rs.current_root_pubkey_b64 = latest_root_pk;
                // Standalone profiles may have no materialized root-state row.
                // Preserve the timestamp of the last checkpoint across restarts.
                if latest_epoch > 0 {
                    let blob: Vec<u8> = tx
                        .query_row(
                            "SELECT signed_blob FROM swarm_governance_epochs WHERE epoch_num=?1",
                            [latest_epoch],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?;
                    let prior = SigEnvelope::<GovernanceEpochCheckpoint>::from_bounded_json(&blob)
                        .map_err(|_| policy("invalid prior checkpoint"))?;
                    rs.last_checkpoint_utc = prior.payload.issued_at;
                }
                rs
            };

            renewal::governance::apply_checkpoint(&mut root_state, &env, &current_roster, now)?;

            insert_checkpoint(&tx, &env, &new_roster, &stamp)?;
            if has_root_row {
                tx.execute(
                    "UPDATE swarm_root_state \
                     SET root_generation=?1, last_checkpoint_utc=?2, min_protocol_version=?3, \
                         upgrade_sunset_at=?4, urgent_cve_hard_cut=?5, updated_at=?6 \
                     WHERE singleton=1",
                    params![
                        target_epoch,
                        env.payload.issued_at.to_rfc3339(),
                        env.payload.min_protocol_version,
                        sunset_rfc,
                        i64::from(urgent_cve),
                        stamp,
                    ],
                )
                .map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Persist a quorum-verified, strictly monotonic operational epoch summary (vault ref only).
    pub async fn install_operational_epoch(
        &self,
        summary: &SwarmOperationalEpochSummary,
        psk_vault_ref: &str,
        starts_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        if !valid_psk_vault_ref(psk_vault_ref) {
            return Err(policy("invalid psk_vault_ref identifier"));
        }
        if starts_at >= expires_at {
            return Err(policy(
                "operational epoch starts_at must precede expires_at",
            ));
        }
        let epoch_day =
            i64::try_from(summary.day).map_err(|_| policy("operational epoch day overflow"))?;
        let summary = summary.clone();
        let vault_ref = psk_vault_ref.to_owned();
        let witness_ids_json = serde_json::to_string(&summary.revealed_cert_ids)
            .map_err(|_| policy("invalid revealed witness list"))?;
        let sigs_json = serde_json::to_string(&summary.quorum_sigs)
            .map_err(|_| policy("invalid quorum signatures"))?;
        let starts_rfc = starts_at.to_rfc3339();
        let expires_rfc = expires_at.to_rfc3339();

        self.call_conn(move |c| {
            let tx = c.transaction().map_err(db_err)?;
            let swarm_id: String = tx
                .query_row("SELECT swarm_id FROM swarm_identity WHERE singleton=1", [], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| policy("enrollment required before operational epoch"))?;
            let (_, _, _, latest_roster_json) = load_latest_governance_epoch(&tx)?
                .ok_or_else(|| policy("governance roster missing"))?;
            let active_roster: Vec<SwarmSupernodeCert> =
                serde_json::from_str(&latest_roster_json)
                    .map_err(|_| policy("invalid stored governance roster"))?;
            summary
                .verify(&swarm_id, &active_roster)
                .map_err(|_| policy("operational epoch summary verification failed"))?;
            let prev_day: Option<i64> = tx
                .query_row(
                    "SELECT MAX(epoch_day) FROM swarm_operational_epochs",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if prev_day.is_some_and(|d| epoch_day <= d) {
                return Err(policy("stale or duplicate operational epoch day"));
            }
            tx.execute(
                "INSERT INTO swarm_operational_epochs(epoch_day,epoch_beacon_hex,psk_vault_ref,active_witness_ids_json,quorum_sigs_json,starts_at,expires_at) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    epoch_day,
                    summary.epoch_beacon_hex,
                    vault_ref,
                    witness_ids_json,
                    sigs_json,
                    starts_rfc,
                    expires_rfc,
                ],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok(())
        })
        .await
    }

    // A local pin is required independently of the enrollment document. A bearer
    // lease cannot establish its own root of trust or supply an unsigned identity.
    pub(super) async fn install_lease(
        &self,
        body: &Value,
        raw: &str,
        key: Option<&SecretString>,
        now: DateTime<Utc>,
        dry: bool,
    ) -> Result<Value> {
        self.install_member_record(body, raw, key, now, dry, None)
            .await
    }

    // Both paths share the membership chain and its SQLite transaction.
    // Automatic renewal additionally pins the preflighted governance generation
    // and installs the independently authenticated operational epoch.
    pub(super) async fn install_member_record(
        &self,
        body: &Value,
        raw: &str,
        key: Option<&SecretString>,
        now: DateTime<Utc>,
        dry: bool,
        renewal_generation: Option<i64>,
    ) -> Result<Value> {
        let mode = renewal_generation.map_or(EnrollmentMode::Ordinary, EnrollmentMode::Renewal);
        self.install_record(body, raw, key, now, dry, mode).await
    }

    async fn install_record(
        &self,
        body: &Value,
        raw: &str,
        key: Option<&SecretString>,
        now: DateTime<Utc>,
        dry: bool,
        mode: EnrollmentMode<'_>,
    ) -> Result<Value> {
        let lease = SwarmStandingLease::decode(raw)
            .map_err(|_| policy("expected a valid scap1 standing lease"))?;
        let swarm = required(body, "swarm_id")?.to_owned();
        let enroll: Enrollment = serde_json::from_value(body["membership"].clone())
            .map_err(|_| policy("signed enrollment bundle required"))?;
        let g = &enroll.genesis.payload;
        g.validate().map_err(|_| policy("invalid genesis"))?;
        let actual = SwarmGenesis::verify_genesis_envelope(&enroll.genesis)
            .map_err(|_| policy("invalid genesis signature"))?;
        if swarm != hex::encode(actual) || g.not_before_utc > now {
            return Err(policy("invalid enrollment pin or date"));
        }
        let genesis = enroll
            .genesis
            .to_bounded_json()
            .map_err(|_| policy("genesis exceeds limit"))?;
        let genesis_sha256 = hex::encode(Sha256::digest(&genesis));
        let genesis_root_pk = g.root_pubkey_b64.clone();
        let fallback_roster = roster_from_genesis(g);

        // Read the currently pinned governance epoch and root state so renewals
        // validate against the active roster after epoch rotation.
        let (expected_epoch_num, active_roster_opt, expected_root_state) = self
            .call_conn(|c| {
                let latest = load_latest_governance_epoch(c)?;
                let root = load_root_state_row(c)?;
                Ok((
                    latest.as_ref().map(|(n, ..)| *n),
                    latest.map(|(n, pk, _, r)| (n, pk, r)),
                    root.map(|rs| (rs.root_generation, rs.active_root_pk_b64)),
                ))
            })
            .await?;

        if let Some((root_gen, ref active_root_pk)) = expected_root_state {
            if let Some((_, ref epoch_root_pk, _)) = active_roster_opt {
                if epoch_root_pk != active_root_pk {
                    return Err(policy("root state mismatch with governance epoch"));
                }
            } else if root_gen > 0 || active_root_pk != &genesis_root_pk {
                return Err(policy("root state mismatch with enrollment genesis"));
            }
        }

        // A signed removal can lower the quorum. Check the first lease
        // against the final roster without first activating a genesis lease.
        // Preserve the actual genesis roster at epoch zero for future replay.
        let mut bootstrap = None;
        if let EnrollmentMode::FirstProfile {
            issuer_key,
            history,
        } = mode
        {
            if expected_epoch_num.is_some() || expected_root_state.is_some() || history.is_empty() {
                return Err(policy(
                    "first profile requires an empty governance store and history",
                ));
            }
            Self::verify_issue_enrollment_with_chain(
                &swarm,
                &genesis_root_pk,
                issuer_key,
                &body["membership"],
                &lease,
                now,
                history.len() as u64,
                history,
            )?;
            let issuer = fallback_roster
                .iter()
                .find(|sn| sn.ed25519_pubkey_b64 == issuer_key)
                .ok_or_else(|| policy("unapproved profile issuer"))?;
            bootstrap = Some((
                issuer.cert_id.to_string(),
                issuer_key.to_owned(),
                history.to_vec(),
            ));
        }
        let mut roster: Vec<SwarmSupernodeCert> = match active_roster_opt {
            Some((epoch_num, _, ref roster_json)) if epoch_num > 0 => {
                serde_json::from_str(roster_json)
                    .map_err(|_| policy("invalid stored governance roster"))?
            }
            _ => fallback_roster.clone(),
        };
        if let Some((_, _, history)) = &bootstrap {
            let head = history
                .last()
                .ok_or_else(|| policy("missing profile history"))?;
            roster.retain(|sn| head.payload.active_supernode_cert_ids.contains(&sn.cert_id));
        }
        for sn in &roster {
            sn.validate(now)
                .map_err(|_| policy("invalid or expired active roster"))?;
        }
        let cert = enroll.certificate;
        cert.verify(&swarm, &roster, now)
            .map_err(|_| policy("invalid membership certificate"))?;
        signing_key(key, &cert.member_ed25519_pubkey_b64)?;
        if !roster
            .iter()
            .any(|s| s.cert_id == cert.cluster_anchor_cert_id)
            || lease.member_cert_id != cert.cert_id
            || lease.cluster_anchor_cert_id != cert.cluster_anchor_cert_id
            || lease.sponsor_cert_id != Some(cert.parent_id)
            || lease.issued_at > now
            || lease.expires_at <= now
            || !matches!(
                lease.verify(&swarm, &roster, now),
                Ok(LeaseValidity::Active)
            )
        {
            return Err(policy("lease is not valid for this membership"));
        }
        let id = cert.cert_id.to_string();
        let cluster = cert.cluster_anchor_cert_id.to_string();
        let parent = cert.parent_id.to_string();
        let issued = lease.issued_at.to_rfc3339();
        let expires = lease.expires_at.to_rfc3339();
        let stamp = now.to_rfc3339();
        let digest = blake3::hash(raw.as_bytes()).to_hex().to_string();
        let subnet = json!(verified_subnet(
            &swarm,
            &roster,
            &cert,
            lease.lease_id,
            &enroll.subnet_attestations
        )?)
        .to_string();
        let mut capabilities =
            json!({"can_invite":cert.can_invite, "subnet_attestations":enroll.subnet_attestations});
        let standing = json!(lease.standing_state);
        let mut outcome =
            json!({"dry_run":dry,"enrolled":!dry,"expires_at":expires,"standing":standing});
        let renewal = if let EnrollmentMode::Renewal(generation) = mode {
            if expected_epoch_num != Some(generation) {
                return Err(policy("governance changed before renewal"));
            }
            if cert.issued_at < g.not_before_utc {
                return Err(policy("renewal certificate predates genesis"));
            }
            let head = self.renewal_head(&swarm, generation, &roster, now).await?;
            let record =
                renewal::Renewal::verify(body, &lease, &cert, &roster, now, head.as_ref())?;
            capabilities["renewal"] = json!(record.binding);
            outcome["epoch_day"] = json!(lease.operational_epoch_day);
            outcome["epoch_rev"] = json!(lease.operational_epoch_rev);
            outcome["lease_id"] = json!(lease.lease_id);
            Some(record)
        } else {
            None
        };
        let capabilities = capabilities.to_string();
        self.call_conn(move |c|{
            let tx=c.transaction().map_err(db_err)?;
            let current_latest_epoch: Option<i64> = tx
                .query_row("SELECT MAX(epoch_num) FROM swarm_governance_epochs", [], |r| r.get(0))
                .map_err(db_err)?;
            if current_latest_epoch != expected_epoch_num {
                return Err(policy("governance epoch changed during lease verification"));
            }
            let current_root: Option<(i64, String)> =
                load_root_state_row(&tx)?.map(|rs| (rs.root_generation, rs.active_root_pk_b64));
            if current_root != expected_root_state {
                return Err(policy("root state changed during lease verification"));
            }
            if let Some((issuer_id, issuer_key, _)) = &bootstrap {
                // Include the same revocations checked by check_membership,
                // even if they arrived during the mailbox round trip.
                let blocked: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_identity)
                     OR EXISTS(SELECT 1 FROM swarm_standing_leases)
                     OR EXISTS(SELECT 1 FROM swarm_controls WHERE cryo<>0)
                     OR EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN (?1,?2,?3,?4))",
                    params![issuer_id, issuer_key, cert.member_ed25519_pubkey_b64, parent],
                    |row| row.get(0),
                ).map_err(db_err)?;
                if blocked {
                    return Err(policy("profile already enrolled, frozen or revoked"));
                }
            }
            let epoch0_sha: Option<String> = tx
                .query_row(
                    "SELECT checkpoint_sha256 FROM swarm_governance_epochs WHERE epoch_num=0",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(pinned_sha) = epoch0_sha {
                if pinned_sha != genesis_sha256 {
                    return Err(policy("enrollment genesis does not match pinned epoch 0"));
                }
            } else if renewal.is_some() {
                return Err(policy("renewal requires pinned genesis"));
            }
            if let Some(record) = renewal {
                if record.stage(&tx, &cert, &lease, &capabilities, &digest, dry)? {
                    // This exact grant and epoch already committed. Recovery
                    // may resume the Vault step without retiring a second lease.
                    return Ok(outcome);
                }
            }
            let invalid:bool=tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_identity WHERE swarm_id<>?1 OR member_id<>?2 OR node_pubkey_b64<>?3 OR cluster_supernode_id<>?4)
                OR EXISTS(SELECT 1 FROM swarm_standing_leases WHERE lease_id=?5 OR julianday(issued_at)>=julianday(?6))
                OR EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN (?2,?4,?5))",
                params![swarm,id,cert.member_ed25519_pubkey_b64,cluster,lease.lease_id.to_string(),issued],
                |r|r.get(0),
            ).map_err(db_err)?;
            if invalid{return Err(policy("stale, revoked, conflicting or replayed enrollment"));}
            if !dry{
                tx.execute("INSERT OR IGNORE INTO swarm_governance_epochs(epoch_num,checkpoint_sha256,root_pubkey_b64,min_protocol_version,supernode_roster_json,signed_blob,verified_at) VALUES(0,?1,?2,'1.0.0',?3,?4,?5)",
                    params![genesis_sha256,genesis_root_pk,json!(fallback_roster).to_string(),genesis,stamp]).map_err(db_err)?;
                if let Some((_, _, history)) = bootstrap {
                    let mut active = fallback_roster;
                    for env in history {
                        active.retain(|sn| env.payload.active_supernode_cert_ids.contains(&sn.cert_id));
                        insert_checkpoint(&tx, &env, &active, &stamp)?;
                    }
                }
                if lease.standing_state == monarr_swarm_crypto::certs::StandingState::Active {
                    crate::rewards::continuity::retire(
                        &tx, &swarm, &cert, &subnet, &lease.lease_id.to_string(), &stamp,
                    ).map_err(db_err)?;
                }
                tx.execute("INSERT INTO swarm_identity(singleton,swarm_id,member_id,node_pubkey_b64,role,sponsor_cert_id,tree_depth,cluster_supernode_id,min_protocol_version,updated_at) VALUES(1,?1,?2,?3,'member',?4,?5,?6,'1.0.0',?7)
                    ON CONFLICT(singleton) DO UPDATE SET sponsor_cert_id=excluded.sponsor_cert_id,tree_depth=excluded.tree_depth,updated_at=excluded.updated_at",
                    params![swarm,id,cert.member_ed25519_pubkey_b64,parent,cert.tree_depth,cluster,stamp]).map_err(db_err)?;
                tx.execute("UPDATE swarm_controls SET member_cert_json=?1,subnet_json=?2 WHERE singleton=1",params![json!(cert).to_string(),subnet]).map_err(db_err)?;
                tx.execute("INSERT INTO swarm_tree_edges(member_id,parent_id,cluster_supernode_id,tree_depth,cert_id,standing,updated_at) VALUES(?1,?2,?3,?4,?1,?5,?6)
                    ON CONFLICT(member_id) DO UPDATE SET parent_id=excluded.parent_id,cluster_supernode_id=excluded.cluster_supernode_id,tree_depth=excluded.tree_depth,standing=excluded.standing,updated_at=excluded.updated_at",
                    params![id,parent,cluster,cert.tree_depth,standing.as_str(),stamp]).map_err(db_err)?;
                tx.execute("UPDATE swarm_standing_leases SET revoked_at=?1 WHERE revoked_at IS NULL",[&stamp]).map_err(db_err)?;
                // Keep a fingerprint, never the raw bearer or a sealed PSK.
                tx.execute("INSERT INTO swarm_standing_leases(lease_id,member_id,standing,capabilities_json,witness_sigs_json,raw_token,issued_at,expires_at)
                    VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",params![lease.lease_id.to_string(),id,standing.as_str(),capabilities,json!(lease.witness_sigs).to_string(),digest,issued,expires]).map_err(db_err)?;
                tx.commit().map_err(db_err)?;
            }
            Ok(outcome)
        }).await
    }

    pub(super) async fn member(&self) -> Result<Option<Member>> {
        self.call_conn(|c|{
            let row=c.query_row("SELECT i.member_id,i.swarm_id,i.cluster_supernode_id,s.subnet_json,s.member_cert_json,
                (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1),
                l.lease_id,json_extract(l.capabilities_json,'$.subnet_attestations'),s.cryo
                FROM swarm_identity i JOIN swarm_controls s USING(singleton)
                LEFT JOIN swarm_standing_leases l ON l.member_id=i.member_id AND l.revoked_at IS NULL
                AND l.standing='ACTIVE' AND unixepoch(l.expires_at)>unixepoch() AND unixepoch(l.issued_at)<=unixepoch()
                AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas WHERE target_id IN(i.member_id,i.cluster_supernode_id,l.lease_id))",[],
                |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,r.get::<_,Option<String>>(6)?,r.get::<_,Option<String>>(7)?,r.get::<_,bool>(8)?))).optional().map_err(db_err)?;
            let Some((id,swarm,cluster,net,raw,roster,lease,proof,cryo))=row else{return Ok(None)};
            let cert:SwarmMemberCert=serde_json::from_str(&raw).map_err(|_|policy("invalid local certificate"))?;
            let roster:Vec<SwarmSupernodeCert>=serde_json::from_str(&roster).map_err(|_|policy("invalid roster"))?;
            let now=Utc::now();
            for sn in &roster{sn.validate(now).map_err(|_|policy("roster needs renewal"))?;}
            let subnet=serde_json::from_str(&net).map_err(|_|policy("missing subnet"))?;
            let (lease_id_opt, active) = if let (Some(lease), Some(proof)) = (lease, proof) {
                let lease_id = Uuid::parse_str(&lease).map_err(|_|policy("invalid local lease ID"))?;
                let attestations: Vec<_> = serde_json::from_str(&proof).map_err(|_|policy("invalid stored subnet proof"))?;
                let ok = cert.cert_id.to_string()==id && cert.cluster_anchor_cert_id.to_string()==cluster
                    && cert.verify(&swarm,&roster,now).is_ok()
                    && verified_subnet(&swarm,&roster,&cert,lease_id,&attestations)? == subnet;
                (Some(lease_id), ok)
            } else {
                (None, false)
            };
            Ok(Some(Member{id,swarm,cluster,cert,subnet,lease_id:lease_id_opt,cert_json:raw,subnet_json:net,roster,active,cryo}))
        }).await
    }

    pub(super) async fn invite(
        &self,
        m: Member,
        body: &Value,
        key: SwarmSigningKey,
        now: DateTime<Utc>,
        dry: bool,
    ) -> Result<Value> {
        if !m.cert.can_invite
            || m.cert.tree_depth >= 4
            || body.get("max_uses").is_some_and(|v| v.as_u64() != Some(1))
        {
            return Err(policy("single-use invite permission required"));
        }
        let token = SwarmInviteToken {
            slot_ticket: Uuid::new_v4(),
            inviter_cert_id: m.cert.cert_id,
            inviter_tree_depth: m.cert.tree_depth,
            cluster_anchor_cert_id: m.cert.cluster_anchor_cert_id,
            issued_at: now,
            expires_at: (now + Duration::hours(72)).min(m.cert.expires_at),
        };
        let envelope = SigEnvelope::sign(&key, DOMAIN_INVITE_TOKEN, &m.swarm, token)
            .map_err(|_| policy("invite signing failed"))?;
        let lineage = json!(m.cert.lineage_path).to_string();
        self.call_conn(move |c|{
            let frozen:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM swarm_invite_freezes WHERE expires_at>?1 AND (target=?2 OR target IN (SELECT value FROM json_each(?3)))) OR (SELECT count(*) FROM swarm_invites WHERE member_id=?2)>=?4",params![now.timestamp(),m.id,lineage,m.cert.invite_quota],|r|r.get(0)).map_err(db_err)?;
            if frozen{return Err(policy("invites frozen or quota exhausted"));}
            if dry{return Ok(json!({"dry_run":true,"max_uses":1,"expires_at":envelope.payload.expires_at}));}
            c.execute("INSERT INTO swarm_invites VALUES(?1,?2,?3)",params![envelope.payload.slot_ticket.to_string(),m.id,envelope.payload.expires_at.timestamp()]).map_err(db_err)?;
            Ok(json!({"dry_run":false,"invite":envelope}))
        }).await
    }
}

impl SwarmDb {
    pub(super) async fn governance(
        &self,
        action: &str,
        body: &Value,
        m: Member,
        now: DateTime<Utc>,
        dry: bool,
    ) -> Result<Value> {
        let target = required(body, "member_id")?.to_owned();
        if action == "adopt" {
            let cert: SwarmAdoptionCert = serde_json::from_value(body["certificate"].clone())
                .map_err(|_| policy("witness-signed adoption certificate required"))?;
            cert.verify(&m.swarm, &m.roster, now)
                .map_err(|_| policy("invalid adoption certificate"))?;
            let parent = cert.new_supernode_cert_id.to_string();
            if target != m.id
                || m.cert.cert_id != cert.adopted_member_cert_id
                || cert.adopted_member_pubkey_b64 != m.cert.member_ed25519_pubkey_b64
                || body["new_parent_id"].as_str().is_some_and(|p| p != parent)
                || cert.issued_at > now
                || cert.issued_at < m.cert.issued_at
                || !m.active
                || parent == m.cluster
            {
                return Err(policy(
                    "adoption requires a current certificate for the local active leaf",
                ));
            }
            return self.call_conn(move |c|{
                let tx=c.transaction().map_err(db_err)?;
                let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM swarm_tree_edges e WHERE e.member_id=?1 AND e.cluster_supernode_id=?2 AND (e.adopted_at IS NULL OR julianday(e.adopted_at)<julianday(?3)) AND NOT EXISTS(SELECT 1 FROM swarm_tree_edges child WHERE child.parent_id=?1))",params![target,m.cluster,cert.issued_at.to_rfc3339()],|r|r.get(0)).map_err(db_err)?;
                if !valid{return Err(policy("adoption requires a leaf and a newer attestation"));}
                if !dry{
                    tx.execute("UPDATE swarm_tree_edges SET parent_id=?2,cluster_supernode_id=?2,tree_depth=1,adopted_at=?3,bv_exclusion_until=?4,updated_at=?3 WHERE member_id=?1",params![target,parent,now.to_rfc3339(),(now+Duration::days(90)).to_rfc3339()]).map_err(db_err)?;
                    tx.execute("UPDATE swarm_identity SET sponsor_cert_id=?1,cluster_supernode_id=?1,tree_depth=1,updated_at=?2",params![parent,now.to_rfc3339()]).map_err(db_err)?;
                    tx.execute("UPDATE swarm_standing_leases SET revoked_at=?1 WHERE revoked_at IS NULL",[now.to_rfc3339()]).map_err(db_err)?;
                    tx.commit().map_err(db_err)?;
                }
                Ok(json!({"dry_run":dry,"new_parent_id":parent,"requires_lease_renewal":true}))
            }).await;
        }
        let env: SigEnvelope<SubtreeFreezeOrder> = serde_json::from_value(body["order"].clone())
            .map_err(|_| policy("signed invites-only freeze order required"))?;
        self.call_conn(move |c|{
            let tx=c.transaction().map_err(db_err)?;
            let (cert_id,anchor):(String,String)=tx.query_row("SELECT cert_id,cluster_supernode_id FROM swarm_tree_edges WHERE member_id=?1",[target],|r| Ok((r.get(0)?,r.get(1)?))).map_err(db_err)?;
            let order=&env.payload;
            if order.target_cert_id.to_string()!=cert_id||order.issued_at>now||order.expires_at<=now{return Err(policy("invalid target or freeze window"));}
            let id=order.order_id.to_string();
            let used:usize=tx.query_row("SELECT count(*) FROM swarm_invite_freezes WHERE signer=?1 AND issued_at>=?2 AND order_id<>?3",params![anchor,now.timestamp()-30*86400,id],|r|r.get(0)).map_err(db_err)?;
            order.verify(&env,&m.swarm,anchor.parse().map_err(|_|policy("invalid anchor"))?,&m.roster,used,now).map_err(|_|policy("freeze order rejected"))?;
            let old:Option<(bool,i64,i64,String,String)>=tx.query_row("SELECT renewed,issued_at,expires_at,signer,target FROM swarm_invite_freezes WHERE order_id=?1",[&id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional().map_err(db_err)?;
            match old {
                None if !order.renewed_by_witnesses=>{},
                Some((false,start,end,s,t)) if order.renewed_by_witnesses && start==order.issued_at.timestamp() && end>now.timestamp() && end<order.expires_at.timestamp() && s==anchor && t==cert_id=>{},
                _=>return Err(policy("duplicate or invalid freeze renewal")),
            }
            if !dry {
                tx.execute("INSERT INTO swarm_invite_freezes(order_id,signer,target,issued_at,expires_at,renewed) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(order_id) DO UPDATE SET expires_at=excluded.expires_at,renewed=1",params![id,anchor,cert_id,order.issued_at.timestamp(),order.expires_at.timestamp(),order.renewed_by_witnesses]).map_err(db_err)?;
                tx.commit().map_err(db_err)?;
            }
            Ok(json!({"dry_run":dry,"invites_only":true,"expires_at":order.expires_at}))
        }).await
    }
}
