//! Two independently sampled audio episodes in a single managed hybrid pack.
//! The broker has read-only payload access and witnesses store only evidence.
use super::*;
use monarr_storage::payload::{self, Client, BLOCK};
use monarr_swarm::{
    catalog::{ManifestFileEntry, ReleaseManifest, ReleaseManifestPayload},
    peer_transport::DOMAIN_RESCUE_PROBE,
    rewards::{
        allocation::{Assignments, Boundary, Decision, Trust},
        assignment::{Assignment, Receipt, RESULT_DOMAIN},
        Check, CoverageFile, EditionCoverage, Grant, Member, PackSelection, Policy, PolicyTerms,
    },
};
use monarr_swarm_crypto::{canonical_json_bytes, SigEnvelope};
use monarr_swarm_econ::mint::rescue_supplement_mbp_per_hour;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::Write,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
};

fn private_file(path: &Path) -> fs::File {
    fs::File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
}

fn episode(path: &Path, number: u8, blocks: u32) {
    let mut target = private_file(path);
    let mut block = [number; BLOCK];
    for index in 0..blocks {
        block[..4].copy_from_slice(&index.to_le_bytes());
        target.write_all(&block).unwrap();
    }
    target.write_all(&[number; 73]).unwrap();
    target.sync_all().unwrap();
}

async fn transport(node: &TestNode, id: SwarmTransportIdentity) -> SwarmPeerTransport {
    let backend = node.module.ensure_opened().await.unwrap();
    let peer = SwarmPeerTransport::new(
        id.clone(),
        node.paths.clone(),
        &node.cfg,
        backend.swarm_db().clone(),
        backend.catalog_db().clone(),
    )
    .unwrap();
    peer.activate_witness_membership(id, chrono::DateTime::UNIX_EPOCH, &[])
        .unwrap();
    peer
}

