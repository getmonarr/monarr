use super::*;
use crate::local::private_file;
use crate::service_probe::external::{self, Applicant, Enrollment, Witness};
use crate::service_probe::operator::ServiceIssuer;
use monarr_swarm::peer_transport::{SwarmTransportIdentity, DEFAULT_HANDSHAKE_TIMEOUT};
use monarr_swarm_crypto::{
    certs::{StandingState, SwarmSupernodeCert},
    generate_x25519_pubkey_b64,
    genesis::{GenesisSupernode, SwarmGenesis},
    governance::{GovernanceEpochCheckpoint, DOMAIN_GOV_CHECKPOINT},
    AlgId,
};
use uuid::Uuid;

#[path = "auth/scheduled_lab.rs"]
mod scheduled_lab;

#[path = "auth/handoff_lab.rs"]
mod handoff_lab;

#[path = "auth/received_lab.rs"]
mod received_lab;
pub use received_lab::{prepare_received, Received};

struct Credentials {
    config: Config,
    node: SwarmSigningKey,
    issuer: SwarmSigningKey,
    token: SecretString,
    others: Vec<SwarmSigningKey>,
}

struct TestAuthority {
    root: SwarmSigningKey,
    roster: Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
    genesis: SwarmGenesis,
    now: DateTime<Utc>,
}

fn authority() -> TestAuthority {
    roster_for_lab(None)
}

fn roster_for_lab(external_settler: Option<&str>) -> TestAuthority {
    service_roster(external_settler, None)
}

fn service_roster(
    external_settler: Option<&str>,
    workers: Option<&[Applicant; 2]>,
) -> TestAuthority {
    let now = Utc::now() - chrono::Duration::minutes(125);
    let start = DateTime::from_timestamp(now.timestamp() / 3600 * 3600, 0).unwrap();
    let root = SwarmSigningKey::generate().unwrap();
    let mut roster = Vec::new();
    let mut seeds = Vec::new();
    for role in 0..if workers.is_some() { 8 } else { 6 } {
        let sk = SwarmSigningKey::generate().unwrap();
        // The lab budget authority can live on another installation. Slot 4
        // never signs enrollment, standing, or a witness attestation.
        let public = match (role, external_settler) {
            (4, Some(k)) => k.to_owned(),
            (5, _) if workers.is_some() => std::env::var("LAB_REVIEW_PUBLIC").unwrap(),
            // These two roster keys exist only at the external witnesses.
            (6 | 7, _) => workers.unwrap()[role - 6].witness_key.clone(),
            _ => sk.public_key_b64(),
        };
        let sn = GenesisSupernode {
            cert_id: Uuid::new_v4(),
            ed25519_pubkey_b64: public,
            x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
            capmail_commitment: "ab".repeat(32),
            invite_quota: 5,
        };
        roster.push((
            sk,
            SwarmSupernodeCert::new_uniform(
                sn.cert_id,
                sn.ed25519_pubkey_b64.clone(),
                sn.x25519_pubkey_b64.clone(),
                sn.capmail_commitment.clone(),
                5,
                start,
            ),
        ));
        seeds.push(sn);
    }
    let genesis =
        SwarmGenesis::new(root.public_key_b64(), "cd".repeat(32), start, seeds, vec![]).unwrap();
    TestAuthority {
        root,
        roster,
        genesis,
        now,
    }
}

fn provision(profile_id: String) -> Credentials {
    let mut active = authority();
    active.now = Utc::now();
    issue(profile_id, &active, "fixture@mail.example.test")
}

fn membership(
    authority: &TestAuthority,
    mailbox: &str,
) -> (Value, SwarmSigningKey, SwarmStandingLease) {
    let node = SwarmSigningKey::generate().unwrap();
    let (membership, lease) = membership_for_key(authority, mailbox, node.public_key_b64());
    (membership, node, lease)
}

fn membership_for_key(
    authority: &TestAuthority,
    mailbox: &str,
    member_ed25519_pubkey_b64: String,
) -> (Value, SwarmStandingLease) {
    let TestAuthority {
        root,
        roster,
        genesis,
        now,
    } = authority;
    let now = *now;
    let anchor = roster[0].1.cert_id;
    let swarm = genesis.swarm_id_hex().unwrap();
    let id = Uuid::new_v4();
    let mut cert = SwarmMemberCert {
        cert_id: id,
        tree_depth: 1,
        cluster_anchor_cert_id: anchor,
        parent_id: anchor,
        lineage_path: vec![anchor],
        member_ed25519_pubkey_b64,
        capmail_commitment: blake3::hash(mailbox.as_bytes()).to_hex().to_string(),
        can_invite: false,
        invite_quota: 0,
        issued_at: now,
        expires_at: now + chrono::Duration::days(30),
        witness_sigs: vec![],
    };
    cert.sign_witnesses(&swarm, &roster[1..4]).unwrap();
    let mut lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: swarm.clone(),
        lease_id: Uuid::new_v4(),
        member_cert_id: id,
        cluster_anchor_cert_id: anchor,
        sponsor_cert_id: Some(anchor),
        standing_state: StandingState::Active,
        issued_at: now,
        expires_at: now + chrono::Duration::hours(3),
        operational_epoch_day: (now.timestamp() / 86400) as u64,
        operational_epoch_rev: 0,
        sealed_epoch_psk_b64: None,
        witness_sigs: vec![],
    };
    lease
        .sign_witnesses(&[&roster[1], &roster[2], &roster[3]])
        .unwrap();
    let proof: Vec<_> = roster[1..4]
        .iter()
        .map(|(sk, _)| {
            SigEnvelope::sign(
                sk,
                "monarr.swarm.subnet_attestation.v1",
                &swarm,
                json!({"member_cert_id":id,"lease_id":lease.lease_id,"subnet":{"V4":[8,8,8]}}),
            )
            .unwrap()
        })
        .collect();
    let membership = json!({"genesis":genesis.sign_genesis(root).unwrap(),"certificate":cert,"subnet_attestations":proof});
    (membership, lease)
}

fn issue(profile_id: String, authority: &TestAuthority, mailbox: &str) -> Credentials {
    let (membership, node, lease) = membership(authority, mailbox);
    let roster = &authority.roster;
    let swarm = lease.swarm_id_hex.clone();
    let issuer = roster[5].0.clone();
    let terms = Grant {
        profile_id,
        member_id: lease.member_cert_id.to_string(),
        member_key: node.public_key_b64(),
        lease_id: lease.lease_id.to_string(),
        server: "https://mail.example.test".into(),
        server_key: authority.root.public_key_b64(),
        scopes: vec!["reward".into(), "export".into()],
        peer_sha256: Some("12".repeat(32)),
    };
    let access = SigEnvelope::sign(&issuer, DOMAIN, &swarm, terms).unwrap();
    Credentials {
        config: Config {
            mailbox: mailbox.into(),
            swarm_id: swarm,
            issuer_key: issuer.public_key_b64(),
            transport_permit: None,
            handoff_permit: None,
            access,
            membership,
        },
        node,
        issuer,
        others: roster[1..5].iter().map(|(k, _)| k.clone()).collect(),
        token: SecretString::new(lease.encode().unwrap()),
    }
}

// Two distinct test members share the same signed genesis. Only compiled in
// the test binary. Verify and activate real certificates and standing proofs.
pub async fn fixture_with_peer(
    profile: &Path,
    db: SwarmDb,
    profile_id: String,
    peer_sha256: String,
    local_sha256: String,
    scopes: Vec<String>,
) -> Auth {
    static SWARM: std::sync::OnceLock<TestAuthority> = std::sync::OnceLock::new();
    let mut state = state(profile, db);
    Arc::get_mut(&mut state).unwrap().signer = profile_id.clone();
    let Credentials {
        mut config,
        node,
        issuer,
        token,
        ..
    } = issue(
        profile_id,
        SWARM.get_or_init(|| {
            let mut active = authority();
            active.now = Utc::now();
            active
        }),
        &format!("{}@mail.example.test", Uuid::new_v4()),
    );
    let mut access = config.access.payload;
    access.peer_sha256 = Some(peer_sha256);
    access.scopes = scopes;
    config.access = SigEnvelope::sign(&issuer, DOMAIN, &config.swarm_id, access).unwrap();
    config.transport_permit = Some(
        Permit::issue(
            &issuer,
            &config.swarm_id,
            &config.access.signature_b64,
            crate::permit::Pairing {
                local: &local_sha256,
                peer: config.access.payload.peer_sha256.as_deref().unwrap(),
                generation: 0,
                scopes: &config.access.payload.scopes,
            },
            SwarmStandingLease::decode(token.expose_secret())
                .unwrap()
                .expires_at,
        )
        .unwrap(),
    );
    let candidate = state.candidate(&config, &token, &node).unwrap();
    let session = state
        .activate(&config, &token, &node, candidate)
        .await
        .unwrap();
    *state.session.write().unwrap() = Some(session);
    Auth(Some(state))
}

