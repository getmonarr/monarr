use super::*;
use monarr_swarm::{
    peer_transport::DOMAIN_RESCUE_PROBE,
    rewards::{
        assignment::Assignment, prefix_commitment, Grant as RescueGrant, Policy, PolicyTerms,
    },
};
use monarr_swarm_econ::SubnetPrefix;

pub(super) fn assignment(c: &Credentials, chain: &[Checkpoint]) -> Assignment {
    let cfg = &c.config;
    let swarm = &cfg.swarm_id;
    let now = Utc::now();
    let genesis = serde_json::from_value(cfg.membership["genesis"].clone()).unwrap();
    let roster = VerifiedRoster::verify(&genesis, swarm, chain.len() as u64, chain, now).unwrap();
    let now = now.timestamp();
    let access = &cfg.access.payload;
    let terms = PolicyTerms {
        swarm_id: swarm.clone(),
        issuer_key: cfg.issuer_key.clone(),
        authority_key: c.others[3].public_key_b64(),
        witness_keys: c.others[..2]
            .iter()
            .map(|key| key.public_key_b64())
            .collect(),
        valid_from: now - 1,
        expires_at: now + 300,
        posting_allowed: true,
        require_coverage: false,
        member_daily_mbp: 5000,
        subnet_daily_mbp: 9000,
        swarm_daily_mbp: 10000,
    };
    let grant = RescueGrant {
        reservation_id: "01".repeat(16),
        policy_digest: terms.commitment().unwrap(),
        swarm_id: swarm.clone(),
        member_id: access.member_id.clone(),
        member_key: access.member_key.clone(),
        edition_id: "02".repeat(32),
        generation: "03".repeat(32),
        info_hash_v1: "04".repeat(20),
        pieces_root: "05".repeat(32),
        size_bytes: 65 * 1024 * 1024,
        piece_bytes: 1024 * 1024,
        pack: None,
        audio_or_ebook: false,
        bonus_limit_mbp: None,
        coverage_v1: None,
        verified_at_acceptance: 1,
        subnet_tag: prefix_commitment(swarm, &SubnetPrefix::v4(8, 8, 8)).unwrap(),
        accepted_at: now,
        qualified_at: now,
        term_end: now + 200,
    };
    Assignment {
        id: "06".repeat(16),
        issued_at: now,
        expires_at: now + 120,
        endpoint: "127.0.0.1:1234".parse().unwrap(),
        observer_id: Uuid::new_v4().to_string(),
        observer_lease_id: Uuid::new_v4().to_string(),
        observer_key: SwarmSigningKey::generate().unwrap().public_key_b64(),
        witness_key: terms.witness_keys[0].clone(),
        target: monarr_swarm::rewards::Member {
            profile_id: access.profile_id.clone(),
            member_id: access.member_id.clone(),
            member_key: access.member_key.clone(),
            lease_id: access.lease_id.clone(),
            issuer_key: cfg.issuer_key.clone(),
            swarm_id: swarm.clone(),
        },
        governance_digest: roster.digest(),
        revocation_delta_seq: 1,
        manifest_sha256: None,
        metainfo_sha256: "07".repeat(32),
        deadline_ms: 800,
        policy: Policy {
            signature: c.issuer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        },
        approval: SigEnvelope::sign(&c.issuer, DOMAIN_RESCUE_PROBE, swarm, grant).unwrap(),
    }
    .issue(&c.issuer, now)
    .unwrap()
    .payload
}

