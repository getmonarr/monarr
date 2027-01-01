//! An explicit measurement by an independently authorized witness.
//! Only hashes and signatures leave this API. A measurement is never a payment.
mod responder;
pub(super) mod timing;
use super::*;
use crate::{
    pos::{POS_BURST_BLOCK_COUNT, POS_BURST_CLAMP_MAX_MS, POS_BURST_CLAMP_MIN_MS},
    rewards::{Check, Grant, Member, Observation, Policy, Sample},
};
use monarr_bt::swarm_noise::{PeerStandingAccess, VerifiedSwarmPeer};
use monarr_swarm_crypto::{decode_ed25519_pubkey_b64, SigEnvelope};

pub const DOMAIN_RESCUE_PROBE: &str = "monarr.mycelium.rescue-probe.v1";

/// The operator supplies a separately trusted member/issuer mapping, signed
/// policy and issuer approval. Never construct the pins from the peer's reply.
pub struct RescueProbe<'a> {
    pub member: &'a Member,
    pub policy: &'a Policy,
    pub approval: &'a SigEnvelope<Grant>,
    pub deadline_ms: u64,
}

pub(super) enum ResultKind {
    Journaled(PosChallengeOutcome),
    Observed(Check),
}

fn held() -> MonarrError {
    MonarrError::Policy("rescue witness check held".into())
}

impl RescueProbe<'_> {
    /// Verify the issuer's approval, policy, target and exact file selection.
    /// A responder still verifies both participants and the signed job.
    pub fn validate_metainfo(&self, meta: &TorrentMetainfo) -> Result<()> {
        self.validate(meta).map(|_| ())
    }

    fn validate(&self, meta: &TorrentMetainfo) -> Result<layout::Span> {
        let now = Utc::now();
        let m = self.member;
        let g = &self.approval.payload;
        let p = &self.policy.terms;
        self.policy
            .verify(m, false, now.timestamp())
            .map_err(|_| held())?;
        let pk = decode_ed25519_pubkey_b64(&m.issuer_key).map_err(|_| held())?;
        self.approval.to_bounded_json().map_err(|_| held())?;
        self.approval
            .verify(&pk, DOMAIN_RESCUE_PROBE, &m.swarm_id)
            .map_err(|_| held())?;
        g.validate_coverage().map_err(|_| held())?;
        let layout = layout::Layout::new(meta)?;
        let span = match g.pack {
            None if meta.files.len() == 1 => layout.spans[0],
            Some(pack)
                if layout.spans.len() >= 2
                    && pack.file_count as usize == layout.spans.len()
                    && pack.total_bytes == layout.content_bytes =>
            {
                // A grouped pack commits even the episodes outside this
                // challenge. Only real files occupy slots in the coverage.
                if let Some(coverage) = &g.coverage_v1 {
                    if coverage.files.len() != layout.spans.len()
                        || coverage.files.iter().zip(&layout.spans).any(|(row, span)| {
                            let file = &meta.files[span.entry];
                            file.length != row.size_bytes
                                || file.pieces_root.map(hex::encode).as_deref()
                                    != Some(row.pieces_root.as_str())
                        })
                    {
                        return Err(held());
                    }
                }
                let span = *layout
                    .spans
                    .get(pack.file_index as usize)
                    .ok_or_else(held)?;
                if pack.first_piece != span.first {
                    return Err(held());
                }
                span
            }
            _ => return Err(held()),
        };
        let file = &meta.files[span.entry];
        if !(POS_BURST_CLAMP_MIN_MS..=POS_BURST_CLAMP_MAX_MS).contains(&self.deadline_ms)
            || (span.end - span.first) < POS_BURST_BLOCK_COUNT as u32
            || !Uuid::parse_str(&m.member_id).is_ok_and(|id| id.to_string() == m.member_id)
            || !Uuid::parse_str(&m.lease_id).is_ok_and(|id| id.to_string() == m.lease_id)
            || g.swarm_id != m.swarm_id
            || g.member_id != m.member_id
            || g.member_key != m.member_key
            || (p.require_coverage && g.coverage_v1.is_none())
            || g.policy_digest != p.commitment().map_err(|_| held())?
            || g.accepted_at < p.valid_from
            || g.qualified_at < g.accepted_at
            || g.term_end <= g.qualified_at
            || now.timestamp() < g.qualified_at
            || now.timestamp() > g.term_end
            || g.term_end > p.expires_at
            || g.verified_at_acceptance >= 5
            || file.is_padding
            || file.length != g.size_bytes
            || file.pieces_root.map(hex::encode).as_deref() != Some(&g.pieces_root)
            || meta.info_hash_v1_hex != g.info_hash_v1
            || meta.info_hash_v2_hex.as_deref() != Some(&g.generation)
            || meta.piece_length != u64::from(g.piece_bytes)
            || meta.pieces_v1.len() > u32::MAX as usize
        {
            return Err(held());
        }
        Ok(span)
    }

    pub(super) fn attest(
        &self,
        row: PosChallengeOutcome,
        pieces: &[u32],
        proofs: &[PosBlockProof],
        signer: &SwarmSigningKey,
        at: i64,
    ) -> Result<ResultKind> {
        let now = Utc::now().timestamp();
        let g = &self.approval.payload;
        self.policy
            .verify(self.member, false, now)
            .map_err(|_| held())?;
        if now < at
            || now.div_euclid(86_400) != at.div_euclid(86_400)
            || at < g.qualified_at
            || now > g.term_end
            || row.outcome != "pass"
            || row.seeder_id != g.member_id
            || row.info_hash_v1 != g.info_hash_v1
            || proofs.len() != POS_BURST_BLOCK_COUNT
        {
            return Err(held());
        }
        let observation = Observation {
            challenge_id: row.challenge_id,
            witness_key: signer.public_key_b64(),
            at,
            wake_ms: row.wake_ms,
            burst_ms: row.burst_ms,
            deadline_ms: row.deadline_ms,
            samples: pieces
                .iter()
                .zip(proofs)
                .map(|(&piece, proof)| Sample {
                    piece,
                    leaf: hex::encode(Sha256::digest(&proof.data)),
                    siblings: proof.merkle_proof.iter().map(hex::encode).collect(),
                })
                .collect(),
            pos_signature: row.witness_sig_b64,
        };
        let check = Check {
            signature: signer.sign_b64(
                &observation
                    .signing_bytes(g, self.member)
                    .map_err(|_| held())?,
            ),
            observation,
        };
        // This also rejects a transport epoch on the wrong side of UTC midnight.
        check
            .verify(&self.policy.terms, g, self.member)
            .map_err(|_| held())?;
        Ok(ResultKind::Observed(check))
    }
}