fn state(profile: &Path, db: SwarmDb) -> Arc<State> {
    Arc::new(State {
        handoff: false,
        signer: SwarmSigningKey::generate().unwrap().public_key_b64(),
        profile: profile.to_owned(),
        db,
        session: RwLock::new(None),
        renew: tokio::sync::Mutex::new(()),
        worker: rotation::Worker::new(false),
    })
}

// Only the trust root and DNS route differ in this test. Use the same
// discovery, selection, provisioning, timeout and session withdrawal path.
impl Auth {
    pub async fn lab_refresh(&self, mail: &crate::mail_lab::MailLab) -> Result<Value> {
        use monarr_swarm::capmail_bridge::verify_mailbox_access_with_builder;
        self.refresh_using(async |trust, bearer| {
            assert_eq!(trust.server, "https://mail.example.test");
            assert!(bearer.expose_secret().starts_with("mbx_lab_only_"));
            verify_mailbox_access_with_builder(
                &trust.server,
                &trust.server_key,
                &trust.mailbox,
                bearer,
                mail.builder(),
            )
            .await
            .map_err(|_| "capmail_access_denied")
        })
        .await
    }
}

impl Auth {
    async fn timer_pass(&self, mail: &crate::mail_lab::MailLab) {
        let state = self.0.as_ref().unwrap();
        assert!(state.worker.enabled);
        // Exercise the same timer-driven pass as the daemon, with only
        // the elapsed time of the prior pass advanced in this fixture.
        let tick = tokio::sync::Notify::new();
        let checks = Self::run_checks(
            Arc::downgrade(state),
            Instant::now() - Duration::from_secs(60),
            true,
            async |auth| {
                auth.lab_refresh(mail).await.unwrap();
                tick.notify_one();
            },
        );
        tokio::select! {
            _ = checks => panic!("refresh worker stopped"),
            _ = tick.notified() => {}
        }
        assert_eq!(self.status()["renewal"]["state"], "renewed");
    }

    // Both passes use normal issuance. Only the operator's next signed
    // epoch should trigger the second renewal on this fresh permit.
    pub async fn lab_initial_rotation(&self, mail: &crate::mail_lab::MailLab, role: &str) {
        let state = self.0.as_ref().unwrap();
        let original = self.authorize(role).unwrap();
        assert!(Provision::read(&state.profile).unwrap().active.is_none());
        self.timer_pass(mail).await;
        let restored = Provision::read(&state.profile).unwrap();
        let current = self.authorize(role).unwrap();
        assert!(current.lease_id != original.lease_id);
        assert!(
            current.member_key == original.member_key && current.profile_id == original.profile_id
        );
        let lease = SwarmStandingLease::decode(restored.lease.expose_secret()).unwrap();
        let permit = restored.cfg.transport_permit.as_ref().unwrap();
        let now = Utc::now();
        assert_eq!((lease.expires_at - lease.issued_at).num_seconds(), 21_600);
        assert_eq!(lease.operational_epoch_rev, 1);
        assert_eq!(
            lease.operational_epoch_day,
            now.timestamp().div_euclid(86400) as u64
        );
        assert!(permit.expires_at <= lease.expires_at.timestamp());
        assert!(permit.expires_at > now.timestamp());
        assert!(restored.active.is_some());
    }

    pub async fn lab_renew(&self, mail: &crate::mail_lab::MailLab, role: &str) -> blake3::Hash {
        let state = self.0.as_ref().unwrap();
        assert!(state.worker.enabled);
        let prior = Provision::read(&state.profile).unwrap();
        let original = self.authorize(role).unwrap();
        assert!(prior.active.is_some());
        self.timer_pass(mail).await;
        let restored = Provision::read(&state.profile).unwrap();
        let current = self.authorize(role).unwrap();
        assert!(current.lease_id != original.lease_id);
        assert!(
            current.member_key == original.member_key && current.profile_id == original.profile_id
        );
        // A UTC midnight cap can give two distinct permits the same deadline.
        let permit = restored.cfg.transport_permit.as_ref().unwrap();
        assert!(permit != prior.cfg.transport_permit.as_ref().unwrap());
        let lease = SwarmStandingLease::decode(restored.lease.expose_secret()).unwrap();
        let old = SwarmStandingLease::decode(prior.lease.expose_secret()).unwrap();
        assert_eq!(old.operational_epoch_day, lease.operational_epoch_day);
        assert_eq!(
            (old.operational_epoch_rev, lease.operational_epoch_rev),
            (1, 2)
        );
        assert_eq!((lease.expires_at - lease.issued_at).num_seconds(), 21_600);
        assert!(lease.issued_at < old.issued_at + chrono::Duration::hours(3));
        assert_eq!(
            restored.active.as_ref().unwrap().predecessor,
            blake3::hash(prior.lease.expose_secret().as_bytes())
                .to_hex()
                .as_str()
        );
        let secret = SecretString::new(STANDARD.encode(restored.key.pkcs8_der()));
        let body = json!({"membership":prior.cfg.membership,"swarm_id":prior.cfg.swarm_id});
        assert!(state
            .db
            .preflight_session(&body, &prior.lease, &secret, &prior.cfg.issuer_key)
            .await
            .is_err());
        let key = restored.active.as_ref().unwrap().package["epoch_psk"]
            .as_str()
            .unwrap();
        let raw = Zeroizing::new(STANDARD.decode(key).unwrap());
        assert!(restored.matches_epoch(raw.as_slice().try_into().unwrap()));
        assert!(!prior.matches_epoch(raw.as_slice().try_into().unwrap()));
        assert!(!restored.matches_epoch(&[0; 32]));
        restored.install_epoch(state, &secret, true).await.unwrap();
        // Recreate the durable pre-commit DB state from the old signed
        // enrollment only. Leave the published file and all payloads alone.
        let recovery = tempfile::tempdir().unwrap();
        let pending = SwarmDb::open(&recovery.path().join("recovery.db")).unwrap();
        let chain = state.checkpoint().unwrap().unwrap();
        let initial: Config =
            serde_json::from_slice(&private_read(&state.profile, "capmail.json", 131072).unwrap())
                .unwrap();
        let initial_lease = standing(&state.profile, &initial).unwrap();
        pending
            .bootstrap_profile_session(
                &json!({"membership":initial.membership,"swarm_id":initial.swarm_id}),
                &initial_lease,
                &secret,
                &initial.issuer_key,
                chain.checkpoints(),
                false,
            )
            .await
            .unwrap();
        let restarted = Self(Some(Arc::new(State {
            handoff: false,
            signer: state.signer.clone(),
            profile: state.profile.clone(),
            db: pending.clone(),
            session: RwLock::new(None),
            renew: tokio::sync::Mutex::new(()),
            worker: rotation::Worker::new(true),
        })));
        prior
            .install_epoch(restarted.0.as_ref().unwrap(), &secret, false)
            .await
            .unwrap();
        // A failed probe cannot advance standing on crash recovery.
        assert!(restarted
            .refresh_using(async |_, _| Err("denied"))
            .await
            .is_err());
        pending
            .preflight_session(&body, &prior.lease, &secret, &prior.cfg.issuer_key)
            .await
            .unwrap();
        let resumed = restarted.lab_refresh(mail).await.unwrap();
        assert_eq!(resumed["capmail"]["renewal"]["state"], "current");
        assert!(restarted.authorize(role).unwrap() == current);
        assert!(pending
            .preflight_session(&body, &prior.lease, &secret, &prior.cfg.issuer_key)
            .await
            .is_err());
        // A changed operational key cannot satisfy quorum or be committed
        // by an idempotent replay of the same standing token.
        let mut changed = restored.active.as_ref().unwrap().package.clone();
        changed["epoch_psk"] = json!(STANDARD.encode([0x55; 32]));
        assert!(pending
            .install_renewal(&changed, &secret, Utc::now(), false)
            .await
            .is_err());
        restored
            .install_epoch(restarted.0.as_ref().unwrap(), &secret, true)
            .await
            .unwrap();
        blake3::hash(&raw)
    }
}

pub async fn fixture_from_issued(
    profile: &Path,
    db: SwarmDb,
    profile_id: String,
    mail: &crate::mail_lab::MailLab,
) -> Auth {
    assert!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref() == Ok("1"));
    let mut profile = state(profile, db);
    Arc::get_mut(&mut profile).unwrap().signer = profile_id;
    Arc::get_mut(&mut profile).unwrap().worker.enabled = true;
    let auth = Auth(Some(profile));
    let activated = auth.lab_refresh(mail).await.unwrap();
    assert_eq!(activated["capmail"]["governance_generation"], 2);
    auth
}

