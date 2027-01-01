//! Offer the measured profile to Monarr only between the final witness
//! response and the wallet handoff. The daemon shares the actual timer's
//! authenticated session and cannot initiate a paired transfer.
use super::{local, publish, Auth, Daemon, Journal, Rewards, SwarmModule};
use crate::responder::Responder;
use monarr_swarm::rewards::Member;
use std::{
    fs,
    future::Future,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UnixListener,
    task::JoinSet,
    time::{sleep, timeout},
};

pub(super) async fn during_rotation(
    dir: &Path,
    swarm: &Arc<SwarmModule>,
    auth: &Auth,
    actor: &Member,
    rotate: impl Future<Output = ()>,
) {
    let uid = local::uid().unwrap();
    let profile = swarm.paths().root();
    let lock = local::private_file(&profile.join("mycelium.lock"), true).unwrap();
    lock.try_lock()
        .expect("another owner of the reward profile");
    let journal = Journal::open(profile).unwrap();
    assert_eq!(journal.profile(), actor.profile_id);
    assert!(Member::from(auth.authorize("reward").unwrap()) == *actor);

    let store = PathBuf::from(crate::service_probe::service_value("SOCKET").unwrap());
    let fixture = dir.parent().unwrap().parent().unwrap().join("service");
    assert!(store.canonicalize().unwrap().starts_with(fixture));
    let rescue = tempfile::tempdir_in(dir).unwrap();
    fs::set_permissions(rescue.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let responder = Responder::new(rescue.path(), Some(&store), true).unwrap();
    let daemon = Arc::new(
        Daemon::new(
            swarm.clone(),
            journal,
            Some(store),
            None,
            None,
            auth.clone(),
            Rewards::open(profile).unwrap(),
        )
        .unwrap()
        .with_responder(Some(responder)),
    );
    assert_eq!(
        daemon.broker().await.unwrap().1.pool_id,
        crate::service_probe::service_value("POOL").unwrap()
    );
    let socket = dir.join("library.socket");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let endpoint = socket.symlink_metadata().unwrap();
    publish(&dir.join("library.profile"), actor.profile_id.as_bytes());

    // Pin one future for the entire schedule. Accepting a control request
    // must never cancel or restart an in-flight renewal or mailbox check.
    let window = async {
        rotate.await;
        let successor = Member::from(daemon.auth.authorize("reward").unwrap());
        assert_ne!(successor.lease_id, actor.lease_id);
        assert!(
            successor
                == Member {
                    lease_id: successor.lease_id.clone(),
                    ..actor.clone()
                }
        );
        let done = dir.join("library.done");
        assert!(!done.try_exists().unwrap());
        publish(&dir.join("library.renewed"), b"1");
        timeout(Duration::from_secs(25), async {
            while !done.try_exists().unwrap() {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Monarr did not finish its post-renewal checks");
    };
    tokio::pin!(window);
    let mut clients = JoinSet::<std::io::Result<()>>::new();
    loop {
        tokio::select! {
            _ = &mut window => break,
            Some(result) = clients.join_next(), if !clients.is_empty() => result.unwrap().unwrap(),
            client = listener.accept(), if clients.len() < 16 => {
                let (stream, _) = client.unwrap();
                assert_eq!(stream.peer_cred().unwrap().uid(), uid);
                clients.spawn(local::serve_client(daemon.clone(), stream));
            }
        }
    }
    drop(listener);
    let current = socket.symlink_metadata().unwrap();
    assert_eq!(
        (endpoint.dev(), endpoint.ino()),
        (current.dev(), current.ino())
    );
    fs::remove_file(socket).unwrap();
    // The wallet reopens the journal. Finish every pending RPC before it
    // can acquire the same profile, even if a client already read its reply.
    timeout(Duration::from_secs(8), async {
        while let Some(result) = clients.join_next().await {
            result.unwrap().unwrap();
        }
    })
    .await
    .expect("library requests still active at wallet handoff");
}
