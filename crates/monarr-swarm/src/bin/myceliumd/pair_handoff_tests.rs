//! Only an authenticated, complete receive can be offered through a handoff.
//! Retain the original sender, TLS and storage pins across the role change.
use super::*;
use crate::{
    auth::{self, Auth},
    control::Request,
    journal::{Entry, Manifest, Phase, ReceiveContext},
    rewards::Rewards,
};
use monarr_core::EventBus;
use monarr_storage::payload::{Client, Object};
use monarr_swarm::{SwarmConfig, SwarmModule};
use std::fs;

struct Routes {
    dir: tempfile::TempDir,
    profile: PathBuf,
}

impl Routes {
    fn new() -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("relay");
        #[cfg(target_os = "macos")]
        let dir = builder.tempdir_in("/tmp").unwrap();
        #[cfg(not(target_os = "macos"))]
        let dir = builder.tempdir().unwrap();
        let profile = dir.path().join("profile");
        local::check_dir(&profile, local::uid().unwrap(), true).unwrap();
        for name in ["a", "b", "b-forward", "c", "other"] {
            initialize(&dir.path().join(name)).unwrap();
        }
        Self { dir, profile }
    }

    fn cert(&self, name: &str) -> PathBuf {
        self.dir.path().join(name).join("cert.der")
    }

    fn pin(&self, name: &str) -> String {
        hex::encode(Sha256::digest(fs::read(self.cert(name)).unwrap()))
    }

    fn incoming(&self) -> Options {
        Options {
            tls_identity: Some(self.dir.path().join("b")),
            tls_peer_cert: Some(self.cert("a")),
            tls_peer: Some("127.0.0.1:50001".parse().unwrap()),
            ..Default::default()
        }
    }

    fn forwarding(&self) -> Options {
        Options {
            handoff: true,
            tls_identity: Some(self.dir.path().join("b-forward")),
            tls_peer_cert: Some(self.cert("c")),
            tls_listen: Some("127.0.0.1:0".parse().unwrap()),
            ..Default::default()
        }
    }

    async fn incoming_record(
        &self,
        journal: &Journal,
        subject: &str,
        isolated: bool,
        pool: &str,
        obj: &Object,
    ) -> (Entry, Manifest) {
        let options = Options {
            isolated_pair: isolated,
            ..self.incoming()
        };
        let pair = options.open(journal, !isolated).await.unwrap().0.unwrap();
        let tls = json!([
            pair.local_pin,
            pair.peer_pin,
            pair.signer.public_key_b64(),
            pair.isolated
        ])
        .to_string();
        let source = Manifest {
            id: "ab".repeat(16),
            object_id: String::new(),
            sha256: obj.sha256.clone(),
            pieces_root: obj.pieces_root.clone(),
            size: obj.size,
            public_key: SwarmSigningKey::generate().unwrap().public_key_b64(),
            signature: String::new(),
            paired: Some(ReceiveContext {
                recipient: subject.to_owned(),
                tls,
            }),
        };
        (
            journal.begin_receive(pool.to_owned(), &source).unwrap(),
            source,
        )
    }
}

// Metadata fixture only. The grant test below separately requires a real
// broker binding before it can exercise any authorization decision.
fn object() -> Object {
    Object {
        object_id: "10".repeat(16),
        sha256: "11".repeat(32),
        pieces_root: "12".repeat(32),
        size: 32768,
        bindings: 1,
        device: 1,
        inode: 1,
    }
}

#[tokio::test]
async fn handoff_refuses_missing_legacy_isolated_and_partial_receipts() {
    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    assert!(routes.forwarding().open(&j, true).await.is_err());
    let obj = object();
    let (mut entry, source) = routes
        .incoming_record(&j, &"ab".repeat(32), false, &"10".repeat(16), &obj)
        .await;
    assert!(routes.forwarding().open(&j, true).await.is_err());
    entry.phase = Phase::Receiving;
    entry.offset = 16384;
    j.save(&entry).unwrap();
    assert!(routes.forwarding().open(&j, true).await.is_err());
    let partial = j.load(&entry.id).unwrap().unwrap();
    assert_eq!(partial.offset, 16384);
    partial.check_source(&source).unwrap();
    entry.paired = None;
    j.complete(&mut entry, &obj).unwrap();
    assert!(routes.forwarding().open(&j, true).await.is_err());

    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    let (mut entry, _) = routes
        .incoming_record(&j, "isolated", true, &"20".repeat(16), &obj)
        .await;
    j.complete(&mut entry, &obj).unwrap();
    assert!(routes.forwarding().open(&j, true).await.is_err());
}