pub struct ServiceEnrollment {
    pub auth: Auth,
    pub mail: crate::mail_lab::MailLab,
    pub actor: monarr_swarm::rewards::Member,
    pub seeder: SwarmTransportIdentity,
    pub observers: [SwarmTransportIdentity; 2],
    pub issuer: ServiceIssuer,
    pub witnesses: [Witness; 2],
    pub renewal: Option<RewardRenewal>,
}

pub struct RewardRenewal {
    lease: SwarmStandingLease,
    membership: Value,
    signers: Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
}

impl RewardRenewal {
    pub async fn rotate(
        mut self,
        auth: &Auth,
        mail: &crate::mail_lab::MailLab,
        issuer: &ServiceIssuer,
        closed: i64,
    ) {
        assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
        let profile = &auth.0.as_ref().unwrap().profile;
        let prior = private_read(profile, "capmail.json", 131072).unwrap();
        auth.lab_refresh(mail).await.unwrap();
        let mut actor = auth.authorize("reward").unwrap();
        assert!(actor.lease_id == self.lease.lease_id.to_string());
        // Evidence is second-granularity. Let the whole closing second pass
        // before signing the successor. Never backdate a standing change.
        tokio::time::timeout(Duration::from_secs(3), async {
            while Utc::now().timestamp() <= closed {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        if auth.0.as_ref().unwrap().worker.enabled {
            scheduled_lab::rotate(auth, mail, actor, closed).await;
            return;
        }
        let lease = &mut self.lease;
        lease.lease_id = Uuid::new_v4();
        lease.issued_at = Utc::now();
        lease.expires_at = lease.issued_at + chrono::Duration::hours(3);
        assert!(lease.issued_at.timestamp() > closed);
        assert_eq!(
            lease.operational_epoch_day,
            (lease.issued_at.timestamp() / 86400) as u64
        );
        lease
            .sign_witnesses(&self.signers.iter().collect::<Vec<_>>())
            .unwrap();
        let proof: Vec<_> = self
            .signers
            .iter()
            .map(|(sk, _)| {
                SigEnvelope::sign(
                    sk,
                    "monarr.swarm.subnet_attestation.v1",
                    &lease.swarm_id_hex,
                    json!({
                        "member_cert_id":lease.member_cert_id,
                        "lease_id":lease.lease_id,
                        "subnet":{"V4":[8,8,8]}
                    }),
                )
                .unwrap()
            })
            .collect();
        self.membership["subnet_attestations"] = json!(proof);
        let token = lease.encode().unwrap();
        let next = issuer.renew(&self.membership, &token).await;
        actor.lease_id = lease.lease_id.to_string();
        store_profile_file(
            profile,
            &format!("standing-{}.scap", actor.lease_id),
            token.as_bytes(),
        );
        let replace = |config: &[u8]| {
            store_profile_file(profile, "capmail-next.json", config);
            std::fs::rename(
                profile.join("capmail-next.json"),
                profile.join("capmail.json"),
            )
            .unwrap();
        };
        replace(&next);
        auth.lab_refresh(mail).await.unwrap();
        assert!(auth.authorize("reward").unwrap() == actor);

        // A genuine old grant and its still-unexpired standing.scap must
        // fail, even though the same mailbox and signing key still work.
        replace(&prior);
        let before = mail.report();
        assert_eq!(auth.lab_refresh(mail).await.unwrap_err(), "standing_denied");
        assert_eq!(mail.report(), before);
        assert!(matches!(
            auth.authorize("reward"),
            Err("authentication_required")
        ));
        replace(&next);
        auth.lab_refresh(mail).await.unwrap();
        assert!(auth.authorize("reward").unwrap() == actor);
    }
}

impl Auth {
    pub async fn lab_reopen_wallet(
        profile: &Path,
        db: SwarmDb,
        profile_id: String,
    ) -> (Self, crate::mail_lab::MailLab) {
        assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
        let trust = Trust::read(profile).unwrap();
        let bearer = credential(profile, "capmail.token", 513).unwrap();
        assert!(crate::mail_lab::matches_member(
            0,
            &trust.server,
            &trust.mailbox,
            bearer.expose_secret()
        ));
        let mail = crate::mail_lab::MailLab::start(trust.server_key).await;
        let mut active = state(profile, db);
        Arc::get_mut(&mut active).unwrap().signer = profile_id;
        let auth = Auth(Some(active));
        assert!(matches!(
            auth.authorize("reward"),
            Err("authentication_required")
        ));
        let activated = auth.lab_refresh(&mail).await.unwrap();
        assert_eq!(activated["capmail"]["scopes"], json!(["reward"]));
        assert_eq!(mail.report()["successful"], 2);
        (auth, mail)
    }
}

struct ServiceIdentity {
    authority: TestAuthority,
    applicants: Option<[Applicant; 2]>,
    enrollment: Value,
    node: SwarmSigningKey,
    lease: SwarmStandingLease,
    server_key: String,
}

// The production issuer makes the reward-only access grant. A participant
// returning from the paired transfer retains its original identity and lease.
pub async fn service_enrollment(
    profile: &Path,
    db: SwarmDb,
    profile_id: String,
    settler_key: &str,
    received: Option<Box<Received>>,
) -> ServiceEnrollment {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    decode_ed25519_pubkey_b64(settler_key).unwrap();
    let mailbox = "member0@mail.example.test";
    let returning = received.is_some();
    let ServiceIdentity {
        authority,
        applicants,
        enrollment,
        node,
        lease,
        server_key,
    } = if let Some(received) = received {
        received.verify(profile, &profile_id, &db)
    } else {
        for name in [
            "capmail.json",
            "standing.scap",
            "member.pk8",
            "capmail-trust.json",
            "capmail.token",
        ] {
            assert_eq!(
                profile.join(name).symlink_metadata().unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        let applicants = external::applicants();
        let mut authority = service_roster(Some(settler_key), applicants.as_ref());
        authority.now = Utc::now() - chrono::Duration::seconds(3);
        let (enrollment, node, lease) = membership(&authority, mailbox);
        ServiceIdentity {
            authority,
            applicants,
            enrollment,
            node,
            lease,
            server_key: SwarmSigningKey::generate().unwrap().public_key_b64(),
        }
    };
    assert_ne!(authority.roster[4].0.public_key_b64(), settler_key);
    let scheduled = std::env::var("LAB_SCHEDULED_REWARD").as_deref() == Ok("1");
    if scheduled {
        let channel = external::channel().unwrap();
        scheduled_lab::prepare(&channel.join("rotation"), &authority, &enrollment, &lease);
    }
    let issuer = if applicants.is_some() {
        let external = std::env::var("LAB_REVIEW_PUBLIC").unwrap();
        decode_ed25519_pubkey_b64(&external).unwrap();
        assert_ne!(authority.roster[5].0.public_key_b64(), external);
        ServiceIssuer::Separate(external)
    } else {
        ServiceIssuer::Embedded(authority.roster[5].0.clone())
    };
    let trust = Trust {
        local_gateway: None,
        server: "https://mail.example.test".into(),
        server_key,
        mailbox: mailbox.into(),
        swarm_id: lease.swarm_id_hex.clone(),
        issuer_key: issuer.public_key_b64(),
    };
    let token = lease.encode().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let operator = temp.path().join("operator");
    let bundle = temp.path().join("application");
    for path in [&operator, &bundle] {
        crate::local::check_dir(path, crate::local::uid().unwrap(), true).unwrap();
    }
    let policy = json!({
        "swarm_id": trust.swarm_id, "root_key": authority.root.public_key_b64(),
        "issuer_key": trust.issuer_key, "member_key": node.public_key_b64(),
        "profile_id": profile_id, "server": trust.server, "server_key": trust.server_key,
        "scopes": ["reward"]
    });
    let request = json!({"mailbox": mailbox, "membership": enrollment});
    store_profile_file(&operator, "policy.json", policy.to_string().as_bytes());
    store_profile_file(&bundle, "request.json", request.to_string().as_bytes());
    store_profile_file(&bundle, "standing.scap", token.as_bytes());
    let grant = issuer.enroll(&operator, &bundle).await;
    temp.close().unwrap();
    if !returning {
        store_profile_file(profile, "standing.scap", token.as_bytes());
        store_profile_file(profile, "member.pk8", node.pkcs8_der());
        store_profile_file(
            profile,
            "capmail-trust.json",
            &serde_json::to_vec(&trust).unwrap(),
        );
        store_profile_file(
            profile,
            "capmail.token",
            crate::mail_lab::synthetic_member(0).1.as_bytes(),
        );
    }
    crate::allocation::write_document(profile, "capmail.json", &grant, false).unwrap();
    let issued = Provision::read(profile).unwrap();
    assert!(issued.trust == trust && issued.cfg.membership == enrollment);
    assert!(issued.active.is_none() && issued.cfg.transport_permit.is_none());
    assert!(issued.lease.expose_secret() == token);
    let mail = crate::mail_lab::MailLab::start(trust.server_key).await;
    let mut state = state(profile, db);
    Arc::get_mut(&mut state).unwrap().signer = profile_id;
    Arc::get_mut(&mut state).unwrap().worker = rotation::Worker::new(scheduled);
    let auth = Auth(Some(state));
    let activated = auth.lab_refresh(&mail).await.unwrap();
    assert_eq!(activated["capmail"]["scopes"], json!(["reward"]));
    assert!(auth.authorize("export").is_err() && auth.authorize("receive").is_err());
    let member = auth.authorize("reward").unwrap();
    assert_eq!(member.lease_id, lease.lease_id.to_string());
    assert_eq!(member.member_id, lease.member_cert_id.to_string());
    assert_eq!(member.member_key, node.public_key_b64());
    let actor = monarr_swarm::rewards::Member {
        profile_id: member.profile_id,
        member_id: member.member_id,
        member_key: member.member_key,
        issuer_key: member.issuer_key,
        swarm_id: member.swarm_id,
        lease_id: member.lease_id,
    };

    // Both witnesses authenticate from distinct participant keys and leases.
    // Their measurement keys are separate from their transport identities.
    let epoch_psk = rand::random::<[u8; 32]>();
    let identity = |node: SwarmSigningKey, lease: SwarmStandingLease| SwarmTransportIdentity {
        swarm_id: validate_hex32(&lease.swarm_id_hex, "swarm").unwrap(),
        member_id: lease.member_cert_id.to_string(),
        local_signer: node,
        standing_lease_b64: lease.encode().unwrap(),
        epoch_psk,
        prev_epoch_psk: None,
        epoch_day: lease.operational_epoch_day,
        witness_roster: authority.roster.iter().map(|(_, sn)| sn.clone()).collect(),
        revocation_delta_seq: 0,
        sunset_policy: None,
        handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        is_revoked: None,
    };
    let renewal = applicants.as_ref().map(|_| RewardRenewal {
        lease: lease.clone(),
        membership: enrollment,
        signers: authority.roster[1..4].to_vec(),
    });
    let seeder = identity(node, lease);
    assert!(seeder.standing_lease_b64 == token);
    let observers = ["opening", "closing"].map(|role| {
        let (_, node, standing) = membership(&authority, &format!("{role}@mail.example.test"));
        identity(node, standing)
    });
    ServiceEnrollment {
        auth,
        mail,
        actor,
        seeder,
        observers,
        issuer,
        renewal,
        witnesses: [0, 1].map(|i| {
            let external = applicants.as_ref().map(|workers| {
                let applicant = &workers[i];
                let (membership, lease) = membership_for_key(
                    &authority,
                    &format!("worker{i}@mail.example.test"),
                    applicant.observer_key.clone(),
                );
                Enrollment {
                    membership,
                    lease,
                    applicant: applicant.clone(),
                }
            });
            Witness {
                auxiliary: authority.roster[i + 1].0.clone(),
                external,
            }
        }),
    }
}

pub async fn fixture(profile: &Path, db: SwarmDb) -> (Auth, SwarmSigningKey, Vec<SwarmSigningKey>) {
    let profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    activate_fixture(profile, db, provision(profile_id)).await
}

pub async fn fixture_for_profile(
    profile: &Path,
    db: SwarmDb,
    profile_id: String,
    external_settler: Option<&str>,
) -> (Auth, SwarmSigningKey, Vec<SwarmSigningKey>) {
    // Historical reward checks can span midnight. Use the same reward-only
    // grant as the independent service, with no transfer scope or peer pin.
    let c = issue(
        profile_id,
        &roster_for_lab(external_settler),
        "fixture@mail.example.test",
    );
    activate_fixture(profile, db, reward_only(c)).await
}

impl Auth {
    // Only the synthetic, already completed service hour uses this clock.
    // The measured lab and every ordinary login record the actual time.
    pub(crate) async fn historical_reward_fixture(self, swarm: &monarr_swarm::SwarmModule) -> Self {
        let member = self.authorize("reward").unwrap().into();
        let state = Arc::into_inner(self.0.unwrap()).unwrap();
        state.db.record_reward_session(&member).await.unwrap();
        drop(state.db);
        swarm.shutdown_graceful(Duration::from_secs(3)).await;
        {
            let db = rusqlite::Connection::open(swarm.paths().swarm_db_path()).unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE swarm_rescue_sessions_v1 SET started=(
                    SELECT unixepoch(issued_at) FROM swarm_standing_leases WHERE lease_id=?1)
                 WHERE lease_id=?1 AND actor_hash=?2 AND successor IS NULL AND retired_at IS NULL",
                    rusqlite::params![member.lease_id, member.reward_actor_digest().unwrap()],
                )
                .unwrap(),
                1
            );
        }
        let db = swarm.ensure_opened().await.unwrap().swarm_db().clone();
        Self(Some(Arc::new(State { db, ..state })))
    }
}

fn reward_only(mut c: Credentials) -> Credentials {
    let mut grant = c.config.access.payload;
    grant.scopes = vec!["reward".into()];
    grant.peer_sha256 = None;
    c.config.access = SigEnvelope::sign(&c.issuer, DOMAIN, &c.config.swarm_id, grant).unwrap();
    c
}

// Only the mailbox round trip is stubbed here. Exercise the staged files,
// signed enrollment and reward session receipt used by the real signer.
pub async fn consent_fixture_for_profile(
    profile: &Path,
    db: SwarmDb,
    profile_id: String,
) -> (Auth, SwarmSigningKey, Vec<SwarmSigningKey>) {
    let c = reward_only(provision(profile_id));
    stage_profile(profile, &c.config, &c.token, &c.node);
    let mut local = state(profile, db);
    Arc::get_mut(&mut local).unwrap().signer = c.config.access.payload.profile_id.clone();
    let auth = Auth(Some(local));
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    (auth, c.issuer, c.others)
}

async fn activate_fixture(
    profile: &Path,
    db: SwarmDb,
    credentials: Credentials,
) -> (Auth, SwarmSigningKey, Vec<SwarmSigningKey>) {
    let mut state = state(profile, db);
    let Credentials {
        config,
        node,
        issuer,
        token,
        others,
    } = credentials;
    Arc::get_mut(&mut state).unwrap().signer = config.access.payload.profile_id.clone();
    let candidate = state.candidate(&config, &token, &node).unwrap();
    let session = state
        .activate(&config, &token, &node, candidate)
        .await
        .unwrap();
    *state.session.write().unwrap() = Some(session);
    (Auth(Some(state)), issuer, others)
}

#[tokio::test]
async fn stale_mixed_grant_can_enroll_but_has_no_privileged_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(
        dir.path(),
        SwarmDb::open(&dir.path().join("swarm.db")).unwrap(),
    );
    let mut authorities = authority();
    let midnight = Utc::now()
        .date_naive()
        .succ_opt()
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    authorities.now = midnight - chrono::Duration::minutes(30);
    let mut c = issue(
        state.signer.clone(),
        &authorities,
        "mixed@mail.example.test",
    );
    let session = |c: &Credentials, at| {
        state
            .candidate_at(&c.config, &c.token, &c.node, at)
            .unwrap()
    };
    // The signed transfer scope matters even without a companion permit.
    assert!(c.config.transport_permit.is_none());
    assert_eq!(
        session(&c, midnight - chrono::Duration::seconds(1))
            .scopes
            .len(),
        2
    );
    let held = session(&c, midnight);
    assert!(held.scopes.is_empty() && held.permit.is_none());
    assert!(held.expiry > midnight);
    let mut grant = c.config.access.payload;
    grant.scopes = vec!["reward".into()];
    grant.peer_sha256 = None;
    c.config.access = SigEnvelope::sign(&c.issuer, DOMAIN, &c.config.swarm_id, grant).unwrap();
    assert_eq!(session(&c, midnight).scopes, ["reward"]);
    authorities.now = midnight;
    let fresh = issue(
        state.signer.clone(),
        &authorities,
        "mixed@mail.example.test",
    );
    assert_eq!(session(&fresh, midnight).scopes, ["reward", "export"]);
}

#[tokio::test]
async fn wallet_request_survives_refresh_but_cannot_resume_after_denial() {
    use monarr_swarm::rewards::SettlementAccess;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let profile = state(dir, SwarmDb::open(&dir.join("swarm.db")).unwrap());
    let credentials = provision(profile.signer.clone());
    stage_profile(
        dir,
        &credentials.config,
        &credentials.token,
        &credentials.node,
    );
    let auth = Auth(Some(profile));
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    let (member, first) = auth.reward_access().unwrap();
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    first.with_session(&member, || Ok(())).unwrap();

    let (_, queued) = auth.reward_access().unwrap();
    assert!(auth
        .refresh_using(async |_, _| Err("capmail_access_denied"))
        .await
        .is_err());
    assert!(auth.reward_access().is_err());
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    let (same, retry) = auth.reward_access().unwrap();
    assert!(same == member);
    let stale = queued.with_session::<()>(&member, || panic!("stale wallet action ran"));
    assert_eq!(stale.unwrap_err(), "reward_authority_held");
    retry.with_session(&member, || Ok(())).unwrap();

    // Replacing a bearer also invalidates queued work, even without an
    // intervening failed login or any change to the signed profile.
    let (_, queued) = auth.reward_access().unwrap();
    std::fs::write(dir.join("capmail.token"), b"mbx_replacement").unwrap();
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(auth.reward_access().unwrap().0 == member);
    assert_eq!(
        queued.with_session(&member, || Ok(())).unwrap_err(),
        "reward_authority_held"
    );
}

#[tokio::test]
async fn status_tracks_denial_and_recovery_with_the_session() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut profile = state(dir, SwarmDb::open(&dir.join("swarm.db")).unwrap());
    Arc::get_mut(&mut profile).unwrap().worker.enabled = true;
    let credentials = provision(profile.signer.clone());
    stage_profile(
        dir,
        &credentials.config,
        &credentials.token,
        &credentials.node,
    );
    let auth = Auth(Some(profile));
    auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert!(auth.authorize("reward").is_ok());
    let refused = auth
        .refresh_using(async |_, _| {
            let checking = auth.status();
            assert_eq!(checking["renewal"]["state"], "checking");
            assert!(checking["renewal"]["checked_at"].is_null());
            assert_eq!(checking["authenticated"], true);
            Err("capmail_access_denied")
        })
        .await;
    assert_eq!(refused.unwrap_err(), "capmail_access_denied");
    let (held, receive, export) = auth.status_with_pair(Some((&"34".repeat(32), &"12".repeat(32))));
    assert_eq!(held["renewal"]["state"], "capmail_access_denied");
    assert_eq!(held["renewal"]["held_at"], "configuration");
    assert_eq!(held["authenticated"], false);
    assert!(!receive && !export && auth.authorize("reward").is_err());
    let resumed = auth.refresh_using(async |_, _| Ok(())).await.unwrap();
    assert_eq!(resumed["capmail"], auth.status());
    assert_eq!(
        resumed["capmail"]["renewal"]["state"],
        "renewal_unavailable"
    );
    assert_eq!(resumed["capmail"]["authenticated"], true);
    assert!(auth.authorize("reward").is_ok());
}

#[tokio::test]
async fn scopes_pins_and_fail_closed_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let (a, _, _) = fixture(tmp.path(), db).await;
    assert!(a.authorize("reward").is_ok() && a.authorize("receive").is_err());
    // A legacy profile can authenticate locally. Its peer pin alone
    // cannot authorize serving content.
    assert!(matches!(
        a.transfer("export", &"34".repeat(32), &"12".repeat(32)),
        Err("transport_approval_required")
    ));
    assert!(matches!(
        a.transfer("export", &"34".repeat(32), &"ab".repeat(32)),
        Err("unauthorized_peer")
    ));
    assert!(a.refresh().await.is_err());
    assert!(a.authorize("reward").is_err());
    assert!(matches!(
        a.transfer("export", &"34".repeat(32), &"12".repeat(32)),
        Err("authentication_required")
    ));
}

