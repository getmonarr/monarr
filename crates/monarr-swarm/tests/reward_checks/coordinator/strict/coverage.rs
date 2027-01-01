//! Concurrent service for two real files must share the season's hourly rate.
use super::*;
use monarr_metainfo::merkle::{compute_single_piece_file_merkle_root, MERKLE_BLOCK_SIZE};
use monarr_swarm::pos::Bep52MerkleTree;
use monarr_swarm::rewards::{CoverageFile, EditionCoverage, PackSelection, Sample};
use monarr_swarm::{CatalogFileInput, CatalogReleaseInput};

fn budget(f: &Fixture, limit: i64) -> Trust {
    Trust {
        require_assignments: true,
        require_bound_review: true,
        ..trust(f, limit)
    }
}

// Keep the original fixture's first file and generate fresh proofs for the
// second. Both episodes contain 320 pieces. The second starts at global 320.
async fn season(swarm: &SwarmModule, f: &mut Fixture) -> Vec<Sample> {
    let g = &mut f.grant;
    let mut data = vec![0x5c; g.size_bytes as usize];
    for (i, block) in data.chunks_mut(MERKLE_BLOCK_SIZE as usize).enumerate() {
        block[..8].copy_from_slice(&(i as u64).to_be_bytes());
    }
    let tree = Bep52MerkleTree::from_bytes(&data, MERKLE_BLOCK_SIZE).unwrap();
    let coverage = EditionCoverage {
        budget_id: "ab".repeat(32),
        files: vec![
            CoverageFile {
                edition_id: g.edition_id.clone(),
                pieces_root: g.pieces_root.clone(),
                size_bytes: g.size_bytes,
            },
            CoverageFile {
                edition_id: "0a".repeat(32),
                pieces_root: hex::encode(compute_single_piece_file_merkle_root(&data)),
                size_bytes: g.size_bytes,
            },
        ],
    };
    g.info_hash_v1 = "bc".repeat(20);
    g.generation = "cd".repeat(32);
    g.reservation_id = Uuid::new_v4().simple().to_string();
    g.pack = Some(PackSelection {
        file_index: 0,
        first_piece: 0,
        file_count: 2,
        total_bytes: g.size_bytes * 2,
    });
    let release = CatalogReleaseInput {
        info_hash_v1: g.info_hash_v1.clone(),
        info_hash_v2: g.generation.clone(),
        raw_info_sha256: g.generation.clone(),
        log_seq: 1,
        title: "Test Season".into(),
        clean_title: "test season".into(),
        category: 1,
        media_kind: "music".into(),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season: Some(1),
        episode: None,
        year: None,
        resolution: None,
        video_codec: None,
        hdr_format: None,
        audio_codec: None,
        audio_channels: None,
        edition: None,
        release_group: None,
        tags_text: String::new(),
        total_bytes: (g.size_bytes * 2) as i64,
        piece_length: i64::from(g.piece_bytes),
        file_count: 2,
        uploader_id: "fixture".into(),
        published_at: "2026-01-01T00:00:00Z".into(),
        manifest_json: "{}".into(),
        publisher_sig_b64: "fixture".into(),
        files: coverage
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| CatalogFileInput {
                file_index: index as i64,
                pieces_root_hex: file.pieces_root.clone(),
                length_bytes: file.size_bytes as i64,
                rel_path: format!("Season/episode-{index}.m4a"),
            })
            .collect(),
    };
    g.coverage_v1 = Some(coverage);
    swarm
        .ensure_opened()
        .await
        .unwrap()
        .catalog_db()
        .upsert_release(release)
        .await
        .unwrap();
    f.samples
        .iter()
        .map(|s| {
            let proof = tree.proof(&data, s.piece).unwrap();
            Sample {
                piece: 320 + s.piece,
                leaf: hex::encode(Sha256::digest(&proof.data)),
                siblings: proof.merkle_proof.iter().map(hex::encode).collect(),
            }
        })
        .collect()
}

fn select_second(f: &mut Fixture, samples: Vec<Sample>) {
    let g = &mut f.grant;
    let second = &g.coverage_v1.as_ref().unwrap().files[1];
    g.edition_id = second.edition_id.clone();
    g.pieces_root = second.pieces_root.clone();
    g.reservation_id = Uuid::new_v4().simple().to_string();
    let pack = g.pack.as_mut().unwrap();
    pack.file_index = 1;
    pack.first_piece = 320;
    f.samples = samples;
}

