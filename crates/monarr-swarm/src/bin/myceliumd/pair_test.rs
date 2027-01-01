use super::*;
use crate::{auth, control::Request, rewards::Rewards};
use monarr_core::EventBus;
use monarr_storage::payload::{self, Client};
use monarr_swarm::{SwarmConfig, SwarmModule};
use std::fs;

#[path = "pair_lab.rs"]
mod lab;

enum Authority<'a> {
    Fixture,
    WrongPin,
    Issued(&'a crate::mail_lab::MailLab),
}

pub(super) async fn broker(
    base: &Path,
    name: &str,
    root: PathBuf,
) -> (PathBuf, tokio::task::JoinHandle<()>) {
    let dir = base.join(name);
    let path = dir.join("store.sock");
    let socket = path.clone();
    let task =
        tokio::spawn(async move { payload::serve(&socket, &dir, &root, true).await.unwrap() });
    let client = Client::new(&path);
    for _ in 0..200 {
        if client.health().await.is_ok() {
            return (path, task);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("storage startup failed");
}

async fn activated(
    base: &Path,
    name: &str,
    storage: PathBuf,
    counterpart: &str,
    peer: Option<SocketAddr>,
    authority: Authority<'_>,
) -> (Arc<Daemon>, Option<TcpListener>) {
    let profile = base.join(name);
    local::check_dir(
        &profile,
        local::uid().unwrap(),
        !matches!(authority, Authority::Issued(_)),
    )
    .unwrap();
    let journal = Journal::open(&profile).unwrap();
    let swarm = Arc::new(SwarmModule::new(
        SwarmConfig {
            data_dir: profile.clone(),
            enabled: true,
            auto_ingest: false,
            ..Default::default()
        },
        EventBus::new(8),
    ));
    let backend = swarm.ensure_opened().await.unwrap();
    let trust = base.join(format!("{counterpart}-transport/cert.der"));
    let auth = if let Authority::Issued(mail) = authority {
        auth::fixture_from_issued(
            &profile,
            backend.swarm_db().clone(),
            journal.profile(),
            mail,
        )
        .await
    } else {
        let pin = if matches!(authority, Authority::WrongPin) {
            "00".repeat(32)
        } else {
            hex::encode(Sha256::digest(fs::read(&trust).unwrap()))
        };
        let scope = if peer.is_some() { "receive" } else { "export" };
        auth::fixture_with_peer(
            &profile,
            backend.swarm_db().clone(),
            journal.profile(),
            pin,
            hex::encode(Sha256::digest(
                fs::read(base.join(format!("{name}-transport/cert.der"))).unwrap(),
            )),
            vec![scope.into()],
        )
        .await
    };
    let (pair, listener) = Options {
        tls_identity: Some(base.join(format!("{name}-transport"))),
        tls_peer_cert: Some(trust),
        handoff: false,
        isolated_pair: false,
        tls_listen: peer.is_none().then(|| "127.0.0.1:0".parse().unwrap()),
        tls_peer: peer,
    }
    .open(&journal, true)
    .await
    .unwrap();
    let rewards = Rewards::open(&profile).unwrap();
    (
        Arc::new(Daemon::new(swarm, journal, Some(storage), None, pair, auth, rewards).unwrap()),
        listener,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_pair_checks_scope_swarm_and_peer_on_a_live_session() {
    // Darwin's long default TMPDIR can exceed sockaddr_un's path limit.
    // Elsewhere honor TMPDIR so brokers can run on a single-device pool.
    let mut builder = tempfile::Builder::new();
    builder.prefix("pair");
    #[cfg(target_os = "macos")]
    let dir = builder.tempdir_in("/tmp").unwrap();
    #[cfg(not(target_os = "macos"))]
    let dir = builder.tempdir().unwrap();
    let base = dir.path();
    for name in ["sender", "receiver", "other"] {
        initialize(&base.join(format!("{name}-transport"))).unwrap();
    }
    let source = base.join("s");
    let destination = base.join("d");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let bytes = vec![7u8; 2 * payload::BLOCK + 42];
    fs::write(source.join("test-file"), &bytes).unwrap();
    let (store_a, task_a) = broker(base, "store-a", source).await;
    let (store_b, task_b) = broker(base, "store-b", destination.clone()).await;
    let object = Client::new(&store_a)
        .adopt("other-tracker", "test-file")
        .await
        .unwrap();
    let (sender, listener) = activated(
        base,
        "sender",
        store_a,
        "receiver",
        None,
        Authority::Fixture,
    )
    .await;
    let listener = listener.unwrap();
    let address = listener.local_addr().unwrap();
    let (receiver, _) = activated(
        base,
        "receiver",
        store_b.clone(),
        "sender",
        Some(address),
        Authority::Fixture,
    )
    .await;
    let (wrong_pin, _) = activated(
        base,
        "other",
        store_b,
        "sender",
        Some(address),
        Authority::WrongPin,
    )
    .await;
    assert!(matches!(
        wrong_pin.paired_authority("receive"),
        Err("unauthorized_peer")
    ));
    assert!(matches!(
        receiver.paired_authority("export"),
        Err("scope_denied")
    ));
    let member = sender.auth.authorize("export").unwrap();
    let remote = receiver.auth.authorize("receive").unwrap();
    assert_eq!(member.swarm_id, remote.swarm_id);
    assert_ne!(member.member_key, remote.member_key);
    let remote_status = receiver.execute(Request::Status {}).await.unwrap();
    assert_eq!(remote_status["member_transport_version"], 2);
    assert_eq!(remote_status["local_receive_authorized"], true);
    assert_eq!(remote_status["local_export_authorized"], false);
    assert_eq!(
        wrong_pin.execute(Request::Status {}).await.unwrap()["local_receive_authorized"],
        false
    );
    assert!(matches!(
        sender.paired_authority("receive"),
        Err("scope_denied")
    ));
    let server = sender.clone();
    let serving = tokio::spawn(async move {
        // A pinned TLS client without a permit, one reflecting the sender's
        // valid approval and one with an altered role must all be rejected.
        for _ in 0..3 {
            let (tcp, _) = listener.accept().await.unwrap();
            assert!(Pair::serve(server.clone(), tcp).await.is_err());
        }
        let (tcp, _) = listener.accept().await.unwrap();
        Pair::serve(server, tcp).await
    });
    let bound = sender
        .execute(Request::Bind {
            object_id: object.object_id,
            sha256: object.sha256.clone(),
        })
        .await
        .unwrap();
    let grant = sender
        .grant(bound["binding"]["id"].as_str().unwrap().into(), 60)
        .await
        .unwrap();
    let id = grant["export_id"].as_str().unwrap();
    let pair = receiver.pair.as_ref().unwrap();
    let (_, mut altered) = receiver
        .auth
        .transfer("receive", &pair.local_pin, &pair.peer_pin)
        .unwrap();
    let (_, reflected) = sender
        .auth
        .transfer("export", &pair.peer_pin, &pair.local_pin)
        .unwrap();
    altered.export = true;
    for frame in [
        json!({"get":"manifest","id":id}),
        json!(reflected),
        json!(altered),
    ] {
        let mut connection = pair.connect().await.unwrap();
        write(&mut connection, &frame, MAX_PERMIT).await.unwrap();
        assert!(timeout(
            Duration::from_secs(3),
            read::<serde_json::Value>(&mut connection, MAX_REPLY)
        )
        .await
        .unwrap()
        .is_err());
    }
    let Reply::Manifest { file } = pair
        .request(&receiver.auth, Query::Manifest { id: id.into() })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        file.verified(pair, id, &object.sha256, &"00".repeat(32)),
        Err("invalid_signature")
    ));
    let result = receiver
        .receive(id.into(), object.sha256.clone(), None)
        .await
        .unwrap();
    assert_eq!(result["received_bytes"], bytes.len());
    let local_id = result["binding"]["id"].as_str().unwrap();
    assert_eq!(
        fs::read(destination.join(format!("mycelium-{local_id}.bin"))).unwrap(),
        bytes
    );
    // Expire the sender by forcing a failed renewal. No CAPMail bearer or
    // external network is present in this test installation.
    assert!(sender.auth.refresh().await.is_err());
    assert_eq!(
        sender.execute(Request::Status {}).await.unwrap()["local_export_authorized"],
        false
    );
    assert_eq!(
        receiver.remote_block(id, 0).await.unwrap_err(),
        "peer_refused"
    );
    assert_eq!(sender.revoke(id.to_owned()).unwrap()["revoked"], true);
    assert!(serving.await.unwrap().is_ok());
    task_a.abort();
    task_b.abort();
}