#[test]
fn renewal_requires_the_same_unique_known_scopes_in_any_order() {
    let roles = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let original = roles(&["receive", "reward"]);
    assert!(same_scopes(&original, &roles(&["reward", "receive"])));
    assert!(same_scopes(
        &roles(&["reward", "export", "receive"]),
        &roles(&["receive", "reward", "export"])
    ));
    for different in [
        roles(&["reward"]),
        roles(&["export", "reward"]),
        roles(&["export", "receive", "reward"]),
    ] {
        assert!(!same_scopes(&original, &different));
        assert!(!same_scopes(&different, &original));
    }
    for invalid in [
        roles(&[]),
        roles(&["receive", "receive"]),
        roles(&["reward", "receive", "reward"]),
        roles(&["receive", "Reward"]),
        roles(&["receive", "unknown"]),
    ] {
        assert!(!same_scopes(&invalid, &invalid));
        assert!(!same_scopes(&invalid, &original));
        assert!(!same_scopes(&original, &invalid));
    }
}

#[tokio::test]
async fn signed_scope_binds_profile_lease_peer_and_active_session_expiry() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let state = state(tmp.path(), db);
    let Credentials {
        mut config,
        node,
        token,
        ..
    } = provision(state.signer.clone());
    let mut valid = state.candidate(&config, &token, &node).unwrap();
    // Ordering is part of the signed payload even though the same roles
    // may arrive in another order under a valid successor signature.
    config.access.payload.scopes.reverse();
    assert!(state.candidate(&config, &token, &node).is_err());
    config.access.payload.scopes.reverse();
    for field in [
        "profile_id",
        "member_id",
        "member_key",
        "lease_id",
        "peer_sha256",
    ] {
        let original = serde_json::to_value(&config.access.payload).unwrap();
        let mut tampered = original.clone();
        tampered[field] = json!("0".repeat(64));
        config.access.payload = serde_json::from_value(tampered).unwrap();
        assert!(state.candidate(&config, &token, &node).is_err());
        config.access.payload = serde_json::from_value(original).unwrap();
    }
    valid.expiry = Utc::now() - chrono::Duration::seconds(1);
    *state.session.write().unwrap() = Some(valid);
    let expired = Auth(Some(state));
    assert!(expired.authorize("export").is_err());
    assert!(matches!(
        expired.transfer("export", &"34".repeat(32), &"12".repeat(32)),
        Err("authentication_required")
    ));

    // Simulate a wall-clock rollback into the original lease window. The
    // monotonic clock already advanced past the shorter remaining lifetime.
    {
        let mut guard = expired.0.as_ref().unwrap().session.write().unwrap();
        let session = guard.as_mut().unwrap();
        session.expiry = session.issued + chrono::Duration::seconds(30);
        session.start = Instant::now() - Duration::from_secs(31);
    }
    assert_eq!(expired.status()["authenticated"], false);
    assert!(matches!(
        expired.transfer("export", &"34".repeat(32), &"12".repeat(32)),
        Err("authentication_required")
    ));
}

