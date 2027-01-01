#![forbid(unsafe_code)]

#[cfg(unix)]
#[path = "swarm_live_transfer_e2e/episode_shares.rs"]
mod episode_shares;

use chrono::{Duration, Utc};
use monarr_bt::swarm_noise::{accept_swarm_noise, connect_swarm_noise, StaticSwarmTrustVerifier};
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, TransferAction, TransferBackend, TransferSource,
    TransferState,
};
use monarr_maker::build_swarm_torrent;
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_swarm::peer_transport::{
    read_transport_frame, write_transport_frame, SwarmPeerTransport, SwarmTransportIdentity,
    TransportFrame,
};
use monarr_swarm::pos::SwapReceiptVerifier;
use monarr_swarm::requests::{
    CreateRequestInput, PosHoldEvaluation, QualityContract, SubmitFillInput, SwarmRequestService,
};
use monarr_swarm::{LedgerLegInput, LedgerTxInput, SwarmConfig, SwarmModule, SwarmPaths};
use monarr_swarm_crypto::certs::{StandingState, SwarmStandingLease, SwarmSupernodeCert};
use monarr_swarm_crypto::{generate_x25519_pubkey_b64, AlgId, SwarmSigningKey};
use monarr_swarm_econ::SubnetPrefix;
use serde_json::json;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PAYLOAD_BYTES: usize = 160 * 1024; // 10 pieces at 16 KiB piece length
const SECS_PER_HOUR: i64 = 3600;

struct TestNode {
    member_id: String,
    signer: SwarmSigningKey,
    lease_id: Uuid,
    lease_b64: String,
    paths: SwarmPaths,
    cfg: SwarmConfig,
    module: SwarmModule,
}

fn make_roster(count: usize) -> Vec<(SwarmSigningKey, SwarmSupernodeCert)> {
    let start = Utc::now() - Duration::hours(1);
    (0..count)
        .map(|i| {
            let sk = SwarmSigningKey::generate().unwrap();
            let cert = SwarmSupernodeCert::new_uniform(
                Uuid::new_v4(),
                sk.public_key_b64(),
                generate_x25519_pubkey_b64().unwrap(),
                hex::encode([i as u8 + 1; 32]),
                10,
                start,
            );
            (sk, cert)
        })
        .collect()
}

fn mint_lease(
    swarm_id_hex: &str,
    member_uuid: Uuid,
    standing_state: StandingState,
    witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
) -> (Uuid, String) {
    let now = Utc::now() - Duration::seconds(5);
    let lease_id = Uuid::new_v4();
    let mut lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: swarm_id_hex.to_string(),
        lease_id,
        member_cert_id: member_uuid,
        cluster_anchor_cert_id: witnesses[0].1.cert_id,
        sponsor_cert_id: Some(witnesses[0].1.cert_id),
        standing_state,
        issued_at: now,
        expires_at: now + Duration::hours(4),
        operational_epoch_day: now.timestamp().div_euclid(86_400) as u64,
        operational_epoch_rev: 0,
        sealed_epoch_psk_b64: None,
        witness_sigs: Vec::new(),
    };
    let threshold = monarr_swarm_crypto::certs::adaptive_witness_quorum(witnesses.len())
        .unwrap()
        .threshold;
    let refs: Vec<&(SwarmSigningKey, SwarmSupernodeCert)> =
        witnesses[1..=threshold].iter().collect();
    lease.sign_witnesses(&refs).unwrap();
    (lease_id, lease.encode().unwrap())
}

async fn make_node(
    dir: &std::path::Path,
    swarm_id_hex: &str,
    standing_state: StandingState,
    witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
) -> TestNode {
    let member_uuid = Uuid::new_v4();
    let member_id = member_uuid.to_string();
    let signer = SwarmSigningKey::generate().unwrap();
    let (lease_id, lease_b64) = mint_lease(swarm_id_hex, member_uuid, standing_state, witnesses);
    let cfg = SwarmConfig {
        enabled: true,
        data_dir: dir.join("swarm-data"),
        listen_addr: "127.0.0.1:0".to_string(),
        ..SwarmConfig::default()
    };
    let module = SwarmModule::new(cfg.clone(), EventBus::new(8));
    let backend = module.ensure_opened().await.unwrap();
    let paths = backend.paths().clone();
    drop(backend);
    TestNode {
        member_id,
        signer,
        lease_id,
        lease_b64,
        paths,
        cfg,
        module,
    }
}

fn make_identity(
    swarm_id: [u8; 32],
    node: &TestNode,
    epoch_day: u64,
    epoch_psk: [u8; 32],
    witness_roster: &[SwarmSupernodeCert],
) -> SwarmTransportIdentity {
    SwarmTransportIdentity {
        swarm_id,
        member_id: node.member_id.clone(),
        local_signer: node.signer.clone(),
        standing_lease_b64: node.lease_b64.clone(),
        epoch_psk,
        prev_epoch_psk: None,
        epoch_day,
        witness_roster: witness_roster.to_vec(),
        revocation_delta_seq: 1,
        sunset_policy: None,
        handshake_timeout: StdDuration::from_secs(3),
        is_revoked: None,
    }
}

fn deterministic_payload(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut state: u64 = 0x5EED_CAFE_BABE_1234;
    for _ in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((state >> 33) as u8);
    }
    out
}

#[tokio::test]
async fn live_authenticated_swarm_transfer_receipts_pos_and_settlement() {
    authenticated_transfer(false).await
}

#[tokio::test]
#[ignore = "qualification uses a 65 MiB fixture and 24s of observed service"]
async fn timed_witness_checks_to_single_reservation() {
    // Keep both boundary checks in the same UTC day and transport epoch.
    let remaining = 86400 - Utc::now().timestamp().rem_euclid(86400);
    if remaining < 120 {
        tokio::time::sleep(StdDuration::from_secs(remaining as u64 + 2)).await;
    }
    authenticated_transfer(true).await
}