// Use the strict fixture's opening and replace its 50-minute close with
// another independently assigned, signed observation at the hour boundary.
fn reviewed_hour(t: &Trust, f: &Fixture) -> (Review, Assignments) {
    let (_, mut d, mut pair, template) = evidence(f, 0);
    let opening = &template.award.opening;
    let closing = f.check(1, f.grant.qualified_at + 3600);
    let mut job = assignment(f, &closing);
    job.manifest_sha256 = Some(d.manifest_sha256.clone());
    d.closing_job_id = job.id.clone();
    pair.closing = boundary(f, job, &closing, 1);
    d.authorized_mbp = f.grant.supplement_mbp_per_hour().unwrap();
    let review = t
        .prepare_review(&f.policy, &d, &pair, opening, &closing, Some(&f.issuer))
        .unwrap()
        .unwrap();
    t.verify_review(&f.policy, &d, &pair, opening, &closing, &review)
        .unwrap();
    (review, pair)
}

#[tokio::test]
async fn sibling_episodes_share_one_hourly_budget_across_both_journal_restarts() {
    let (temp, swarm, mut f) = fixture().await;
    let strict = budget(&f, 38);
    let samples = season(&swarm, &mut f).await;
    let first = reviewed_hour(&strict, &f);
    select_second(&mut f, samples);
    let second = reviewed_hour(&strict, &f);
    let day = f.grant.qualified_at / 86400;
    let path = temp.path().join("coverage.sqlite");
    let mut db = Connection::open(&path).unwrap();
    strict.initialize(&mut db).unwrap();
    let mut claims = Vec::new();
    for (i, (review, pair)) in [&first, &second].into_iter().enumerate() {
        let a = &review.award;
        assert_eq!(a.grant.pack.unwrap().file_index as usize, i);
        assert_eq!(a.authorized_mbp, 19);
        for check in [&a.opening, &a.closing] {
            assert!(check
                .observation
                .samples
                .iter()
                .all(|s| s.piece / 320 == i as u32));
        }
        let preview = strict
            .reserve_with_assignments(&mut db, &f.policy, review, Some(pair), None)
            .unwrap();
        assert_eq!(preview.amount_mbp, 19);
        assert!(preview.claim.is_none() && !preview.replayed);
        let result = strict
            .reserve_with_assignments(&mut db, &f.policy, review, Some(pair), Some(&f.authority))
            .unwrap();
        assert!(!result.replayed);
        let claim = result.claim.unwrap();
        assert_eq!(claim.award.member_used_mbp, i as i64 * 19);
        claims.push(claim);
    }
    drop(db);
    assert_eq!(
        settle(&swarm, &f, &claims[1], true).await.unwrap_err(),
        "reward_order_held"
    );
    for claim in &claims {
        let receipt = settle(&swarm, &f, claim, true).await.unwrap();
        assert!(receipt.posted && !receipt.replayed);
        assert_eq!((receipt.seconds, receipt.amount_mbp), (3600, 19));
    }
    // ledger() shuts down the wallet actor before inspecting its SQLite file.
    assert_eq!(ledger(&swarm).await, (4, 0, 38));
    swarm.ensure_opened().await.unwrap();
    let mut db = Connection::open(&path).unwrap();
    for ((review, pair), claim) in [&first, &second].into_iter().zip(&claims) {
        let retry = strict
            .reserve_with_assignments(&mut db, &f.policy, review, Some(pair), Some(&f.authority))
            .unwrap();
        assert!(retry.replayed);
        let recovered = retry.claim.unwrap();
        assert_eq!(
            canonical_json_bytes(&recovered).unwrap(),
            canonical_json_bytes(claim).unwrap()
        );
        assert!(settle(&swarm, &f, &recovered, true).await.unwrap().replayed);
    }
    let statement = strict.statement(&mut db, day).unwrap();
    assert_eq!((statement.reserved_count, statement.reserved_mbp), (2, 38));
    assert_eq!(ledger(&swarm).await, (4, 0, 38));

    let report = strict
        .edition_statement(&mut db, day, &claims[0].award.id)
        .unwrap();
    assert_eq!((report.files_with_evidence, report.required_files), (2, 2));
    assert_eq!(
        (
            report.full_coverage_seconds,
            report.full_acknowledged_seconds
        ),
        (3600, 0)
    );
    assert_eq!((report.reserved_mbp, report.acknowledged_mbp), (38, 0));
    assert_eq!(report.edition_rate_mbp_per_hour, 38);
    assert!(strict
        .edition_statement(&mut db, day + 1, &claims[0].award.id)
        .is_err());
    // Confirmation is separate. Neither a pending payment nor its replay
    // can substitute for the other episode's signed acknowledgment.
    let key = crate::journal::Journal::open(swarm.paths().root())
        .unwrap()
        .signer;
    swarm.ensure_opened().await.unwrap();
    for (index, c) in claims.iter().enumerate() {
        let posting = swarm
            .rescue_posting(f.member.clone(), c.clone())
            .await
            .unwrap();
        let ack = posting.acknowledge(&key).unwrap();
        assert!(!strict.reconcile(&mut db, &ack, true).unwrap());
        assert!(strict.reconcile(&mut db, &ack, true).unwrap());
        let report = strict.edition_statement(&mut db, day, &c.award.id).unwrap();
        assert_eq!(
            report.full_acknowledged_seconds,
            if index == 0 { 0 } else { 3600 }
        );
        assert_eq!(report.acknowledged_mbp, (index as i64 + 1) * 19);
        // Even a signed acknowledgment on a legacy award cannot substitute
        // for the advance funding and consent required for personal progress.
        assert!(strict.service_statement(&mut db, &c.award.id).is_err());
    }
    // Each independent decision fits. Together they exceed this smaller cap.
    let tight = budget(&f, 37);
    let mut capped = Connection::open_in_memory().unwrap();
    tight.initialize(&mut capped).unwrap();
    tight
        .reserve_with_assignments(
            &mut capped,
            &f.policy,
            &first.0,
            Some(&first.1),
            Some(&f.authority),
        )
        .unwrap();
    for signer in [None, Some(&f.authority)] {
        assert_eq!(
            tight
                .reserve_with_assignments(
                    &mut capped,
                    &f.policy,
                    &second.0,
                    Some(&second.1),
                    signer
                )
                .err(),
            Some("reward_budget_held")
        );
    }
    assert_eq!(tight.statement(&mut capped, day).unwrap().reserved_mbp, 19);
    let report = tight
        .edition_statement(&mut capped, day, &claims[0].award.id)
        .unwrap();
    assert_eq!(
        (report.files_with_evidence, report.full_coverage_seconds),
        (1, 0)
    );
}

