use super::*;
use monarr_bt::swarm_noise::{StaticSwarmTrustVerifier, SwarmNoiseStream};
use monarr_swarm_crypto::{generate_x25519_pubkey_b64, AlgId};

mod cutover;

type Witnesses = Vec<(SwarmSigningKey, SwarmSupernodeCert)>;

fn witnesses() -> Witnesses {
    witnesses_at(4, Utc::now() - chrono::Duration::days(1))
}

fn witnesses_at(count: u8, issued: DateTime<Utc>) -> Witnesses {
    (1..=count)
        .map(|i| {
            let key = SwarmSigningKey::generate().unwrap();
            let cert = SwarmSupernodeCert::new_uniform(
                Uuid::new_v4(),
                key.public_key_b64(),
                generate_x25519_pubkey_b64().unwrap(),
                hex::encode([i; 32]),
                10,
                issued,
            );
            (key, cert)
        })
        .collect()
}

fn issue(
    witnesses: &Witnesses,
    revision: u32,
    previous: Option<&SwarmTransportIdentity>,
) -> SwarmTransportIdentity {
    issue_in([33; 32], witnesses, revision, previous)
}

fn issue_in(
    swarm_id: [u8; 32],
    witnesses: &Witnesses,
    revision: u32,
    previous: Option<&SwarmTransportIdentity>,
) -> SwarmTransportIdentity {
    let member_cert_id = previous
        .map(|p| Uuid::parse_str(&p.member_id).unwrap())
        .unwrap_or_else(Uuid::new_v4);
    let issued_at = Utc::now() - chrono::Duration::seconds(if previous.is_some() { 5 } else { 60 });
    let day = Utc::now().timestamp().div_euclid(86400) as u64;
    let mut lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: hex::encode(swarm_id),
        lease_id: Uuid::new_v4(),
        member_cert_id,
        cluster_anchor_cert_id: witnesses[0].1.cert_id,
        sponsor_cert_id: Some(witnesses[0].1.cert_id),
        standing_state: StandingState::Active,
        issued_at,
        expires_at: issued_at + chrono::Duration::hours(3),
        operational_epoch_day: day,
        operational_epoch_rev: revision,
        sealed_epoch_psk_b64: None,
        witness_sigs: Vec::new(),
    };
    let threshold = monarr_swarm_crypto::certs::adaptive_witness_quorum(witnesses.len())
        .unwrap()
        .threshold;
    lease
        .sign_witnesses(&witnesses[1..=threshold].iter().collect::<Vec<_>>())
        .unwrap();
    SwarmTransportIdentity {
        swarm_id,
        member_id: member_cert_id.to_string(),
        local_signer: previous
            .map(|p| p.local_signer.clone())
            .unwrap_or_else(|| SwarmSigningKey::generate().unwrap()),
        standing_lease_b64: lease.encode().unwrap(),
        epoch_psk: [revision as u8 + 1; 32],
        prev_epoch_psk: None,
        epoch_day: day,
        witness_roster: witnesses.iter().map(|(_, cert)| cert.clone()).collect(),
        revocation_delta_seq: 0,
        sunset_policy: None,
        handshake_timeout: Duration::from_secs(2),
        is_revoked: None,
    }
}

// Isolate lease and rollover checks in fixtures without an installed profile.
impl SwarmPeerTransport {
    fn update_membership(&self, identity: SwarmTransportIdentity) -> Result<()> {
        self.replace_membership(identity, None)
    }
}

fn server(identity: &SwarmTransportIdentity, dir: &tempfile::TempDir) -> Arc<SwarmPeerTransport> {
    let paths = SwarmPaths::new(dir.path().join("pool"));
    paths.ensure_dirs_0700().unwrap();
    let db = SwarmDb::open(&paths.swarm_db_path()).unwrap();
    let catalog = SwarmCatalogDb::open(&paths.catalog_db_path()).unwrap();
    let transport = SwarmPeerTransport::new(
        identity.clone(),
        paths,
        &SwarmConfig::default(),
        db,
        catalog,
    )
    .unwrap();
    transport.update_membership(identity.clone()).unwrap();
    Arc::new(transport)
}

async fn connect(
    address: SocketAddr,
    client: &SwarmTransportIdentity,
    server: &SwarmTransportIdentity,
) -> Result<SwarmNoiseStream<TcpStream>> {
    let mut trusted = StaticSwarmTrustVerifier::new(client.witness_roster.clone());
    trusted.bind_member(&server.member_id, server.local_signer.public_key_bytes());
    connect_swarm_noise(
        TcpStream::connect(address).await?,
        false,
        &client.to_noise_config(),
        &trusted,
        Utc::now(),
    )
    .await
}

