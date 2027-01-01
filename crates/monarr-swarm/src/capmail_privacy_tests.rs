use super::*;

pub(super) fn assert_private_body(body: &str) -> &'static str {
    let encoded = body.strip_prefix("MYCELIUM_CAPMAIL_V2:").unwrap();
    let data = B64URL.decode(encoded).unwrap();
    let signed = SigEnvelope::<SwarmCapmailMessage>::from_bounded_json(&data).unwrap();
    assert_eq!(signed.domain_tag, "monarr.swarm.capmail.v2");
    let wire = String::from_utf8(data).unwrap();
    for marker in [
        "@",
        "from_address",
        "capmail_address",
        "mail.example.test",
        "mbx_node",
    ] {
        assert!(!wire.contains(marker));
    }
    signed.payload.kind_label()
}

#[tokio::test]
async fn v2_reply_route_comes_only_from_approved_certified_mailboxes() {
    let (url, hub) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let (mut a, mut b, _) = setup_pair(&url).await;
    let alice = a.bridge.cfg.address.clone();
    let bob = b.bridge.cfg.address.clone();
    a.bridge.broadcast_beacon().await.unwrap();
    b.bridge.broadcast_beacon().await.unwrap();
    assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
    assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 1);
    let ping_id = a.bridge.ping_peer(&bob).await.unwrap();
    // Metadata is neither a routing authority nor a signed sender identity.
    hub.inboxes
        .lock()
        .unwrap()
        .get_mut(&bob)
        .unwrap()
        .last_mut()
        .unwrap()
        .1 = "stranger@mail.example.test".into();
    assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 1);
    {
        let mail = hub.inboxes.lock().unwrap();
        assert_eq!(mail.len(), 2);
        let reply = mail[&alice].last().unwrap();
        assert_eq!(reply.1, bob);
        assert_eq!(assert_private_body(&reply.3), "pong");
        let decoded = B64URL
            .decode(reply.3.strip_prefix(CAPMAIL_ENVELOPE_PREFIX).unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&decoded).unwrap()["payload"]["ping_id"],
            ping_id
        );
    }
    assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
    let snap = a.bridge.status_snapshot().await.unwrap();
    for output in [
        json!(snap).to_string(),
        format!("{snap:?}"),
        format!("{:?}", a.bridge.cfg),
    ] {
        assert!(
            !output.contains('@')
                && !output.contains("127.0.0.1")
                && !output.contains(&b.member_id)
        );
    }
    b.bridge.ping_peer(&alice).await.unwrap();
    a.bridge.cfg.peers.clear();
    assert_eq!(
        a.bridge
            .route_plan()
            .await
            .unwrap()
            .unconfigured_certificates,
        1
    );
    assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 0);
    assert_eq!(a.bridge.broadcast_beacon().await.unwrap(), 0);
    assert!(a.bridge.ping_peer(&bob).await.is_err());
    assert_eq!(hub.inboxes.lock().unwrap()[&bob].len(), 2);
    b.bridge.cfg.peers = vec!["wrong@mail.example.test".into()];
    assert!(b
        .bridge
        .trusted_sender(&a.member_id, None, Utc::now())
        .await
        .is_err());
}

#[tokio::test]
async fn v2_rejects_legacy_routes_cross_version_wrappers_and_reflected_text() {
    let (url, hub) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let (a, b, _) = setup_pair(&url).await;
    a.bridge.broadcast_beacon().await.unwrap();
    assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 1);
    let ping = |route: &str, id: &str| SwarmCapmailMessage::DirectPing {
        ping_id: id.into(),
        from_member_id: a.member_id.clone(),
        from_address: route.into(),
        sent_at_ms: Utc::now().timestamp_millis(),
        nonce: Uuid::new_v4().to_string(),
    };
    let legacy = ping(&a.bridge.cfg.address, &Uuid::new_v4().to_string());
    assert!(!format!("{legacy:?}").contains('@'));
    assert!(a
        .bridge
        .send_signed_message(&b.bridge.cfg.address, legacy.clone())
        .await
        .is_err());
    let private = ping("", &Uuid::new_v4().to_string());
    for (idx, (domain, prefix, msg)) in [
        (LEGACY_DOMAIN, CAPMAIL_ENVELOPE_PREFIX, legacy.clone()),
        (DOMAIN_SWARM_CAPMAIL, LEGACY_PREFIX, private.clone()),
        (DOMAIN_SWARM_CAPMAIL, CAPMAIL_ENVELOPE_PREFIX, legacy),
        (LEGACY_DOMAIN, LEGACY_PREFIX, private),
        (
            DOMAIN_SWARM_CAPMAIL,
            CAPMAIL_ENVELOPE_PREFIX,
            ping("", "hidden@mail.example.test"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let signed = SigEnvelope::sign(&a.signer, domain, &a.swarm_id, msg).unwrap();
        let body = format!(
            "{prefix}{}",
            B64URL.encode(signed.to_bounded_json().unwrap())
        );
        hub.inboxes
            .lock()
            .unwrap()
            .get_mut(&b.bridge.cfg.address)
            .unwrap()
            .push((
                100 + idx as u64,
                a.bridge.cfg.address.clone(),
                "inbound".into(),
                body,
            ));
    }
    assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 0);
    assert!(!hub
        .inboxes
        .lock()
        .unwrap()
        .contains_key(&a.bridge.cfg.address));
}