#[tokio::test]
async fn session_requires_node_issuer_swarm_mailbox_and_witness_quorum() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let state = state(tmp.path(), db);
    let Credentials {
        mut config,
        node,
        issuer,
        token,
        ..
    } = provision(state.signer.clone());
    let original = std::mem::replace(&mut config.mailbox, "another@mail.example.test".into());
    assert!(state.candidate(&config, &token, &node).is_err());
    config.mailbox = original;
    assert!(state.candidate(&config, &token, &issuer).is_err());
    config.access.payload.scopes.push("receive".into());
    assert!(state.candidate(&config, &token, &node).is_err());
    config.access.payload.scopes.pop();
    let candidate = state.candidate(&config, &token, &node).unwrap();
    config.membership["subnet_attestations"] = json!([]);
    assert!(state
        .activate(&config, &token, &node, candidate)
        .await
        .is_err());
}

#[tokio::test]
async fn reject_redirected_or_unapproved_renewal_before_loading_mailbox_secret() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let mut state = state(tmp.path(), db);
    let Credentials {
        mut config,
        node,
        token,
        ..
    } = provision(state.signer.clone());
    let write = |name: &str, data: &[u8]| {
        let mut f = private_file(&tmp.path().join(name), true).unwrap();
        f.set_len(0).unwrap();
        f.write_all(data).unwrap();
    };
    let mut trusted = Trust {
        local_gateway: None,
        server: config.access.payload.server.clone(),
        server_key: config.access.payload.server_key.clone(),
        mailbox: config.mailbox.clone(),
        swarm_id: config.swarm_id.clone(),
        issuer_key: config.issuer_key.clone(),
    };
    write("capmail-trust.json", &serde_json::to_vec(&trusted).unwrap());
    write("standing.scap", token.expose_secret().as_bytes());
    write("member.pk8", node.pkcs8_der());
    let other = SwarmSigningKey::generate().unwrap();
    config.issuer_key = other.public_key_b64();
    config.access =
        SigEnvelope::sign(&other, DOMAIN, &config.swarm_id, config.access.payload).unwrap();
    write("capmail.json", &serde_json::to_vec(&config).unwrap());
    assert!(matches!(
        state.verify().await,
        Err("untrusted_access_bundle")
    ));
    trusted.issuer_key = config.issuer_key.clone();
    write("capmail-trust.json", &serde_json::to_vec(&trusted).unwrap());
    assert!(matches!(state.verify().await, Err("standing_denied")));
    Arc::get_mut(&mut state).unwrap().worker.enabled = true;
    assert!(matches!(state.verify().await, Err("standing_denied")));
    config.access.payload.server = "https://elsewhere.example.org".into();
    config.access =
        SigEnvelope::sign(&other, DOMAIN, &config.swarm_id, config.access.payload).unwrap();
    write("capmail.json", &serde_json::to_vec(&config).unwrap());
    assert!(matches!(
        state.verify().await,
        Err("untrusted_access_bundle")
    ));
}

