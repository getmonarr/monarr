use super::*;
use crate::pos::{Bep52MerkleTree, POS_BURST_BLOCK_COUNT};
use crate::rewards::{Observation, PolicyTerms, Sample};
use monarr_metainfo::merkle::{compute_single_piece_file_merkle_root, MERKLE_BLOCK_SIZE};
use uuid::Uuid;

const NOW: i64 = 1_800_000_000;

fn uuid() -> String {
    Uuid::new_v4().to_string()
}

fn signer() -> SwarmSigningKey {
    SwarmSigningKey::generate().unwrap()
}

struct Fixture {
    issuer: SwarmSigningKey,
    witness: SwarmSigningKey,
    assignment: Assignment,
    samples: Vec<Sample>,
}

impl Fixture {
    fn new() -> Self {
        Self::at(NOW)
    }

    fn at(now: i64) -> Self {
        let issuer = signer();
        let witness = signer();
        let target = Member {
            swarm_id: "03".repeat(32),
            issuer_key: issuer.public_key_b64(),
            member_id: uuid(),
            member_key: signer().public_key_b64(),
            profile_id: signer().public_key_b64(),
            lease_id: uuid(),
        };
        let terms = PolicyTerms {
            swarm_id: target.swarm_id.clone(),
            issuer_key: target.issuer_key.clone(),
            authority_key: signer().public_key_b64(),
            witness_keys: vec![witness.public_key_b64(), signer().public_key_b64()],
            valid_from: now - 600,
            expires_at: now + 7200,
            posting_allowed: true,
            require_coverage: false,
            member_daily_mbp: 5000,
            subnet_daily_mbp: 9000,
            swarm_daily_mbp: 10000,
        };
        let mut data = vec![0u8; MERKLE_BLOCK_SIZE as usize * POS_BURST_BLOCK_COUNT];
        for (i, block) in data.chunks_mut(MERKLE_BLOCK_SIZE as usize).enumerate() {
            block.fill(i as u8);
        }
        let tree = Bep52MerkleTree::from_bytes(&data, MERKLE_BLOCK_SIZE).unwrap();
        let samples = (0..POS_BURST_BLOCK_COUNT as u32)
            .map(|piece| {
                let proof = tree.proof(&data, piece).unwrap();
                Sample {
                    piece,
                    leaf: hex::encode(Sha256::digest(proof.data)),
                    siblings: proof.merkle_proof.iter().map(hex::encode).collect(),
                }
            })
            .collect();
        let grant = Grant {
            reservation_id: "01".repeat(16),
            policy_digest: terms.commitment().unwrap(),
            swarm_id: target.swarm_id.clone(),
            member_id: target.member_id.clone(),
            member_key: target.member_key.clone(),
            edition_id: "02".repeat(32),
            generation: "05".repeat(32),
            info_hash_v1: "06".repeat(20),
            pieces_root: hex::encode(compute_single_piece_file_merkle_root(&data)),
            size_bytes: data.len() as u64,
            piece_bytes: MERKLE_BLOCK_SIZE,
            pack: None,
            bonus_limit_mbp: None,
            coverage_v1: None,
            audio_or_ebook: true,
            verified_at_acceptance: 1,
            subnet_tag: "07".repeat(32),
            accepted_at: now - 120,
            qualified_at: now - 60,
            term_end: now + 3600,
        };
        let assignment = Assignment {
            id: "ac".repeat(16),
            issued_at: now,
            expires_at: now + MAX_LIFETIME,
            endpoint: "127.0.0.1:1234".parse().unwrap(),
            observer_id: uuid(),
            observer_lease_id: uuid(),
            observer_key: signer().public_key_b64(),
            witness_key: witness.public_key_b64(),
            governance_digest: "08".repeat(32),
            revocation_delta_seq: 2,
            manifest_sha256: None,
            metainfo_sha256: "09".repeat(32),
            deadline_ms: 800,
            policy: Policy {
                signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
                terms,
            },
            approval: SigEnvelope::sign(&issuer, DOMAIN_RESCUE_PROBE, &target.swarm_id, grant)
                .unwrap(),
            target,
        };
        Self {
            issuer,
            witness,
            assignment,
            samples,
        }
    }

