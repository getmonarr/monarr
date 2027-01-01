//! Synthetic, offline proof authorities for service tests only.
use chrono::Utc;
use monarr_metainfo::merkle::{compute_single_piece_file_merkle_root, MERKLE_BLOCK_SIZE};
use monarr_swarm::pos::Bep52MerkleTree;
use monarr_swarm::rewards::*;
use monarr_swarm_crypto::SwarmSigningKey;
use monarr_swarm_econ::mint::MIB;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub struct Fixture {
    pub member: Member,
    pub policy: Policy,
    pub grant: Grant,
    pub issuer: SwarmSigningKey,
    pub authority: SwarmSigningKey,
    pub witnesses: [SwarmSigningKey; 2],
    pub samples: Vec<Sample>,
}

impl Fixture {
    pub fn new(issuer: SwarmSigningKey, member: Member, mut ops: Vec<SwarmSigningKey>) -> Self {
        let authority = ops.pop().unwrap();
        let witnesses = [ops.pop().unwrap(), ops.pop().unwrap()];
        let now = Utc::now().timestamp();
        // Always choose a finished hour within a single UTC day.
        let start = now.div_euclid(3600) * 3600 - 3600;
        let terms = PolicyTerms {
            swarm_id: member.swarm_id.clone(),
            issuer_key: issuer.public_key_b64(),
            authority_key: authority.public_key_b64(),
            witness_keys: witnesses.iter().map(|k| k.public_key_b64()).collect(),
            valid_from: start - 60,
            expires_at: now + 86400,
            posting_allowed: true,
            require_coverage: false,
            member_daily_mbp: 5000,
            subnet_daily_mbp: 9000,
            swarm_daily_mbp: 10000,
        };
        let policy = Policy {
            signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        };
        let data: Vec<u8> = (0..(5 * MIB)).map(|i| (i % 251) as u8).collect();
        let root = compute_single_piece_file_merkle_root(&data);
        let tree = Bep52MerkleTree::from_bytes(&data, MERKLE_BLOCK_SIZE).unwrap();
        let grant = Grant {
            reservation_id: Uuid::new_v4().simple().to_string(),
            policy_digest: policy.terms.commitment().unwrap(),
            swarm_id: member.swarm_id.clone(),
            member_id: member.member_id.clone(),
            member_key: member.member_key.clone(),
            edition_id: "09".repeat(32),
            generation: "02".repeat(32),
            info_hash_v1: "65".repeat(20),
            pieces_root: hex::encode(root),
            size_bytes: data.len() as u64,
            piece_bytes: MERKLE_BLOCK_SIZE,
            pack: None,
            audio_or_ebook: true,
            bonus_limit_mbp: None,
            coverage_v1: None,
            verified_at_acceptance: 4,
            subnet_tag: prefix_commitment(
                &member.swarm_id,
                &monarr_swarm_econ::SubnetPrefix::v4(8, 8, 8),
            )
            .unwrap(),
            accepted_at: start - 30,
            qualified_at: start,
            term_end: start + 24 * 3600,
        };
        let samples = [0, 5, 21, 89, 127, 202, 256, 319]
            .into_iter()
            .map(|piece| {
                let proof = tree.proof(&data, piece).unwrap();
                Sample {
                    piece,
                    leaf: hex::encode(Sha256::digest(&proof.data)),
                    siblings: proof.merkle_proof.iter().map(hex::encode).collect(),
                }
            })
            .collect();
        Self {
            member,
            policy,
            grant,
            issuer,
            authority,
            witnesses,
            samples,
        }
    }

    pub fn check(&self, witness: usize, at: i64) -> Check {
        let signer = &self.witnesses[witness];
        let mut o = Observation {
            challenge_id: Uuid::new_v4().to_string(),
            witness_key: signer.public_key_b64(),
            at,
            wake_ms: 100,
            burst_ms: 115,
            deadline_ms: 800,
            samples: self.samples.clone(),
            pos_signature: String::new(),
        };
        o.pos_signature = signer.sign_b64(&o.pos_signing_bytes(&self.grant).unwrap());
        Check {
            signature: signer.sign_b64(&o.signing_bytes(&self.grant, &self.member).unwrap()),
            observation: o,
        }
    }

    pub fn claim(&self, from: i64, to: i64, used: i64) -> Claim {
        let start = self.grant.qualified_at;
        let now = Utc::now().timestamp();
        let award = Award {
            lease_id: self.member.lease_id.clone(),
            profile_id: self.member.profile_id.clone(),
            prior_service_seconds: from,
            authorized_mbp: to * 38 / 3600 - from * 38 / 3600,
            id: Uuid::new_v4().simple().to_string(),
            grant: self.grant.clone(),
            opening: self.check(0, start + from),
            closing: self.check(1, start + to),
            approved_at: now,
            valid_until: now + 600,
            continuously_authorized: true,
            reviewed_full_edition: true,
            service_confirmed: true,
            member_used_mbp: used,
            subnet_used_mbp: used,
            swarm_used_mbp: used,
        };
        Claim {
            signature: self.authority.sign_b64(&award.signing_bytes().unwrap()),
            award,
        }
    }
}