#[tokio::test]
async fn handoff_of_a_manual_bind_requires_authorized_reuse_and_preserves_origin() {
    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    let obj = object();
    let pool = "10".repeat(16);
    let bind = format!("bind:{}", obj.object_id);
    let mut entry = j
        .begin(pool.clone(), obj.sha256.clone(), bind.clone(), 0)
        .unwrap();
    j.complete(&mut entry, &obj).unwrap();
    let original = entry.active().unwrap().signature.clone();
    let subject = "ab".repeat(32);
    let (existing, source) = routes
        .incoming_record(&j, &subject, false, &pool, &obj)
        .await;
    assert_eq!(entry.owner(), existing.owner());
    // Neither a manual bind nor begin_receive records a successful reuse.
    assert!(routes.forwarding().open(&j, true).await.is_err());
    let before = j.changes();
    for change in 0..6 {
        let mut wrong = source.clone();
        match change {
            0 => wrong.size += 1,
            1 => wrong.pieces_root = "11".repeat(32),
            2 => wrong.sha256 = "12".repeat(32),
            3 => wrong.paired.as_mut().unwrap().recipient = "cd".repeat(32),
            4 => wrong.paired.as_mut().unwrap().tls.push('x'),
            _ => wrong.public_key = SwarmSigningKey::generate().unwrap().public_key_b64(),
        }
        assert!(j.record_reuse(&existing, &wrong, &obj).is_err());
    }
    assert_eq!(before, j.changes());
    assert!(j
        .load(&entry.id)
        .unwrap()
        .unwrap()
        .paired_receipt()
        .is_none());
    j.record_reuse(&existing, &source, &obj).unwrap();
    drop(j);
    let j = Journal::open(&routes.profile).unwrap();
    let mut saved = j.load(&entry.id).unwrap().unwrap();
    assert_eq!(saved.source, bind);
    assert_eq!(saved.owner(), existing.owner());
    assert_eq!(saved.active().unwrap().signature, original);
    assert!(saved.active().unwrap().matches(&obj));
    assert_eq!(saved.paired_receipt().unwrap().0.recipient, subject);
    let after = j.changes();
    j.record_reuse(&saved, &source, &obj).unwrap();
    assert_eq!(after, j.changes());
    assert!(routes.forwarding().open(&j, true).await.is_ok());
    saved.phase = Phase::Detached;
    j.save(&saved).unwrap();
    drop(j);
    let j = Journal::open(&routes.profile).unwrap();
    assert!(routes.forwarding().open(&j, true).await.is_err());
}

#[tokio::test]
async fn handoff_refuses_missing_authority_pins_and_reused_signer() {
    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    let obj = object();
    let (mut entry, _) = routes
        .incoming_record(&j, &"ab".repeat(32), false, &"10".repeat(16), &obj)
        .await;
    j.complete(&mut entry, &obj).unwrap();
    // Exercise the live checks even when the startup audit already passed.
    for kind in ["tls", "peer", "storage", "recipient"] {
        j.db.execute_batch("SAVEPOINT missing").unwrap();
        assert_eq!(
            j.db.execute("DELETE FROM pins WHERE kind=?1", [kind])
                .unwrap(),
            1
        );
        assert!(routes.forwarding().open(&j, true).await.is_err(), "{kind}");
        j.db.execute_batch("ROLLBACK TO missing; RELEASE missing")
            .unwrap();
    }
    // New certificates alone must not allow the incoming export signer
    // to appear on a second route. Move only disposable test credentials.
    let old = routes.dir.path().join("b/exports.pk8");
    let other = routes.dir.path().join("other/exports.pk8");
    fs::rename(&old, &other).unwrap();
    let changed = Options {
        tls_identity: Some(routes.dir.path().join("other")),
        ..routes.forwarding()
    };
    assert!(changed.open(&j, true).await.is_err());
    fs::rename(&other, &old).unwrap();
    assert!(routes.incoming().open(&j, true).await.is_ok());
    assert!(routes.forwarding().open(&j, true).await.is_ok());
}

