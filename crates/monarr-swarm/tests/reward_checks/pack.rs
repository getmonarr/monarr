//! Catalog and wallet checks for standalone files and hybrid packs.
use super::{fixture, ledger, settle, Fixture, SwarmModule};
use monarr_swarm::rewards::{Grant, PackSelection};
use monarr_swarm::{CatalogFileInput, CatalogReleaseInput};
use uuid::Uuid;

fn select_episode(f: &mut Fixture) -> CatalogReleaseInput {
    let g = &mut f.grant;
    let piece = u64::from(g.piece_bytes);
    // The first two files occupy three pieces. Rounding their combined
    // lengths once would give two, shifting every challenge by one piece.
    let pack = PackSelection {
        file_index: 2,
        first_piece: 3,
        file_count: 3,
        total_bytes: g.size_bytes + piece + 2,
    };
    g.pack = Some(pack);
    g.reservation_id = Uuid::new_v4().simple().to_string();
    g.edition_id = "aa".repeat(32);
    g.info_hash_v1 = "bc".repeat(20);
    g.generation = "cd".repeat(32);
    for sample in &mut f.samples {
        sample.piece += pack.first_piece;
    }
    let file = |index: i64, root, size: u64| CatalogFileInput {
        file_index: index,
        pieces_root_hex: root,
        length_bytes: size as i64,
        rel_path: format!("Season/episode-{index}.m4a"),
    };
    catalog_release(
        g,
        vec![
            file(0, "0a".repeat(32), piece + 1),
            file(1, "0b".repeat(32), 1),
            file(2, g.pieces_root.clone(), g.size_bytes),
        ],
    )
}

fn catalog_release(g: &Grant, files: Vec<CatalogFileInput>) -> CatalogReleaseInput {
    CatalogReleaseInput {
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
        total_bytes: files.iter().map(|file| file.length_bytes).sum(),
        piece_length: i64::from(g.piece_bytes),
        file_count: files.len() as i64,
        uploader_id: "fixture".into(),
        published_at: "2026-01-01T00:00:00Z".into(),
        manifest_json: "{}".into(),
        publisher_sig_b64: "fixture".into(),
        files,
    }
}

async fn publish(swarm: &SwarmModule, release: CatalogReleaseInput) {
    swarm
        .ensure_opened()
        .await
        .unwrap()
        .catalog_db()
        .upsert_release(release)
        .await
        .unwrap();
}