impl SwarmPeerTransport {
    /// Answer one approved observer on a caller-accepted connection. The
    /// operator must pin the issuer, governance, profile, budget authority
    /// and advertised endpoint independently, and claim the job once. The
    /// callback rechecks that authorization before releasing either reply.
    /// This never enters the general peer dispatcher.
    pub async fn answer_rescue_service<F: std::future::Future<Output = bool> + Send>(
        &self,
        tcp: TcpStream,
        metainfo: &[u8],
        job: &crate::rewards::assignment::Job,
        authorized: impl Fn() -> F + Send + Sync,
    ) -> Result<()> {
        Box::pin(responder::answer(self, tcp, metainfo, job, &authorized))
            .await
            .map_err(|_| held())
    }

    /// Validate the local credentials, peer key pin, signed policy, approval and
    /// file selection without opening a socket or touching the journal. This
    /// uses the in-memory revocation snapshot. Only the live handshake can
    /// establish the seeder's current standing, lease, anchor and sponsor.
    pub fn validate_rescue_observation(
        &self,
        metainfo: &[u8],
        probe: &RescueProbe<'_>,
        witness: &SwarmSigningKey,
    ) -> Result<()> {
        self.prepare_rescue_observation(metainfo, probe, witness)
            .map(|_| ())
    }

    fn prepare_rescue_observation(
        &self,
        metainfo: &[u8],
        probe: &RescueProbe<'_>,
        witness: &SwarmSigningKey,
    ) -> Result<(TorrentMetainfo, layout::Span)> {
        let meta = validate_swarm_metainfo(metainfo, &self.bt_cfg).map_err(|_| held())?;
        let span = probe.validate(&meta)?;
        self.for_witness()?
            .check_probe_roles(probe, witness, None)?;
        Ok((meta, span))
    }

    /// Measure one approved boundary with a fresh, random eight-piece challenge.
    /// The caller controls scheduling, peer address authorization and private
    /// delivery to the reviewer. No request record or wallet entry is written.
    pub async fn observe_rescue_service(
        &self,
        peer: SocketAddr,
        metainfo: &[u8],
        probe: RescueProbe<'_>,
        witness: &SwarmSigningKey,
    ) -> Result<Check> {
        let (meta, span) = self.prepare_rescue_observation(metainfo, &probe, witness)?;
        let selected = rand::seq::index::sample_array::<_, POS_BURST_BLOCK_COUNT>(
            &mut rand::rng(),
            (span.end - span.first) as usize,
        )
        .ok_or_else(held)?;
        // Keep the signed transcript in torrent coordinates. The v2 proof
        // itself uses the selected episode's block numbers.
        let indices = selected
            .into_iter()
            .map(|n| span.first + n as u32)
            .collect();
        let ResultKind::Observed(check) = Box::pin(self.challenge(
            peer,
            &meta,
            indices,
            probe.deadline_ms,
            witness,
            Some(&probe),
        ))
        .await?
        else {
            return Err(held());
        };
        Ok(check)
    }
}

