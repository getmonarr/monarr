//! Test-only participants. The normal daemon cannot synthesize a mailbox
//! session, provision an authority key, or install these trust anchors.
use super::*;
use crate::{
    auth::{Auth, ServiceEnrollment},
    mail_lab::MailLab,
};
use crate::{control::Daemon, journal::Journal, local, rewards::Rewards};
use monarr_swarm::rewards::Policy;
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use tokio::time::{sleep, timeout};

mod library;

fn publish(path: &Path, data: &[u8]) {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(path)
        .unwrap();
    f.write_all(data).unwrap();
    f.sync_all().unwrap();
}

fn private_lab() -> std::path::PathBuf {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    let dir = std::env::temp_dir().join("award-lab");
    local::check_dir(&dir, local::uid().unwrap(), false).unwrap();
    monarr_storage::payload::guard_legacy_path(&dir).unwrap();
    dir
}

#[tokio::test]
#[ignore = "independent synthetic issuer only"]
async fn lab_issuer() {
    crate::service_probe::operator::serve(&private_lab()).await;
}

#[tokio::test]
#[ignore = "isolated two-machine rehearsal only"]
async fn lab_settler() {
    let dir = private_lab();
    let signer = SwarmSigningKey::generate().unwrap();
    publish(&dir.join("authority.pk8"), signer.pkcs8_der());
    publish(&dir.join("public"), signer.public_key_b64().as_bytes());
}

#[tokio::test]
#[ignore = "isolated two-machine rehearsal only"]
async fn lab_recipient() {
    let dir = private_lab();
    let remote = std::env::var("LAB_SETTLER_PUBLIC").unwrap();
    monarr_swarm_crypto::decode_ed25519_pubkey_b64(&remote).unwrap();
    let (_temp, swarm, mut f, auth) = authenticated_with(Some(&remote)).await;
    assert_ne!(f.authority.public_key_b64(), remote);
    f.policy.terms.authority_key = remote.clone();
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    f.grant.policy_digest = f.policy.terms.commitment().unwrap();
    let mut pins = trust(&f, 38);
    pins.authority_key = remote;
    let review = review(&f, 0, 3600);
    Recipient {
        swarm: Arc::new(swarm),
        auth,
        measurement: None,
        pins,
        policy: f.policy,
        review,
    }
    .serve(&dir)
    .await;
}

