//! Private, disposable roles for the scheduled reward renewal rehearsal.
use super::TestAuthority;
use crate::{allocation::write_document, local};
use monarr_swarm_crypto::certs::SwarmStandingLease;
use serde_json::{json, Value};
use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt, path::Path};
use uuid::Uuid;

pub(super) fn prepare(
    root: &Path,
    authority: &TestAuthority,
    enrollment: &Value,
    lease: &SwarmStandingLease,
) {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    local::check_dir(root, local::uid().unwrap(), false).unwrap();
    assert_eq!(authority.roster.len(), 8);
    assert_eq!(lease.operational_epoch_rev, 0);

    // The separate signer processes derive the replacement epoch only
    // after measurement. No replacement key is in the enrollment bundle.
    super::handoff_lab::epoch_witnesses(root, authority);
    let certificate = &enrollment["certificate"];
    let now = authority.now.timestamp();
    let policy = serde_json::to_vec(&json!({
        "swarm_id": lease.swarm_id_hex, "genesis": enrollment["genesis"],
        "governance_generation": 0, "governance": [],
        "certificate": certificate, "subnet": {"V4": [8, 8, 8]},
        "valid_from": now, "valid_until": now + 28800, "lease_seconds": 10800,
        "epoch_source": "daily",
    }))
    .unwrap();

    for (slot, name) in ["role0", "role1", "role2", "role3", "issuer"]
        .iter()
        .enumerate()
    {
        let dir = root.join(name);
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let save = |file: &str, data: &[u8]| write_document(&dir, file, data, false).unwrap();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        save("cert.der", cert.der());
        save("key.der", &signing_key.serialize_der());
        let config = json!({
            "swarm_id": lease.swarm_id_hex, "member_id": lease.member_cert_id,
            "node_pubkey_b64": certificate["member_ed25519_pubkey_b64"],
            "governance_generation": 0,
            "token": format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
        });
        save("config.json", config.to_string().as_bytes());
        // The separate profile issuer supplies its own key and policy.
        if slot == 4 {
            continue;
        }
        save("policy.json", &policy);
        if slot > 0 {
            let (key, cert) = &authority.roster[slot];
            let identity = json!({"id": cert.cert_id});
            save("identity.json", identity.to_string().as_bytes());
            save("witness.der", key.pkcs8_der());
        }
    }
}

// Use the daemon's normal timer with the synthetic mailbox transport.
pub(super) async fn rotate(
    auth: &super::Auth,
    mail: &crate::mail_lab::MailLab,
    mut actor: super::Member,
    closed: i64,
) {
    use super::{external, Auth, Provision};
    use std::time::{Duration, Instant};
    use std::{fs, sync::Arc};
    use tokio::time::{sleep, timeout};

    let state = auth.0.as_ref().unwrap();
    let dir = &state.profile;
    let channel = external::channel().unwrap();
    let active = dir.join("renewal-active.json");
    let endpoints = dir.join("renewal.json");
    assert!(!active.exists() && !endpoints.exists());
    let start = Instant::now();
    write_document(&channel, "schedule.ready", b"1", false).unwrap();
    timeout(Duration::from_secs(50), async {
        while !endpoints.try_exists().unwrap() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("scheduled issuer readiness");
    let tick = tokio::sync::Notify::new();
    let checks = Auth::run_checks(Arc::downgrade(state), start, true, async |service| {
        let _ = service.lab_refresh(mail).await;
        tick.notify_one();
    });
    tokio::select! {
        _ = checks => panic!("renewal worker stopped"),
        _ = tick.notified() => {},
        _ = sleep(Duration::from_secs(90)) => panic!("renewal timer expired"),
    }
    let elapsed = start.elapsed().as_secs();
    assert!(elapsed >= 59);
    let status = &auth.status()["renewal"];
    assert_eq!(status["state"], "renewed", "renewal status {status}");
    assert_eq!(status["epoch_revision"], 1);
    let successor = Provision::read(dir).unwrap();
    let issued = SwarmStandingLease::decode(successor.lease.expose_secret()).unwrap();
    assert!(issued.issued_at.timestamp() > closed);
    assert!(actor.lease_id != issued.lease_id.to_string());
    actor.lease_id = issued.lease_id.to_string();
    assert!(auth.authorize("reward").unwrap() == actor);
    assert!(auth.authorize("export").is_err() && auth.authorize("receive").is_err());
    assert!(auth.rescue_epoch().unwrap().is_some());

    // An unexpired bootstrap grant with a lost overlay must be refused.
    // Use a separate login without the scheduler so automatic repair
    // cannot conceal an accepted stale grant.
    let held = dir.join("active.held");
    assert!(!held.exists());
    fs::rename(&active, &held).unwrap();
    let mut stale = super::state(dir, state.db.clone());
    Arc::get_mut(&mut stale)
        .unwrap()
        .signer
        .clone_from(&state.signer);
    let stale = Auth(Some(stale));
    let before = mail.report();
    let denied = stale.lab_refresh(mail).await;
    fs::rename(held, active).unwrap();
    assert_eq!(denied.unwrap_err(), "standing_denied");
    assert_eq!(mail.report(), before);
    assert!(stale.authorize("reward").is_err());
    assert!(auth.authorize("reward").unwrap() == actor);
    write_document(
        &channel,
        "schedule.elapsed",
        elapsed.to_string().as_bytes(),
        false,
    )
    .unwrap();
}