impl membership::Credentials {
    pub(super) fn check_probe_peer(
        &self,
        probe: &RescueProbe<'_>,
        peer: &VerifiedSwarmPeer,
        witness: &SwarmSigningKey,
    ) -> Result<()> {
        let m = probe.member;
        if peer.standing != PeerStandingAccess::Full
            || peer.lease_expires_at <= Utc::now()
            || peer.used_prev_psk
            || peer.lease_id != m.lease_id
            || peer.member_id != m.member_id
            || peer.cluster_anchor_cert_id == self.identity.member_id
            || peer.sponsor_cert_id.as_ref() == Some(&self.identity.member_id)
            || peer.node_pubkey != decode_ed25519_pubkey_b64(&m.member_key).map_err(|_| held())?
            || !self
                .identity
                .witness_roster
                .iter()
                .any(|sn| sn.cert_id.to_string() == peer.cluster_anchor_cert_id)
        {
            return Err(held());
        }
        self.check_probe_roles(probe, witness, Some(peer))
    }

    pub(super) fn check_probe_roles(
        &self,
        probe: &RescueProbe<'_>,
        witness: &SwarmSigningKey,
        peer: Option<&VerifiedSwarmPeer>,
    ) -> Result<()> {
        let m = probe.member;
        let p = &probe.policy.terms;
        let local = self.identity.local_signer.public_key_b64();
        let now = Utc::now();
        if self.identity.swarm_id_hex() != m.swarm_id
            || !self.independent_witness(&m.member_id, &m.lease_id)
            || local == m.member_key
            || local == m.profile_id
            || !p.witness_keys.contains(&witness.public_key_b64())
            || now.timestamp() < probe.approval.payload.qualified_at
            || now.timestamp() > probe.approval.payload.term_end
            || now.timestamp() >= p.expires_at
            || self.trust.expected_node_pubkey(&m.member_id)
                != Some(decode_ed25519_pubkey_b64(&m.member_key).map_err(|_| held())?)
            || self.trust.check_revocation(
                &m.member_id,
                &m.lease_id,
                peer.map_or(0, |p| p.revocation_delta_seq),
            ) != PeerRevocationState::NotRevoked
        {
            return Err(held());
        }
        self.check_reward_roles(
            probe,
            &self.identity.member_id,
            &local,
            peer.map(|p| {
                (
                    p.cluster_anchor_cert_id.as_str(),
                    p.sponsor_cert_id.as_deref(),
                )
            }),
        )
    }

    fn check_reward_roles(
        &self,
        probe: &RescueProbe<'_>,
        observer_id: &str,
        observer_key: &str,
        target_lineage: Option<(&str, Option<&str>)>,
    ) -> Result<()> {
        let m = probe.member;
        let p = &probe.policy.terms;
        let now = Utc::now();
        let revoked = self.trust.revoked_ids.read().map_err(|_| held())?;
        let grant = &probe.approval.payload;
        if [
            &m.member_key,
            &m.profile_id,
            &grant.info_hash_v1,
            &grant.generation,
            &grant.edition_id,
        ]
        .iter()
        .any(|k| revoked.contains(&k.to_ascii_lowercase()))
            || grant
                .coverage_v1
                .as_ref()
                .is_some_and(|coverage| revoked.contains(&coverage.budget_id))
            || revoked.contains(&observer_key.to_ascii_lowercase())
            || target_lineage.is_some_and(|(anchor, sponsor)| {
                revoked.contains(anchor) || sponsor.is_some_and(|id| revoked.contains(id))
            })
        {
            return Err(held());
        }
        for key in [&p.issuer_key, &p.authority_key]
            .into_iter()
            .chain(&p.witness_keys)
        {
            let sn = self
                .identity
                .witness_roster
                .iter()
                .find(|sn| &sn.ed25519_pubkey_b64 == key)
                .ok_or_else(held)?;
            let id = sn.cert_id.to_string();
            if key == observer_key
                || id == m.member_id
                || id == observer_id
                || sn.issued_at.timestamp() > grant.accepted_at
                || sn.expires_at <= now
                || revoked.contains(&id)
                || revoked.contains(&key.to_ascii_lowercase())
                || target_lineage
                    .is_some_and(|(anchor, sponsor)| id == anchor || sponsor == Some(id.as_str()))
            {
                return Err(held());
            }
        }
        Ok(())
    }
}