#[tokio::test]
async fn handoff_requires_new_identity_distinct_peer_and_a_member_listener_only() {
    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    let obj = object();
    let (mut entry, source) = routes
        .incoming_record(&j, &"ab".repeat(32), false, &"10".repeat(16), &obj)
        .await;
    j.complete(&mut entry, &obj).unwrap();
    let snapshots = || fs::read(routes.dir.path().join("b/pair.owner")).unwrap();
    let owner = snapshots();
    for (opts, capmail) in [
        (
            Options {
                isolated_pair: true,
                ..routes.forwarding()
            },
            false,
        ),
        (
            Options {
                tls_peer: routes.incoming().tls_peer,
                ..routes.forwarding()
            },
            true,
        ),
        (
            Options {
                tls_listen: None,
                ..routes.forwarding()
            },
            true,
        ),
        (
            Options {
                tls_identity: routes.incoming().tls_identity,
                ..routes.forwarding()
            },
            true,
        ),
        (
            Options {
                tls_peer_cert: Some(routes.cert("a")),
                ..routes.forwarding()
            },
            true,
        ),
        (
            Options {
                tls_peer_cert: Some(routes.cert("b")),
                ..routes.forwarding()
            },
            true,
        ),
        (
            Options {
                tls_peer_cert: Some(routes.cert("b-forward")),
                ..routes.forwarding()
            },
            true,
        ),
        (
            Options {
                handoff: false,
                ..routes.forwarding()
            },
            true,
        ),
    ] {
        assert!(opts.open(&j, capmail).await.is_err());
    }
    let (pair, listener) = routes.forwarding().open(&j, true).await.unwrap();
    let pair = pair.unwrap();
    assert!(pair.handoff && !pair.isolated && pair.peer.is_none() && listener.is_some());
    drop((pair, listener, j));
    let j = Journal::open(&routes.profile).unwrap();
    let ctx = source.paired.as_ref().unwrap();
    assert!(j.check_pin("recipient", &ctx.recipient).unwrap());
    assert!(j.check_pin("tls", &ctx.tls).unwrap());
    assert!(j.check_pin("peer", &source.public_key).unwrap());
    assert_eq!(snapshots(), owner);
    let saved = j.load(&entry.id).unwrap().unwrap();
    saved.active().unwrap().verify().unwrap();
    saved.check_source(&source).unwrap();
    let old = routes.incoming().open(&j, true).await.unwrap().0.unwrap();
    assert!(!old.handoff && old.peer.is_some() && old.listen.is_none());
    drop(old);
    let changed = Options {
        tls_peer_cert: Some(routes.cert("other")),
        ..routes.forwarding()
    };
    assert!(changed.open(&j, true).await.is_err());
    assert!(routes.forwarding().open(&j, true).await.is_ok());
}

async fn issued(routes: &Routes, swarm: &SwarmModule, profile: String, scopes: &[&str]) -> Auth {
    auth::fixture_with_peer(
        &routes.profile,
        swarm.ensure_opened().await.unwrap().swarm_db().clone(),
        profile,
        routes.pin("c"),
        routes.pin("b-forward"),
        scopes.iter().map(|s| s.to_string()).collect(),
    )
    .await
}

fn swarm(profile: &Path) -> Arc<SwarmModule> {
    Arc::new(SwarmModule::new(
        SwarmConfig {
            data_dir: profile.to_owned(),
            enabled: true,
            auto_ingest: false,
            ..Default::default()
        },
        EventBus::new(8),
    ))
}