#[tokio::test]
async fn coverage_cannot_be_reissued_standalone_legacy_or_under_changed_terms() {
    let (_temp, swarm, mut f) = fixture().await;
    let strict = budget(&f, 100);
    let single = reviewed_hour(&strict, &f);
    let second_samples = season(&swarm, &mut f).await;
    let (first, proof) = reviewed_hour(&strict, &f);
    let mut db = Connection::open_in_memory().unwrap();
    strict.initialize(&mut db).unwrap();
    let original = strict
        .reserve_with_assignments(&mut db, &f.policy, &first, Some(&proof), Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(
        settle(&swarm, &f, &original, true)
            .await
            .unwrap()
            .amount_mbp,
        19
    );
    f.grant.reservation_id = Uuid::new_v4().simple().to_string();
    let duplicate = reviewed_hour(&strict, &f);
    select_second(&mut f, second_samples);
    f.grant.verified_at_acceptance = 3;
    let repriced = reviewed_hour(&strict, &f);
    f.grant.verified_at_acceptance = 4;
    f.grant.coverage_v1.as_mut().unwrap().budget_id = "aa".repeat(32);
    let changed_budget = reviewed_hour(&strict, &f);
    f.grant.coverage_v1 = None;
    let legacy = reviewed_hour(&strict, &f);
    for (review, pair) in [single, duplicate, repriced, changed_budget, legacy] {
        for signer in [None, Some(&f.authority)] {
            assert_eq!(
                strict
                    .reserve_with_assignments(&mut db, &f.policy, &review, Some(&pair), signer)
                    .err(),
                Some("reward_overlap")
            );
        }
        // An independently signed payment still cannot bypass the wallet.
        let mut award = review.award;
        award.member_used_mbp = 19;
        award.subnet_used_mbp = 19;
        award.swarm_used_mbp = 19;
        let invalid = Claim {
            signature: f.authority.sign_b64(&award.signing_bytes().unwrap()),
            award,
        };
        for post in [false, true] {
            assert_eq!(
                settle(&swarm, &f, &invalid, post).await.unwrap_err(),
                "reward_overlap"
            );
        }
    }
    let statement = strict
        .statement(&mut db, f.grant.qualified_at / 86400)
        .unwrap();
    assert_eq!((statement.reserved_count, statement.reserved_mbp), (1, 19));
    assert_eq!(ledger(&swarm).await, (2, 0, 19));

    // Simulate an incomplete restore in the disposable authority journal.
    // A lost map must not silently turn a grouped award into a legacy one.
    assert_eq!(
        db.execute("DELETE FROM swarm_rescue_coverage_v1", [])
            .unwrap(),
        1
    );
    assert!(strict
        .statement(&mut db, f.grant.qualified_at / 86400)
        .is_err());
    assert!(strict
        .reserve_with_assignments(&mut db, &f.policy, &first, Some(&proof), Some(&f.authority))
        .is_err());

    // The wallet must also check the sibling that was never paid. A changed
    // file there would invalidate the budget for the selected episode.
    {
        let catalog = Connection::open(swarm.paths().catalog_db_path()).unwrap();
        assert_eq!(
            catalog
                .execute(
                    "UPDATE catalog_release_files SET pieces_root_hex=?1 WHERE file_index=1",
                    ["ee".repeat(32)]
                )
                .unwrap(),
            1
        );
    }
    swarm.ensure_opened().await.unwrap();
    assert_eq!(
        settle(&swarm, &f, &original, true).await.unwrap_err(),
        "reward_release_held"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 19));
}