fn manifest(meta: &TorrentMetainfo, seeder: &TestNode, actor: &Member) -> Vec<u8> {
    let files: Vec<_> = meta.files.iter().filter(|f| !f.is_padding).collect();
    let payload = ReleaseManifestPayload {
        log_seq: 1,
        info_hash_v1: meta.info_hash_v1_hex.clone(),
        info_hash_v2: meta.info_hash_v2_hex.clone().unwrap(),
        raw_info_sha256: meta.info_hash_v2_hex.clone().unwrap(),
        title: "Synthetic Audio Season".into(),
        clean_title: "synthetic audio season".into(),
        category: 2040,
        media_kind: "music".into(),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season: Some(1),
        episode: None,
        year: None,
        mediainfo: Default::default(),
        tags: vec!["synthetic".into()],
        total_bytes: files.iter().map(|f| f.length).sum(),
        piece_length: meta.piece_length,
        private: 1,
        info_source: meta.source.clone().unwrap(),
        files: files
            .into_iter()
            .map(|file| ManifestFileEntry {
                rel_path: file.relative_path.to_str().unwrap().to_owned(),
                length: file.length,
                pieces_root: hex::encode(file.pieces_root.unwrap()),
            })
            .collect(),
        uploader_id: actor.member_id.clone(),
        published_at: Utc::now(),
        is_freeleech: true,
        bounty_milli: 1000,
        fulfills_request_id: None,
        supersedes: None,
    };
    let signed = ReleaseManifest::sign(&seeder.signer, &actor.swarm_id, payload).unwrap();
    signed.to_bounded_json().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_observers_measure_both_episode_shares_on_one_padded_pack() {
    exercise(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measures 73 seconds of simultaneous service before private in-memory allocation"]
async fn timed_two_episode_shares_to_strict_edition_statement() {
    exercise(true).await;
}

async fn exercise(timed: bool) {
    // Keep both the backdated test leases and the checks in a single UTC day.
    let second = Utc::now().timestamp().rem_euclid(86400);
    let latest = if timed { 86400 - 300 } else { 86400 - 30 };
    if !(6..latest).contains(&second) {
        tokio::time::sleep(StdDuration::from_secs((86406 - second) as u64 % 86400)).await;
    }
    let tmp = tempfile::Builder::new()
        .prefix("sh")
        .tempdir_in("/tmp")
        .unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let pool = base.join("season");
    let inputs = base.join("approved");
    for path in [&pool, &inputs] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let names = ["episode-1.m4a", "episode-2.m4a"];
    episode(&pool.join(names[0]), 1, 128);
    episode(&pool.join(names[1]), 2, 256);
    let swarm = [0x83; 32];
    let swarm_hex = hex::encode(swarm);
    let built =
        build_swarm_torrent(pool.clone(), &swarm_hex[..16], "Monarr-Swarm/1.0".into()).unwrap();
    let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
    let hash = &meta.info_hash_v1_hex;
    assert_eq!(meta.files.len(), 3);
    assert!(meta.files[1].is_padding);

    // Build metainfo before enrollment so the pool marker is never listed.
    let state = base.join("owner");
    let socket = state.join("s");
    let store = Client::new(&socket);
    let (ready, listening) = tokio::sync::oneshot::channel();
    let broker = tokio::spawn({
        let socket = socket.clone();
        let pool = pool.clone();
        async move {
            payload::serve_with_startup(&socket, &state, &pool, false, |_| {
                ready.send(()).unwrap();
            })
            .await
            .unwrap();
        }
    });
    listening.await.unwrap();
    let health = store.health().await.unwrap();
    assert!(!health.allow_writes);
    let mut bindings = vec![];
    let mut files = vec![];
    let mut originals = vec![];
    for (i, name) in names.iter().enumerate() {
        let owner = format!("mycelium:{}", Uuid::new_v4().simple());
        let obj = store.adopt(&owner, name).await.unwrap();
        let stat = pool.join(name).symlink_metadata().unwrap();
        assert_eq!(
            (obj.device, obj.inode, 1),
            (stat.dev(), stat.ino(), stat.nlink())
        );
        bindings.push(json!({
            "owner": owner, "object_id": obj.object_id, "device": obj.device,
            "inode": obj.inode, "sha256": obj.sha256
        }));
        assert_eq!(
            obj.pieces_root,
            hex::encode(meta.files[2 * i].pieces_root.unwrap())
        );
        files.push(CoverageFile {
            edition_id: obj.sha256.clone(),
            pieces_root: obj.pieces_root.clone(),
            size_bytes: obj.size,
        });
        originals.push((owner, obj));
    }
    assert_ne!(originals[0].1.inode, originals[1].1.inode);
    let mut ordered = files.iter().collect::<Vec<_>>();
    ordered.sort_unstable_by(|a, b| a.edition_id.cmp(&b.edition_id));
    let coverage = EditionCoverage {
        budget_id: hex::encode(Sha256::digest(canonical_json_bytes(&ordered).unwrap())),
        files,
    };
    let total_bytes = coverage.files.iter().map(|f| f.size_bytes).sum::<u64>();
    assert_eq!(meta.total_size - total_bytes, meta.files[1].length);

    let roles = make_roster(5);
    let roster: Vec<_> = roles.iter().map(|(_, cert)| cert.clone()).collect();
    let seeder = make_node(
        &base.join("seed"),
        &swarm_hex,
        StandingState::Active,
        &roles,
    )
    .await;
    let day = Utc::now().timestamp().div_euclid(86400) as u64;
    let identity = |node: &TestNode| make_identity(swarm, node, day, [0x21; 32], &roster);
    let mut server = transport(&seeder, identity(&seeder)).await;
    let mut observers = vec![];
    for name in ["opening", "closing"] {
        let observer = make_node(&base.join(name), &swarm_hex, StandingState::Active, &roles).await;
        let client = transport(&observer, identity(&observer)).await;
        client
            .register_peer_pubkey(&seeder.member_id, seeder.signer.public_key_bytes())
            .await
            .unwrap();
        server
            .register_peer_pubkey(&observer.member_id, observer.signer.public_key_bytes())
            .await
            .unwrap();
        observers.push((observer, client));
    }
    let issuer = &roles[3].0;
    let target = Member {
        swarm_id: swarm_hex.clone(),
        member_id: seeder.member_id.clone(),
        member_key: seeder.signer.public_key_b64(),
        issuer_key: issuer.public_key_b64(),
        lease_id: seeder.lease_id.to_string(),
        profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
    };
    let now = Utc::now().timestamp();
    let terms = PolicyTerms {
        swarm_id: swarm_hex.clone(),
        issuer_key: target.issuer_key.clone(),
        authority_key: roles[4].0.public_key_b64(),
        witness_keys: roles[1..3]
            .iter()
            .map(|(key, _)| key.public_key_b64())
            .collect(),
        valid_from: now - 5,
        expires_at: now + 300,
        posting_allowed: timed,
        require_coverage: true,
        member_daily_mbp: 5000,
        subnet_daily_mbp: 10000,
        swarm_daily_mbp: 20000,
    };
    let policy = Policy {
        signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
        terms,
    };
    let release = manifest(&meta, &seeder, &target);
    let backend = seeder.module.ensure_opened().await.unwrap();
    let mut jobs = vec![];
    let mut grants = vec![];
    let mut first_piece = 0;
    let mut combined = 0;
    for (i, row) in coverage.files.iter().enumerate() {
        let grant = Grant {
            reservation_id: Uuid::new_v4().simple().to_string(),
            policy_digest: policy.terms.commitment().unwrap(),
            member_id: target.member_id.clone(),
            member_key: target.member_key.clone(),
            swarm_id: swarm_hex.clone(),
            edition_id: row.edition_id.clone(),
            pieces_root: row.pieces_root.clone(),
            size_bytes: row.size_bytes,
            piece_bytes: meta.piece_length as u32,
            generation: meta.info_hash_v2_hex.clone().unwrap(),
            info_hash_v1: hash.clone(),
            pack: Some(PackSelection {
                file_index: i as u32,
                first_piece,
                file_count: 2,
                total_bytes,
            }),
            bonus_limit_mbp: None,
            coverage_v1: Some(coverage.clone()),
            audio_or_ebook: true,
            verified_at_acceptance: 1,
            subnet_tag: "66".repeat(32),
            accepted_at: now,
            qualified_at: now,
            term_end: now + 270,
        };
        let rate = grant.supplement_mbp_per_hour().unwrap();
        assert!(rate > 0);
        combined += rate;
        first_piece += row.size_bytes.div_ceil(meta.piece_length) as u32;
        let approval =
            SigEnvelope::sign(issuer, DOMAIN_RESCUE_PROBE, &swarm_hex, grant.clone()).unwrap();
        grants.push(grant);
        for (j, (observer, _)) in observers.iter().enumerate() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let job = Assignment {
                id: Uuid::new_v4().simple().to_string(),
                issued_at: now,
                expires_at: now + 240,
                endpoint: listener.local_addr().unwrap(),
                observer_id: observer.member_id.clone(),
                observer_key: observer.signer.public_key_b64(),
                observer_lease_id: observer.lease_id.to_string(),
                witness_key: policy.terms.witness_keys[j].clone(),
                target: target.clone(),
                revocation_delta_seq: 1,
                governance_digest: hex::encode(Sha256::digest(
                    serde_json::to_vec(&roster).unwrap(),
                )),
                metainfo_sha256: hex::encode(Sha256::digest(&built.bytes)),
                manifest_sha256: Some(hex::encode(Sha256::digest(&release))),
                deadline_ms: 1200,
                policy: policy.clone(),
                approval: approval.clone(),
            }
            .issue(issuer, now)
            .unwrap();
            let present = backend
                .catalog_db()
                .admit_rescue_manifest(
                    &job,
                    &target.issuer_key,
                    &swarm_hex,
                    &release,
                    &built.bytes,
                    true,
                )
                .await
                .unwrap();
            assert_eq!(present, !jobs.is_empty());
            jobs.push((i, j, listener, job));
        }
    }
    assert_eq!(first_piece as usize, meta.pieces_v1.len());
    assert_eq!(
        combined,
        rescue_supplement_mbp_per_hour(total_bytes, true, 1)
    );
    assert_ne!(grants[0].reservation_id, grants[1].reservation_id);
    let approvals = json!([{
        "member_id": target.member_id, "swarm_id": swarm_hex, "pool_id": health.pool_id,
        "info_hash_v1": hash, "info_hash_v2": meta.info_hash_v2_hex, "files": bindings
    }]);
    private_file(&inputs.join("approvals.json"))
        .write_all(&serde_json::to_vec(&approvals).unwrap())
        .unwrap();
    private_file(&inputs.join(format!("{hash}.torrent")))
        .write_all(&built.bytes)
        .unwrap();
    assert_eq!(
        seeder
            .module
            .stage_broker_seeds(&mut server, &socket, &inputs)
            .await
            .unwrap(),
        1
    );
    let server = Arc::new(server);
    backend.attach_live_transport(Arc::clone(&server)).await;
    backend
        .control_transfer(hash, TransferAction::Recheck, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    assert_eq!(
        backend.get_transfer(hash).await.unwrap().unwrap().state,
        TransferState::Seeding
    );

    let mut challenges = BTreeSet::new();
    let mut evidence = [Vec::new(), Vec::new()];
    // Measure both openings before the pause so the smaller share earns
    // at least one milli-point and both intervals overlap for the full wait.
    jobs.sort_unstable_by_key(|(i, j, ..)| (*j, *i));
    for (i, j, listener, job) in jobs {
        if timed && (i, j) == (0, 1) {
            tokio::time::sleep(StdDuration::from_secs(73)).await;
        }
        let answer = async {
            let (tcp, _) = listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            server
                .answer_rescue_service(tcp, &built.bytes, &job, || async { true })
                .await
                .unwrap();
        };
        let measure = observers[j].1.observe_rescue_service(
            job.payload.endpoint,
            &built.bytes,
            job.payload.probe(),
            &roles[1 + j].0,
        );
        let ((), result) = tokio::time::timeout(StdDuration::from_secs(10), async {
            tokio::join!(answer, measure)
        })
        .await
        .unwrap();
        let check = result.unwrap();
        job.payload
            .verify_result(&check, Utc::now().timestamp())
            .unwrap();
        assert!(check
            .verify(&policy.terms, &grants[1 - i], &target)
            .is_err());
        assert!(challenges.insert(check.observation.challenge_id.clone()));
        assert_eq!(check.observation.samples.len(), 8);
        // Independently translate the signed global index into this file's
        // first block. Neither a neighboring file nor hybrid padding counts.
        let file = fs::File::open(pool.join(names[i])).unwrap();
        let start = grants[i].pack.unwrap().first_piece;
        for sample in &check.observation.samples {
            let offset = u64::from(sample.piece.checked_sub(start).unwrap()) * meta.piece_length;
            let len = grants[i]
                .size_bytes
                .checked_sub(offset)
                .unwrap()
                .min(BLOCK as u64);
            let mut block = vec![0; len as usize];
            file.read_exact_at(&mut block, offset).unwrap();
            assert_eq!(sample.leaf, hex::encode(Sha256::digest(block)));
        }
        if timed {
            let receipt = SigEnvelope::sign(
                &roles[1 + j].0,
                RESULT_DOMAIN,
                &swarm_hex,
                Receipt {
                    job_sha256: hex::encode(Sha256::digest(job.to_bounded_json().unwrap())),
                    check_sha256: hex::encode(Sha256::digest(
                        canonical_json_bytes(&check).unwrap(),
                    )),
                },
            )
            .unwrap();
            evidence[i].push((Boundary { job, receipt }, check));
        }
    }
    assert_eq!(challenges.len(), 4);
    if timed {
        verify_allocations(&policy, issuer, &roles[4].0, evidence);
    }
    for (name, (owner, obj)) in names.iter().zip(originals) {
        assert_eq!(store.inspect(&owner).await.unwrap(), obj);
        let stat = pool.join(name).symlink_metadata().unwrap();
        assert_eq!(
            (obj.device, obj.inode, 1),
            (stat.dev(), stat.ino(), stat.nlink())
        );
    }
    let after = store.health().await.unwrap();
    assert_eq!((after.objects, after.bindings, after.writers), (2, 2, 0));
    for node in std::iter::once(&seeder).chain(observers.iter().map(|(node, _)| node)) {
        assert_eq!(fs::read_dir(node.paths.seeds_dir()).unwrap().count(), 0);
    }
    broker.abort();
    assert!(broker.await.unwrap_err().is_cancelled());
}

// A real strict allocator with disposable synthetic keys and no wallet.
// The signed reservation can be recovered, but no delivery is acknowledged.
fn verify_allocations(
    policy: &Policy,
    issuer: &SwarmSigningKey,
    authority: &SwarmSigningKey,
    evidence: [Vec<(Boundary, Check)>; 2],
) {
    let trust = Trust {
        swarm_id: policy.terms.swarm_id.clone(),
        issuer_key: issuer.public_key_b64(),
        authority_key: authority.public_key_b64(),
        daily_mbp: policy.terms.swarm_daily_mbp,
        require_assignments: true,
        require_bound_review: true,
        funded_mbp: None,
        batch_only: false,
    };
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    trust.initialize(&mut db).unwrap();
    let mut total = 0;
    let mut last_open = 0;
    let mut first_close = i64::MAX;
    let mut reservations = Vec::new();
    for mut observations in evidence {
        assert_eq!(observations.len(), 2);
        let (closing, end) = observations.pop().unwrap();
        let (opening, start) = observations.pop().unwrap();
        let pair = Assignments { opening, closing };
        let job = &pair.opening.job.payload;
        let grant = &job.approval.payload;
        trust
            .verify_collection(policy, &grant.reservation_id, &pair, &start, &end)
            .unwrap();
        let elapsed = end.observation.at - start.observation.at;
        last_open = last_open.max(start.observation.at);
        first_close = first_close.min(end.observation.at);
        let amount = grant.supplement_mbp_per_hour().unwrap() * elapsed / SECS_PER_HOUR;
        assert!(amount > 0);
        let decision = Decision {
            id: Uuid::new_v4().simple().to_string(),
            target: job.target.clone(),
            grant: grant.clone(),
            prior_service_seconds: 0,
            authorized_mbp: amount,
            approved_at: Utc::now().timestamp(),
            valid_until: policy.terms.expires_at,
            continuously_authorized: true,
            reviewed_full_edition: true,
            service_confirmed: true,
            opening_job_id: job.id.clone(),
            closing_job_id: pair.closing.job.payload.id.clone(),
            manifest_sha256: job.manifest_sha256.clone().unwrap(),
            metainfo_sha256: job.metainfo_sha256.clone(),
            governance_digest: job.governance_digest.clone(),
            revocation_delta_seq: job.revocation_delta_seq,
        };
        let review = trust
            .prepare_review(policy, &decision, &pair, &start, &end, Some(issuer))
            .unwrap()
            .unwrap();
        trust
            .verify_review(policy, &decision, &pair, &start, &end, &review)
            .unwrap();
        let issued = trust
            .reserve_with_assignments(&mut db, policy, &review, Some(&pair), Some(authority))
            .unwrap();
        assert!(!issued.replayed);
        assert_eq!(issued.amount_mbp, amount);
        total += issued.amount_mbp;
        reservations.push((review, pair, issued.claim.unwrap()));
    }
    // Recover both reservations after the second debit. The statement
    // must count their overlap exactly once and leave both sums pending.
    for (index, (review, pair, claim)) in reservations.into_iter().enumerate() {
        let recovered = trust
            .reserve_with_assignments(&mut db, policy, &review, Some(&pair), Some(authority))
            .unwrap();
        assert!(recovered.replayed);
        assert_eq!(
            canonical_json_bytes(&recovered.claim.unwrap()).unwrap(),
            canonical_json_bytes(&claim).unwrap()
        );
        let statement = trust
            .edition_statement(&mut db, last_open / 86400, &claim.award.id)
            .unwrap();
        assert_eq!(statement.required_files, 2);
        assert_eq!(statement.files_with_evidence, 2);
        assert!(statement.full_coverage_seconds >= 72);
        assert_eq!(statement.full_coverage_seconds, first_close - last_open);
        assert_eq!(statement.reserved_mbp, total);
        assert_eq!(statement.acknowledged_mbp, 0);
        assert_eq!(statement.full_acknowledged_seconds, 0);
        if index == 1 {
            println!(
                "{}",
                json!({"synthetic":true, "loopback":true, "episode_statement":statement,
                "replayed_reservations":2, "wallet_postings":0})
            );
        }
    }
}