fn recipient(auth: &Auth, scope: &str) -> String {
    let m = auth.authorize(scope).unwrap();
    hex::encode(Sha256::digest(
        json!([m.issuer_key, m.swarm_id, m.member_id, m.member_key]).to_string(),
    ))
}

#[tokio::test]
async fn handoff_rejects_receive_scope_or_a_different_holder_even_with_signed_permit() {
    for (scopes, wrong_actor) in [
        (&["receive"][..], false),
        (&["export", "receive"][..], false),
        (&["export"][..], true),
    ] {
        let routes = Routes::new();
        let j = Journal::open(&routes.profile).unwrap();
        let swarm = swarm(&routes.profile);
        let auth = issued(&routes, &swarm, j.profile(), scopes).await;
        let subject = if wrong_actor {
            "ff".repeat(32)
        } else {
            recipient(&auth, scopes[0])
        };
        let obj = object();
        let (mut entry, _) = routes
            .incoming_record(&j, &subject, false, &"10".repeat(16), &obj)
            .await;
        j.complete(&mut entry, &obj).unwrap();
        assert!(routes
            .forwarding()
            .open_for(&j, true, Some(&auth))
            .await
            .is_err());
        assert_eq!(
            fs::metadata(routes.dir.path().join("b-forward/pair.owner"))
                .unwrap()
                .len(),
            0
        );
        let (pair, _listener) = routes.forwarding().open(&j, true).await.unwrap();
        let rewards = Rewards::open(&routes.profile).unwrap();
        let daemon = Daemon::new(swarm, j, None, None, pair, auth, rewards).unwrap();
        assert!(daemon.paired_authority("export").is_err());
        assert!(daemon.paired_authority("receive").is_err());
        let status = daemon.execute(Request::Status {}).await.unwrap();
        assert_eq!(status["local_export_authorized"], false);
        assert_eq!(status["local_receive_authorized"], false);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_grants_only_the_received_object_and_rechecks_revocation() {
    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    let swarm = swarm(&routes.profile);
    let auth = issued(&routes, &swarm, j.profile(), &["export"]).await;
    let subject = recipient(&auth, "export");
    let root = routes.dir.path().join("files");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("received"), b"authenticated episode").unwrap();
    fs::write(root.join("local"), b"private local material").unwrap();
    let (socket, task) = super::tests::broker(routes.dir.path(), "store", root.clone()).await;
    let client = Client::new(&socket);
    let pool = client.health().await.unwrap().pool_id;
    let episode = client.adopt("tracker:episode", "received").await.unwrap();
    let private = client.adopt("tracker:other", "local").await.unwrap();
    let (mut entry, _) = routes
        .incoming_record(&j, &subject, false, &pool, &episode)
        .await;
    let bound = client
        .bind_if(&entry.owner(), &episode.object_id, &episode.sha256)
        .await
        .unwrap();
    j.complete(&mut entry, &bound).unwrap();
    let (pair, _listener) = routes
        .forwarding()
        .open_for(&j, true, Some(&auth))
        .await
        .unwrap();
    let rewards = Rewards::open(&routes.profile).unwrap();
    let daemon = Daemon::new(swarm, j, Some(socket), None, pair, auth, rewards).unwrap();
    let status = daemon.execute(Request::Status {}).await.unwrap();
    assert_eq!(status["local_export_authorized"], true);
    assert_eq!(status["local_receive_authorized"], false);
    let binding = daemon
        .execute(Request::Bind {
            object_id: private.object_id,
            sha256: private.sha256,
        })
        .await
        .unwrap();
    let local_id = binding["binding"]["id"].as_str().unwrap();
    assert!(daemon.grant(local_id.to_owned(), 60).await.is_err());
    let grant = daemon.grant(entry.id.clone(), 60).await.unwrap();
    let export_id = grant["export_id"].as_str().unwrap().to_owned();
    let retry = daemon.grant(entry.id.clone(), 60).await.unwrap();
    assert_eq!(retry["export_id"], export_id);
    assert_eq!(retry["reused"], true);
    let query = || Query::Manifest {
        id: export_id.clone(),
    };
    let first_block = || Query::Block {
        id: export_id.clone(),
        offset: 0,
    };
    assert!(matches!(
        daemon.export(query()).await,
        Ok(Reply::Manifest { .. })
    ));
    assert!(matches!(
        daemon.export(first_block()).await,
        Ok(Reply::Block { .. })
    ));
    daemon.revoke(export_id.clone()).unwrap();
    assert!(daemon.export(query()).await.is_err());
    assert!(daemon.export(first_block()).await.is_err());
    let after = client.inspect("tracker:episode").await.unwrap();
    assert_eq!((after.device, after.inode), (episode.device, episode.inode));
    assert_eq!(
        fs::read(root.join("received")).unwrap(),
        b"authenticated episode"
    );
    let health = client.health().await.unwrap();
    assert_eq!((health.objects, health.writers), (2, 0));
    task.abort();
}

#[tokio::test]
async fn handoff_worker_may_reopen_only_its_exact_enrolled_route_while_held() {
    let routes = Routes::new();
    let j = Journal::open(&routes.profile).unwrap();
    let swarm = swarm(&routes.profile);
    // No credentials or external services. The empty profile must remain held.
    let held = Auth::open(
        &routes.profile,
        &j.profile(),
        true,
        true,
        true,
        swarm.ensure_opened().await.unwrap().swarm_db().clone(),
    )
    .await
    .unwrap();
    let auth = issued(&routes, &swarm, j.profile(), &["export"]).await;
    let obj = object();
    let subject = recipient(&auth, "export");
    let local = routes.pin("b-forward");
    let peer = routes.pin("c");
    assert!(!held.handoff_matches(&local, &peer, &subject));
    let (mut entry, _) = routes
        .incoming_record(&j, &subject, false, &"10".repeat(16), &obj)
        .await;
    j.complete(&mut entry, &obj).unwrap();
    assert!(routes
        .forwarding()
        .open_for(&j, true, Some(&held))
        .await
        .is_err());
    assert!(!held.handoff_matches(&local, &peer, &subject));
    assert!(routes
        .forwarding()
        .open_for(&j, true, Some(&auth))
        .await
        .is_ok());
    // Both durable pins now exist, but a failed bind must not arm renewal.
    let busy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied = Options {
        tls_listen: Some(busy.local_addr().unwrap()),
        ..routes.forwarding()
    };
    assert!(occupied.open_for(&j, true, Some(&held)).await.is_err());
    assert!(!held.handoff_matches(&local, &peer, &subject));
    let (pair, _listener) = routes
        .forwarding()
        .open_for(&j, true, Some(&held))
        .await
        .unwrap();
    let pair = pair.unwrap();
    assert!(held.handoff_matches(&local, &peer, &subject));
    assert!(!held.handoff_matches(&routes.pin("other"), &peer, &subject));
    assert!(!held.handoff_matches(&local, &routes.pin("other"), &subject));
    assert!(!held.handoff_matches(&local, &peer, "another recipient"));
    assert!(pair.approval(&held, "export").is_err());
    assert!(pair.approval(&held, "receive").is_err());
    assert!(pair.approval(&auth, "export").is_ok());
    drop(pair);
    assert!(!held.handoff_matches(&local, &peer, &subject));
    let mut other = routes.forwarding();
    let path = routes.dir.path().join("unapproved");
    initialize(&path).unwrap();
    other.tls_peer_cert = Some(path.join("cert.der"));
    assert!(other.open_for(&j, true, Some(&held)).await.is_err());
    // Losing the purpose record requires review even if the profile pin is valid.
    fs::rename(
        routes.dir.path().join("b-forward/pair.owner"),
        routes.dir.path().join("saved.owner"),
    )
    .unwrap();
    assert!(routes
        .forwarding()
        .open_for(&j, true, Some(&held))
        .await
        .is_err());
    assert!(!held.handoff_matches(&local, &peer, &subject));
}