#[tokio::test]
async fn legacy_single_accepts_absent_catalog_but_rejects_conflicting_evidence() {
    let (_temp, swarm, f) = fixture().await;
    let g = &f.grant;
    assert!(g.pack.is_none() && g.coverage_v1.is_none());
    let claim = f.claim(0, 3600, 0);
    let preview = settle(&swarm, &f, &claim, false).await.unwrap();
    assert!(!preview.posted);
    assert_eq!(preview.amount_mbp, 38);
    let release = catalog_release(
        g,
        vec![CatalogFileInput {
            file_index: 0,
            pieces_root_hex: g.pieces_root.clone(),
            length_bytes: g.size_bytes as i64,
            rel_path: "track.m4a".into(),
        }],
    );
    // Inject inconsistent local metadata directly into the isolated catalog.
    // Ordinary upserts preserve the original release hashes on conflict.
    for sql in [
        "UPDATE catalog_releases SET raw_info_sha256='wrong'",
        "UPDATE catalog_release_files SET rel_path='../outside.m4a'",
        "INSERT INTO catalog_release_files
         SELECT pieces_root_hex,info_hash_v1,1,'extra.m4a',length_bytes FROM catalog_release_files",
        "DELETE FROM catalog_release_files",
        "DELETE FROM catalog_release_files;
         UPDATE catalog_releases SET info_hash_v1='other',info_hash_v2='other'",
        "PRAGMA foreign_keys=OFF; UPDATE catalog_releases SET info_hash_v1=NULL",
        "PRAGMA foreign_keys=OFF; DELETE FROM catalog_releases",
    ] {
        publish(&swarm, release.clone()).await;
        // The catalog actor owns the database exclusively. Inject faults
        // only while the fixture is stopped, then reopen the real actor.
        assert_eq!(ledger(&swarm).await, (0, 0, 0));
        {
            let db = rusqlite::Connection::open(swarm.paths().catalog_db_path()).unwrap();
            db.execute_batch(sql).unwrap();
        }
        swarm.ensure_opened().await.unwrap();
        for post in [false, true] {
            assert_eq!(
                settle(&swarm, &f, &claim, post).await.unwrap_err(),
                "reward_release_held",
                "catalog corruption {sql}"
            );
        }
        assert_eq!(ledger(&swarm).await, (0, 0, 0));
        let db = rusqlite::Connection::open(swarm.paths().catalog_db_path()).unwrap();
        db.execute_batch("DELETE FROM catalog_release_files; DELETE FROM catalog_releases")
            .unwrap();
    }
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    publish(&swarm, release.clone()).await;
    let posted = settle(&swarm, &f, &claim, true).await.unwrap();
    assert!(posted.posted && !posted.replayed);
    assert!(settle(&swarm, &f, &claim, true).await.unwrap().replayed);
    let mut bad = release;
    bad.files[0].rel_path = "../outside.m4a".into();
    publish(&swarm, bad).await;
    assert_eq!(
        settle(&swarm, &f, &claim, true).await.unwrap_err(),
        "reward_release_held"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn episode_requires_complete_active_catalog_in_preview_post_and_replay() {
    let (_temp, swarm, mut f) = fixture().await;
    let release = select_episode(&mut f);
    let claim = f.claim(0, 3600, 0);
    for post in [false, true] {
        assert_eq!(
            settle(&swarm, &f, &claim, post).await.unwrap_err(),
            "reward_release_held"
        );
    }
    for variant in 0..7 {
        let mut bad = release.clone();
        match variant {
            0 => {
                bad.files.remove(0);
            }
            1 => bad.files[1].file_index = 7,
            2 => bad.files[2].pieces_root_hex = "ab".repeat(32),
            3 => bad.files[2].length_bytes -= 1,
            4 => {
                bad.files[0].length_bytes -= 1;
                bad.files[1].length_bytes += 1;
            }
            5 => {
                bad.files[0].length_bytes += 1;
                bad.files[1].length_bytes = 0;
            }
            _ => bad.files[1].rel_path = bad.files[0].rel_path.clone(),
        }
        publish(&swarm, bad).await;
        for post in [false, true] {
            assert_eq!(
                settle(&swarm, &f, &claim, post).await.unwrap_err(),
                "reward_release_held",
                "catalog variant {variant}"
            );
        }
    }
    publish(&swarm, release).await;
    f.grant.generation = "de".repeat(32);
    assert_eq!(
        settle(&swarm, &f, &f.claim(0, 3600, 0), true)
            .await
            .unwrap_err(),
        "reward_release_held"
    );
    f.grant.generation = claim.award.grant.generation.clone();
    let preview = settle(&swarm, &f, &claim, false).await.unwrap();
    assert!(!preview.posted);
    assert_eq!(preview.amount_mbp, 38);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    swarm.ensure_opened().await.unwrap();
    let posted = settle(&swarm, &f, &claim, true).await.unwrap();
    assert!(posted.posted && !posted.replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    swarm.ensure_opened().await.unwrap();
    assert!(settle(&swarm, &f, &claim, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    {
        let db = rusqlite::Connection::open(swarm.paths().catalog_db_path()).unwrap();
        db.execute(
            "UPDATE catalog_releases SET quarantined_state='quarantined'",
            [],
        )
        .unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert_eq!(
        settle(&swarm, &f, &claim, true).await.unwrap_err(),
        "reward_release_held"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn episode_proofs_use_file_offsets_and_refuse_out_of_range_global_samples() {
    let (_temp, _swarm, mut f) = fixture().await;
    select_episode(&mut f);
    let pack = f.grant.pack.unwrap();
    let verify = |fixture: &Fixture| {
        fixture.check(0, fixture.grant.qualified_at).verify(
            &fixture.policy.terms,
            &fixture.grant,
            &fixture.member,
        )
    };
    verify(&f).unwrap();
    for invalid in [
        PackSelection {
            file_index: 3,
            ..pack
        },
        PackSelection {
            file_index: 0,
            ..pack
        },
        PackSelection {
            file_count: 1,
            ..pack
        },
        PackSelection {
            first_piece: 1,
            ..pack
        },
        PackSelection {
            first_piece: u32::MAX,
            ..pack
        },
        PackSelection {
            total_bytes: f.grant.size_bytes + 1,
            ..pack
        },
        PackSelection {
            total_bytes: f.grant.size_bytes - 1,
            ..pack
        },
    ] {
        f.grant.pack = Some(invalid);
        assert_eq!(verify(&f).unwrap_err(), "invalid_service_evidence");
    }
    f.grant.pack = Some(pack);
    f.samples[0].piece = pack.first_piece - 1;
    assert_eq!(verify(&f).unwrap_err(), "invalid_service_evidence");
    f.samples[0].piece = pack.first_piece + 320;
    assert_eq!(verify(&f).unwrap_err(), "invalid_service_evidence");
    f.samples[0].piece = pack.first_piece + 1;
    assert_eq!(verify(&f).unwrap_err(), "invalid_reward_proof");
}

#[tokio::test]
async fn standalone_and_pack_aliases_share_the_same_episode_credit() {
    let (_temp, swarm, mut f) = fixture().await;
    let legacy = serde_json::to_value(&f.grant).unwrap();
    assert!(legacy.get("pack").is_none());
    f.grant = serde_json::from_value::<Grant>(legacy).unwrap();
    assert!(f.grant.pack.is_none());
    let single = f.claim(0, 3600, 0);
    assert_eq!(
        settle(&swarm, &f, &single, true).await.unwrap().amount_mbp,
        38
    );
    let release = select_episode(&mut f);
    publish(&swarm, release).await;
    assert_ne!(f.grant.edition_id, single.award.grant.edition_id);
    assert_ne!(f.grant.generation, single.award.grant.generation);
    assert_eq!(f.grant.pieces_root, single.award.grant.pieces_root);
    assert_eq!(
        settle(&swarm, &f, &f.claim(0, 3600, 38), true)
            .await
            .unwrap_err(),
        "reward_overlap"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn one_pack_cannot_pay_for_two_distinct_episodes_at_the_same_time() {
    use super::coordinator::{review, trust};
    use monarr_metainfo::merkle::{compute_single_piece_file_merkle_root, MERKLE_BLOCK_SIZE};
    use monarr_swarm::pos::Bep52MerkleTree;
    use sha2::{Digest, Sha256};

    let (_temp, swarm, mut f) = fixture().await;
    let mut release = select_episode(&mut f);
    let data = vec![0x5c; f.grant.size_bytes as usize];
    let root = hex::encode(compute_single_piece_file_merkle_root(&data));
    let tree = Bep52MerkleTree::from_bytes(&data, MERKLE_BLOCK_SIZE).unwrap();
    release.files.push(CatalogFileInput {
        file_index: 3,
        pieces_root_hex: root.clone(),
        length_bytes: data.len() as i64,
        rel_path: "Season/episode-3.m4a".into(),
    });
    release.total_bytes += data.len() as i64;
    release.file_count += 1;
    publish(&swarm, release).await;
    let mut pack = f.grant.pack.unwrap();
    pack.file_count += 1;
    pack.total_bytes += data.len() as u64;
    f.grant.pack = Some(pack);
    let allocator = trust(&f, 100);
    let mut budget = rusqlite::Connection::open_in_memory().unwrap();
    allocator.initialize(&mut budget).unwrap();
    let first = allocator
        .reserve(
            &mut budget,
            &f.policy,
            &review(&f, 0, 3600),
            Some(&f.authority),
        )
        .unwrap()
        .claim
        .unwrap();
    assert!(settle(&swarm, &f, &first, true).await.unwrap().posted);
    let previous = pack.first_piece;
    pack.file_index += 1;
    pack.first_piece += f.grant.size_bytes.div_ceil(u64::from(f.grant.piece_bytes)) as u32;
    f.grant.pack = Some(pack);
    f.grant.edition_id = "cc".repeat(32);
    f.grant.reservation_id = Uuid::new_v4().simple().to_string();
    f.grant.pieces_root = root;
    assert_ne!(f.grant.pieces_root, first.award.grant.pieces_root);
    for sample in &mut f.samples {
        let local = sample.piece - previous;
        let proof = tree.proof(&data, local).unwrap();
        sample.piece = pack.first_piece + local;
        sample.leaf = hex::encode(Sha256::digest(&proof.data));
        sample.siblings = proof.merkle_proof.iter().map(hex::encode).collect();
    }
    let overlapping = review(&f, 0, 3600);
    for signer in [None, Some(&f.authority)] {
        assert_eq!(
            allocator
                .reserve(&mut budget, &f.policy, &overlapping, signer)
                .err(),
            Some("reward_overlap")
        );
    }
    // The local wallet also refuses to post a second signed allocation.
    let second = f.claim(0, 3600, 38);
    assert_eq!(
        settle(&swarm, &f, &second, true).await.unwrap_err(),
        "reward_overlap"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}
