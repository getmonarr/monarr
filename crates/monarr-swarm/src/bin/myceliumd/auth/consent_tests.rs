use super::*;
use monarr_swarm::rewards::assignment::Assignment;
use rescue_tests::assignment;

// Return only the authorization identity and a public key. The test callback
// never receives user input, writes an acceptance or accesses the wallet.
async fn inspect(auth: &Auth, job: &Assignment) -> Result<Arc<()>> {
    let (key, session) = auth
        .with_reward_signer(
            &job.target,
            &job.approval.payload,
            &job.policy,
            |signer, session| Ok((signer.public_key_b64(), session)),
        )
        .await?;
    assert_eq!(key, job.target.member_key);
    Ok(session)
}

#[tokio::test]
async fn consent_pins_the_member_files_and_signed_history_across_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let local = state(dir, SwarmDb::open(&dir.join("swarm.db")).unwrap());
    let mut issuer = authority();
    issuer.now = Utc::now();
    let c = reward_only(issue(
        local.signer.clone(),
        &issuer,
        "consent@mail.example.test",
    ));
    stage_profile(dir, &c.config, &c.token, &c.node);
    let chain = [issuer.checkpoint(1, 5, &[])];
    store_profile_file(dir, "governance.json", &serde_json::to_vec(&chain).unwrap());
    let job = assignment(&c, &chain);
    let auth = Auth(Some(local));
    assert!(inspect(&auth, &job).await.is_err());
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    let preview = inspect(&auth, &job).await.unwrap();
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(Arc::ptr_eq(&preview, &inspect(&auth, &job).await.unwrap()));

    // A different signed checkpoint at the same height is not interchangeable.
    let fork = [issuer.checkpoint(1, 4, &[])];
    store_profile_file(dir, "governance.json", &serde_json::to_vec(&fork).unwrap());
    assert!(inspect(&auth, &job).await.is_err());
    store_profile_file(dir, "governance.json", &serde_json::to_vec(&chain).unwrap());
    store_profile_file(dir, "member.pk8", c.issuer.pkcs8_der());
    assert!(inspect(&auth, &job).await.is_err());
    store_profile_file(dir, "member.pk8", c.node.pkcs8_der());
    store_profile_file(dir, "capmail.token", b"mbx_changed");
    assert!(inspect(&auth, &job).await.is_err());
    store_profile_file(dir, "capmail.token", b"mbx_history");
    assert!(inspect(&auth, &job).await.is_ok());

    assert!(auth
        .refresh_using(async |_, _| Err("mail_denied"))
        .await
        .is_err());
    assert!(inspect(&auth, &job).await.is_err());
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(!Arc::ptr_eq(&preview, &inspect(&auth, &job).await.unwrap()));
}

#[tokio::test]
async fn consent_rejects_revoked_release_wrong_prefix_role_or_actor() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("swarm.db");
    drop(SwarmDb::open(&path).unwrap());
    let revoked = "ad".repeat(32);
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute("INSERT INTO swarm_revocation_deltas VALUES(1,'release',?1,'revoke','fixture','hash','[]',datetime('now'))",
            [&revoked]).unwrap();
    }
    let local = state(dir, SwarmDb::open(&path).unwrap());
    let c = reward_only(provision(local.signer.clone()));
    stage_profile(dir, &c.config, &c.token, &c.node);
    let mut job = assignment(&c, &[]);
    let auth = Auth(Some(local));
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    inspect(&auth, &job).await.unwrap();

    let original = job.approval.payload.clone();
    job.approval.payload.pieces_root = revoked;
    assert!(inspect(&auth, &job).await.is_err());
    job.approval.payload = original.clone();
    job.approval.payload.subnet_tag = "ba".repeat(32);
    assert!(inspect(&auth, &job).await.is_err());
    job.approval.payload = original;
    let recipient = job.target.clone();
    job.target.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    assert!(inspect(&auth, &job).await.is_err());
    job.target = recipient;
    // The correct issuer's signature cannot add an unrostered authority.
    job.policy.terms.authority_key = SwarmSigningKey::generate().unwrap().public_key_b64();
    job.policy.signature = c
        .issuer
        .sign_b64(&job.policy.terms.signing_bytes().unwrap());
    job.approval.payload.policy_digest = job.policy.terms.commitment().unwrap();
    assert!(inspect(&auth, &job).await.is_err());
}

#[tokio::test]
async fn consent_cannot_use_an_export_only_login() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let local = state(dir, SwarmDb::open(&dir.join("swarm.db")).unwrap());
    let mut c = provision(local.signer.clone());
    let mut access = c.config.access.payload;
    access.scopes = vec!["export".into()];
    c.config.access = SigEnvelope::sign(&c.issuer, DOMAIN, &c.config.swarm_id, access).unwrap();
    stage_profile(dir, &c.config, &c.token, &c.node);
    let job = assignment(&c, &[]);
    let auth = Auth(Some(local));
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(matches!(inspect(&auth, &job).await, Err("scope_denied")));
}