#[tokio::test]
async fn altered_ping_time_cannot_consume_the_valid_reply() {
    let (url, hub) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let (a, b, _) = setup_pair(&url).await;
    a.bridge.broadcast_beacon().await.unwrap();
    b.bridge.broadcast_beacon().await.unwrap();
    a.bridge.poll_inbox_once().await.unwrap();
    b.bridge.poll_inbox_once().await.unwrap();
    let ping_id = a.bridge.ping_peer(&b.bridge.cfg.address).await.unwrap();
    assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 1);
    let body = hub.inboxes.lock().unwrap()[&a.bridge.cfg.address]
        .last()
        .unwrap()
        .3
        .clone();
    let bytes = B64URL
        .decode(body.strip_prefix(CAPMAIL_ENVELOPE_PREFIX).unwrap())
        .unwrap();
    let mut pong = SigEnvelope::<SwarmCapmailMessage>::from_bounded_json(&bytes)
        .unwrap()
        .payload;
    let SwarmCapmailMessage::DirectPong {
        ref mut echoed_sent_at_ms,
        ..
    } = pong
    else {
        panic!()
    };
    let at = *echoed_sent_at_ms;
    assert_ne!(
        ping_guard(&a.bridge.cfg.address, &ping_id, at),
        ping_guard(&b.bridge.cfg.address, &ping_id, at)
    );
    *echoed_sent_at_ms += 1;
    let modified = SigEnvelope::sign(&b.signer, DOMAIN_SWARM_CAPMAIL, &b.swarm_id, pong).unwrap();
    assert!(a
        .bridge
        .handle_verified_message(modified, Utc::now())
        .await
        .is_err());
    assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
    assert!(a.bridge.status_snapshot().await.unwrap().capmail_peers[0]
        .last_pong_rtt_ms
        .is_some());
}