fn open_swarm(dir: &Path) -> Arc<SwarmModule> {
    Arc::new(SwarmModule::new(
        SwarmConfig {
            enabled: true,
            data_dir: dir.join("profile"),
            auto_ingest: false,
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
        EventBus::new(8),
    ))
}

// Use the same private CLI exchange as the fast fixture, but derive both
// checks from the active member's actual transport and the bound seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "timed loopback rehearsal with separate allocation process"]
async fn lab_measured() {
    let dir = private_lab();
    let remote = std::env::var("LAB_SETTLER_PUBLIC").unwrap();
    // Let the ordinary receive and handoff processes own the profile first.
    let received = Box::pin(crate::auth::prepare_received(&dir, &remote)).await;
    let swarm = open_swarm(&dir);
    let profile = swarm.paths().root();
    let scratch = dir.join("seed");
    for path in [profile, scratch.as_path()] {
        local::check_dir(path, local::uid().unwrap(), true).unwrap();
    }
    let profile_id = Journal::open(profile).unwrap().profile();
    let db = swarm.ensure_opened().await.unwrap().swarm_db().clone();
    let ServiceEnrollment {
        auth,
        mail,
        actor,
        issuer,
        seeder,
        observers,
        witnesses,
        renewal,
    } = Box::pin(crate::auth::service_enrollment(
        profile, db, profile_id, &remote, received,
    ))
    .await;
    // Keep the long-running service probe out of the parent test future,
    // which also owns enrollment and wallet settlement on the same thread.
    let (policy, review, entry) = Box::pin(crate::service_probe::measure(
        &swarm,
        seeder,
        observers,
        &actor,
        &issuer,
        &witnesses,
        remote.clone(),
        &scratch,
        &auth,
        &mail,
    ))
    .await;
    assert_eq!(review.award.grant.member_id, actor.member_id);
    assert_eq!(review.award.lease_id, actor.lease_id);
    assert_eq!(review.award.profile_id, actor.profile_id);
    let independent = witnesses.iter().all(|worker| worker.external.is_some());
    let integrated = std::env::var("MYCELIUM_INTEGRATED_REWARD").as_deref() == Ok("1");
    let batch = std::env::var("MYCELIUM_BATCH_REWARD").as_deref() == Ok("1");
    assert_eq!(review.award.grant.bonus_limit_mbp, batch.then_some(1));
    if batch {
        assert!(integrated);
        assert_eq!(review.award.authorized_mbp, 1);
        let seconds = review.award.closing.observation.at - review.award.opening.observation.at;
        // The witnesses observed enough real service to exceed the signed cap.
        assert!(review.award.grant.supplement_mbp_per_hour().unwrap() * seconds / 3600 > 1);
    }
    if integrated {
        assert_eq!(std::env::var("LAB_SCHEDULED_REWARD").as_deref(), Ok("1"));
        assert!(independent && renewal.is_some() && review.award.grant.pack.is_some());
    }
    if let Some(next) = renewal {
        let rotate =
            Box::pin(next.rotate(&auth, &mail, &issuer, review.award.closing.observation.at));
        if integrated {
            Box::pin(library::during_rotation(
                &dir, &swarm, &auth, &actor, rotate,
            ))
            .await;
        } else {
            rotate.await;
        }
    }
    let pins = Trust {
        swarm_id: actor.swarm_id,
        issuer_key: actor.issuer_key,
        authority_key: remote,
        daily_mbp: 100,
        require_assignments: independent,
        require_bound_review: independent,
        funded_mbp: integrated.then_some(if batch { 1 } else { 100 }),
        batch_only: batch,
    };
    Recipient {
        swarm,
        auth,
        measurement: Some((mail, entry)),
        pins,
        policy,
        review,
    }
    .serve(&dir)
    .await;
}

struct Recipient {
    swarm: Arc<SwarmModule>,
    auth: Auth,
    measurement: Option<(MailLab, monarr_swarm::CatalogReleaseInput)>,
    pins: Trust,
    policy: Policy,
    review: Review,
}

impl Recipient {
    async fn serve(self, dir: &Path) {
        let Self {
            swarm,
            auth,
            measurement,
            pins,
            policy,
            review,
        } = self;
        let selected = review.award.grant.pack.map_or(0, |p| p.file_index as usize);
        let id = review.award.id.clone();
        let amount = review.award.authorized_mbp;
        assert!(amount > 0);
        let policy = serde_json::to_vec(&policy).unwrap();
        let profile = swarm.paths().root().to_owned();
        if pins.require_assignments {
            assert!(review.signature.is_empty());
            assert!(!dir.join("review.json").exists());
            assert!(!dir.join("reward-trust.json").exists());
        } else {
            publish(
                &dir.join("reward-trust.json"),
                &serde_json::to_vec(&pins).unwrap(),
            );
            publish(&dir.join("rewards-policy.json"), &policy);
            publish(
                &dir.join("review.json"),
                &serde_json::to_vec(&review).unwrap(),
            );
        }
        if pins.batch_only {
            // The member reviewed these pins and policy on the consent
            // endpoint before service. Reuse the exact inputs at settlement.
            let saved = |name| {
                let data = crate::issuer::read(&profile, name, 16 * 1024).unwrap();
                serde_json::from_slice::<serde_json::Value>(&data).unwrap()
            };
            assert!(
                saved("rewards-policy.json")
                    == serde_json::from_slice::<serde_json::Value>(&policy).unwrap()
            );
            assert!(saved("reward-trust.json") == serde_json::to_value(&pins).unwrap());
            assert!(!dir.join("consent.sock").exists());
        } else {
            publish(&profile.join("rewards-policy.json"), &policy);
        }
        let journal = Journal::open(&profile).unwrap();
        let daemon = Arc::new(
            Daemon::new(
                swarm.clone(),
                journal,
                None,
                None,
                None,
                auth,
                Rewards::open(&profile).unwrap(),
            )
            .unwrap(),
        );
        let listener = tokio::net::UnixListener::bind(dir.join("socket")).unwrap();
        publish(&dir.join("ready"), id.as_bytes());
        timeout(Duration::from_secs(75), async {
            while !dir.join("arrived").exists() {
                sleep(Duration::from_millis(50)).await;
            }
            let data = crate::issuer::read(dir, "claim.json", 96 * 1024).unwrap();
            publish(&profile.join(format!("reward-{id}.json")), &data);
            // The signed claim is already present. A denied mailbox poll must
            // invalidate the session before it can create a wallet transaction.
            if let Some((mail,entry)) = &measurement {
                daemon.auth.lab_refresh(mail).await.unwrap();
                let active = daemon.auth.authorize("reward").unwrap();
                assert_eq!(active.lease_id != review.award.lease_id, pins.require_assignments);
                let (prior_member, queued) = daemon.auth.reward_access().unwrap();
                mail.revoke(0, true);
                assert_eq!(
                    daemon.auth.lab_refresh(mail).await.unwrap_err(),
                    "capmail_access_denied"
                );
                let request = || crate::control::Request::Rewards {
                    command: crate::rewards::Command::Settle {
                        id: id.clone(),
                        post: true,
                    },
                };
                assert_eq!(
                    daemon.execute(request()).await.unwrap_err(),
                    "authentication_required"
                );
                mail.revoke(0, false);
                daemon.auth.lab_refresh(mail).await.unwrap();
                // A wallet request held in the actor queue must still abort
                // after the exact same grant has logged in again.
                assert!(daemon.auth.reward_access().unwrap().0 == prior_member);
                let rejected = swarm.settle_rescue(
                    prior_member,
                    serde_json::from_slice(&policy).unwrap(),
                    serde_json::from_slice(&data).unwrap(),
                    true,
                    queued,
                ).await;
                assert!(matches!(rejected, Err("reward_authority_held")));
                // Simulate a conflicting file index through the owning
                // catalog actor, preserving the original signed manifest.
                let backend = swarm.ensure_opened().await.unwrap();
                let mut conflict = entry.clone();
                conflict.files[selected].pieces_root_hex = "00".repeat(32);
                backend.catalog_db().upsert_release(conflict).await.unwrap();
                assert_eq!(
                    daemon.execute(request()).await.unwrap_err(),
                    "reward_release_held"
                );
                backend.catalog_db().upsert_release(entry.clone()).await.unwrap();
                let counts = mail.report();
                assert_eq!(counts["revoked"], if pins.require_assignments {2} else {1});
                assert_eq!(counts["unexpected"], 0);
                let report =
                    json!({"mailbox":counts,"denied_before_post":true,"reauthenticated":true,
                           "pre_denial_commit_held":true,"catalog_conflict_denied":true});
                publish(&dir.join("session.json"), report.to_string().as_bytes());
            }
            if pins.require_assignments {
                // Only fresh processes may post or replay an independent claim.
                return;
            }
            for _ in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                assert_eq!(stream.peer_cred().unwrap().uid(), local::uid().unwrap());
                local::serve_client(daemon.clone(), stream).await.unwrap();
            }
        })
        .await
        .expect("timed out waiting for lab coordinator");
        drop(daemon);
        if pins.require_assignments {
            assert!(!profile.join(format!("ack-{id}.json")).exists());
            assert_eq!(ledger(&swarm).await, (0, 0, 0));
            return;
        }
        audit(&swarm, dir, &review.award).await;
    }
}