    fn job(&self) -> Job {
        self.assignment.clone().issue(&self.issuer, NOW).unwrap()
    }

    // Re-sign the outer instruction to exercise semantic checks independently
    // of signature tampering.
    fn reject(&self, edit: impl FnOnce(&mut Assignment)) {
        let mut a = self.assignment.clone();
        edit(&mut a);
        assert!(a.issue(&self.issuer, NOW).is_err());
    }

    fn check(&self, at: i64) -> Check {
        let a = &self.assignment;
        let g = &a.approval.payload;
        let mut observation = Observation {
            challenge_id: uuid(),
            witness_key: a.witness_key.clone(),
            at,
            wake_ms: 50,
            burst_ms: 100,
            deadline_ms: a.deadline_ms,
            samples: self.samples.clone(),
            pos_signature: String::new(),
        };
        observation.pos_signature = self
            .witness
            .sign_b64(&observation.pos_signing_bytes(g).unwrap());
        Check {
            signature: self
                .witness
                .sign_b64(&observation.signing_bytes(g, &a.target).unwrap()),
            observation,
        }
    }
}

#[test]
fn grouped_assignments_require_a_manifest_and_match_every_real_episode() {
    use crate::rewards::{CoverageFile, EditionCoverage, PackSelection};
    use monarr_maker::build_swarm_torrent;

    let now = chrono::Utc::now().timestamp();
    let f = Fixture::at(now);
    let swarm = &f.assignment.target.swarm_id;
    let dir = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for n in 1..=3u8 {
        let data = vec![n; 2 * 1024 * 1024 + 53];
        ids.push(hex::encode(Sha256::digest(&data)));
        std::fs::write(dir.path().join(format!("{n}.m4a")), data).unwrap();
    }
    let build = |path| build_swarm_torrent(path, &swarm[..16], "Monarr-Swarm/1.0".into()).unwrap();
    let pack = build(dir.path().to_owned());
    let meta = &pack.metainfo;
    let files: Vec<_> = meta
        .files
        .iter()
        .filter(|file| !file.is_padding)
        .zip(ids)
        .map(|(file, edition_id)| CoverageFile {
            edition_id,
            pieces_root: hex::encode(file.pieces_root.unwrap()),
            size_bytes: file.length,
        })
        .collect();
    assert_eq!(files.len(), 3);
    assert!(meta.files.iter().any(|file| file.is_padding));
    let mut g = f.assignment.approval.payload.clone();
    g.info_hash_v1 = meta.info_hash_v1_hex.clone();
    g.generation = meta.info_hash_v2_hex.clone().unwrap();
    g.edition_id = files[1].edition_id.clone();
    g.size_bytes = files[1].size_bytes;
    g.pieces_root = files[1].pieces_root.clone();
    g.piece_bytes = meta.piece_length.try_into().unwrap();
    g.pack = Some(PackSelection {
        file_index: 1,
        file_count: 3,
        first_piece: files[0].size_bytes.div_ceil(meta.piece_length) as u32,
        total_bytes: files.iter().map(|file| file.size_bytes).sum(),
    });
    g.coverage_v1 = Some(EditionCoverage {
        budget_id: "ab".repeat(32),
        files,
    });

    // Sign the grant as well as the job so rejection exercises the mapping.
    let issue = |grant: Grant, bytes: &[u8], manifest: bool| {
        let mut a = f.assignment.clone();
        a.metainfo_sha256 = hex::encode(Sha256::digest(bytes));
        a.manifest_sha256 = manifest.then(|| "bb".repeat(32));
        a.approval = SigEnvelope::sign(&f.issuer, DOMAIN_RESCUE_PROBE, swarm, grant).unwrap();
        a.issue(&f.issuer, now)
    };
    let job = issue(g.clone(), &pack.bytes, true).unwrap();
    job.payload.probe().validate_metainfo(meta).unwrap();
    assert!(issue(g.clone(), &pack.bytes, false).is_err());
    let mut duplicate = g.clone();
    duplicate.coverage_v1.as_mut().unwrap().files[2].edition_id = g.edition_id.clone();
    let mut direct = job.payload.clone();
    direct.approval =
        SigEnvelope::sign(&f.issuer, DOMAIN_RESCUE_PROBE, swarm, duplicate.clone()).unwrap();
    assert!(direct.probe().validate_metainfo(meta).is_err());
    assert!(issue(duplicate, &pack.bytes, true).is_err());

    // Keep the selected span, total and piece offsets unchanged. Each
    // substituted mapping is internally valid but disagrees with the pack.
    for variant in 0..3 {
        let mut changed = g.clone();
        let rows = &mut changed.coverage_v1.as_mut().unwrap().files;
        match variant {
            0 => rows[2].pieces_root = "cc".repeat(32),
            1 => rows.swap(0, 2),
            _ => {
                rows[0].size_bytes += 1;
                rows[2].size_bytes -= 1;
            }
        }
        let job = issue(changed, &pack.bytes, true).unwrap();
        assert!(job.payload.probe().validate_metainfo(meta).is_err());
    }

    // The same file can also be measured via a standalone release.
    let single = build(dir.path().join("2.m4a"));
    g.pack = None;
    g.info_hash_v1 = single.metainfo.info_hash_v1_hex.clone();
    g.generation = single.metainfo.info_hash_v2_hex.clone().unwrap();
    g.piece_bytes = single.metainfo.piece_length.try_into().unwrap();
    let job = issue(g.clone(), &single.bytes, true).unwrap();
    job.payload
        .probe()
        .validate_metainfo(&single.metainfo)
        .unwrap();
    assert!(issue(g, &single.bytes, false).is_err());
}

