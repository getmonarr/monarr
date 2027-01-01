use super::*;
use monarr_swarm_crypto::{
    genesis::{GenesisSupernode, SwarmGenesis},
    governance::{GovernanceEpochCheckpoint, DOMAIN_GOV_CHECKPOINT},
    SigEnvelope,
};

async fn pin_genesis(
    db: &SwarmDb,
    id: &SwarmTransportIdentity,
    genesis: &SigEnvelope<SwarmGenesis>,
) {
    let bytes = genesis.to_bounded_json().unwrap();
    let digest = hex::encode(Sha256::digest(&bytes));
    let root = genesis.payload.root_pubkey_b64.clone();
    let roster = serde_json::to_string(&id.witness_roster).unwrap();
    let swarm = id.swarm_id_hex();
    let member = id.member_id.clone();
    let signer = id.local_signer.public_key_b64();
    let anchor = id.witness_roster[0].cert_id.to_string();
    db.call_conn(move |c| {
        c.execute(
            "INSERT INTO swarm_governance_epochs(epoch_num,checkpoint_sha256,root_pubkey_b64,
                min_protocol_version,supernode_roster_json,signed_blob,verified_at)
             VALUES(0,?1,?2,'1.0.0',?3,?4,datetime('now'))",
            params![digest, root, roster, bytes],
        )
        .map_err(db_err)?;
        c.execute(
            "INSERT INTO swarm_identity(singleton,swarm_id,member_id,node_pubkey_b64,role,
                sponsor_cert_id,tree_depth,cluster_supernode_id,min_protocol_version,updated_at)
             VALUES(1,?1,?2,?3,'member',?4,1,?4,'1.0.0',datetime('now'))",
            params![swarm, member, signer, anchor],
        )
        .map_err(db_err)?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn signed_removal_retires_sessions_until_both_leases_are_current() {
    let dir = tempfile::tempdir().unwrap();
    let start = (Utc::now() - chrono::Duration::days(1))
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let mut roster = witnesses_at(5, start);
    roster.sort_by_key(|(_, cert)| cert.cert_id);
    let root = SwarmSigningKey::generate().unwrap();
    let genesis = SwarmGenesis::new(
        root.public_key_b64(),
        "dd".repeat(32),
        start,
        roster
            .iter()
            .map(|(_, cert)| GenesisSupernode {
                cert_id: cert.cert_id,
                ed25519_pubkey_b64: cert.ed25519_pubkey_b64.clone(),
                x25519_pubkey_b64: cert.sn_x25519_pubkey_b64.clone(),
                capmail_commitment: cert.capmail_commitment.clone(),
                invite_quota: cert.invite_quota,
            })
            .collect(),
        vec![],
    )
    .unwrap();
    let swarm = genesis.swarm_id().unwrap();
    let first = issue_in(swarm, &roster, 0, None);
    let peer = issue_in(swarm, &roster, 0, None);
    let module = crate::SwarmModule::new(
        SwarmConfig {
            enabled: true,
            data_dir: dir.path().join("member"),
            listen_addr: "127.0.0.1:0".into(),
            ..Default::default()
        },
        monarr_core::EventBus::default(),
    );
    let backend = module.ensure_opened().await.unwrap();
    let transport = Arc::new(
        SwarmPeerTransport::new(
            first.clone(),
            module.paths().clone(),
            module.config(),
            backend.swarm_db().clone(),
            backend.catalog_db().clone(),
        )
        .unwrap(),
    );
    pin_genesis(
        &transport.swarm_db,
        &first,
        &genesis.sign_genesis(&root).unwrap(),
    )
    .await;
    transport
        .update_live_membership(first.clone(), 0)
        .await
        .unwrap();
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
    backend.attach_live_transport(transport.clone()).await;
    let prior = transport.for_handshake().unwrap();
    let mut open = connect(address, &peer, &first).await.unwrap();
    roundtrip(&mut open).await.unwrap();

    // Remove a non-signing witness. The same PSK and all three signatures
    // still work, even after the quorum threshold falls from three to two.
    roster.pop();
    let issued_at = Utc::now() - chrono::Duration::seconds(20);
    let first_cutoff = issued_at + chrono::Duration::days(30);
    let checkpoint = GovernanceEpochCheckpoint {
        generation: 1,
        epoch_month: issued_at.format("%Y-%m").to_string(),
        issued_at,
        active_root_pubkey_b64: root.public_key_b64(),
        active_supernode_cert_ids: roster.iter().map(|(_, cert)| cert.cert_id).collect(),
        min_alg: AlgId::Ed25519V1,
        min_protocol_version: "1.1.0".into(),
        previous_min_protocol_version: Some("1.0.0".into()),
        announced_utc: Some(issued_at),
        sunset_utc: Some(first_cutoff),
        urgent_cve: false,
        urgent_cve_cosigs: vec![],
        trusted_zk_relay_domains: vec![],
    };
    let signed = SigEnvelope::sign(
        &root,
        DOMAIN_GOV_CHECKPOINT,
        &first.swarm_id_hex(),
        checkpoint,
    )
    .unwrap();
    let db = &transport.swarm_db;
    assert_eq!(
        db.sync_profile_governance(&first.swarm_id_hex(), Some(&signed), Utc::now())
            .await
            .unwrap(),
        Some(1)
    );

    // No activation tick yet. The next frame itself must notice the new head.
    assert!(roundtrip(&mut open).await.is_err());
    assert!(prior.retired.is_cancelled());
    assert!(connect(address, &peer, &first).await.is_err());
    assert!(transport
        .update_live_membership(first.clone(), 1)
        .await
        .is_err());
    let mut stale = first.clone();
    stale.witness_roster.pop();
    BoundLease::verify(&stale, Instant::now(), Utc::now()).unwrap();
    assert!(transport.update_live_membership(stale, 1).await.is_err());
    assert!(transport.for_handshake().is_err());

    let fresh = issue_in(swarm, &roster, 0, Some(&first));
    // Simulate an authority validation that raced a checkpoint commit.
    assert!(transport
        .update_live_membership(fresh.clone(), 0)
        .await
        .is_err());
    transport
        .update_live_membership(fresh.clone(), 1)
        .await
        .unwrap();
    assert!(connect(address, &peer, &fresh).await.is_err());
    let current_peer = issue_in(swarm, &roster, 0, Some(&peer));
    let mut active = connect(address, &current_peer, &fresh).await.unwrap();
    roundtrip(&mut active).await.unwrap();
    assert_eq!(transport.local_addr(), Some(address));
    assert!(prior.retired.is_cancelled());

    // The activation tick must retire even idle sessions after a checkpoint
    // when Vault has no replacement. An unchanged roster still has a new floor.
    let idle = transport.for_handshake().unwrap();
    let at = Utc::now();
    let successor = GovernanceEpochCheckpoint {
        generation: 2,
        issued_at: at,
        epoch_month: at.format("%Y-%m").to_string(),
        previous_min_protocol_version: Some("1.1.0".into()),
        announced_utc: Some(at),
        sunset_utc: Some(at + chrono::Duration::days(30)),
        ..signed.payload
    };
    let signed = SigEnvelope::sign(
        &root,
        DOMAIN_GOV_CHECKPOINT,
        &first.swarm_id_hex(),
        successor,
    )
    .unwrap();
    assert_eq!(
        db.sync_profile_governance(&first.swarm_id_hex(), Some(&signed), Utc::now())
            .await
            .unwrap(),
        Some(2)
    );
    assert!(!module
        .try_start_live_services(None, None, None, None, cancel.clone())
        .await
        .unwrap());
    assert!(idle.retired.is_cancelled());
    let head = GovernanceHead::load(db, &fresh).await.unwrap();
    assert_eq!(head.lease_start, Some(at));
    assert_eq!(head.sunset, Some(first_cutoff));
    assert!(transport.update_live_membership(fresh, 2).await.is_err());
    assert!(roundtrip(&mut active).await.is_err());
    assert!(Arc::ptr_eq(
        &transport,
        &backend.live_transport_arc().unwrap()
    ));
    assert_eq!(transport.local_addr(), Some(address));
    cancel.cancel();
    accept.await.unwrap().unwrap();
}