fn verify_legs(db: &Connection, award: &monarr_swarm::rewards::Award) {
    let tx_id = format!("rescue:v1:{}", award.id);
    let wallet = format!("USER:{}", award.grant.member_id);
    let amount = award.authorized_mbp;
    for (idx, account, expected) in [
        (0, "SYS:TREASURY_MINT", -amount),
        (1, wallet.as_str(), amount),
    ] {
        let delta: i64 = db
            .query_row(
                "SELECT delta_mbp FROM swarm_ledger_legs WHERE tx_id=?1 AND account_id=?2 AND leg_idx=?3",
                rusqlite::params![tx_id, account, idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(delta, expected);
    }
}

async fn audit(swarm: &SwarmModule, dir: &Path, award: &monarr_swarm::rewards::Award) {
    let id = &award.id;
    let ack = crate::issuer::read(swarm.paths().root(), &format!("ack-{id}.json"), 4096).unwrap();
    assert_eq!(ledger(swarm).await, (2, 0, award.authorized_mbp));
    let db = Connection::open_with_flags(
        swarm.paths().swarm_db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    verify_legs(&db, award);
    publish(&dir.join("ack.json"), &ack);
    publish(&dir.join("complete"), b"balanced");
}

// Authenticate the offline documents with the operator's local issuer pin.
// Witness signatures cover the original lease. The signed access grant names
// its successor, which must still belong to the same member and profile.
fn verified_actor(profile: &Path, claim: &Claim) -> Member {
    use monarr_swarm_crypto::{decode_ed25519_pubkey_b64, verify_ed25519_b64, SigEnvelope};
    use serde_json::Value;

    let read = |name, limit| crate::issuer::read(profile, name, limit).unwrap();
    let trust: Value = serde_json::from_slice(&read("capmail-trust.json", 16 * 1024)).unwrap();
    let config: Value = if profile.join("renewal-active.json").try_exists().unwrap() {
        let mut record: Value =
            serde_json::from_slice(&read("renewal-active.json", 768 * 1024)).unwrap();
        record["config"].take()
    } else {
        serde_json::from_slice(&read("capmail.json", 131072)).unwrap()
    };
    let a = &claim.award;
    let issuer = trust["issuer_key"].as_str().unwrap();
    let key = decode_ed25519_pubkey_b64(issuer).unwrap();
    let access: SigEnvelope<Value> = serde_json::from_value(config["access"].clone()).unwrap();
    access
        .verify(&key, "monarr.mycelium.profile-access.v1", &a.grant.swarm_id)
        .unwrap();
    let grant = &access.payload;
    assert!(["swarm_id", "issuer_key", "mailbox"]
        .iter()
        .all(|k| trust[*k] == config[*k]));
    assert!(
        trust["swarm_id"] == a.grant.swarm_id
            && grant["server"] == trust["server"]
            && grant["server_key"] == trust["server_key"]
            && grant["scopes"] == json!(["reward"])
    );
    assert!(
        grant["member_id"] == a.grant.member_id
            && grant["member_key"] == a.grant.member_key
            && grant["profile_id"] == a.profile_id
            && grant["lease_id"] != a.lease_id
    );
    let mut actor = Member {
        swarm_id: a.grant.swarm_id.clone(),
        member_id: a.grant.member_id.clone(),
        member_key: a.grant.member_key.clone(),
        profile_id: a.profile_id.clone(),
        issuer_key: issuer.to_owned(),
        lease_id: a.lease_id.clone(),
    };
    let policy: Policy = serde_json::from_slice(&read("rewards-policy.json", 16 * 1024)).unwrap();
    let terms = &policy.terms;
    assert!(
        terms.posting_allowed && terms.issuer_key == issuer && terms.swarm_id == actor.swarm_id
    );
    verify_ed25519_b64(&key, &terms.signing_bytes().unwrap(), &policy.signature).unwrap();
    let authority = decode_ed25519_pubkey_b64(&terms.authority_key).unwrap();
    verify_ed25519_b64(&authority, &a.signing_bytes().unwrap(), &claim.signature).unwrap();
    assert!(
        a.authorized_mbp > 0
            && a.opening.observation.witness_key != a.closing.observation.witness_key
    );
    for check in [&a.opening, &a.closing] {
        check.verify(terms, &a.grant, &actor).unwrap();
    }
    actor.lease_id = grant["lease_id"].as_str().unwrap().to_owned();
    actor
}

// Never open the wallet actor, authenticate or contact the storage broker
// here. The stopped wallet's ledger is inspected with read-only SQLite.
fn inspect_wallet(
    dir: &Path,
    swarm: &SwarmModule,
    posted: bool,
    acknowledged: bool,
) -> (Claim, Member, Journal, String) {
    use monarr_swarm_crypto::{
        canonical_json_bytes, decode_ed25519_pubkey_b64, verify_ed25519_b64,
    };
    use sha2::{Digest, Sha256};

    let profile = swarm.paths().root();
    let data = crate::issuer::read(dir, "claim.json", 96 * 1024).unwrap();
    let claim: Claim = serde_json::from_slice(&data).unwrap();
    let award = &claim.award;
    let id = &award.id;
    assert!(id.len() == 32 && id.bytes().all(|c| c.is_ascii_alphanumeric()));
    assert!(data == crate::issuer::read(profile, &format!("reward-{id}.json"), 96 * 1024).unwrap());
    assert_eq!(
        profile.join(format!("ack-{id}.json")).try_exists().unwrap(),
        acknowledged
    );
    let actor = verified_actor(profile, &claim);
    let db = Connection::open_with_flags(
        swarm.paths().swarm_db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    // Both rows must survive. The old lease was superseded strictly after
    // measurement and remains within its original expiry at the time of login.
    let retired: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_standing_leases a
             JOIN swarm_standing_leases b ON b.member_id=a.member_id
             JOIN swarm_rescue_sessions_v1 s ON s.lease_id=a.lease_id
             JOIN swarm_rescue_sessions_v1 t ON t.lease_id=b.lease_id
             WHERE a.lease_id=?1 AND b.lease_id=?2 AND a.member_id=?3
             AND unixepoch(a.revoked_at)>?4 AND unixepoch(a.expires_at)>unixepoch()
             AND unixepoch(b.issued_at)>?4 AND b.revoked_at IS NULL
             AND s.started<=?5 AND t.started>?4 AND s.retired_at=a.revoked_at
             AND s.successor=t.lease_id AND t.successor IS NULL AND t.retired_at IS NULL
             AND s.actor_hash=t.actor_hash AND t.actor_hash=?6 AND s.token_hash<>t.token_hash
             AND s.token_hash=a.raw_token AND t.token_hash=b.raw_token
             AND b.standing='ACTIVE' AND unixepoch(b.expires_at)>unixepoch())",
            rusqlite::params![
                award.lease_id,
                actor.lease_id,
                award.grant.member_id,
                award.closing.observation.at,
                award.opening.observation.at,
                actor.reward_actor_digest().unwrap()
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert!(retired);
    let (transactions, legs): (i64, i64) = db.query_row(
        "SELECT (SELECT COUNT(*) FROM swarm_ledger_tx), (SELECT COUNT(*) FROM swarm_ledger_legs)",
        [], |r| Ok((r.get(0)?, r.get(1)?))
    ).unwrap();
    assert_eq!((transactions, legs), if posted { (1, 2) } else { (0, 0) });
    if posted {
        verify_legs(&db, award);
        let digest = hex::encode(Sha256::digest(canonical_json_bytes(&claim).unwrap()));
        let posted_claim: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_ledger_tx t JOIN swarm_rescue_issued_v1 s ON s.ledger_id=t.tx_id
             WHERE t.tx_id=?1 AND t.idem_key=t.tx_id AND t.kind='rescue_supplement_v1'
             AND s.id=?2 AND t.ref_id=?3 AND s.digest=t.ref_id AND s.amount=?4 AND s.member=?5)",
            rusqlite::params![format!("rescue:v1:{id}"), id, digest, award.authorized_mbp, actor.member_id],
            |r| r.get(0),
        ).unwrap();
        assert!(posted_claim);
        if acknowledged {
            let raw = crate::issuer::read(profile, &format!("ack-{id}.json"), 4096).unwrap();
            let ack: monarr_swarm::rewards::delivery::Acknowledgment =
                serde_json::from_slice(&raw).unwrap();
            assert!(
                ack.id == id.as_str()
                    && ack.claim_digest == digest
                    && ack.amount_mbp == award.authorized_mbp
            );
            let posting = json!({"id":id, "claim_digest":digest, "amount_mbp":award.authorized_mbp,
                                 "profile":actor.profile_id});
            let message =
                canonical_json_bytes(&("monarr.mycelium.rescue-delivery.v1", posting)).unwrap();
            verify_ed25519_b64(
                &decode_ed25519_pubkey_b64(&actor.profile_id).unwrap(),
                &message,
                &ack.signature,
            )
            .unwrap();
        }
    }
    drop(db);
    let journal = Journal::open(profile).unwrap();
    let bindings = crate::service_probe::bindings_hash(&journal, &actor, &award.grant);
    assert_eq!(
        bindings.as_bytes(),
        crate::issuer::read(dir, "bindings.sha256", 64)
            .unwrap()
            .as_slice()
    );
    (claim, actor, journal, bindings)
}

#[tokio::test]
#[ignore = "audit a stopped synthetic wallet between independent daemon launches"]
async fn lab_wallet_audit() {
    let dir = private_lab();
    let step = std::env::var("LAB_WALLET_STEP").unwrap();
    let posted = match step.as_str() {
        "before" | "preview" => false,
        "first" | "replay" | "complete" => true,
        _ => panic!("unknown wallet audit stage"),
    };
    let swarm = open_swarm(&dir);
    let (claim, _, journal, bindings) = inspect_wallet(&dir, &swarm, posted, step == "complete");
    drop(journal);
    for name in ["ack.json", "complete"] {
        assert!(!dir.join(name).try_exists().unwrap());
    }
    if step == "first" {
        publish(&dir.join("first.bindings.sha256"), bindings.as_bytes());
    } else if step == "complete" {
        audit(&swarm, &dir, &claim.award).await;
        publish(&dir.join("replay.bindings.sha256"), bindings.as_bytes());
    }
}

#[tokio::test]
#[ignore = "reopen the same synthetic reward profile after standing rotation"]
async fn lab_wallet_restart() {
    let dir = private_lab();
    let step = std::env::var("LAB_WALLET_STEP").unwrap();
    assert!(matches!(step.as_str(), "first" | "replay"));
    let first = step == "first";
    let swarm = open_swarm(&dir);
    let profile = swarm.paths().root();
    let (claim, expected, journal, bindings) = inspect_wallet(&dir, &swarm, !first, false);
    let award = &claim.award;
    let id = &award.id;
    let storage = swarm.ensure_opened().await.unwrap().swarm_db().clone();
    let (auth, _mail) = Auth::lab_reopen_wallet(profile, storage.clone(), journal.profile()).await;
    let actor = auth.authorize("reward").unwrap();
    assert!(Member::from(actor.clone()) == expected);
    let wallet = format!("USER:{}", actor.member_id);
    let daemon = Arc::new(
        Daemon::new(
            swarm.clone(),
            journal,
            None,
            None,
            None,
            auth,
            Rewards::open(profile).unwrap(),
        )
        .unwrap(),
    );
    let listener = tokio::net::UnixListener::bind(dir.join(format!("{step}.socket"))).unwrap();
    publish(&dir.join(format!("{step}.ready")), b"1");
    // First process previews and posts. The next replays and acknowledges.
    timeout(Duration::from_secs(30), async {
        for i in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.peer_cred().unwrap().uid(), local::uid().unwrap());
            local::serve_client(daemon.clone(), stream).await.unwrap();
            let amount = if first && i == 0 {
                0
            } else {
                award.authorized_mbp
            };
            assert_eq!(
                storage.account_balance_mbp(wallet.clone()).await.unwrap(),
                amount
            );
            assert_eq!(
                storage
                    .account_balance_mbp("SYS:TREASURY_MINT".into())
                    .await
                    .unwrap(),
                -amount
            );
        }
    })
    .await
    .expect("timed out waiting for wallet requests");
    drop(storage);
    drop(daemon);
    if first {
        assert!(!profile.join(format!("ack-{id}.json")).exists());
        assert_eq!(ledger(&swarm).await, (2, 0, award.authorized_mbp));
    } else {
        audit(&swarm, &dir, award).await;
    }
    publish(
        &dir.join(format!("{step}.bindings.sha256")),
        bindings.as_bytes(),
    );
}