#[test]
fn issuer_and_swarm_pins_cover_the_entire_signed_job() {
    let f = Fixture::new();
    let job = f.job();
    let m = &f.assignment.target;
    let verify = |j: &Job| verify_job(j, &m.swarm_id, &m.issuer_key, NOW);
    let wire = job.to_bounded_json().unwrap();
    let digest = verify(&job).unwrap();
    assert_eq!(digest, hex::encode(Sha256::digest(&wire)));
    assert_eq!(
        verify(&Job::from_bounded_json(&wire).unwrap()).unwrap(),
        digest
    );
    assert!(verify_job(&job, &"04".repeat(32), &m.issuer_key, NOW).is_err());
    assert!(verify_job(&job, &m.swarm_id, &f.witness.public_key_b64(), NOW).is_err());
    assert!(f.assignment.clone().issue(&f.witness, NOW).is_err());
    let mut tampered = job.clone();
    tampered.payload.endpoint.set_port(5678);
    assert!(verify(&tampered).is_err());
    // Same ID and grant but different endpoint is a journal conflict, even
    // with an authentic replacement signature.
    let replacement = tampered.payload.issue(&f.issuer, NOW).unwrap();
    assert_eq!(replacement.payload.id, job.payload.id);
    assert_ne!(verify(&replacement).unwrap(), digest);
    let mut tampered = job.clone();
    tampered.payload.metainfo_sha256 = "11".repeat(32);
    assert!(verify(&tampered).is_err());
    let mut tampered = job;
    tampered.payload.revocation_delta_seq += 1;
    assert!(verify(&tampered).is_err());
    f.reject(|a| a.policy.terms.swarm_daily_mbp += 1);
    f.reject(|a| a.approval.payload.edition_id = "22".repeat(32));
    f.reject(|a| {
        a.approval = SigEnvelope::sign(
            &f.witness,
            DOMAIN_RESCUE_PROBE,
            &m.swarm_id,
            a.approval.payload.clone(),
        )
        .unwrap();
    });
}