#[test]
fn catalog_metadata_and_endpoint_cannot_smuggle_the_mailbox() {
    for url in [
        "https://mail.example.test/user@example.test",
        "https://mail.example.test/user%40example.test",
    ] {
        assert!(validate_server_url(url, false).is_err());
    }
    let catalog =
        |manifest: &str, attachment: Option<&[u8]>| SwarmCapmailMessage::CatalogAnnounce {
            manifest_json: manifest.into(),
            torrent_bytes_b64: attachment.map(|bytes| B64URL.encode(bytes)),
            sent_at_ms: 0,
            nonce: "catalog".into(),
        };
    for msg in [
        catalog(r#"{"title":"owner\u0040mail.example.test"}"#, None),
        catalog("{}", Some(b"d7:comment23:owner@mail.example.teste")),
        catalog(r#"{"title":"owner@例子.test"}"#, None),
        catalog(
            r#"{"url":"https://example.test/owner%40mail%2Eexample.test"}"#,
            None,
        ),
        catalog("{}", Some(b"owner%40mail.example.test")),
    ] {
        assert!(msg.check_wire_fields(DOMAIN_SWARM_CAPMAIL).is_err());
    }
    assert!(catalog(r#"{"title":"Screening @ 7"}"#, Some(b"\x02@\xff"))
        .check_wire_fields(DOMAIN_SWARM_CAPMAIL)
        .is_ok());
}

#[tokio::test]
async fn migrated_contacts_ping_before_another_beacon_and_honor_revocation() {
    let (url, hub) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let (a, b, _) = setup_pair_version(&url, 7).await;

    for (receiver, peer) in [(&a, &b), (&b, &a)] {
        let raw: String = peer
            .bridge
            .swarm_db
            .call_conn(|conn| {
                conn.query_row(
                    "SELECT member_cert_json FROM swarm_controls WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await
            .unwrap();
        let id = peer.member_id.clone();
        let key = peer.signer.public_key_b64();
        let route = peer.bridge.cfg.address.clone();
        let now = Utc::now().to_rfc3339();
        receiver
            .bridge
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "INSERT INTO swarm_member_keys VALUES (?1,?2,?3,?4)",
                    params![id, key, raw, now],
                )
                .map_err(db_err)?;
                conn.execute(
                    "INSERT INTO swarm_capmail_peers VALUES (?1,?2,?3,NULL,?4,NULL,NULL,?4)",
                    params![id, route, key, now],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
            .unwrap();
    }
    fn upgrade(mut node: NodeFixture) -> NodeFixture {
        let path = node.bridge.swarm_db.path().unwrap().to_owned();
        drop(node.bridge.swarm_db);
        node.bridge.swarm_db = SwarmDb::open(&path).unwrap();
        node
    }
    let (a, b) = (upgrade(a), upgrade(b));
    let bob = &b.bridge.cfg.address;
    a.bridge.ping_peer(bob).await.unwrap();
    assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 1);
    assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
    let snapshot = a.bridge.status_snapshot().await.unwrap();
    assert!(snapshot.capmail_peers[0].last_pong_rtt_ms.is_some());
    {
        let messages = hub.inboxes.lock().unwrap();
        assert_eq!(assert_private_body(&messages[bob][0].3), "ping");
        assert_eq!(
            assert_private_body(&messages[&a.bridge.cfg.address][0].3),
            "pong"
        );
    }
    let blocked = b.member_id.clone();
    a.bridge.swarm_db.call_conn(move |conn| {
        conn.execute("INSERT INTO swarm_revocation_deltas(seq,target_kind,target_id,action,reason_code,evidence_hash,quorum_sigs_json,created_at)
                  VALUES(1,'member',?1,'revoke','test','ev','[]',?2)",params![blocked,Utc::now().to_rfc3339()]).map_err(db_err)?;
        Ok(())
    }).await.unwrap();
    assert!(a.bridge.ping_peer(bob).await.is_err());
    assert_eq!(a.bridge.broadcast_beacon().await.unwrap(), 0);
    assert_eq!(hub.inboxes.lock().unwrap()[bob].len(), 1);
}

#[tokio::test]
async fn surplus_witness_text_cannot_disclose_a_mailbox() {
    let (url, hub) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let (a, b, _) = setup_pair(&url).await;
    a.bridge.broadcast_beacon().await.unwrap();
    let body = hub.inboxes.lock().unwrap()[&b.bridge.cfg.address][0]
        .3
        .clone();
    let data = B64URL
        .decode(body.strip_prefix(CAPMAIL_ENVELOPE_PREFIX).unwrap())
        .unwrap();
    let mut msg = SigEnvelope::<SwarmCapmailMessage>::from_bounded_json(&data)
        .unwrap()
        .payload;
    let SwarmCapmailMessage::PeerBeacon { cert, .. } = &mut msg else {
        panic!()
    };
    let mut extra = cert.witness_sigs[0].clone();
    extra.signature_b64 = a.bridge.cfg.address.clone();
    cert.witness_sigs.push(extra);
    assert!(a
        .bridge
        .send_signed_message(&b.bridge.cfg.address, msg.clone())
        .await
        .is_err());
    let signed = SigEnvelope::sign(&a.signer, DOMAIN_SWARM_CAPMAIL, &a.swarm_id, msg).unwrap();
    assert!(b
        .bridge
        .handle_verified_message(signed, Utc::now())
        .await
        .is_err());
    assert_eq!(
        b.bridge.status_snapshot().await.unwrap().capmail_peer_count,
        0
    );
    assert_eq!(hub.inboxes.lock().unwrap()[&b.bridge.cfg.address].len(), 1);
}

#[tokio::test]
async fn overlapping_contacts_hold_until_one_current_identity_remains() {
    let (url, hub) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let (a, b, witnesses) = setup_pair(&url).await;
    b.bridge.broadcast_beacon().await.unwrap();
    assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
    let bob = &b.bridge.cfg.address;
    let data = {
        let mail = hub.inboxes.lock().unwrap();
        B64URL
            .decode(
                mail[&a.bridge.cfg.address][0]
                    .3
                    .strip_prefix(CAPMAIL_ENVELOPE_PREFIX)
                    .unwrap(),
            )
            .unwrap()
    };
    let SwarmCapmailMessage::PeerBeacon { mut cert, .. } =
        SigEnvelope::<SwarmCapmailMessage>::from_bounded_json(&data)
            .unwrap()
            .payload
    else {
        panic!()
    };
    cert.cert_id = Uuid::new_v4();
    cert.member_ed25519_pubkey_b64 = SwarmSigningKey::generate().unwrap().public_key_b64();
    for expired in [false, true] {
        if expired {
            cert.issued_at = Utc::now() - ChronoDuration::days(2);
            cert.expires_at = Utc::now() - ChronoDuration::days(1);
        }
        cert.sign_witnesses(&b.swarm_id, &witnesses[1..3]).unwrap();
        let key = cert.member_ed25519_pubkey_b64.clone();
        let id = cert.cert_id.to_string();
        let raw = serde_json::to_string(&cert).unwrap();
        a.bridge
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO swarm_member_keys VALUES (?1,?2,?3,?4)",
                    params![id, key, raw, Utc::now().to_rfc3339()],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
            .unwrap();
        let plan = a.bridge.route_plan().await.unwrap();
        assert_eq!(plan.withheld_routes, usize::from(!expired));
        assert_eq!(a.bridge.ping_peer(bob).await.is_ok(), expired);
    }
    assert_eq!(hub.inboxes.lock().unwrap()[bob].len(), 1);
}