async fn authenticated_transfer(timed: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let swarm_id = [0x7Au8; 32];
    let swarm_id_hex = hex::encode(swarm_id);
    let swarm_id_short = &swarm_id_hex[..16];
    let epoch_day = Utc::now().timestamp().div_euclid(86_400) as u64;
    let epoch_psk = [0x33u8; 32];
    let wrong_psk = [0x99u8; 32];
    // Distinct roles for sponsor, two observers, issuer and budget authority.
    let witnesses = make_roster(5);
    let roster: Vec<SwarmSupernodeCert> = witnesses.iter().map(|(_, c)| c.clone()).collect();

    // Build a real BEP-52 Hybrid private .torrent (10 pieces x 16 KiB).
    let source_dir = tmp.path().join("src");
    fs::create_dir_all(&source_dir).unwrap();
    let payload_path = source_dir.join("sample-release.mkv");
    let payload = deterministic_payload(PAYLOAD_BYTES);
    fs::write(&payload_path, &payload).unwrap();
    let built = build_swarm_torrent(
        payload_path.clone(),
        swarm_id_short,
        "Monarr-Swarm/1.0".to_string(),
    )
    .unwrap();
    let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
    assert_eq!(meta.pieces_v1.len(), 10);
    let info_hash_v1 = meta.info_hash_v1_hex.clone();

    // Spin up enrolled nodes A (seeder), B (leecher), C (bad PSK / wrong swarm), D (revoked), E (SEED_ONLY).
    let node_a = make_node(
        &tmp.path().join("node-a"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let node_b = make_node(
        &tmp.path().join("node-b"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let node_c_psk = make_node(
        &tmp.path().join("node-c-psk"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let wrong_swarm = [0x55u8; 32];
    let wrong_swarm_hex = hex::encode(wrong_swarm);
    let node_c_swarm = make_node(
        &tmp.path().join("node-c-swarm"),
        &wrong_swarm_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let node_d = make_node(
        &tmp.path().join("node-d"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let node_e = make_node(
        &tmp.path().join("node-e"),
        &swarm_id_hex,
        StandingState::SeedOnly,
        &witnesses,
    )
    .await;

    // Seed Node A's isolated seeds/<info_hash_v1>/ directory and stage torrent.
    let a_seed_dir = node_a.paths.seeds_dir().join(&info_hash_v1);
    fs::create_dir_all(&a_seed_dir).unwrap();
    fs::rename(&payload_path, a_seed_dir.join("sample-release.mkv")).unwrap();

    // Revoke Node D's lease via SwarmTransportIdentity.is_revoked callback on Node A.
    let revoked_lease_str = node_d.lease_id.to_string();
    let revoked_member = node_d.member_id.to_ascii_lowercase();
    let revoked_lease_lc = revoked_lease_str.to_ascii_lowercase();
    let mut id_a = make_identity(swarm_id, &node_a, epoch_day, epoch_psk, &roster);
    id_a.is_revoked = Some(Arc::new(move |member_id, lease_id| {
        member_id == revoked_member || lease_id == revoked_lease_lc
    }));

    let backend_a = node_a.module.ensure_opened().await.unwrap();
    let transport_a = Arc::new(
        SwarmPeerTransport::new(
            id_a,
            node_a.paths.clone(),
            &node_a.cfg,
            backend_a.swarm_db().clone(),
            backend_a.catalog_db().clone(),
        )
        .unwrap(),
    );
    transport_a
        .register_peer_pubkey(&node_b.member_id, node_b.signer.public_key_bytes())
        .await
        .unwrap();
    transport_a
        .register_peer_pubkey(&node_c_psk.member_id, node_c_psk.signer.public_key_bytes())
        .await
        .unwrap();
    transport_a
        .register_peer_pubkey(
            &node_c_swarm.member_id,
            node_c_swarm.signer.public_key_bytes(),
        )
        .await
        .unwrap();
    transport_a
        .register_peer_pubkey(&node_d.member_id, node_d.signer.public_key_bytes())
        .await
        .unwrap();
    transport_a
        .register_peer_pubkey(&node_e.member_id, node_e.signer.public_key_bytes())
        .await
        .unwrap();

    let addr_a: SocketAddr = transport_a
        .bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    assert!(!backend_a.has_live_transport());
    assert!(!backend_a.client_version().await.unwrap().reachable);
    assert_eq!(
        node_a
            .module
            .dispatch("status", json!({}), None, None)
            .await
            .unwrap()["peer_transport_available"],
        false
    );
    backend_a
        .attach_live_transport(Arc::clone(&transport_a))
        .await;
    assert!(backend_a.has_live_transport());
    assert!(backend_a.client_version().await.unwrap().reachable);
    assert_eq!(
        node_a
            .module
            .dispatch("status", json!({}), None, None)
            .await
            .unwrap()["peer_transport_available"],
        true
    );

    // Stage and recheck torrent on Node A so it moves directly to Seeding.
    let mut add_a =
        AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes.clone()));
    add_a.paused = true;
    backend_a.add_transfer(add_a).await.unwrap();
    backend_a
        .control_transfer(
            &info_hash_v1,
            TransferAction::Recheck,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
    let info_a = backend_a
        .get_transfer(&info_hash_v1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info_a.state, TransferState::Seeding);
    assert_eq!(info_a.progress, 1.0);

    let cancel_a = CancellationToken::new();
    let accept_task = {
        let t = Arc::clone(&transport_a);
        let c = cancel_a.clone();
        tokio::spawn(async move { t.run_accept_loop(c).await })
    };

    // 1. Node C (bad PSK) and Node C (wrong swarm_id) MUST fail at SwarmNoise handshake.
    let trust_client = {
        let mut t = StaticSwarmTrustVerifier::new(roster.clone());
        t.bind_member(&node_a.member_id, node_a.signer.public_key_bytes());
        t
    };
    let bad_psk_cfg =
        make_identity(swarm_id, &node_c_psk, epoch_day, wrong_psk, &roster).to_noise_config();
    let sock_c1 = TcpStream::connect(addr_a).await.unwrap();
    assert!(
        connect_swarm_noise(sock_c1, false, &bad_psk_cfg, &trust_client, Utc::now())
            .await
            .is_err(),
        "bad PSK must fail at SwarmNoise handshake"
    );

    let wrong_swarm_cfg =
        make_identity(wrong_swarm, &node_c_swarm, epoch_day, epoch_psk, &roster).to_noise_config();
    let sock_c2 = TcpStream::connect(addr_a).await.unwrap();
    assert!(
        connect_swarm_noise(sock_c2, false, &wrong_swarm_cfg, &trust_client, Utc::now())
            .await
            .is_err(),
        "wrong swarm_id must fail at SwarmNoise handshake"
    );

    // 2. Node D (revoked lease) MUST fail at SwarmNoise handshake before any piece frame.
    let revoked_cfg =
        make_identity(swarm_id, &node_d, epoch_day, epoch_psk, &roster).to_noise_config();
    let sock_d = TcpStream::connect(addr_a).await.unwrap();
    assert!(
        connect_swarm_noise(sock_d, false, &revoked_cfg, &trust_client, Utc::now())
            .await
            .is_err(),
        "revoked lease must fail at SwarmNoise handshake"
    );

    // 3. Node E (SEED_ONLY) MUST be refused on RequestPiece before receiving any piece bytes.
    let seed_only_cfg =
        make_identity(swarm_id, &node_e, epoch_day, epoch_psk, &roster).to_noise_config();
    let sock_e = TcpStream::connect(addr_a).await.unwrap();
    let mut stream_e =
        connect_swarm_noise(sock_e, false, &seed_only_cfg, &trust_client, Utc::now())
            .await
            .unwrap();
    write_transport_frame(
        &mut stream_e,
        &TransportFrame::RequestPiece {
            info_hash_v1: info_hash_v1.clone(),
            piece_index: 0,
        },
    )
    .await
    .unwrap();
    match read_transport_frame(&mut stream_e).await.unwrap() {
        TransportFrame::Error { code, .. } => {
            assert!(
                code.contains("QUARANTINED") || code.contains("SEED_ONLY"),
                "unexpected SEED_ONLY refusal code: {code}"
            );
        }
        other => panic!("expected Error refusing SEED_ONLY download, got {other:?}"),
    }
    drop(stream_e);

    // 4. Node B stages paused, shuts down, reopens, and proves Paused survived restart.
    let backend_b_pre = node_b.module.ensure_opened().await.unwrap();
    assert!(!backend_b_pre.has_live_transport());
    assert!(backend_b_pre
        .control_transfer(
            &info_hash_v1,
            TransferAction::Resume,
            DeletePolicy::TorrentOnly
        )
        .await
        .is_err());
    let mut add_b =
        AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes.clone()));
    add_b.paused = true;
    let staged_b = backend_b_pre.add_transfer(add_b).await.unwrap();
    assert_eq!(staged_b.state, TransferState::Paused);
    assert_eq!(staged_b.progress, 0.0);
    drop(backend_b_pre);

    node_b
        .module
        .shutdown_graceful(StdDuration::from_secs(2))
        .await;
    let backend_b = node_b.module.ensure_opened().await.unwrap();
    let persisted_b = backend_b
        .get_transfer(&info_hash_v1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted_b.state, TransferState::Paused);
    assert_eq!(persisted_b.info_hash, info_hash_v1);

    let transport_b = Arc::new(
        SwarmPeerTransport::new(
            make_identity(swarm_id, &node_b, epoch_day, epoch_psk, &roster),
            node_b.paths.clone(),
            &node_b.cfg,
            backend_b.swarm_db().clone(),
            backend_b.catalog_db().clone(),
        )
        .unwrap(),
    );
    transport_b
        .register_peer_pubkey(&node_a.member_id, node_a.signer.public_key_bytes())
        .await
        .unwrap();

    // 5. Tampered piece rejection: rogue authenticated peer flips 1 byte in PieceData.
    let rogue_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rogue_addr = rogue_listener.local_addr().unwrap();
    let rogue_cfg =
        make_identity(swarm_id, &node_a, epoch_day, epoch_psk, &roster).to_noise_config();
    let mut rogue_trust = StaticSwarmTrustVerifier::new(roster.clone());
    rogue_trust.bind_member(&node_b.member_id, node_b.signer.public_key_bytes());
    let rogue_ih = info_hash_v1.clone();
    let rogue_piece0 = payload[..16 * 1024].to_vec();
    let rogue_task = tokio::spawn(async move {
        let (sock, _) = rogue_listener.accept().await.unwrap();
        let mut s = accept_swarm_noise(sock, false, &rogue_cfg, &rogue_trust, Utc::now())
            .await
            .unwrap();
        let _ = read_transport_frame(&mut s).await.unwrap(); // RequestBitfield
        write_transport_frame(
            &mut s,
            &TransportFrame::HaveBitfield {
                info_hash_v1: rogue_ih.clone(),
                piece_count: 10,
                bitfield_b64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [0xFFu8, 0xC0u8],
                ),
            },
        )
        .await
        .unwrap();
        let _ = read_transport_frame(&mut s).await.unwrap(); // RequestPiece(0)
        let mut bad = rogue_piece0;
        bad[42] ^= 0x01;
        write_transport_frame(
            &mut s,
            &TransportFrame::PieceData {
                info_hash_v1: rogue_ih,
                piece_index: 0,
                data: bad,
            },
        )
        .await
        .unwrap();
    });

    backend_b
        .attach_live_transport(Arc::clone(&transport_b))
        .await;
    // Mark downloading temporarily to exercise download_torrent_from_peer against rogue peer.
    backend_b
        .control_transfer(
            &info_hash_v1,
            TransferAction::Resume,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
    let tamper_err = transport_b
        .download_torrent_from_peer(rogue_addr, &info_hash_v1, &built.bytes)
        .await;
    assert!(tamper_err.is_err(), "tampered piece MUST be rejected");
    rogue_task.await.unwrap();
    assert!(
        !node_b
            .paths
            .seeds_dir()
            .join(&info_hash_v1)
            .join("sample-release.mkv")
            .exists(),
        "corrupt piece must never produce a seed file"
    );

    // 6. Real multi-piece download from Node A -> Node B via non-blocking Resume, verifying byte-exact file & Seeding state.
    // Also verify on-demand RequestMetainfo/MetainfoData cache-miss fetch over SwarmNoise!
    let raw_info_sha = {
        let (_, raw_info_opt) =
            monarr_metainfo::bencode::decode_with_raw_info(&built.bytes).unwrap();
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            raw_info_opt.unwrap(),
        ))
    };
    let manifest_payload = monarr_swarm::catalog::ReleaseManifestPayload {
        log_seq: 1,
        info_hash_v1: info_hash_v1.clone(),
        info_hash_v2: meta.info_hash_v2_hex.clone().unwrap(),
        raw_info_sha256: raw_info_sha.clone(),
        title: "Sample Live Transfer 2026".into(),
        clean_title: "sample live transfer 2026".into(),
        category: 2040,
        media_kind: "movie".into(),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season: None,
        episode: None,
        year: Some(2026),
        mediainfo: monarr_swarm::catalog::ManifestMediaInfo::default(),
        tags: vec!["test".into()],
        total_bytes: PAYLOAD_BYTES as u64,
        piece_length: meta.piece_length,
        private: 1,
        info_source: "MONARR-SWARM:test1234".into(),
        files: meta
            .files
            .iter()
            .filter(|f| !f.is_padding)
            .map(|f| monarr_swarm::catalog::ManifestFileEntry {
                rel_path: f.relative_path.to_string_lossy().into_owned(),
                length: f.length,
                pieces_root: f.pieces_root.map(hex::encode).unwrap_or_default(),
            })
            .collect(),
        uploader_id: node_a.member_id.clone(),
        published_at: Utc::now(),
        is_freeleech: true,
        bounty_milli: 1000,
        fulfills_request_id: None,
        supersedes: None,
    };
    let m_a = monarr_swarm::catalog::ReleaseManifest::sign(
        &node_a.signer,
        &swarm_id_hex,
        manifest_payload,
    )
    .unwrap();
    let m_a_json = String::from_utf8(m_a.to_bounded_json().unwrap()).unwrap();
    let rel_in = m_a
        .payload()
        .to_catalog_release_input(m_a_json, m_a.publisher_sig_b64().into())
        .unwrap();
    backend_a
        .catalog_db()
        .upsert_release(rel_in.clone())
        .await
        .unwrap();
    backend_b.catalog_db().upsert_release(rel_in).await.unwrap();
    backend_a
        .catalog_db()
        .put_cached_torrent(raw_info_sha.clone(), built.bytes.clone(), None)
        .await
        .unwrap();

    transport_b.register_peer_addr(addr_a).await;
    let fetched = transport_b
        .fetch_metainfo_from_peers(&info_hash_v1, &raw_info_sha)
        .await
        .unwrap();
    assert_eq!(
        fetched, built.bytes,
        "RequestMetainfo/MetainfoData must return exact verified torrent bytes"
    );
    assert_eq!(
        backend_b
            .catalog_db()
            .get_cached_torrent(raw_info_sha.clone(), None)
            .await
            .unwrap()
            .as_deref(),
        Some(built.bytes.as_slice()),
        "fetched metainfo must be cached locally"
    );

    backend_b
        .control_transfer(
            &info_hash_v1,
            TransferAction::Resume,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(10);
    let done_b = loop {
        let info = backend_b
            .get_transfer(&info_hash_v1)
            .await
            .unwrap()
            .unwrap();
        if info.state == TransferState::Seeding {
            break info;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for background download to finish; state={:?} err={:?}",
            info.state,
            info.error_message
        );
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    };
    assert_eq!(done_b.state, TransferState::Seeding);
    assert_eq!(done_b.progress, 1.0);
    assert_eq!(done_b.downloaded_bytes, PAYLOAD_BYTES as u64);
    assert!(done_b.error_message.is_none());

    let downloaded_bytes = fs::read(
        node_b
            .paths
            .seeds_dir()
            .join(&info_hash_v1)
            .join("sample-release.mkv"),
    )
    .unwrap();
    assert_eq!(
        downloaded_bytes, payload,
        "downloaded file must be byte-exact"
    );

    // 7. Verify uploaded bytes & cross-session 1.05x SwapReceipt credit cap on Node A.
    let cap_bytes = SwapReceiptVerifier::credit_cap_bytes(PAYLOAD_BYTES as u64);
    let info_a_after = backend_a
        .get_transfer(&info_hash_v1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info_a_after.uploaded_bytes, PAYLOAD_BYTES as u64);
    assert!(cap_bytes >= PAYLOAD_BYTES as u64);

    // Also attempt an inflated SwapReceipt from Node B exceeding 1.05x cap and verify clamping.
    let sock_cap = TcpStream::connect(addr_a).await.unwrap();
    let cfg_b = make_identity(swarm_id, &node_b, epoch_day, epoch_psk, &roster).to_noise_config();
    let mut s_cap = connect_swarm_noise(sock_cap, false, &cfg_b, &trust_client, Utc::now())
        .await
        .unwrap();
    let inflated_receipt = monarr_swarm::pos::SwapReceiptRecord::sign(
        &swarm_id_hex,
        meta.info_hash_v2.unwrap(),
        epoch_day,
        &node_a.member_id,
        &node_b.member_id,
        (PAYLOAD_BYTES as u64) * 3,
        "aa".repeat(32),
        [0xEFu8; 32],
        &node_b.signer,
    )
    .unwrap();
    write_transport_frame(
        &mut s_cap,
        &TransportFrame::SwapReceiptNotice {
            receipt_json: serde_json::to_string(&inflated_receipt).unwrap(),
        },
    )
    .await
    .unwrap();
    match read_transport_frame(&mut s_cap).await.unwrap() {
        TransportFrame::SwapReceiptAck {
            accepted,
            credited_bytes,
            ..
        } => {
            assert!(accepted);
            let max_extra = cap_bytes - PAYLOAD_BYTES as u64;
            assert_eq!(
                credited_bytes, max_extra,
                "cross-session credits MUST cap strictly at 1.05x total_bytes"
            );
        }
        other => panic!("expected SwapReceiptAck, got {other:?}"),
    }
    drop(s_cap);

    // 8. Create an escrowed request on Node B, fill it as Node A, run a REAL 2-phase BEP-52 PoS
    //    challenge over SwarmNoise writing into Node B's swarm_pos_journal, then settle!
    let req_svc = SwarmRequestService::new(backend_b.swarm_db().clone());
    backend_b
        .swarm_db()
        .commit_ledger_tx(LedgerTxInput {
            tx_id: "mint-b".into(),
            idem_key: "mint-b".into(),
            epoch_day: epoch_day as i64,
            kind: "MINT".into(),
            ref_id: None,
            quorum_sigs_json: None,
            legs: vec![
                LedgerLegInput {
                    account_id: "SYS:TREASURY_MINT".into(),
                    delta_mbp: -2_000_000,
                },
                LedgerLegInput {
                    account_id: format!("USER:{}", node_b.member_id),
                    delta_mbp: 2_000_000,
                },
            ],
        })
        .await
        .unwrap();
    let t0 = Utc::now().timestamp();
    let req = req_svc
        .create_request(
            CreateRequestInput {
                request_id: "req-live-pos".into(),
                requester_id: node_b.member_id.clone(),
                requester_subtree: "sub-b".into(),
                requester_subnet: SubnetPrefix::v4(198, 51, 100),
                requester_is_vanguard: false,
                media_kind: "movie".into(),
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                season: None,
                episode: None,
                title: "Live Swarm Transfer Test Release".into(),
                peer_notes: None,
                quality_contract: QualityContract::default(),
                amount_mbp: 1_000_000,
            },
            t0,
        )
        .await
        .unwrap();
    assert_eq!(req.status, "open");
    req_svc
        .submit_fill(
            SubmitFillInput {
                request_id: "req-live-pos".into(),
                fulfiller_id: node_a.member_id.clone(),
                fulfiller_subtree: "sub-a".into(),
                fulfiller_subnet: SubnetPrefix::v4(203, 0, 113),
                info_hash_v1: info_hash_v1.clone(),
                probe_json: json!({
                    "streams": [
                        { "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080 },
                        { "codec_type": "audio", "codec_name": "flac", "channels": 2 }
                    ]
                }),
                total_bytes: PAYLOAD_BYTES as u64,
                file_names: vec!["sample-release.mkv".into()],
                authority_guard: None,
            },
            t0,
        )
        .await
        .unwrap();

    // Execute real 2-phase BEP-52 PoS over SwarmNoise against Node A (8 distinct pieces).
    let pos_outcome = transport_b
        .issue_pos_challenge_with_metainfo(
            addr_a,
            &meta,
            vec![0, 1, 2, 3, 4, 5, 6, 7],
            5_000,
            &witnesses[1].0,
        )
        .await
        .unwrap();
    assert_eq!(pos_outcome.outcome, "pass");
    assert_eq!(pos_outcome.seeder_id, node_a.member_id);
    assert!(!pos_outcome.witness_sig_b64.is_empty());

    // A second kind of observation reuses the actual transport and verified
    // peer but must remain separate from the request journal and budget.
    {
        use monarr_swarm::peer_transport::{RescueProbe, DOMAIN_RESCUE_PROBE};
        use monarr_swarm::rewards::{Grant, Member, Policy, PolicyTerms};
        use monarr_swarm_crypto::SigEnvelope;
        // The small regression fixture is below the funding floor. For the
        // timed qualification, add a separate eligible file to the same seed.
        let built = if timed {
            use std::io::Write;
            let path = source_dir.join("eligible.mkv");
            let mut out = fs::File::create(&path).unwrap();
            let mut block = deterministic_payload(16384);
            for n in 0..(65 * 64u32) {
                block[..4].copy_from_slice(&n.to_le_bytes());
                out.write_all(&block).unwrap();
            }
            out.write_all(&[1; 73]).unwrap();
            drop(out);
            let eligible =
                build_swarm_torrent(path.clone(), swarm_id_short, "Monarr-Swarm/1.0".into())
                    .unwrap();
            let hash = TorrentMetainfo::from_bytes(&eligible.bytes)
                .unwrap()
                .info_hash_v1_hex;
            let dir = node_a.paths.seeds_dir().join(&hash);
            fs::create_dir_all(&dir).unwrap();
            fs::rename(path, dir.join("eligible.mkv")).unwrap();
            let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(
                eligible.bytes.clone(),
            ));
            req.paused = true;
            backend_a.add_transfer(req).await.unwrap();
            backend_a
                .control_transfer(&hash, TransferAction::Recheck, DeletePolicy::TorrentOnly)
                .await
                .unwrap();
            eligible
        } else {
            built
        };
        let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
        let t0 = Utc::now().timestamp();
        let issuer = &witnesses[3].0;
        let member = Member {
            swarm_id: swarm_id_hex.clone(),
            member_id: node_a.member_id.clone(),
            member_key: node_a.signer.public_key_b64(),
            issuer_key: issuer.public_key_b64(),
            lease_id: node_a.lease_id.to_string(),
            profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
        };
        let terms = PolicyTerms {
            swarm_id: swarm_id_hex.clone(),
            issuer_key: member.issuer_key.clone(),
            authority_key: witnesses[4].0.public_key_b64(),
            witness_keys: witnesses[1..3]
                .iter()
                .map(|(sk, _)| sk.public_key_b64())
                .collect(),
            valid_from: t0 - 5,
            expires_at: t0 + 300,
            posting_allowed: timed,
            require_coverage: false,
            member_daily_mbp: 5000,
            subnet_daily_mbp: 10000,
            swarm_daily_mbp: 20000,
        };
        let policy = Policy {
            signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        };
        let grant = Grant {
            reservation_id: "2a".repeat(16),
            policy_digest: policy.terms.commitment().unwrap(),
            member_id: member.member_id.clone(),
            member_key: member.member_key.clone(),
            swarm_id: swarm_id_hex.clone(),
            edition_id: "33".repeat(32),
            generation: meta.info_hash_v2_hex.clone().unwrap(),
            info_hash_v1: meta.info_hash_v1_hex.clone(),
            pieces_root: hex::encode(meta.files[0].pieces_root.unwrap()),
            size_bytes: meta.total_size,
            piece_bytes: meta.piece_length as u32,
            pack: None,
            audio_or_ebook: false,
            bonus_limit_mbp: None,
            coverage_v1: None,
            verified_at_acceptance: 1,
            subnet_tag: "66".repeat(32),
            accepted_at: t0,
            qualified_at: t0,
            term_end: t0 + 180,
        };
        let approval =
            SigEnvelope::sign(issuer, DOMAIN_RESCUE_PROBE, &swarm_id_hex, grant.clone()).unwrap();
        let probe = |member, approval| RescueProbe {
            member,
            policy: &policy,
            approval,
            deadline_ms: 1200,
        };
        let second = make_node(
            &tmp.path().join("closing-observer"),
            &swarm_id_hex,
            StandingState::Active,
            &witnesses,
        )
        .await;
        let backend = second.module.ensure_opened().await.unwrap();
        let closing = SwarmPeerTransport::new(
            make_identity(swarm_id, &second, epoch_day, epoch_psk, &roster),
            second.paths.clone(),
            &second.cfg,
            backend.swarm_db().clone(),
            backend.catalog_db().clone(),
        )
        .unwrap();
        closing
            .register_peer_pubkey(&node_a.member_id, node_a.signer.public_key_bytes())
            .await
            .unwrap();
        transport_a
            .register_peer_pubkey(&second.member_id, second.signer.public_key_bytes())
            .await
            .unwrap();
        let mut checks = vec![];
        for ((observer, _), source) in witnesses[1..3].iter().zip([transport_b.as_ref(), &closing])
        {
            if timed && !checks.is_empty() {
                tokio::time::sleep(StdDuration::from_secs(24)).await;
            }
            let check = source
                .observe_rescue_service(addr_a, &built.bytes, probe(&member, &approval), observer)
                .await
                .unwrap();
            check.verify(&policy.terms, &grant, &member).unwrap();
            assert_eq!(check.observation.samples.len(), 8);
            assert_eq!(check.observation.witness_key, observer.public_key_b64());
            assert!(!serde_json::to_string(&check).unwrap().contains("\"data\""));
            checks.push(check);
        }
        assert_ne!(
            checks[0].observation.challenge_id,
            checks[1].observation.challenge_id
        );
        if timed {
            use monarr_swarm::rewards::{
                allocation::{Review, Trust},
                Award,
            };
            let start = checks[0].observation.at;
            let end = checks[1].observation.at;
            assert!(end - start >= 24);
            let award = Award {
                id: "41".repeat(16),
                lease_id: member.lease_id.clone(),
                profile_id: member.profile_id.clone(),
                prior_service_seconds: 0,
                authorized_mbp: monarr_swarm_econ::mint::rescue_supplement_mbp_per_hour(
                    grant.size_bytes,
                    grant.audio_or_ebook,
                    grant.verified_at_acceptance,
                ) * (end - start)
                    / 3600,
                grant: grant.clone(),
                opening: checks[0].clone(),
                closing: checks[1].clone(),
                approved_at: end,
                valid_until: end + 120,
                continuously_authorized: true,
                reviewed_full_edition: true,
                service_confirmed: true,
                member_used_mbp: 0,
                subnet_used_mbp: 0,
                swarm_used_mbp: 0,
            };
            let review = Review {
                signature: issuer.sign_b64(&award.review_bytes().unwrap()),
                award,
            };
            let trust = Trust {
                swarm_id: swarm_id_hex.clone(),
                issuer_key: member.issuer_key.clone(),
                authority_key: policy.terms.authority_key.clone(),
                daily_mbp: 100,
                require_assignments: false,
                require_bound_review: false,
                funded_mbp: None,
                batch_only: false,
            };
            let mut budget = rusqlite::Connection::open_in_memory().unwrap();
            trust.initialize(&mut budget).unwrap();
            let preview = trust.reserve(&mut budget, &policy, &review, None).unwrap();
            assert!(preview.claim.is_none() && preview.amount_mbp > 0);
            let posted = trust
                .reserve(&mut budget, &policy, &review, Some(&witnesses[4].0))
                .unwrap();
            let replay = trust
                .reserve(&mut budget, &policy, &review, Some(&witnesses[4].0))
                .unwrap();
            assert!(!posted.replayed && replay.replayed);
            assert_eq!(
                posted.claim.unwrap().signature,
                replay.claim.unwrap().signature
            );
            assert_eq!(
                budget
                    .query_row("SELECT COUNT(*) FROM swarm_ledger_tx", [], |r| r
                        .get::<_, usize>(0))
                    .unwrap(),
                1
            );
        }
        checks[0].observation.samples[0].leaf = "00".repeat(32);
        assert!(checks[0].verify(&policy.terms, &grant, &member).is_err());
        assert!(transport_b
            .observe_rescue_service(addr_a, &built.bytes, probe(&member, &approval), issuer)
            .await
            .is_err());
        let mut stale = member.clone();
        stale.lease_id = Uuid::new_v4().to_string();
        assert!(transport_b
            .observe_rescue_service(
                addr_a,
                &built.bytes,
                probe(&stale, &approval),
                &witnesses[1].0
            )
            .await
            .is_err());
        let mut changed = approval.clone();
        changed.payload.edition_id = "42".repeat(32);
        assert!(transport_b
            .observe_rescue_service(
                addr_a,
                &built.bytes,
                probe(&member, &changed),
                &witnesses[2].0
            )
            .await
            .is_err());
    }

    // Settle the escrowed bounty at t0 + 72h using the real swarm_pos_journal row!
    match req_svc
        .evaluate_pos_hold("req-live-pos", t0 + 72 * SECS_PER_HOUR)
        .await
        .unwrap()
    {
        PosHoldEvaluation::Settled {
            pos_passed,
            pos_total,
            ..
        } => {
            assert_eq!(pos_passed, 1);
            assert_eq!(pos_total, 1);
        }
        other => panic!("expected Settled after real PoS pass, got {other:?}"),
    }
    assert_eq!(
        req_svc.ledger_residual_mbp().await.unwrap(),
        0,
        "ledger SUM(delta_mbp) must remain strictly 0"
    );

    cancel_a.cancel();
    let _ = accept_task.await;

    // Release all DB actor clones so EXCLUSIVE locks drop before reopening with rusqlite directly.
    drop(req_svc);
    drop(transport_a);
    drop(transport_b);
    drop(backend_a);
    drop(backend_b);

    // Close DBs cleanly, then inspect persisted SQLite rows directly (zero lock contention!).
    node_a
        .module
        .shutdown_graceful(StdDuration::from_secs(2))
        .await;
    node_b
        .module
        .shutdown_graceful(StdDuration::from_secs(2))
        .await;

    // Confirm zero lingering *-shm files under both nodes right after graceful shutdown.
    for path in [&node_a.paths, &node_b.paths] {
        for entry in fs::read_dir(path.root()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with("-shm"), "unexpected -shm file: {name}");
        }
    }

    let conn_a = rusqlite::Connection::open(node_a.paths.swarm_db_path()).unwrap();
    conn_a
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
        .unwrap();
    let (receipt_count, total_credited, subnet_bucket): (i64, i64, String) = conn_a
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(credited_bytes), 0), MIN(subnet_bucket) \
             FROM swarm_swap_receipts WHERE info_hash_v1=?1 AND uploader_id=?2 AND downloader_id=?3",
            rusqlite::params![info_hash_v1, node_a.member_id, node_b.member_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(receipt_count, 2);
    assert_eq!(total_credited as u64, cap_bytes);
    assert_eq!(subnet_bucket, "127.0.0.0/24");

    let conn_b = rusqlite::Connection::open(node_b.paths.swarm_db_path()).unwrap();
    conn_b
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
        .unwrap();
    let (pos_outcome_db, pos_sig_db): (String, String) = conn_b
        .query_row(
            "SELECT outcome, witness_sig_b64 FROM swarm_pos_journal WHERE challenge_id=?1",
            [pos_outcome.challenge_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pos_outcome_db, "pass");
    assert_eq!(
        conn_b
            .query_row("SELECT COUNT(*) FROM swarm_pos_journal", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        1
    );
    assert_eq!(pos_sig_db, pos_outcome.witness_sig_b64);
    drop(conn_a);
    drop(conn_b);

    // Still zero *-shm files after EXCLUSIVE readback.
    for path in [&node_a.paths, &node_b.paths] {
        for entry in fs::read_dir(path.root()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with("-shm"), "unexpected -shm file: {name}");
        }
    }
}

#[tokio::test]
async fn drive_download_falls_back_past_zero_piece_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let swarm_id = [0x44u8; 32];
    let swarm_id_hex = hex::encode(swarm_id);
    let epoch_day = Utc::now().timestamp().div_euclid(86_400) as u64;
    let epoch_psk = [0x66u8; 32];
    let witnesses = make_roster(4);
    let roster: Vec<SwarmSupernodeCert> = witnesses.iter().map(|(_, c)| c.clone()).collect();

    let src_dir = tmp.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let payload_path = src_dir.join("fallback-release.mkv");
    let payload = deterministic_payload(PAYLOAD_BYTES);
    fs::write(&payload_path, &payload).unwrap();
    let built = build_swarm_torrent(
        payload_path.clone(),
        &swarm_id_hex[..16],
        "Monarr-Swarm/1.0".to_string(),
    )
    .unwrap();
    let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
    let ih = meta.info_hash_v1_hex.clone();

    let empty = make_node(
        &tmp.path().join("empty"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let seeder = make_node(
        &tmp.path().join("seeder"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let leecher = make_node(
        &tmp.path().join("leecher"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;

    let seeder_dir = seeder.paths.seeds_dir().join(&ih);
    fs::create_dir_all(&seeder_dir).unwrap();
    fs::rename(&payload_path, seeder_dir.join("fallback-release.mkv")).unwrap();

    let b_empty = empty.module.ensure_opened().await.unwrap();
    let b_seeder = seeder.module.ensure_opened().await.unwrap();
    let b_leecher = leecher.module.ensure_opened().await.unwrap();

    let t_empty = Arc::new(
        SwarmPeerTransport::new(
            make_identity(swarm_id, &empty, epoch_day, epoch_psk, &roster),
            empty.paths.clone(),
            &empty.cfg,
            b_empty.swarm_db().clone(),
            b_empty.catalog_db().clone(),
        )
        .unwrap(),
    );
    let t_seeder = Arc::new(
        SwarmPeerTransport::new(
            make_identity(swarm_id, &seeder, epoch_day, epoch_psk, &roster),
            seeder.paths.clone(),
            &seeder.cfg,
            b_seeder.swarm_db().clone(),
            b_seeder.catalog_db().clone(),
        )
        .unwrap(),
    );
    let t_leecher = Arc::new(
        SwarmPeerTransport::new(
            make_identity(swarm_id, &leecher, epoch_day, epoch_psk, &roster),
            leecher.paths.clone(),
            &leecher.cfg,
            b_leecher.swarm_db().clone(),
            b_leecher.catalog_db().clone(),
        )
        .unwrap(),
    );

    t_empty
        .register_peer_pubkey(&leecher.member_id, leecher.signer.public_key_bytes())
        .await
        .unwrap();
    t_seeder
        .register_peer_pubkey(&leecher.member_id, leecher.signer.public_key_bytes())
        .await
        .unwrap();
    t_leecher
        .register_peer_pubkey(&empty.member_id, empty.signer.public_key_bytes())
        .await
        .unwrap();
    t_leecher
        .register_peer_pubkey(&seeder.member_id, seeder.signer.public_key_bytes())
        .await
        .unwrap();

    let addr_empty = t_empty.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let addr_seeder = t_seeder.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    b_empty.attach_live_transport(Arc::clone(&t_empty)).await;
    b_seeder.attach_live_transport(Arc::clone(&t_seeder)).await;
    b_leecher
        .attach_live_transport(Arc::clone(&t_leecher))
        .await;

    let mut add_seeder =
        AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes.clone()));
    add_seeder.paused = true;
    b_seeder.add_transfer(add_seeder).await.unwrap();
    b_seeder
        .control_transfer(&ih, TransferAction::Recheck, DeletePolicy::TorrentOnly)
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let c1 = cancel.clone();
    let c2 = cancel.clone();
    let h1 = tokio::spawn(async move {
        let _ = t_empty.run_accept_loop(c1).await;
    });
    let h2 = tokio::spawn(async move {
        let _ = t_seeder.run_accept_loop(c2).await;
    });

    // register_peer_addr inserts newest-first, so registering empty last guarantees
    // drive_download_inner dials the 0-piece peer first and must fall back to seeder.
    t_leecher.register_peer_addr(addr_seeder).await;
    t_leecher.register_peer_addr(addr_empty).await;

    let mut add_leecher =
        AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes));
    add_leecher.paused = false;
    b_leecher.add_transfer(add_leecher).await.unwrap();

    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(10);
    loop {
        let row = b_leecher.get_transfer(&ih).await.unwrap().unwrap();
        if row.state == TransferState::Seeding {
            assert!((row.progress - 1.0).abs() < 1e-9);
            assert_eq!(row.downloaded_bytes, PAYLOAD_BYTES as u64);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "leecher did not fall back to seeder before timeout: {row:?}"
        );
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }

    assert_eq!(
        fs::read(
            leecher
                .paths
                .seeds_dir()
                .join(&ih)
                .join("fallback-release.mkv")
        )
        .unwrap(),
        payload
    );
    cancel.cancel();
    let _ = h1.await;
    let _ = h2.await;
}

#[tokio::test]
async fn stalled_peer_times_out_and_pause_cancels_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let swarm_id = [0x22u8; 32];
    let swarm_id_hex = hex::encode(swarm_id);
    let epoch_day = Utc::now().timestamp().div_euclid(86_400) as u64;
    let epoch_psk = [0x77u8; 32];
    let witnesses = make_roster(4);
    let roster: Vec<SwarmSupernodeCert> = witnesses.iter().map(|(_, c)| c.clone()).collect();

    let src_dir = tmp.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let payload_path = src_dir.join("stalled-release.mkv");
    fs::write(&payload_path, deterministic_payload(PAYLOAD_BYTES)).unwrap();
    let built = build_swarm_torrent(
        payload_path,
        &swarm_id_hex[..16],
        "Monarr-Swarm/1.0".to_string(),
    )
    .unwrap();
    let meta = TorrentMetainfo::from_bytes(&built.bytes).unwrap();
    let ih = meta.info_hash_v1_hex.clone();

    let leecher = make_node(
        &tmp.path().join("leecher"),
        &swarm_id_hex,
        StandingState::Active,
        &witnesses,
    )
    .await;
    let b_leecher = leecher.module.ensure_opened().await.unwrap();
    let mut id_leecher = make_identity(swarm_id, &leecher, epoch_day, epoch_psk, &roster);
    id_leecher.handshake_timeout = StdDuration::from_millis(300);
    let t_leecher = Arc::new(
        SwarmPeerTransport::new(
            id_leecher,
            leecher.paths.clone(),
            &leecher.cfg,
            b_leecher.swarm_db().clone(),
            b_leecher.catalog_db().clone(),
        )
        .unwrap()
        .with_frame_io_timeout(StdDuration::from_millis(300)),
    );

    // Blackhole listener accepts TCP and holds it open silently forever.
    let blackhole = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bh_addr = blackhole.local_addr().unwrap();
    let bh_cancel = CancellationToken::new();
    let bh_c = bh_cancel.clone();
    let bh_task = tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            tokio::select! {
                _ = bh_c.cancelled() => break,
                res = blackhole.accept() => {
                    if let Ok((s, _)) = res {
                        sockets.push(s);
                    } else {
                        break;
                    }
                }
            }
        }
    });

    t_leecher.register_peer_addr(bh_addr).await;
    b_leecher
        .attach_live_transport(Arc::clone(&t_leecher))
        .await;

    let mut add_req = AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes));
    add_req.paused = false;
    b_leecher.add_transfer(add_req).await.unwrap();

    // 1. Pause cancels the in-flight stalled download immediately and allows immediate Resume.
    tokio::time::sleep(StdDuration::from_millis(50)).await;
    let pause_t0 = std::time::Instant::now();
    b_leecher
        .control_transfer(&ih, TransferAction::Pause, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    assert!(pause_t0.elapsed() < StdDuration::from_millis(500));
    let paused_row = b_leecher.get_transfer(&ih).await.unwrap().unwrap();
    assert_eq!(paused_row.state, TransferState::Paused);

    // 2. Resume against the silent blackhole times out cleanly and records last_error.
    b_leecher
        .control_transfer(&ih, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(20);
    loop {
        let row = b_leecher.get_transfer(&ih).await.unwrap().unwrap();
        if row.error_message.is_some() {
            let msg = row.error_message.unwrap().to_ascii_lowercase();
            assert!(
                msg.contains("timed out") || msg.contains("timeout") || msg.contains("handshake"),
                "expected timeout/handshake error, got: {msg}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stalled peer never surfaced error_message: {row:?}"
        );
        tokio::time::sleep(StdDuration::from_millis(100)).await;
    }

    bh_cancel.cancel();
    let _ = bh_task.await;
}

#[tokio::test]
async fn resume_and_recheck_require_finished_files_even_with_every_piece() {
    let tmp = tempfile::tempdir().unwrap();
    let swarm_id = [0x44u8; 32];
    let hex_id = hex::encode(swarm_id);
    let witnesses = make_roster(4);
    let roster: Vec<_> = witnesses.iter().map(|(_, c)| c.clone()).collect();
    let node = make_node(tmp.path(), &hex_id, StandingState::Active, &witnesses).await;
    let backend = node.module.ensure_opened().await.unwrap();
    let identity = make_identity(
        swarm_id,
        &node,
        Utc::now().timestamp().div_euclid(86_400) as u64,
        [0x66; 32],
        &roster,
    );
    let transport = Arc::new(
        SwarmPeerTransport::new(
            identity,
            node.paths.clone(),
            &node.cfg,
            backend.swarm_db().clone(),
            backend.catalog_db().clone(),
        )
        .unwrap(),
    );
    backend.attach_live_transport(transport).await;

    let source = tmp.path().join("fixture.mkv");
    let bytes = deterministic_payload(PAYLOAD_BYTES);
    fs::write(&source, &bytes).unwrap();
    let torrent =
        build_swarm_torrent(source, &hex_id[..16], "Monarr-Swarm/1.0".to_string()).unwrap();
    let meta = TorrentMetainfo::from_bytes(&torrent.bytes).unwrap();
    let hash = &meta.info_hash_v1_hex;
    let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent.bytes));
    req.paused = true;
    backend.add_transfer(req).await.unwrap();
    let seed_dir = node.paths.seeds_dir().join(hash);
    let parts = seed_dir.join(".parts");
    fs::create_dir_all(&parts).unwrap();
    for (index, data) in bytes.chunks(meta.piece_length as usize).enumerate() {
        fs::write(parts.join(format!("{index}.part")), data).unwrap();
    }
    for action in [TransferAction::Recheck, TransferAction::Resume] {
        backend
            .control_transfer(hash, action, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        let info = backend.get_transfer(hash).await.unwrap().unwrap();
        assert_eq!(info.pieces_have, info.pieces_num);
        assert_eq!(info.state, TransferState::Error);
        assert!(info.error_message.unwrap().contains("finished files"));
    }
    let dest = seed_dir.join("fixture.mkv");
    fs::write(&dest, [&bytes[..], &[0]].concat()).unwrap();
    backend
        .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap_err();
    // Preview only. The conflicting file, the saved parts and the transfer
    // generation must all remain intact until a separate apply.
    let repairs = || node.module.dispatch("file_repairs", json!({}), None, None);
    let command = |generation: serde_json::Value, dry: bool| {
        node.module.dispatch(
            "rebuild_files",
            json!({"info_hash":hash,"generation":generation,"dry_run":dry}),
            None,
            None,
        )
    };
    // Older layouts hold several physical fragments for one logical file.
    // They must stay recoverable rather than being copied into a second file.
    let legacy = repairs().await.unwrap()["repairs"][0].clone();
    assert_eq!(legacy["can_rebuild"], false);
    assert!(command(legacy["generation"].clone(), true).await.is_err());
    assert!(command(legacy["generation"].clone(), false).await.is_err());
    for (index, data) in bytes.chunks(meta.piece_length as usize).enumerate() {
        let piece = parts.join(format!("{index}.part"));
        assert_eq!(fs::read(&piece).unwrap(), data);
        fs::remove_file(piece).unwrap();
    }

    // Simulate interruption after downloading the final range into the new
    // per-file slot. Publication must reuse this exact inode.
    let incoming = parts.join(format!(
        "{}-{}.incoming",
        hex::encode(meta.files[0].pieces_root.unwrap()),
        bytes.len()
    ));
    fs::write(&incoming, &bytes).unwrap();
    let owner = incoming.with_extension("owner");
    fs::hard_link(&incoming, &owner).unwrap();
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&incoming).unwrap());
    let first = repairs().await.unwrap()["repairs"][0].clone();
    assert_eq!(first["can_rebuild"], true);
    let preview = command(first["generation"].clone(), true).await.unwrap();
    assert_eq!(preview["file_count"], 1);
    assert_eq!(preview["destination"], json!(seed_dir));
    assert_eq!(preview["required_bytes"], 0);
    assert_eq!(repairs().await.unwrap()["repairs"][0], first);
    let conflict = command(first["generation"].clone(), false).await.unwrap();
    let outcome = || async {
        tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                let row = repairs().await.unwrap()["repairs"][0].clone();
                if row["repair_status"] != "running" {
                    break row;
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    };
    let failed = outcome().await;
    assert_eq!(failed["operation_id"], conflict["operation_id"]);
    assert_eq!(failed["repair_status"], "failed");
    assert!(failed["message"].as_str().unwrap().contains("different"));
    assert_eq!(fs::read(&dest).unwrap(), [&bytes[..], &[0]].concat());
    assert_eq!(fs::read(&incoming).unwrap(), bytes);
    fs::remove_file(&dest).unwrap();
    fs::write(parts.join("unrelated"), b"keep").unwrap();
    let request = failed["generation"].clone();
    let started = command(request.clone(), false).await.unwrap();
    let final_row = outcome().await;
    assert_eq!(final_row["operation_id"], started["operation_id"]);
    assert_eq!(final_row["repair_status"], "finished");
    assert_eq!(final_row["can_rebuild"], false);
    assert_eq!(
        backend.get_transfer(hash).await.unwrap().unwrap().state,
        TransferState::Paused
    );
    assert_eq!(fs::read(&dest).unwrap(), bytes);
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(&dest).unwrap()),
        inode
    );
    assert!(!incoming.exists() && !owner.exists());
    assert_eq!(fs::read(parts.join("unrelated")).unwrap(), b"keep");
    let retry = command(request, false).await.unwrap();
    assert_eq!(retry["operation_id"], started["operation_id"]);
    assert_eq!(retry["existing"], true);
    assert_eq!(retry["repair_status"], "finished");
    backend
        .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    assert_eq!(
        backend.get_transfer(hash).await.unwrap().unwrap().state,
        TransferState::Seeding
    );
}