// A protocol error is a deterministic application-level response without a payload.
async fn roundtrip(stream: &mut SwarmNoiseStream<TcpStream>) -> Result<()> {
    write_transport_frame(
        stream,
        &TransportFrame::PosChallenge {
            challenge_id: "unpaired".into(),
            info_hash_v1: "00".repeat(20),
            piece_indices: vec![0],
            nonce_hex: "01".repeat(32),
            witness_id: "test".into(),
            deadline_ms: 500,
        },
    )
    .await?;
    let reply = read_transport_frame_bounded(stream, Duration::from_secs(2), None).await?;
    assert!(matches!(reply, TransportFrame::Error {code, ..} if code == "POS_PHASE_ORDER"));
    Ok(())
}

#[tokio::test]
async fn pos_wake_cannot_authorize_a_paused_replaced_or_frozen_seed() {
    let dir = tempfile::tempdir().unwrap();
    let identity = issue(&witnesses(), 0, None);
    let server = server(&identity, &dir);
    let source = dir.path().join("seed.mkv");
    fs::write(&source, [7u8; 123]).unwrap();
    let built = monarr_maker::build_swarm_torrent(
        source.clone(),
        &identity.swarm_id_hex()[..16],
        "Monarr-Swarm/1.0".into(),
    )
    .unwrap();
    let meta = validate_swarm_metainfo(&built.bytes, &server.bt_cfg).unwrap();
    assert_eq!(meta.pieces_v1.len(), 1);
    let hash = meta.info_hash_v1_hex.clone();
    let seeds = server.paths.seeds_dir().join(&hash);
    ensure_dir_0700(&seeds).unwrap();
    fs::rename(source, seeds.join(&meta.files[0].relative_path)).unwrap();
    crate::ingest::persist_swarm_torrent_0600(&server.paths.torrents_dir(), &hash, &built.bytes)
        .unwrap();
    server
        .swarm_db
        .call_conn(move |c| {
            c.execute(
                "INSERT INTO swarm_staged_torrents
                 (info_hash_v1,info_hash_v2,total_bytes,added_at,state,verified_pieces,
                  total_pieces,verified_map,generation)
                 VALUES (?1,?2,?3,unixepoch(),'seeding',1,1,X'80','00000000000000000000000000000001')",
                params![meta.info_hash_v1_hex, meta.info_hash_v2_hex, meta.total_size],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await
        .unwrap();
    let change = async |sql: &'static str| {
        let changed = server
            .swarm_db
            .call_conn(move |c| c.execute(sql, []).map_err(db_err))
            .await
            .unwrap();
        assert_eq!(changed, 1);
    };
    let wake = async || {
        let id = Uuid::new_v4().simple().to_string();
        let (ticket, _) = server.handle_pos_wake(&id, &hash).await.unwrap();
        (id, ticket)
    };
    let nonce = "42".repeat(32);
    assert_eq!(server.serve_piece(&hash, 0).await.unwrap(), [7u8; 123]);
    assert_eq!(server.build_bitfield(&hash).await.unwrap().0, 1);
    let (id, mut expired) = wake().await;
    expired.started -= Duration::from_millis(POS_WAKE_BUDGET_MS + 1);
    assert!(matches!(
        server.handle_pos_challenge(&id, &expired, &[0], &nonce, &identity).await,
        Err(MonarrError::Policy(reason)) if reason == "proof wake expired"
    ));
    let (id, first) = wake().await;
    let proof = server
        .handle_pos_challenge(&id, &first, &[0], &nonce, &identity)
        .await
        .unwrap();
    assert!(
        matches!(proof, TransportFrame::PosResponse { block_proofs, .. }
        if block_proofs.len() == 1 && block_proofs[0].data == [7u8; 123])
    );

    // Isolate pause from replacement. The second rejection must hold even
    // with an active seed, unchanged metainfo and the original payload.
    let (id, old) = wake().await;
    change("UPDATE swarm_staged_torrents SET state='paused'").await;
    assert!(server.serve_piece(&hash, 0).await.is_err());
    assert!(server.build_bitfield(&hash).await.is_err());
    assert!(matches!(
        server
            .handle_pos_challenge(&id, &old, &[0], &nonce, &identity)
            .await,
        Err(MonarrError::Policy(reason)) if reason == "transfer is not serving"
    ));
    change(
        "UPDATE swarm_staged_torrents SET state='seeding',generation='00000000000000000000000000000002'",
    )
    .await;
    assert!(matches!(
        server
            .handle_pos_challenge(&id, &old, &[0], &nonce, &identity)
            .await,
        Err(MonarrError::Policy(reason)) if reason == "transfer changed during request"
    ));
    let (id, fresh) = wake().await;
    assert!(matches!(
        server
            .handle_pos_challenge(&id, &fresh, &[0], &nonce, &identity)
            .await,
        Ok(TransportFrame::PosResponse { .. })
    ));
    assert_eq!(server.serve_piece(&hash, 0).await.unwrap(), [7u8; 123]);
    let (id, frozen) = wake().await;
    change("UPDATE swarm_controls SET cryo=1 WHERE singleton=1").await;
    assert!(server.serve_piece(&hash, 0).await.is_err());
    assert!(server.build_bitfield(&hash).await.is_err());
    let uploaded: i64 = server
        .swarm_db
        .call_conn(|c| {
            c.query_row(
                "SELECT uploaded_bytes FROM swarm_staged_torrents",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)
        })
        .await
        .unwrap();
    assert_eq!(uploaded, 2 * 123);
    assert!(matches!(
        server
            .handle_pos_challenge(&id, &frozen, &[0], &nonce, &identity)
            .await,
        Err(MonarrError::Policy(reason)) if reason == "Cryo-Freeze active"
    ));
}

#[tokio::test]
async fn live_renewal_and_rollover_preserve_listener_and_peer_directory() {
    let dir = tempfile::tempdir().unwrap();
    let mut roster = witnesses();
    let first = issue(&roster, 0, None);
    let peer = issue(&roster, 0, None);
    let transport = server(&first, &dir);
    transport
        .register_peer_pubkey(&peer.member_id, peer.local_signer.public_key_bytes())
        .await
        .unwrap();
    let address = transport
        .bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let accept = tokio::spawn(transport.clone().run_accept_loop(cancel.clone()));
    let mut old = connect(address, &peer, &first).await.unwrap();
    roundtrip(&mut old).await.unwrap();

    transport.hold_membership();
    assert!(connect(address, &peer, &first).await.is_err());
    roundtrip(&mut old).await.unwrap();
    let next = issue(&roster, 0, Some(&first));
    transport.update_membership(next.clone()).unwrap();
    let expected = SwarmStandingLease::decode(&next.standing_lease_b64)
        .unwrap()
        .lease_id
        .to_string();
    let mut renewed = connect(address, &peer, &next).await.unwrap();
    assert_eq!(renewed.peer_info().lease_id, expected);
    assert_ne!(old.peer_info().lease_id, expected);
    roundtrip(&mut old).await.unwrap();
    roundtrip(&mut renewed).await.unwrap();

    // A same-day emergency rotation changes witnesses and removes the old PSK.
    let mut changed = witnesses();
    changed[0] = roster.remove(0);
    let rotated = issue(&changed, 1, Some(&next));
    let rotated_peer = issue(&changed, 1, Some(&peer));
    transport.update_membership(rotated.clone()).unwrap();
    assert!(roundtrip(&mut old).await.is_err());
    assert!(roundtrip(&mut renewed).await.is_err());
    assert!(connect(address, &peer, &first).await.is_err());
    // Even possession of the rotated key cannot refresh an older signed lease.
    let mut stale_rev = issue(&changed, 0, Some(&peer));
    stale_rev.epoch_psk = rotated.epoch_psk;
    assert!(connect(address, &stale_rev, &rotated).await.is_err());
    let mut current = connect(address, &rotated_peer, &rotated).await.unwrap();
    roundtrip(&mut current).await.unwrap();
    assert_eq!(transport.local_addr(), Some(address));

    let credentials = transport.for_handshake().unwrap();
    let mut projected = current.peer_info().clone();
    assert_eq!(projected.operational_epoch_rev, 1);
    assert_eq!(projected.operational_epoch_day, rotated.epoch_day);
    credentials.check_peer(&projected).unwrap();
    projected.operational_epoch_day -= 1;
    assert!(credentials.check_peer(&projected).is_err());
    projected.operational_epoch_day += 1;
    projected.lease_expires_at = Utc::now() - chrono::Duration::minutes(1);
    assert!(credentials.check_peer(&projected).is_err());
    use monarr_bt::swarm_noise::{PeerStandingAccess, SeedOnlyReason};
    projected.standing = PeerStandingAccess::SeedOnly(SeedOnlyReason::PartitionGrace72h);
    credentials.check_peer(&projected).unwrap();
    projected.lease_expires_at = Utc::now() - chrono::Duration::hours(73);
    assert!(credentials.check_peer(&projected).is_err());

    let lease_id = current.peer_info().lease_id.clone();
    transport.swarm_db.call_conn(move |c| {
        c.execute("INSERT INTO swarm_revocation_deltas VALUES (1,'lease',?1,'revoke','fixture','fake','[]',datetime('now'))", [lease_id]).map_err(db_err)?;
        Ok(())
    }).await.unwrap();
    assert!(roundtrip(&mut current).await.is_err());
    assert!(connect(address, &rotated_peer, &rotated).await.is_err());
    cancel.cancel();
    accept.await.unwrap().unwrap();
}

#[tokio::test]
async fn refresh_rejects_replay_key_changes_and_invalid_leases_without_losing_valid_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let roster = witnesses();
    let first = issue(&roster, 0, None);
    let transport = server(&first, &dir);
    let next = issue(&roster, 1, Some(&first));
    transport.update_membership(next.clone()).unwrap();
    let before = transport.for_handshake().unwrap();
    let mut wrong_day = next.clone();
    wrong_day.epoch_day += 1;
    let mut wrong_key = next.clone();
    wrong_key.epoch_psk = [33; 32];
    let mut wrong_signer = next.clone();
    wrong_signer.local_signer = SwarmSigningKey::generate().unwrap();
    let mut invalid = next.clone();
    invalid.standing_lease_b64.clear();
    for bad in [
        first,
        wrong_day,
        wrong_key,
        wrong_signer,
        invalid,
        issue(&roster, 1, None),
    ] {
        assert!(transport.update_membership(bad).is_err());
        assert!(Arc::ptr_eq(&before, &transport.for_handshake().unwrap()));
    }
    transport.hold_membership();
    let mut revoked = next.clone();
    revoked.is_revoked = Some(Arc::new(|_, _| true));
    assert!(transport.update_membership(revoked).is_err());
    assert!(transport.for_handshake().is_err());
    transport.update_membership(next).unwrap();
    assert!(
        transport
            .for_handshake()
            .unwrap()
            .lease
            .as_ref()
            .unwrap()
            .deadline
            <= before.lease.as_ref().unwrap().deadline
    );
}

#[test]
fn managed_lease_and_monotonic_timer_end_at_midnight_even_with_longer_lease() {
    let roster = witnesses();
    let mut id = issue(&roster, 0, None);
    let midnight = Utc::now()
        .date_naive()
        .succ_opt()
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let now = midnight - chrono::Duration::seconds(70);
    let mut lease = SwarmStandingLease::decode(&id.standing_lease_b64).unwrap();
    lease.issued_at = now - chrono::Duration::minutes(1);
    lease.expires_at = now + chrono::Duration::hours(1);
    lease.witness_sigs.clear();
    lease.sign_witnesses(&[&roster[1], &roster[2]]).unwrap();
    id.standing_lease_b64 = lease.encode().unwrap();
    let started = Instant::now();
    let bound = BoundLease::verify(&id, started, now).unwrap();
    assert_eq!(bound.expires, midnight);
    assert_eq!(bound.deadline, started + Duration::from_secs(70));
    assert!(BoundLease::verify(&id, started, midnight).is_err());
}

// The isolated multi-process rehearsal exercises both directions of the
// existing encrypted transport, including the listener bound before rollover.
impl SwarmPeerTransport {
    pub(crate) async fn lab_check_peer(&self, addr: SocketAddr, member: &str, rev: u32) {
        let creds = self.for_handshake().unwrap();
        let mut stream = connect_swarm_noise(
            TcpStream::connect(addr).await.unwrap(),
            false,
            &creds.identity.to_noise_config(),
            &creds.trust,
            Utc::now(),
        )
        .await
        .unwrap();
        self.check_access(&creds, stream.peer_info()).unwrap();
        assert_eq!(stream.peer_info().member_id, member);
        assert_eq!(stream.peer_info().operational_epoch_rev, rev);
        assert!(!stream.peer_info().used_prev_psk);
        roundtrip(&mut stream).await.unwrap();
    }
}