#[test]
fn even_signed_assignments_require_separate_roles_and_canonical_pins() {
    let f = Fixture::new();
    let a = &f.assignment;
    let terms = &a.policy.terms;
    for role in [
        &a.target.member_key,
        &a.target.profile_id,
        &terms.authority_key,
        &terms.issuer_key,
    ]
    .into_iter()
    .chain(&terms.witness_keys)
    {
        f.reject(|a| a.observer_key = role.clone());
    }
    f.reject(|a| a.witness_key = signer().public_key_b64());
    f.reject(|a| a.observer_id = a.target.member_id.clone());
    f.reject(|a| a.observer_lease_id = a.target.lease_id.clone());
    f.reject(|a| a.observer_id = "not-a-certificate".into());
    f.reject(|a| a.observer_lease_id = Uuid::new_v4().simple().to_string());
    f.reject(|a| a.target.lease_id.clear());
    f.reject(|a| a.id = "AC".repeat(16));
    f.reject(|a| a.governance_digest.truncate(63));
    f.reject(|a| a.metainfo_sha256 = "zz".repeat(32));
    f.reject(|a| a.endpoint.set_port(0));
    f.reject(|a| a.endpoint = "[::]:1234".parse().unwrap());
    f.reject(|a| a.endpoint = "224.0.0.1:1234".parse().unwrap());
}

#[test]
fn assignment_window_is_half_open_and_nested_inside_the_reservation() {
    let f = Fixture::new();
    let job = f.job();
    let m = &job.payload.target;
    let verify = |now| verify_job(&job, &m.swarm_id, &m.issuer_key, now);
    assert!(verify(NOW - 1).is_err());
    assert!(verify(NOW).is_ok());
    assert!(verify(job.payload.expires_at - 1).is_ok());
    assert!(verify(job.payload.expires_at).is_err());
    f.reject(|a| a.expires_at += 1);
    f.reject(|a| a.expires_at = NOW);
    f.reject(|a| a.deadline_ms = POS_BURST_CLAMP_MIN_MS - 1);
    f.reject(|a| a.deadline_ms = POS_BURST_CLAMP_MAX_MS + 1);
    f.reject(|a| {
        a.issued_at = a.approval.payload.qualified_at - 1;
        a.expires_at = NOW + 1;
    });
    let mut late = f.assignment.clone();
    late.issued_at = late.approval.payload.term_end - 1;
    late.expires_at = late.issued_at + 2;
    let now = late.issued_at;
    assert!(late.issue(&f.issuer, now).is_err());
}

#[test]
fn signed_result_cannot_be_replayed_for_another_target_lease_witness_or_edition() {
    let f = Fixture::new();
    let a = f.job().payload;
    let check = f.check(NOW);
    a.verify_result(&check, NOW).unwrap();
    assert!(a.verify_result(&f.check(NOW - 1), NOW).is_err());
    assert!(a.verify_result(&f.check(NOW + 1), NOW).is_err());
    assert!(a
        .verify_result(&f.check(a.expires_at), a.expires_at)
        .is_err());
    let reject_replay = |mut changed: Assignment| {
        changed.approval = SigEnvelope::sign(
            &f.issuer,
            DOMAIN_RESCUE_PROBE,
            &changed.target.swarm_id,
            changed.approval.payload,
        )
        .unwrap();
        let replacement = changed.issue(&f.issuer, NOW).unwrap();
        assert!(replacement.payload.verify_result(&check, NOW).is_err());
    };
    let mut changed = a.clone();
    changed.target.lease_id = uuid();
    reject_replay(changed);
    let mut changed = a.clone();
    changed.target.profile_id = signer().public_key_b64();
    reject_replay(changed);
    let mut changed = a.clone();
    changed.witness_key = a.policy.terms.witness_keys[1].clone();
    reject_replay(changed);
    let mut changed = a.clone();
    changed.deadline_ms += 1;
    reject_replay(changed);
    let mut changed = a.clone();
    changed.approval.payload.edition_id = "de".repeat(32);
    reject_replay(changed);
    let mut wrong = check.clone();
    wrong.observation.pos_signature.clear();
    wrong.signature = f.witness.sign_b64(
        &wrong
            .observation
            .signing_bytes(&a.approval.payload, &a.target)
            .unwrap(),
    );
    assert!(a.verify_result(&wrong, NOW).is_err());
    let mut wrong = check;
    wrong.signature.clear();
    assert!(a.verify_result(&wrong, NOW).is_err());
}