#[tokio::test]
async fn mailbox_reply_cannot_activate_a_replaced_or_withdrawn_grant() {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let state = state(dir, SwarmDb::open(&dir.join("swarm.db")).unwrap());
    let Credentials {
        mut config,
        node,
        token,
        issuer,
        ..
    } = provision(state.signer.clone());
    let trust = Trust {
        local_gateway: None,
        server: config.access.payload.server.clone(),
        server_key: config.access.payload.server_key.clone(),
        mailbox: config.mailbox.clone(),
        swarm_id: config.swarm_id.clone(),
        issuer_key: config.issuer_key.clone(),
    };
    // Replace complete read-only files as an operator would, including a
    // narrower signed grant issued for the same member and standing lease.
    let install = |name: &str, data: &[u8]| {
        let stage = dir.join("next");
        let mut f = std::fs::File::options()
            .mode(0o400)
            .write(true)
            .create_new(true)
            .open(&stage)
            .unwrap();
        f.write_all(data).unwrap();
        std::fs::rename(stage, dir.join(name)).unwrap();
    };
    install("capmail-trust.json", &serde_json::to_vec(&trust).unwrap());
    install("capmail.json", &serde_json::to_vec(&config).unwrap());
    install("standing.scap", token.expose_secret().as_bytes());
    install("member.pk8", node.pkcs8_der());
    install("capmail.token", b"mbx_original");

    config.access.payload.scopes = vec!["reward".to_owned()];
    config.access =
        SigEnvelope::sign(&issuer, DOMAIN, &config.swarm_id, config.access.payload).unwrap();
    let narrowed = serde_json::to_vec(&config).unwrap();
    let changed = state
        .verify_using(async |_, bearer| {
            assert_eq!(bearer.expose_secret(), "mbx_original");
            install("capmail.json", &narrowed);
            Ok(())
        })
        .await;
    assert!(matches!(changed, Err("credentials_changed")));
    let changed = state
        .verify_using(async |_, _| {
            install("capmail.token", b"mbx_replaced");
            Ok(())
        })
        .await;
    assert!(matches!(changed, Err("credentials_changed")));
    for file in [
        "capmail.token",
        "standing.scap",
        "member.pk8",
        "capmail-trust.json",
        "capmail.json",
    ] {
        let previous = private_read(dir, file, 131072).unwrap();
        let withdrawn = state
            .verify_using(async |_, _| {
                std::fs::remove_file(dir.join(file)).unwrap();
                Ok(())
            })
            .await;
        assert!(matches!(withdrawn, Err(INVALID)), "{file}");
        install(file, &previous);
    }
    // No old session or lease may have been committed during the failures.
    assert!(state.session.read().unwrap().is_none());
    assert_eq!(state.governance(&config, &token, None).await.unwrap(), None);
    let session = state
        .verify_using(async |_, bearer| {
            assert_eq!(bearer.expose_secret(), "mbx_replaced");
            Ok(())
        })
        .await
        .unwrap();
    *state.session.write().unwrap() = Some(session);
    let auth = Auth(Some(state));
    assert!(auth.authorize("reward").is_ok());
    assert!(matches!(auth.authorize("export"), Err("scope_denied")));
}

#[tokio::test]
async fn renewal_preserves_stream_only_under_the_same_mailbox_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state(
        tmp.path(),
        SwarmDb::open(&tmp.path().join("swarm.db")).unwrap(),
    );
    let mut authorities = authority();
    authorities.now = Utc::now();
    let Credentials {
        mut config,
        token,
        node,
        issuer,
        ..
    } = issue(
        state.signer.clone(),
        &authorities,
        "member0@mail.example.test",
    );
    let tls = rcgen::generate_simple_self_signed(vec!["mail.example.test".to_owned()]).unwrap();
    let trust = |port: u16| -> Trust {
        serde_json::from_value(json!({
            "server":config.access.payload.server,"server_key":config.access.payload.server_key,
            "mailbox":config.mailbox,"swarm_id":config.swarm_id,"issuer_key":config.issuer_key,
            "local_gateway":{"hostname":"mail.example.test","port":port,
                             "tls_root_der":STANDARD.encode(tls.cert.der())}
        }))
        .unwrap()
    };
    let original = trust(4433);
    let moved = trust(4434);
    let token_pin =
        |trust: &Trust, token: &str| Some(trust.mail_pin(&SecretString::new(token)).unwrap());
    let mut lease = SwarmStandingLease::decode(token.expose_secret()).unwrap();
    let mut candidate = |lease: &SwarmStandingLease, reverse: bool| {
        let mut grant: Grant = serde_json::from_value(json!(config.access.payload)).unwrap();
        grant.lease_id = lease.lease_id.to_string();
        if reverse {
            grant.scopes.reverse();
        }
        config.access = SigEnvelope::sign(&issuer, DOMAIN, &config.swarm_id, grant).unwrap();
        config.transport_permit = Some(
            Permit::issue(
                &issuer,
                &config.swarm_id,
                &config.access.signature_b64,
                crate::permit::Pairing {
                    local: &"34".repeat(32),
                    peer: config.access.payload.peer_sha256.as_deref().unwrap(),
                    generation: 0,
                    scopes: &config.access.payload.scopes,
                },
                lease.expires_at,
            )
            .unwrap(),
        );
        let signed = SecretString::new(lease.encode().unwrap());
        let mut session = state.candidate(&config, &signed, &node).unwrap();
        session.authenticated_source = Some(blake3::hash(signed.expose_secret().as_bytes()));
        session.authenticated_mail = token_pin(&original, "mbx_a");
        session
    };
    let prior = candidate(&lease, false);
    lease.lease_id = Uuid::new_v4();
    let r = &authorities.roster;
    lease.sign_witnesses(&[&r[1], &r[2], &r[3]]).unwrap();
    assert!(candidate(&lease, false).continues_pair(&prior));
    let mut next = candidate(&lease, true);
    assert_ne!(prior.scopes, next.scopes);
    assert_ne!(prior.authenticated_source, next.authenticated_source);
    assert!(next.continues_pair(&prior));
    next.authenticated_mail = token_pin(&moved, "mbx_a");
    assert!(!next.continues_pair(&prior));
    next.authenticated_mail = token_pin(&original, "mbx_b");
    assert!(!next.continues_pair(&prior));
}

#[tokio::test]
async fn staged_renewal_keeps_old_pair_until_switch_and_blocks_retired_authority() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db_path = dir.join("swarm.db");
    let profile = state(dir, SwarmDb::open(&db_path).unwrap());
    let authorities = authority();
    let Credentials {
        config,
        node,
        token,
        issuer,
        ..
    } = issue(
        profile.signer.clone(),
        &authorities,
        "renew@mail.example.test",
    );
    let old_doc = serde_json::to_vec(&config).unwrap();
    let store = |name: &str, data: &[u8]| {
        private_file(&dir.join(name), true)
            .unwrap()
            .write_all(data)
            .unwrap()
    };
    store("standing.scap", token.expose_secret().as_bytes());
    store("capmail.json", &old_doc);
    let initial = profile.candidate(&config, &token, &node).unwrap();
    profile
        .activate(&config, &token, &node, initial)
        .await
        .unwrap();

    let mut next: Config = serde_json::from_slice(&old_doc).unwrap();
    let mut lease = SwarmStandingLease::decode(token.expose_secret()).unwrap();
    let r = &authorities.roster;
    lease.lease_id = Uuid::new_v4();
    lease.issued_at += chrono::Duration::minutes(1);
    lease.expires_at += chrono::Duration::minutes(1);
    lease.operational_epoch_day = (lease.issued_at.timestamp() / 86400) as u64;
    lease.sign_witnesses(&[&r[1], &r[2], &r[3]]).unwrap();
    let attestations:Vec<_>=r[1..4].iter().map(|(sk,_)|SigEnvelope::sign(sk,
        "monarr.swarm.subnet_attestation.v1",&next.swarm_id,
        json!({"member_cert_id":lease.member_cert_id,"lease_id":lease.lease_id,"subnet":{"V4":[8,8,8]}})
    ).unwrap()).collect();
    next.membership["subnet_attestations"] = json!(attestations);
    next.access.payload.lease_id = lease.lease_id.to_string();
    next.access = SigEnvelope::sign(&issuer, DOMAIN, &next.swarm_id, next.access.payload).unwrap();
    let latest = lease.encode().unwrap();
    store(
        &format!("standing-{}.scap", lease.lease_id),
        latest.as_bytes(),
    );
    store("next.json", &serde_json::to_vec(&next).unwrap());
    let current = || {
        serde_json::from_slice::<Config>(&private_read(dir, "capmail.json", 131072).unwrap())
            .unwrap()
    };
    assert_eq!(
        standing(dir, &current()).unwrap().expose_secret(),
        token.expose_secret()
    );
    std::fs::rename(dir.join("next.json"), dir.join("capmail.json")).unwrap();
    let lease_token = standing(dir, &current()).unwrap();
    assert_eq!(lease_token.expose_secret(), latest);
    let session = profile.candidate(&next, &lease_token, &node).unwrap();
    let body = json!({"swarm_id":next.swarm_id,"membership":next.membership});
    let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
    let issuer_pk = issuer.public_key_b64();
    profile
        .db
        .preflight_session(&body, &lease_token, &key, &issuer_pk)
        .await
        .unwrap();
    profile
        .activate(&next, &lease_token, &node, session)
        .await
        .unwrap();
    let old: Config = serde_json::from_slice(&old_doc).unwrap();
    let old_body = json!({"swarm_id":old.swarm_id,"membership":old.membership});
    assert!(profile
        .db
        .preflight_session(&old_body, &token, &key, &issuer_pk)
        .await
        .is_err());
    profile
        .db
        .preflight_session(&body, &lease_token, &key, &issuer_pk)
        .await
        .unwrap();
    drop(profile);
    {
        let c = rusqlite::Connection::open(&db_path).unwrap();
        c.execute("INSERT INTO swarm_revocation_deltas VALUES(1,'issuer',?1,'revoke','fixture','hash','[]',datetime('now'))",
            [&issuer_pk]).unwrap();
    }
    let db = SwarmDb::open(&db_path).unwrap();
    assert!(db
        .preflight_session(&body, &lease_token, &key, &issuer_pk)
        .await
        .is_err());
    assert!(db
        .activate_session(&body, &lease_token, &key, &issuer_pk)
        .await
        .is_err());
}