#[tokio::test]
async fn reordered_wrapper_keeps_shares_and_cannot_rewrite_an_edition() {
    let (_temp, swarm, mut f) = fixture().await;
    let strict = budget(&f, 100);
    let samples = season(&swarm, &mut f).await;
    let (first, proof) = reviewed_hour(&strict, &f);
    let mut db = Connection::open_in_memory().unwrap();
    strict.initialize(&mut db).unwrap();
    strict
        .reserve_with_assignments(&mut db, &f.policy, &first, Some(&proof), Some(&f.authority))
        .unwrap();
    select_second(&mut f, samples);
    // New torrent, second real episode first, with correctly shifted proofs.
    let g = &mut f.grant;
    g.generation = "e1".repeat(32);
    g.info_hash_v1 = "d1".repeat(20);
    g.coverage_v1.as_mut().unwrap().files.reverse();
    let selection = g.pack.as_mut().unwrap();
    selection.file_index = 0;
    selection.first_piece = 0;
    for sample in &mut f.samples {
        sample.piece -= 320;
    }
    let (second, proof) = reviewed_hour(&strict, &f);
    assert_eq!(
        strict
            .reserve_with_assignments(&mut db, &f.policy, &second, Some(&proof), None)
            .unwrap()
            .amount_mbp,
        19
    );
    // An episode distributed by itself must use its assigned share too.
    f.grant.pack = None;
    let (standalone, proof) = reviewed_hour(&strict, &f);
    assert_eq!(
        strict
            .reserve_with_assignments(&mut db, &f.policy, &standalone, Some(&proof), None)
            .unwrap()
            .amount_mbp,
        19
    );
    // Change the unmapped neighbor for a different member. The budget
    // version is pinned globally, even without overlapping personal service.
    f.member.member_id = Uuid::new_v4().to_string();
    f.grant.member_id.clone_from(&f.member.member_id);
    f.grant.reservation_id = Uuid::new_v4().simple().to_string();
    f.grant.coverage_v1.as_mut().unwrap().files[1].pieces_root = "af".repeat(32);
    let (changed, proof) = reviewed_hour(&strict, &f);
    for signer in [None, Some(&f.authority)] {
        assert_eq!(
            strict
                .reserve_with_assignments(&mut db, &f.policy, &changed, Some(&proof), signer)
                .err(),
            Some("reward_overlap")
        );
    }
    assert_eq!(
        strict
            .statement(&mut db, f.grant.qualified_at / 86400)
            .unwrap()
            .reserved_mbp,
        19
    );
}