#[test]
fn receipt_prevents_relabeling_a_valid_check_between_overlapping_jobs() {
    let f = Fixture::new();
    let job = f.job();
    let swarm = &job.payload.target.swarm_id;
    let issuer = &f.issuer.public_key_b64();
    let check = f.check(NOW);
    let bytes = serde_json::to_vec(&check).unwrap();
    let receipt = |key: &SwarmSigningKey| {
        SigEnvelope::sign(
            key,
            RESULT_DOMAIN,
            swarm,
            Receipt {
                job_sha256: hex::encode(Sha256::digest(job.to_bounded_json().unwrap())),
                check_sha256: hex::encode(Sha256::digest(&bytes)),
            },
        )
        .unwrap()
        .to_bounded_json()
        .unwrap()
    };
    let signed = receipt(&f.witness);
    let verified = verify_reply(&job, swarm, issuer, &signed, &bytes, NOW).unwrap();
    assert_eq!(serde_json::to_vec(&verified).unwrap(), bytes);

    // Both issuer-signed jobs accept the underlying observation. Only the
    // witness receipt distinguishes them when the job ID alone changes.
    let mut other = job.payload.clone();
    other.id = "ab".repeat(16);
    let other = other.issue(&f.issuer, NOW).unwrap();
    other.payload.verify_result(&check, NOW).unwrap();
    assert!(verify_reply(&other, swarm, issuer, &signed, &bytes, NOW).is_err());
    assert!(verify_reply(
        &job,
        swarm,
        &signer().public_key_b64(),
        &signed,
        &bytes,
        NOW
    )
    .is_err());
    assert!(verify_reply(&job, swarm, issuer, &receipt(&f.issuer), &bytes, NOW).is_err());

    // Whitespace preserves every field and both signatures of the Check,
    // but the witness authorized one exact serialization for delivery.
    let reencoded = serde_json::to_vec_pretty(&check).unwrap();
    assert_ne!(bytes, reencoded);
    assert!(verify_reply(&job, swarm, issuer, &signed, &reencoded, NOW).is_err());
}

#[test]
fn edition_only_policy_refuses_an_otherwise_valid_legacy_job() {
    let mut f = Fixture::new();
    let a = &mut f.assignment;
    assert!(serde_json::to_value(&a.policy.terms)
        .unwrap()
        .get("require_coverage")
        .is_none());
    assert!(serde_json::to_value(&a.approval.payload)
        .unwrap()
        .get("coverage_v1")
        .is_none());
    a.policy.terms.require_coverage = true;
    a.policy.signature = f.issuer.sign_b64(&a.policy.terms.signing_bytes().unwrap());
    let mut grant = a.approval.payload.clone();
    grant.policy_digest = a.policy.terms.commitment().unwrap();
    a.approval =
        SigEnvelope::sign(&f.issuer, DOMAIN_RESCUE_PROBE, &a.target.swarm_id, grant).unwrap();
    a.manifest_sha256 = Some("c1".repeat(32));
    assert!(a.clone().issue(&f.issuer, NOW).is_err());
    assert!(f.assignment.verify_result(&f.check(NOW), NOW).is_err());
}