#[tokio::test]
async fn signed_roster_removes_authority_across_refresh_and_restart() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("swarm.db");
    let file = tmp.path().join("governance.json");
    let profile = state(tmp.path(), SwarmDb::open(&path).unwrap());
    let authorities = authority();
    let Credentials {
        config,
        node,
        token,
        ..
    } = issue(
        profile.signer.clone(),
        &authorities,
        "fixture@mail.example.test",
    );
    let stage = |cp: &SigEnvelope<GovernanceEpochCheckpoint>| {
        let mut f = private_file(&file, true).unwrap();
        f.set_len(0).unwrap();
        f.write_all(&cp.to_bounded_json().unwrap()).unwrap();
    };
    let sign = |cp| {
        SigEnvelope::sign(
            &authorities.root,
            DOMAIN_GOV_CHECKPOINT,
            &config.swarm_id,
            cp,
        )
        .unwrap()
    };
    let now = Utc::now();
    let mut cp = GovernanceEpochCheckpoint {
        generation: 1,
        epoch_month: now.format("%Y-%m").to_string(),
        issued_at: now - chrono::Duration::minutes(1),
        active_root_pubkey_b64: authorities.root.public_key_b64(),
        active_supernode_cert_ids: authorities
            .roster
            .iter()
            .map(|(_, sn)| sn.cert_id)
            .collect(),
        min_alg: AlgId::Ed25519V1,
        min_protocol_version: "1.0.0".into(),
        previous_min_protocol_version: None,
        announced_utc: None,
        sunset_utc: None,
        urgent_cve: false,
        urgent_cve_cosigs: vec![],
        trusted_zk_relay_domains: vec![],
    };
    let original = sign(cp.clone());
    let mut modified = original.clone();
    modified.payload.active_supernode_cert_ids.remove(4);
    stage(&modified);
    assert!(profile
        .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
        .await
        .is_err());
    stage(&original);
    assert_eq!(
        profile
            .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
            .await
            .unwrap(),
        None
    );
    let initial = profile.candidate(&config, &token, &node).unwrap();
    let mut session = profile
        .activate(&config, &token, &node, initial)
        .await
        .unwrap();
    assert_eq!(
        profile
            .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
            .await
            .unwrap(),
        Some(1)
    );
    session.generation = 1;
    *profile.session.write().unwrap() = Some(session);
    let auth = Auth(Some(profile.clone()));
    assert_eq!(auth.status()["governance_generation"], 1);
    let authorize = || {
        let body = json!({"swarm_id":config.swarm_id, "membership":config.membership});
        let secret = SecretString::new(STANDARD.encode(node.pkcs8_der()));
        let current = &profile;
        let token = &token;
        let issuer = &config.issuer_key;
        async move {
            current
                .db
                .preflight_session(&body, token, &secret, issuer)
                .await
        }
    };
    assert!(authorize().await.is_ok());
    cp.generation = 2;
    cp.active_supernode_cert_ids.pop();
    stage(&sign(cp.clone()));
    assert!(profile
        .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
        .await
        .is_err()); // repeated timestamp
    cp.issued_at = now;
    let mut foreign = cp.clone();
    foreign.active_supernode_cert_ids.push(Uuid::new_v4());
    stage(&sign(foreign));
    assert!(profile
        .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
        .await
        .is_err());
    assert!(authorize().await.is_ok());
    let next = sign(cp);
    stage(&next);
    assert_eq!(
        profile
            .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
            .await
            .unwrap(),
        Some(2)
    );
    assert!(auth.authorize("reward").is_err());
    assert!(authorize().await.is_err());
    stage(&original);
    assert!(profile
        .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
        .await
        .is_err());
    stage(&next);
    assert_eq!(
        profile
            .governance(&config, &token, profile.checkpoint().unwrap().as_ref())
            .await
            .unwrap(),
        Some(2)
    );
    drop(auth);
    drop(profile);
    std::fs::remove_file(file).unwrap();
    let reopened = state(tmp.path(), SwarmDb::open(&path).unwrap());
    assert_eq!(
        reopened
            .governance(&config, &token, reopened.checkpoint().unwrap().as_ref())
            .await
            .unwrap(),
        Some(2)
    );
    let body = json!({"swarm_id":config.swarm_id, "membership":config.membership});
    let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
    assert!(reopened
        .db
        .preflight_session(&body, &token, &key, &config.issuer_key)
        .await
        .is_err());
}

fn store_profile_file(dir: &Path, name: &str, data: &[u8]) {
    use std::io::Write;
    let mut file = private_file(&dir.join(name), true).unwrap();
    file.set_len(0).unwrap();
    file.write_all(data).unwrap();
}

fn stage_profile(dir: &Path, config: &Config, token: &SecretString, node: &SwarmSigningKey) {
    let trust = Trust {
        local_gateway: None,
        server: config.access.payload.server.clone(),
        server_key: config.access.payload.server_key.clone(),
        mailbox: config.mailbox.clone(),
        swarm_id: config.swarm_id.clone(),
        issuer_key: config.issuer_key.clone(),
    };
    store_profile_file(
        dir,
        "capmail-trust.json",
        &serde_json::to_vec(&trust).unwrap(),
    );
    store_profile_file(dir, "capmail.json", &serde_json::to_vec(&config).unwrap());
    store_profile_file(dir, "standing.scap", token.expose_secret().as_bytes());
    store_profile_file(dir, "member.pk8", node.pkcs8_der());
    store_profile_file(dir, "capmail.token", b"mbx_history");
}

impl TestAuthority {
    fn checkpoint(&self, generation: u64, before_lease: i64, removed: &[usize]) -> Checkpoint {
        let issued_at = self.now - chrono::Duration::minutes(before_lease);
        let cp = GovernanceEpochCheckpoint {
            generation,
            epoch_month: issued_at.format("%Y-%m").to_string(),
            issued_at,
            active_root_pubkey_b64: self.root.public_key_b64(),
            active_supernode_cert_ids: self
                .roster
                .iter()
                .enumerate()
                .filter_map(|(i, (_, sn))| (!removed.contains(&i)).then_some(sn.cert_id))
                .collect(),
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.0.0".into(),
            previous_min_protocol_version: None,
            announced_utc: None,
            sunset_utc: None,
            urgent_cve: false,
            urgent_cve_cosigs: vec![],
            trusted_zk_relay_domains: vec![],
        };
        SigEnvelope::sign(
            &self.root,
            DOMAIN_GOV_CHECKPOINT,
            &self.genesis.swarm_id_hex().unwrap(),
            cp,
        )
        .unwrap()
    }
}