#[tokio::test]
async fn rescue_requires_authenticated_source_and_exact_pinned_history_until_egress() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("swarm.db");
    drop(SwarmDb::open(&path).unwrap());
    let revoked = [Uuid::new_v4().to_string()];
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute("INSERT INTO swarm_revocation_deltas VALUES(1,'member',?1,'revoke','fixture','hash','[]',datetime('now'))",
            [&revoked[0]]).unwrap();
    }
    let local = state(dir, SwarmDb::open(&path).unwrap());
    let mut issuer = authority();
    issuer.now = Utc::now();
    let c = issue(local.signer.clone(), &issuer, "rescue@mail.example.test");
    stage_profile(dir, &c.config, &c.token, &c.node);
    let chain = [issuer.checkpoint(1, 5, &[])];
    store_profile_file(dir, "governance.json", &serde_json::to_vec(&chain).unwrap());
    let job = assignment(&c, &chain);
    let auth = Auth(Some(local));
    let key = [8; 32];
    assert!(auth
        .rescue_identity(&job, &chain, key, 0, &revoked)
        .await
        .is_err());
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!auth.rescue_current(&job, 1));
    assert!(auth
        .rescue_identity(&job, &chain, key, 0, &[])
        .await
        .is_err());
    assert!(auth
        .rescue_identity(&job, &chain, key, 1, &revoked)
        .await
        .is_err());
    assert!(auth
        .rescue_identity(&job, &chain, [0; 32], 0, &revoked)
        .await
        .is_err());
    for id in [
        &job.observer_id,
        &job.observer_lease_id,
        &job.target.profile_id,
        &job.witness_key,
    ] {
        let denied = [revoked[0].clone(), id.clone()];
        assert!(auth
            .rescue_identity(&job, &chain, key, 0, &denied)
            .await
            .is_err());
    }
    let mut wrong_seq = job.clone();
    wrong_seq.revocation_delta_seq = 2;
    assert!(auth
        .rescue_identity(&wrong_seq, &chain, key, 0, &revoked)
        .await
        .is_err());
    let mut other = job.clone();
    other.target.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    assert!(auth
        .rescue_identity(&other, &chain, key, 0, &revoked)
        .await
        .is_err());

    let (identity, floor) = auth
        .rescue_identity(&job, &chain, key, 0, &revoked)
        .await
        .unwrap();
    assert_eq!(floor, chain[0].payload.issued_at);
    assert_eq!(identity.member_id, job.target.member_id);
    assert_eq!(identity.revocation_delta_seq, 1);
    assert!(auth.clone().rescue_current(&job, 1));
    assert!(!auth.rescue_current(&job, 0));
    assert!(!auth.rescue_current(&other, 1));
    assert!(!auth.rescue_current(&wrong_seq, 1));
    assert_refresh_guards(&auth, &job, &chain, key, &revoked, dir).await;

    store_profile_file(dir, "capmail.token", b"mbx_changed");
    assert!(!auth.rescue_current(&job, 1));
    assert!(auth
        .rescue_identity(&job, &chain, key, 0, &revoked)
        .await
        .is_err());
    store_profile_file(dir, "capmail.token", b"mbx_history");
    auth.rescue_identity(&job, &chain, key, 0, &revoked)
        .await
        .unwrap();
    assert!(auth.rescue_current(&job, 1));

    // A valid alternative at the same generation cannot replace the durable
    // history even if its issuer and every active roster key are identical.
    let fork = [issuer.checkpoint(1, 4, &[])];
    let alternate = assignment(&c, &fork);
    store_profile_file(dir, "governance.json", &serde_json::to_vec(&fork).unwrap());
    assert!(!auth.rescue_current(&job, 1));
    assert!(auth
        .rescue_identity(&alternate, &fork, key, 0, &revoked)
        .await
        .is_err());
    store_profile_file(dir, "governance.json", &serde_json::to_vec(&chain).unwrap());
    auth.rescue_identity(&job, &chain, key, 0, &revoked)
        .await
        .unwrap();
    assert!(auth.rescue_current(&job, 1));
    assert!(auth
        .refresh_using(async |_, _| Err("revoked"))
        .await
        .is_err());
    assert!(!auth.rescue_current(&job, 1));
    // A later successful login cannot revive the withdrawn assignment.
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!auth.rescue_current(&job, 1));
}

async fn assert_refresh_guards(
    auth: &Auth,
    job: &Assignment,
    chain: &[Checkpoint],
    key: [u8; 32],
    revoked: &[String],
    dir: &Path,
) {
    let current = || auth.rescue_current(job, 1);
    let bind = async || {
        auth.rescue_identity(job, chain, key, 0, revoked)
            .await
            .unwrap();
        assert!(current());
    };
    assert!(current());
    // A proof decision queued behind a probe must wait. Check both
    // possible outcomes without relying on a timer or scheduler latency.
    for accepted in [true, false] {
        let started = tokio::sync::Notify::new();
        let resume = tokio::sync::Notify::new();
        let probe = auth.refresh_using(async |_, _| {
            assert!(!current());
            started.notify_one();
            resume.notified().await;
            accepted.then_some(()).ok_or("denied")
        });
        let proof = async {
            started.notified().await;
            let check = auth.with_current_rescue(job, chain, revoked, || {
                assert!(accepted);
                Ok(())
            });
            tokio::pin!(check);
            tokio::select! {
                biased;
                _ = &mut check => panic!("answered before CAPMail returned"),
                _ = std::future::ready(()) => resume.notify_one(),
            }
            check.await
        };
        let (session, decision) = tokio::join!(probe, proof);
        assert_eq!(session.is_ok(), accepted);
        assert_eq!(decision.is_ok(), accepted);
        assert_eq!(current(), accepted);
    }
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!current());
    bind().await;

    // Drop the future only after the probe has started. The old pin must
    // remain withdrawn, including after the next successful mailbox check.
    let started = tokio::sync::Notify::new();
    tokio::select! {
        _ = auth.refresh_using(async |_, _| {
            assert!(!current());
            started.notify_one();
            std::future::pending().await
        }) => panic!("pending probe completed"),
        _ = started.notified() => {}
    }
    assert!(!current());
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!current());
    bind().await;

    // Neither direction of a successful bearer rotation can transfer a
    // pending proof, even with an unchanged profile and standing lease.
    store_profile_file(dir, "capmail.token", b"mbx_changed");
    auth.refresh_using(async |_, bearer| {
        assert_eq!(bearer.expose_secret(), "mbx_changed");
        Ok(())
    })
    .await
    .unwrap();
    assert!(!current());
    store_profile_file(dir, "capmail.token", b"mbx_history");
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!current());
    bind().await;

    // Expire the prior session without changing any signed credentials.
    {
        let mut guard = auth.0.as_ref().unwrap().session.write().unwrap();
        let old = guard.as_mut().unwrap();
        old.expiry = old.issued;
    }
    assert!(!current());
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!current());
    bind().await;
}