#[tokio::test]
async fn cold_profile_catches_up_from_signed_history_without_granting_new_scopes() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db_path = dir.join("swarm.db");
    let profile = state(dir, SwarmDb::open(&db_path).unwrap());
    let mut authorities = authority();
    let now = Utc::now();
    authorities.now = (now - chrono::Duration::minutes(60))
        .max(now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc());
    let Credentials {
        mut config,
        node,
        token,
        issuer,
        ..
    } = issue(
        profile.signer.clone(),
        &authorities,
        "history@mail.example.test",
    );
    let local = "34".repeat(32);
    let peer = config.access.payload.peer_sha256.as_deref().unwrap();
    config.transport_permit = Some(
        Permit::issue(
            &issuer,
            &config.swarm_id,
            &config.access.signature_b64,
            crate::permit::Pairing {
                local: &local,
                peer,
                generation: 2,
                scopes: &config.access.payload.scopes,
            },
            SwarmStandingLease::decode(token.expose_secret())
                .unwrap()
                .expires_at,
        )
        .unwrap(),
    );
    stage_profile(dir, &config, &token, &node);
    let first = authorities.checkpoint(1, 30, &[]);
    let second = authorities.checkpoint(2, 20, &[4]);
    let mut forged = second.clone();
    forged.payload.active_supernode_cert_ids.pop();
    let stage = |chain: Value| {
        store_profile_file(dir, "governance.json", &serde_json::to_vec(&chain).unwrap())
    };
    let no_probe = async |_: &Trust, _: &SecretString| -> Result<()> {
        panic!("governance must be checked before accessing the mailbox")
    };
    assert!(matches!(profile.verify_using(no_probe).await, Err(HELD)));
    for chain in [
        json!([]),
        json!(first),   // a single legacy checkpoint would also leave the profile behind
        json!([first]), // does not match the grant's pinned generation
        json!([second]),
        json!([first, forged]),
        json!([first, authorities.checkpoint(2, 20, &[5])]), // issuer removed
        json!([first, authorities.checkpoint(2, 20, &[2])]), // witness removed
        json!([first, authorities.checkpoint(2, -1, &[4])]), // lease predates update
    ] {
        stage(chain);
        assert!(matches!(profile.verify_using(no_probe).await, Err(HELD)));
    }
    let path = dir.join("governance.json");
    stage(json!([first, second]));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(profile.verify_using(no_probe).await.is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        profile
            .db
            .sync_profile_governance(&config.swarm_id, None, Utc::now())
            .await
            .unwrap(),
        None
    );
    assert!(matches!(
        profile
            .verify_using(async |_, _| Err("mailbox_denied"))
            .await,
        Err("mailbox_denied")
    ));
    assert!(matches!(
        profile
            .verify_using(async |_, _| {
                stage(json!([
                    first,
                    second,
                    authorities.checkpoint(3, 10, &[4, 5])
                ]));
                Ok(())
            })
            .await,
        Err("credentials_changed")
    ));
    stage(json!([first, second]));
    assert_eq!(
        profile
            .db
            .sync_profile_governance(&config.swarm_id, None, Utc::now())
            .await
            .unwrap(),
        None
    );
    let session = profile
        .verify_using(async |_, bearer| {
            assert_eq!(bearer.expose_secret(), "mbx_history");
            Ok(())
        })
        .await
        .unwrap();
    *profile.session.write().unwrap() = Some(session);
    let auth = Auth(Some(profile.clone()));
    assert_eq!(auth.status()["governance_generation"], 2);
    assert!(auth.transfer("export", &local, peer).is_ok());
    assert!(auth.transfer("receive", &local, peer).is_err());
    assert!(auth.transfer("export", &"ab".repeat(32), peer).is_err());
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        profile
            .verify_using(async |_, _| Ok(()))
            .await
            .unwrap()
            .generation,
        2
    );

    // Both a conflicting prefix under a valid root and a rollback must fail
    // before contacting the mailbox, even with the original grant installed.
    for history in [
        json!([authorities.checkpoint(1, 29, &[]), second]),
        json!([first]),
    ] {
        stage(history);
        assert!(matches!(profile.verify_using(no_probe).await, Err(HELD)));
    }
    stage(json!([first, second]));
    let session = profile.verify_using(async |_, _| Ok(())).await.unwrap();
    *profile.session.write().unwrap() = Some(session);
    assert!(auth.authorize("reward").is_ok());
    stage(json!([
        first,
        second,
        authorities.checkpoint(3, 10, &[4, 5])
    ]));
    assert!(matches!(profile.verify_using(no_probe).await, Err(HELD)));
    assert!(auth.authorize("reward").is_err());
    let signer = profile.signer.clone();
    drop(auth);
    drop(profile);
    std::fs::remove_file(path).unwrap();
    let mut reopened = state(dir, SwarmDb::open(&db_path).unwrap());
    Arc::get_mut(&mut reopened).unwrap().signer = signer;
    assert_eq!(
        reopened.governance(&config, &token, None).await.unwrap(),
        Some(3)
    );
    assert!(matches!(
        reopened.verify_using(no_probe).await,
        Err("standing_denied")
    ));
}

#[tokio::test]
async fn cold_profile_commits_five_to_four_transition_and_two_witness_lease_atomically() {
    for array in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("swarm.db");
        let profile = state(dir, SwarmDb::open(&path).unwrap());
        let mut authorities = authority();
        // Keep the anchor, three witnesses and issuer in genesis. The root
        // then removes the third witness before the two signatures are used.
        authorities
            .genesis
            .supernodes
            .retain(|sn| sn.cert_id != authorities.roster[4].1.cert_id);
        authorities.now = Utc::now() - chrono::Duration::minutes(30);
        let Credentials {
            mut config,
            node,
            token,
            ..
        } = issue(
            profile.signer.clone(),
            &authorities,
            "reduced@mail.example.test",
        );
        let mut lease = SwarmStandingLease::decode(token.expose_secret()).unwrap();
        lease.witness_sigs.pop();
        let token = SecretString::new(lease.encode().unwrap());
        config.membership["certificate"]["witness_sigs"]
            .as_array_mut()
            .unwrap()
            .pop();
        config.membership["subnet_attestations"]
            .as_array_mut()
            .unwrap()
            .pop();
        assert_eq!(lease.witness_sigs.len(), 2);
        let update = authorities.checkpoint(1, 1, &[3, 4]);
        stage_profile(dir, &config, &token, &node);
        // The identical two signatures do not meet the genesis threshold.
        assert!(matches!(
            profile
                .verify_using(async |_, _| panic!("missing approval"))
                .await,
            Err("standing_denied")
        ));
        let history = if array {
            json!([update])
        } else {
            json!(update)
        };
        store_profile_file(
            dir,
            "governance.json",
            &serde_json::to_vec(&history).unwrap(),
        );
        // The daemon owns the database exclusively. Install and remove the
        // test trigger only while the profile has been fully shut down.
        drop(profile);
        let reopen = || {
            let mut profile = state(dir, SwarmDb::open(&path).unwrap());
            Arc::get_mut(&mut profile).unwrap().signer = config.access.payload.profile_id.clone();
            profile
        };
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_lease BEFORE INSERT ON swarm_standing_leases
            BEGIN SELECT RAISE(ABORT, 'fixture lease failure'); END;",
            )
            .unwrap();
        let profile = reopen();
        let mut probed = false;
        let failed = profile
            .verify_using(async |_, _| {
                assert_eq!(
                    profile
                        .db
                        .sync_profile_governance(&config.swarm_id, None, Utc::now())
                        .await
                        .unwrap(),
                    None
                );
                probed = true;
                Ok(())
            })
            .await;
        assert!(probed && matches!(failed, Err("standing_denied")));
        assert!(profile.session.read().unwrap().is_none());
        drop(profile);
        let connection = rusqlite::Connection::open(&path).unwrap();
        let rows:i64 = connection.query_row(
            "SELECT (SELECT count(*) FROM swarm_identity) + (SELECT count(*) FROM swarm_governance_epochs)
            + (SELECT count(*) FROM swarm_standing_leases) + (SELECT count(*) FROM swarm_tree_edges)",
            [], |r|r.get(0)).unwrap();
        assert_eq!(rows, 0);
        connection
            .execute_batch("DROP TRIGGER reject_lease")
            .unwrap();
        drop(connection);
        let profile = reopen();
        let session = profile.verify_using(async |_, _| Ok(())).await.unwrap();
        assert_eq!(session.generation, 1);
        let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
        let body = json!({"swarm_id":config.swarm_id, "membership":config.membership});
        assert!(profile
            .db
            .bootstrap_profile_session(&body, &token, &key, &config.issuer_key, &[update], false)
            .await
            .is_err());
        assert_eq!(
            profile
                .verify_using(async |_, _| Ok(()))
                .await
                .unwrap()
                .generation,
            1
        );
        drop(profile);
        let connection = rusqlite::Connection::open(&path).unwrap();
        let sizes:(i64,i64) = connection.query_row(
            "SELECT (SELECT json_array_length(supernode_roster_json) FROM swarm_governance_epochs WHERE epoch_num=0),
                    (SELECT json_array_length(supernode_roster_json) FROM swarm_governance_epochs WHERE epoch_num=1)",
            [], |r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(sizes, (5, 4));
    }
}

#[path = "auth/rescue_tests.rs"]
mod rescue_tests;

#[path = "auth/consent_tests.rs"]
mod consent_tests;
