//! Real daemon, root locks, protected Unix socket and SQLite recovery.
#![cfg(unix)]
use monarr_storage::payload::{guard_legacy_path, Client, BLOCK, MAX_READ};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{symlink, DirBuilderExt, FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::process::{Child, Command};
use std::time::Duration;
use tempfile::TempDir;

#[path = "storage_owner/prefix_races.rs"]
mod prefix_races;
#[path = "storage_owner/season_identities.rs"]
mod season_identities;

struct Device {
    temp: TempDir,
    pool: PathBuf,
    socket: PathBuf,
    client: Client,
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Device {
    fn new() -> io::Result<Self> {
        // Keep socket names below Darwin's sockaddr_un limit.
        let temp = tempfile::tempdir_in("/tmp")?;
        let pool = temp.path().join("pool");
        fs::create_dir(&pool)?;
        let socket = temp.path().join("state/owner.sock");
        let client = Client::new(&socket);
        Ok(Self {
            temp,
            pool,
            socket,
            client,
        })
    }

    fn command(&self, root: &Path, state: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_monarr-storaged"));
        let state = self.temp.path().join(state);
        cmd.arg("--socket")
            .arg(state.join("owner.sock"))
            .arg("--state")
            .arg(state)
            .arg("--root")
            .arg(root);
        cmd
    }

    async fn start(&self, writes: bool) -> io::Result<Running> {
        let mut cmd = self.command(&self.pool, "state");
        if writes {
            cmd.arg("--allow-writes");
        }
        let mut running = Running(cmd.spawn()?);
        for _ in 0..250 {
            if let Some(status) = running.0.try_wait()? {
                return Err(io::Error::other(format!("owner exited: {status}")));
            }
            if self.client.health().await.is_ok() {
                return Ok(running);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(io::Error::from(ErrorKind::TimedOut))
    }

    async fn refuses(&self, root: &Path, state: &str) -> io::Result<()> {
        let mut running = Running(self.command(root, state).stderr(Stdio::null()).spawn()?);
        for _ in 0..250 {
            if let Some(status) = running.0.try_wait()? {
                assert!(!status.success());
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("a second owner was allowed to start");
    }
}

#[tokio::test]
async fn pool_pin_survives_socket_replacement_and_original_restart() -> io::Result<()> {
    fn denied<T>(result: io::Result<T>) {
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(ErrorKind::PermissionDenied)
        );
    }

    let a = Device::new()?;
    let b = Device::new()?;
    fs::write(a.pool.join("seed"), b"existing A")?;
    fs::write(b.pool.join("seed"), b"existing B")?;
    let original = a.start(true).await?;
    let _other = b.start(true).await?;
    // Atomically retarget a stable parent alias between commands. Both
    // daemons have valid same-UID credentials and the same owner names.
    let route = a.temp.path().join("current");
    let select = |device: &Device| -> io::Result<()> {
        let next = route.with_extension("next");
        symlink(device.socket.parent().unwrap(), &next)?;
        fs::rename(next, &route)
    };
    select(&a)?;
    let socket = route.join("owner.sock");
    let client = Client::new(&socket);
    let clone = client.clone();
    let id = client.health().await?.pool_id;
    let observed = Client::new(&socket);
    let other_id = b.client.health().await?.pool_id;
    denied(observed.probe_health(&other_id).await);
    assert_eq!(observed.probe_health(&id).await?.pool_id, id);
    let implicit = Client::new(&socket);
    let first = implicit.adopt("tracker", "seed").await?;
    let second = b.client.adopt("tracker", "seed").await?;
    let data = b"pending B";
    let root = hex::encode(Sha256::digest(data));
    let w = b
        .client
        .reserve("writer", "partial", data.len() as u64, &root)
        .await?;
    let marker = b.pool.join(".monarr-storage-pool");
    let before = fs::read(&marker)?;
    let partial = b.pool.join("partial");
    let inode = partial.metadata()?.ino();
    select(&b)?;

    // Neither a rejected nor a successful observer call may have selected A
    // for this fresh writer. An established writer pin still wins.
    observed.pin_pool(&other_id)?;
    assert_eq!(observed.probe_health(&other_id).await?.pool_id, other_id);
    denied(client.probe_health(&other_id).await);

    // A cold process pins its saved pool before making any calls, even if
    // its configured socket already serves a different root on first use.
    let cold = Client::new(&socket);
    assert!(cold.pin_pool("invalid").is_err());
    cold.pin_pool(&id)?;
    cold.pin_pool(&id)?;
    denied(cold.pin_pool(&b.client.health().await?.pool_id));
    denied(cold.detach("tracker").await);
    denied(client.health().await);
    denied(
        clone
            .reserve("retry", "new/duplicate", first.size, &first.pieces_root)
            .await,
    );
    denied(implicit.adopt("unexpected", "seed").await);
    denied(client.inspect("tracker").await);
    denied(client.pin("tracker").await);
    // Even an otherwise valid object ID or writer epoch cannot cross pools.
    denied(client.link("alias", &second.object_id, "alias").await);
    denied(client.write("writer", &w.epoch, 0, data, &[]).await);
    denied(client.pause("writer", &w.epoch).await);
    assert_eq!(fs::read(marker)?, before);
    assert_eq!(fs::read_dir(&b.pool)?.count(), 3); // marker, seed, partial
    assert!(!b.pool.join("new").exists() && !b.pool.join("alias").exists());
    assert_eq!(
        (partial.metadata()?.ino(), partial.metadata()?.len()),
        (inode, 0)
    );
    let health = b.client.health().await?;
    assert_eq!((health.objects, health.bindings, health.writers), (1, 1, 1));
    assert_eq!(b.client.inspect("tracker").await?, second);
    assert_eq!(a.client.inspect("tracker").await?, first);

    drop(original);
    let _restarted = a.start(true).await?;
    select(&a)?;
    for pinned in [&client, &clone, &implicit, &cold] {
        assert_eq!(pinned.health().await?.pool_id, id);
        assert_eq!(pinned.inspect("tracker").await?, first);
    }
    Ok(())
}

#[tokio::test]
async fn pool_pin_keeps_discovery_compatible_but_old_brokers_reject_effects() -> io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OldEnvelope {
        protocol: u32,
        request: serde_json::Value,
    }

    async fn command(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
        let n = stream.read_u32().await?;
        assert!(n <= 16 * 1024);
        assert_eq!(stream.read_u32().await?, 0);
        let mut bytes = vec![0; n as usize];
        stream.read_exact(&mut bytes).await?;
        Ok(bytes)
    }

    let temp = tempfile::tempdir_in("/tmp")?;
    let socket = temp.path().join("old.sock");
    let listener = UnixListener::bind(&socket)?;
    let client = Client::new(&socket);
    let server = async move {
        let (mut stream, _) = listener.accept().await?;
        let discover: OldEnvelope = serde_json::from_slice(&command(&mut stream).await?)?;
        assert_eq!(discover.protocol, 1);
        assert_eq!(discover.request["op"], "health");
        let id = "da".repeat(16);
        let health = serde_json::to_vec(&serde_json::json!({
            "result":"health","protocol":1,"pool_id":id,"objects":1,
            "bindings":1,"writers":0,"allow_writes":true
        }))?;
        stream.write_u32(health.len() as u32).await?;
        stream.write_u32(0).await?;
        stream.write_all(&health).await?;
        drop(stream);
        let (mut next, _) = listener.accept().await?;
        let pinned = command(&mut next).await?;
        assert!(serde_json::from_slice::<OldEnvelope>(&pinned).is_err());
        let request: serde_json::Value = serde_json::from_slice(&pinned)?;
        assert_eq!(request["expected_pool"], id);
        assert_eq!(request["request"]["op"], "detach");
        Ok::<(), io::Error>(())
    };
    let (observed, reply) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(server, client.detach("seed"))
    })
    .await?;
    observed?;
    assert!(reply.is_err());
    Ok(())
}

#[tokio::test]
async fn pool_pin_required_before_legacy_wire_mutations() -> io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let device = Device::new()?;
    let _daemon = device.start(true).await?;
    let marker = device.pool.join(".monarr-storage-pool");
    let before = fs::read(&marker)?;
    let mut stream = tokio::net::UnixStream::connect(&device.socket).await?;
    let legacy = serde_json::to_vec(&serde_json::json!({
        "protocol": 1, "request": {"op":"reserve","owner":"legacy","path":"new/file",
            "size":1,"pieces_root":"ad".repeat(32)}
    }))?;
    stream.write_u32(legacy.len() as u32).await?;
    stream.write_u32(0).await?;
    stream.write_all(&legacy).await?;
    let n = stream.read_u32().await?;
    assert!(n <= 16 * 1024);
    assert_eq!(stream.read_u32().await?, 0);
    let mut reply = vec![0; n as usize];
    stream.read_exact(&mut reply).await?;
    let reply: serde_json::Value = serde_json::from_slice(&reply)?;
    assert_eq!(reply["result"], "error");
    assert_eq!(reply["kind"], "PermissionDenied");
    assert_eq!(fs::read(marker)?, before);
    assert_eq!(device.client.health().await?.writers, 0);
    assert!(!device.pool.join("new").exists());
    Ok(())
}

#[tokio::test]
async fn journal_only_restore_preserves_seeds_and_refuses_wrong_or_duplicate_work() -> io::Result<()>
{
    // The daemon is stopped. Recover its WAL into a coherent SQLite snapshot
    // in a private directory. No payload, marker, lock or socket is copied.
    fn snapshot(state: &Path, target: &Path, key_dir: &Path) -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(target)?;
        let db = target.canonicalize()?.join("payload.db");
        let source = rusqlite::Connection::open_with_flags(
            state.canonicalize()?.join("payload.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(io::Error::other)?;
        source
            .execute("VACUUM INTO ?1", [db.to_str().unwrap()])
            .map_err(io::Error::other)?;
        fs::set_permissions(db, fs::Permissions::from_mode(0o600))?;
        fs::copy(key_dir.join("lookup.key"), target.join("lookup.key"))?;
        assert_eq!(fs::read_dir(target)?.count(), 2);
        Ok(())
    }

    let d = Device::new()?;
    let other = Device::new()?;
    let seed = d.pool.join("seed");
    let alias = d.pool.join("library/Episode");
    let bytes = b"survive journal restore";
    fs::write(&seed, bytes)?;
    let inode = seed.metadata()?;
    let daemon = d.start(true).await?;
    let c = &d.client;
    let first = c.adopt("tracker.a", "seed").await?;
    c.bind_if("tracker.b", &first.object_id, &first.sha256)
        .await?;
    let expected = c
        .link_if("library", &first.object_id, &first.sha256, &alias)
        .await?;
    let pool_id = c.health().await?.pool_id;
    let marker = d.pool.join(".monarr-storage-pool");
    let marker_inode = marker.metadata()?.ino();
    assert_eq!(expected.bindings, 3);
    drop(daemon);
    let unchanged = || -> io::Result<()> {
        for path in [&seed, &alias] {
            let m = path.metadata()?;
            assert_eq!((m.dev(), m.ino(), m.nlink()), (inode.dev(), inode.ino(), 2));
            assert_eq!(fs::read(path)?, bytes);
        }
        assert_eq!(marker.metadata()?.ino(), marker_inode);
        assert_eq!(&fs::read(&marker)?[..32], pool_id.as_bytes());
        Ok(())
    };

    let state = d.temp.path().join("state");
    let offline = d.temp.path().join("offline");
    fs::rename(&state, &offline)?;
    let backup = d.temp.path().join("backup");
    snapshot(&offline, &backup, &offline)?;

    drop(other.start(false).await?);
    let other_state = other.temp.path().join("state");
    snapshot(&other_state, &d.temp.path().join("foreign"), &other_state)?;
    d.refuses(&d.pool, "foreign").await?;
    snapshot(&backup, &d.temp.path().join("wrong-key"), &other_state)?;
    d.refuses(&d.pool, "wrong-key").await?;
    unchanged()?;

    snapshot(&backup, &state, &backup)?;
    let restored = d.start(true).await?;
    assert_eq!(c.health().await?.pool_id, pool_id);
    for owner in ["tracker.a", "tracker.b", "library"] {
        assert_eq!(c.inspect(owner).await?, expected);
        assert_eq!(c.read(owner, 0, bytes.len() as u32).await?, bytes);
    }
    unchanged()?;

    let later = b"a distinct later episode";
    let size = later.len() as u64;
    let root = hex::encode(Sha256::digest(later));
    let claim = c.reserve("later", "later", size, &root).await?;
    c.write("later", &claim.epoch, 0, later, &[]).await?;
    let completed = c.finish("later", &claim.epoch).await?;
    let payload = vec![8; BLOCK + 17];
    let digest =
        hex::encode(monarr_metainfo::merkle::compute_single_piece_file_merkle_root(&payload));
    let length = payload.len() as u64;
    let busy = c.reserve("partial", "partial", length, &digest).await?;
    c.write(
        "partial",
        &busy.epoch,
        0,
        &payload[..BLOCK],
        &[Sha256::digest(&payload[BLOCK..]).into()],
    )
    .await?;
    let partial = d.pool.join("partial");
    let partial_inode = partial.metadata()?.ino();
    drop(restored);
    fs::rename(&state, d.temp.path().join("newer"))?;
    snapshot(&backup, &state, &backup)?;
    let stale = d.start(true).await?;
    let status = c.health().await?;
    assert!(!status.allow_writes);
    assert_eq!(
        status.write_hold.as_deref(),
        Some("journal_marker_mismatch")
    );
    assert_eq!(
        c.inspect("later").await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        c.reserve("retry", "new/duplicate", size, &root)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        c.reserve("copy", "new/other", length, &digest)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert!(c.adopt("unguarded", "partial").await.is_err());
    assert!(c.detach("tracker.a").await.is_err());
    assert_eq!(c.pin("tracker.a").await?.metadata()?.ino(), inode.ino());
    assert_eq!(fs::read(&partial)?, &payload[..BLOCK]);
    assert!(!d.pool.join("new").exists());
    assert_eq!(d.pool.join("later").metadata()?.ino(), completed.inode);
    assert_eq!(fs::read(d.pool.join("later"))?, later);
    assert_eq!(c.inspect("library").await?, expected);
    drop(stale);
    // Recover the correct journal without touching the marker or data.
    fs::rename(&state, d.temp.path().join("stale"))?;
    fs::rename(d.temp.path().join("newer"), &state)?;
    let _newer = d.start(true).await?;
    assert!(c.health().await?.allow_writes);
    let resumed = c.reserve("partial", "partial", length, &digest).await?;
    assert_eq!(resumed.object_id, busy.object_id);
    assert_ne!(resumed.epoch, busy.epoch);
    assert_eq!(resumed.offset, BLOCK as u64);
    assert_eq!(partial.metadata()?.ino(), partial_inode);
    assert_eq!(c.inspect("later").await?, completed);
    unchanged()
}

#[tokio::test]
async fn torn_generation_and_legacy_journals_preserve_reads_without_upgrading() -> io::Result<()> {
    for legacy in [false, true] {
        let d = Device::new()?;
        fs::write(d.pool.join("seed"), b"verified seed")?;
        let daemon = d.start(false).await?;
        let c = &d.client;
        let seed = c.adopt("incumbent", "seed").await?;
        drop(daemon);
        let marker = d.pool.join(".monarr-storage-pool");
        let db_path = d.temp.path().join("state/payload.db");
        if legacy {
            let db = rusqlite::Connection::open(&db_path).map_err(io::Error::other)?;
            db.execute_batch("ALTER TABLE pool DROP COLUMN generation; PRAGMA user_version=1;")
                .map_err(io::Error::other)?;
        }
        fs::OpenOptions::new()
            .write(true)
            .open(&marker)?
            .set_len(if legacy { 32 } else { 41 })?;
        let before = fs::read(&marker)?;
        let restarted = d.start(true).await?;
        let status = c.health().await?;
        assert!(!status.allow_writes);
        let reason = if legacy {
            "legacy_journal"
        } else {
            "journal_marker_mismatch"
        };
        assert_eq!(status.write_hold.as_deref(), Some(reason));
        assert_eq!(c.inspect("incumbent").await?, seed);
        assert_eq!(c.read("incumbent", 0, 13).await?, b"verified seed");
        assert!(c
            .reserve("other", "other", 10, &"00".repeat(32))
            .await
            .is_err());
        assert!(!d.pool.join("other").exists());
        drop(restarted);
        assert_eq!(fs::read(marker)?, before);
        let db = rusqlite::Connection::open(db_path).map_err(io::Error::other)?;
        let version: u32 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(io::Error::other)?;
        assert_eq!(version, if legacy { 1 } else { 2 });
    }
    Ok(())
}

#[tokio::test]
async fn relative_and_object_readers_survive_broker_restart_without_writes() -> io::Result<()> {
    let d = Device::new()?;
    let path = d.pool.join("episode");
    let bytes = b"synthetic episode";
    fs::write(&path, bytes)?;
    let original = path.metadata()?;
    let daemon = d.start(false).await?;
    let c = &d.client;
    assert_eq!(
        c.pin("unknown").await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let obj = c.adopt("relative", "episode").await?;
    let bound = c.bind_if("by-id", &obj.object_id, &obj.sha256).await?;
    let ((receipt, a), b) = tokio::try_join!(c.pin_object("relative"), c.pin("by-id"))?;
    assert_eq!(receipt, bound);
    assert_eq!(receipt.device, a.metadata()?.dev());
    assert_eq!(receipt.inode, a.metadata()?.ino());
    assert_eq!(receipt.size, a.metadata()?.len());
    assert_eq!(c.health().await?.bindings, 2);
    drop(daemon);
    assert!(c.pin("relative").await.is_err());
    for file in [&a, &b] {
        assert!(rustix::io::fcntl_getfd(file)?.contains(rustix::io::FdFlags::CLOEXEC));
        assert_eq!(file.metadata()?.ino(), original.ino());
        assert_eq!(file.metadata()?.dev(), original.dev());
        assert_eq!(file.metadata()?.nlink(), 1);
        assert!(file.write_at(b"X", 0).is_err());
        let mut got = [0; 17];
        file.read_exact_at(&mut got, 0)?;
        assert_eq!(&got, bytes);
    }
    let _daemon = d.start(true).await?;
    let (recovered, new_pin) = c.pin_object("by-id").await?;
    assert_eq!(recovered, receipt);
    assert_eq!(new_pin.metadata()?.ino(), original.ino());
    assert!(new_pin.write_at(b"X", 0).is_err());
    drop(a);
    c.detach("relative").await?;
    assert_eq!(
        c.pin_object("relative").await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let mut got = [0; 7];
    b.read_exact_at(&mut got, 10)?;
    assert_eq!(&got, b"episode");
    assert_eq!(c.health().await?.bindings, 1);
    assert_eq!(path.metadata()?.nlink(), 1);
    assert_eq!(fs::read(path)?, bytes);
    Ok(())
}

#[tokio::test]
async fn cross_seed_and_library_keep_one_inode_across_restart_and_detach() -> io::Result<()> {
    let d = Device::new()?;
    let old = d.pool.join("seed");
    fs::create_dir(&old)?;
    let episode = old.join("S01E01");
    let bytes = b"synthetic episode";
    fs::write(&episode, bytes)?;
    let original = episode.metadata()?;
    let daemon = d.start(false).await?;
    assert_eq!(d.socket.metadata()?.mode() & 0o777, 0o600);
    let c = &d.client;
    let health = c.health().await?;
    assert_eq!(health.objects, 0);
    assert!(!health.allow_writes);
    let first = c.adopt("tracker.a", &episode).await?;
    assert_eq!(first, c.adopt("tracker.a", "seed/S01E01").await?);
    let id = &first.object_id;
    let hash = &first.sha256;
    let root = &first.pieces_root;
    assert!(c.bind_if("bad", id, "wrong").await.is_err());
    assert!(c.link_if("bad", id, "wrong", "wrong/file").await.is_err());
    assert!(!d.pool.join("wrong").exists());
    assert_eq!(
        c.inspect("bad").await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(c
        .bind_content("bad", first.size, root, "wrong")
        .await
        .is_err());
    assert_eq!(c.health().await?.bindings, 1);
    let (b, m) = tokio::join!(
        c.bind_if("tracker.b", id, hash),
        c.bind_content("swarm", first.size, root, hash)
    );
    assert_eq!(b?.object_id, *id);
    assert_eq!(m?.object_id, *id);
    let target = d.pool.join("library/Episode 1");
    let linked = c.link_if("library", id, hash, &target).await?;
    assert_eq!(linked, c.link_if("library", id, hash, &target).await?);
    assert_eq!(linked.bindings, 4);
    assert_eq!(target.metadata()?.ino(), original.ino());
    assert_eq!(target.metadata()?.nlink(), 2);
    assert_eq!(c.health().await?.objects, 1);
    assert_eq!(c.read("tracker.b", 1, 4).await?, &bytes[1..5]);
    assert!(c.read("tracker.b", 0, MAX_READ + 1).await.is_err());
    assert_eq!(
        c.reserve("new", "elsewhere", first.size, root)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::PermissionDenied
    );
    d.refuses(&d.pool, "other").await?;
    d.refuses(&old, "nested").await?;
    assert_eq!(c.inspect("tracker.a").await?.inode, original.ino());
    drop(daemon);
    assert!(guard_legacy_path(&episode).is_err());
    d.refuses(&old, "nested-offline").await?;
    d.refuses(&d.pool, "fresh").await?;
    // Reproduce a crash after linkat and before the successful final journal
    // transition. The library entry alone should be pending on restart.
    {
        let db = rusqlite::Connection::open(d.temp.path().join("state/payload.db")).unwrap();
        let updated=db.execute(
            "UPDATE bindings SET pending=1 WHERE locator != (SELECT locator FROM objects WHERE objects.id=bindings.id)",
            []
        ).unwrap();
        assert_eq!(updated, 1);
    }
    let _daemon = d.start(true).await?;
    assert_eq!(c.health().await?.pool_id, health.pool_id);
    assert_eq!(
        c.inspect("library").await.unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(c.read("tracker.b", 0, bytes.len() as u32).await?, bytes);
    assert_eq!(c.link_if("library", id, hash, &target).await?, linked);
    assert_eq!(c.inspect("library").await?, linked);
    assert_eq!(
        c.reserve("new", "elsewhere", first.size, root)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert!(!d.pool.join("elsewhere").exists());
    assert_eq!(c.detach("swarm").await?.bindings, 3);
    assert_eq!(
        c.detach("swarm").await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    c.detach("library").await?;
    assert_eq!(c.inspect("tracker.a").await?.bindings, 2);
    assert_eq!(fs::read(&episode)?, bytes);
    assert_eq!(fs::read(&target)?, bytes);
    assert_eq!(target.metadata()?.nlink(), 2);
    Ok(())
}

#[tokio::test]
async fn stored_names_survive_restarts_for_existing_links_and_resumed_writes() -> io::Result<()> {
    // Let the volume decide which spellings are equivalent. Exercise both
    // case folding and composed/decomposed Unicode on the actual filesystem.
    for (folder, variant, leaf, requested) in [
        ("Season", "season", "Episode", "episode"),
        ("Se\u{301}rie", "Série", "Film-e\u{301}", "Film-é"),
    ] {
        let d = Device::new()?;
        let actual = Path::new(folder).join(leaf);
        let other = Path::new(variant).join(requested);
        let bytes = b"incumbent episode";
        fs::create_dir(d.pool.join(folder))?;
        fs::write(d.pool.join(&actual), bytes)?;
        let inode = d.pool.join(&actual).metadata()?.ino();
        let equivalent = d.pool.join(&other).try_exists()?;
        let input = if equivalent { &other } else { &actual };
        let parent = input.parent().unwrap();
        let alias = Path::new("Library").join(&actual);
        fs::create_dir_all(d.pool.join(alias.parent().unwrap()))?;
        fs::hard_link(d.pool.join(&actual), d.pool.join(alias))?;
        let dest = Path::new("Library").join(input);
        let published = Path::new("Library")
            .join(parent)
            .join("New")
            .join(requested);
        let received = parent.join("More").join(requested);
        let daemon = d.start(true).await?;
        let c = &d.client;
        if !equivalent {
            assert!(c.adopt("absent", &other).await.is_err());
            assert_eq!(c.health().await?.objects, 0);
        }
        let source = c.adopt("tracker.a", input).await?;
        assert_eq!(source.inode, inode);
        c.bind_if("tracker.b", &source.object_id, &source.sha256)
            .await?;
        c.link("existing", &source.object_id, &dest).await?;
        c.link("published", &source.object_id, &published).await?;
        assert_eq!(d.pool.join(&actual).metadata()?.nlink(), 3);

        let (payload, root, proof) = longer_release();
        let size = payload.len() as u64;
        let lease = c.reserve("receive", &received, size, &root).await?;
        let fresh = d.pool.join(&received).metadata()?.ino();
        c.write("receive", &lease.epoch, 0, &payload[..BLOCK], &proof[0])
            .await?;
        drop(daemon);
        let daemon = d.start(true).await?;
        // Inspect before a replay can teach the broker any caller spelling.
        for owner in ["tracker.a", "tracker.b", "existing", "published"] {
            assert_eq!(c.pin(owner).await?.metadata()?.ino(), inode);
            assert_eq!(c.read(owner, 0, bytes.len() as u32).await?, bytes);
        }
        assert_eq!(
            c.adopt("tracker.a", &actual).await?.object_id,
            source.object_id
        );
        assert_eq!(
            c.link("published", &source.object_id, &published)
                .await?
                .inode,
            inode
        );
        let mut next = c.reserve("receive", &received, size, &root).await?;
        assert_ne!(lease.epoch, next.epoch);
        assert_eq!(next.offset, BLOCK as u64);
        for (block, hashes) in payload.chunks(BLOCK).zip(&proof).skip(1) {
            next = c
                .write("receive", &next.epoch, next.offset, block, hashes)
                .await?;
        }
        assert_eq!(c.finish("receive", &next.epoch).await?.inode, fresh);
        drop(daemon);
        let _daemon = d.start(true).await?;
        assert_eq!(c.pin("receive").await?.metadata()?.ino(), fresh);
        assert_eq!(c.pin("tracker.b").await?.metadata()?.ino(), inode);
        assert_eq!(d.pool.join(&actual).metadata()?.nlink(), 3);
        assert_eq!(d.pool.join(&received).metadata()?.nlink(), 1);
        let health = c.health().await?;
        assert_eq!((health.objects, health.bindings, health.writers), (2, 5, 0));
    }
    Ok(())
}

#[tokio::test]
async fn an_alternate_spelling_never_guesses_between_hardlinks() -> io::Result<()> {
    let d = Device::new()?;
    let seed = d.pool.join("Seed");
    fs::write(&seed, b"one source")?;
    fs::hard_link(&seed, d.pool.join("Archive"))?;
    let folded = d.pool.join("seed").try_exists()?;
    if !folded {
        // A case-sensitive pool can contain both names for distinct files.
        fs::write(d.pool.join("seed"), b"another source")?;
    }
    let c = &d.client;
    let daemon = d.start(true).await?;
    let first = c.adopt("a", "Seed").await?;
    let second = c.adopt("b", "Archive").await?;
    assert_eq!(first.inode, second.inode);
    if folded {
        assert!(c.adopt("ambiguous", "seed").await.is_err());
        assert!(c
            .link("ambiguous", &first.object_id, "archive")
            .await
            .is_err());
        assert_eq!(c.health().await?.bindings, 2);
    } else {
        let other = c.adopt("other", "seed").await?;
        assert_ne!(other.inode, first.inode);
    }
    drop(daemon);
    let _daemon = d.start(true).await?;
    assert_eq!(c.pin("a").await?.metadata()?.ino(), first.inode);
    assert_eq!(c.pin("b").await?.metadata()?.ino(), first.inode);
    if !folded {
        assert_ne!(c.pin("other").await?.metadata()?.ino(), first.inode);
    }
    Ok(())
}

#[tokio::test]
async fn verified_direct_acquisition_resumes_only_in_place_after_restart() -> io::Result<()> {
    let a = Device::new()?;
    let b = Device::new()?;
    let payload: Vec<u8> = (0..BLOCK * 2 + 37).map(|i| (i % 251) as u8).collect();
    fs::write(a.pool.join("episode"), &payload)?;
    let _source = a.start(false).await?;
    let receiver = b.start(true).await?;
    let s = &a.client;
    let c = &b.client;
    let spec = s.adopt("source", "episode").await?;
    let size = spec.size;
    let root = &spec.pieces_root;
    let target = b.pool.join("received");
    assert_eq!(
        c.lookup_content(size, root, &spec.sha256)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    let lease = c.reserve("receive", &target, size, root).await?;
    assert!(c.pin("receive").await.is_err());
    assert_eq!(
        c.lookup_content(size, root, &spec.sha256)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::WouldBlock
    );
    let epoch = &lease.epoch;
    assert_eq!(lease.offset, 0);
    let ino = target.metadata()?.ino();
    assert_eq!(
        c.reserve("receive", &target, size, root).await?.epoch,
        *epoch
    );
    assert_eq!(
        c.reserve("other", "second", size, root)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert!(!b.pool.join("second").exists());
    let first = s.read("source", 0, BLOCK as u32).await?;
    let proof = s.proof("source", 0).await?;
    assert!(c.write("receive", epoch, 0, &first, &[]).await.is_err());
    assert!(c
        .write("receive", epoch, 0, &vec![0; BLOCK], &proof)
        .await
        .is_err());
    assert_eq!(target.metadata()?.len(), 0);
    assert_eq!(
        c.write("receive", epoch, 0, &first, &proof).await?.offset,
        BLOCK as u64
    );
    assert_eq!(
        c.write("receive", epoch, 0, &first, &proof).await?.offset,
        BLOCK as u64
    );
    assert!(c.finish("receive", epoch).await.is_err());
    assert!(c.adopt("partial", "received").await.is_err());
    c.pause("receive", epoch).await?;
    assert!(c.write("receive", epoch, 0, &first, &proof).await.is_err());
    let next = c.reserve("receive", &target, size, root).await?;
    assert_ne!(next.epoch, *epoch);
    drop(receiver);
    let _restarted = b.start(true).await?;
    assert_eq!(c.health().await?.writers, 0);
    let mut resumed = c.reserve("receive", &target, size, root).await?;
    assert_ne!(resumed.epoch, next.epoch);
    assert_eq!(resumed.object_id, lease.object_id);
    assert_eq!(resumed.offset, BLOCK as u64);
    assert!(c
        .write("receive", &next.epoch, 0, &first, &proof)
        .await
        .is_err());
    while resumed.offset < size {
        let at = resumed.offset;
        let n = (size - at).min(BLOCK as u64) as u32;
        let data = s.read("source", at, n).await?;
        let proof = s.proof("source", at).await?;
        resumed = c
            .write("receive", &resumed.epoch, at, &data, &proof)
            .await?;
        assert_eq!(target.metadata()?.ino(), ino);
        assert_eq!(fs::read_dir(&b.pool)?.count(), 2); // payload and pool marker
    }
    let complete = c.finish("receive", &resumed.epoch).await?;
    assert_eq!(c.lookup_content(size, root, &spec.sha256).await?, complete);
    assert_eq!(c.health().await?.bindings, 1);
    assert_eq!(complete.object_id, lease.object_id);
    assert_eq!(complete.inode, ino);
    assert_eq!(complete.sha256, spec.sha256);
    assert_eq!(complete.pieces_root, *root);
    assert_eq!(c.health().await?.writers, 0);
    assert_eq!(c.read("receive", 0, size as u32).await?, payload);
    assert_eq!(
        c.bind_content("another", size, root, &spec.sha256)
            .await?
            .inode,
        ino
    );
    assert_eq!(target.metadata()?.nlink(), 1);
    assert_eq!(fs::read_dir(&b.pool)?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn refuse_path_escape_and_changed_seeds() -> io::Result<()> {
    let d = Device::new()?;
    let original = d.pool.join("seed");
    let unrelated = d.pool.join("unrelated");
    fs::write(&original, b"original")?;
    fs::write(&unrelated, b"unrelated file")?;
    let _daemon = d.start(true).await?;
    let c = &d.client;
    assert!(c.adopt("bad", "../state/payload.db").await.is_err());
    assert!(c.adopt("bad", ".monarr-storage-pool").await.is_err());
    assert!(c.adopt("bad", "/etc/passwd").await.is_err());
    let obj = c.adopt("old", "seed").await?;
    let id = &obj.object_id;
    assert!(c.link("new", id, &unrelated).await.is_err());
    assert_eq!(fs::read(&unrelated)?, b"unrelated file");
    assert!(c.link("new", id, "../escape").await.is_err());
    let outside = d.temp.path().join("outside");
    fs::create_dir(&outside)?;
    symlink(&outside, d.pool.join("alias"))?;
    assert!(c.link("new", id, "alias/escape").await.is_err());
    assert!(!outside.join("escape").exists());
    assert!(c
        .reserve("new", "target", 1, &"00".repeat(32))
        .await
        .is_err());
    assert!(!d.pool.join("target").exists());
    fs::write(&original, b"modified")?;
    assert!(c.inspect("old").await.is_err());
    assert!(c.pin("old").await.is_err());
    assert!(c.read("old", 0, 8).await.is_err());
    assert!(c.detach("old").await.is_err());
    assert_eq!(c.health().await?.bindings, 1);
    Ok(())
}

#[tokio::test]
async fn same_root_adoption_and_reservation_race_never_creates_any_other_file() -> io::Result<()> {
    let d = Device::new()?;
    let bytes = b"existing payload";
    let source = d.pool.join("seed");
    fs::write(&source, bytes)?;
    let original = source.metadata()?;
    let _daemon = d.start(true).await?;
    let c = &d.client;
    let root = hex::encode(Sha256::digest(bytes));
    let size = bytes.len() as u64;
    assert_eq!(
        c.lookup_content(size, &root, &root)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    let (a, b, writer) = tokio::join!(
        c.adopt("old", "seed"),
        c.adopt("swarm", &source),
        c.reserve("other", "temp/duplicate", size, &root)
    );
    let a = a?;
    assert_eq!(a.object_id, b?.object_id);
    assert_eq!(a.inode, original.ino());
    assert_eq!(writer.err().unwrap().kind(), ErrorKind::AlreadyExists);
    assert!(!d.pool.join("temp").exists());
    assert_eq!(c.lookup_content(size, &root, &root).await?.bindings, 2);
    assert_eq!(c.health().await?.writers, 0);
    Ok(())
}

#[tokio::test]
async fn unclassified_files_hold_acquisition_but_allow_incremental_admission() -> io::Result<()> {
    let d = Device::new()?;
    let seed = d.pool.join("seed");
    let alias = d.pool.join("second-name");
    let other = d.pool.join("unknown");
    fs::write(&seed, b"still serving")?;
    fs::hard_link(&seed, &alias)?;
    let bytes = vec![6; BLOCK + 17];
    let size = bytes.len() as u64;
    let root = hex::encode(monarr_metainfo::merkle::compute_single_piece_file_merkle_root(&bytes));
    let digest = hex::encode(Sha256::digest(&bytes));
    let other_bytes = b"different short release";
    fs::write(&other, other_bytes)?;
    let _daemon = d.start(true).await?;
    let c = &d.client;
    let known = c.adopt("tracker.a", &seed).await?;
    let pin = c.pin("tracker.a").await?;
    assert_eq!(
        c.lookup_content(size, &root, &digest)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        c.reserve("new", "nested/new", size, &root)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert!(!d.pool.join("nested").exists());
    assert_eq!(c.health().await?.writers, 0);
    assert_eq!(
        c.adopt("tracker.b", &alias).await?.object_id,
        known.object_id
    );
    assert_eq!(c.read("tracker.b", 0, 13).await?, b"still serving");
    assert_eq!(fs::read(&other)?, other_bytes);

    // The operator identifies the untracked file as an independent complete
    // object. Admission now has a length and verified root for every inode.
    c.adopt("other", &other).await?;
    assert_eq!(
        c.lookup_content(size, &root, &digest)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    let writer = c.reserve("new", "nested/new", size, &root).await?;
    assert_eq!(writer.offset, 0);
    assert_eq!(pin.metadata()?.ino(), known.inode);
    assert_eq!(pin.metadata()?.nlink(), 2);
    Ok(())
}

#[tokio::test]
async fn unassigned_claim_cannot_recreate_a_moved_partial_after_recovery() -> io::Result<()> {
    let d = Device::new()?;
    let bytes = vec![7; BLOCK + 2];
    let size = bytes.len() as u64;
    let root = hex::encode(monarr_metainfo::merkle::compute_single_piece_file_merkle_root(&bytes));
    let daemon = d.start(true).await?;
    let c = &d.client;
    let writer = c.reserve("job", "target", size, &root).await?;
    let proof = [Sha256::digest(&bytes[BLOCK..]).into()];
    c.write("job", &writer.epoch, 0, &bytes[..BLOCK], &proof)
        .await?;
    drop(daemon);
    // Restore the journal state from between the allocation-generation
    // commit and the inode commit, with the original partial still present.
    {
        let db = rusqlite::Connection::open(d.temp.path().join("state/payload.db")).unwrap();
        let rows = db
            .execute(
                "UPDATE claims SET dev=NULL,ino=NULL,epoch=NULL,progress=0,chain=zeroblob(32)",
                [],
            )
            .unwrap();
        assert_eq!(rows, 1);
    }
    let target = d.pool.join("target");
    let moved = d.pool.join("unclassified");
    let original = target.metadata()?.ino();
    fs::rename(&target, &moved)?;
    let _restarted = d.start(true).await?;
    assert_eq!(
        c.reserve("job", "target", size, &root)
            .await
            .err()
            .unwrap()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert!(!target.exists());
    assert_eq!(moved.metadata()?.ino(), original);
    assert_eq!(fs::read(moved)?, &bytes[..BLOCK]);
    assert_eq!(c.health().await?.writers, 0);
    Ok(())
}

type BlockProof = [[u8; 32]; 2];

/// Three valid blocks. Keep the larger release in memory until the broker
/// accepts each append. Never create a second source file for a comparison.
fn longer_release() -> (Vec<u8>, String, [BlockProof; 3]) {
    use monarr_metainfo::merkle::{
        compute_merkle_root_from_hashes, compute_single_piece_file_merkle_root,
    };
    let payload: Vec<u8> = (0..2 * BLOCK + 37).map(|i| (i % 251) as u8).collect();
    let root = hex::encode(compute_single_piece_file_merkle_root(&payload));
    let first = Sha256::digest(&payload[..BLOCK]).into();
    let second = Sha256::digest(&payload[BLOCK..2 * BLOCK]).into();
    let last = Sha256::digest(&payload[2 * BLOCK..]).into();
    let left = compute_merkle_root_from_hashes(&[first, second]);
    let right = compute_merkle_root_from_hashes(&[last, [0; 32]]);
    (
        payload,
        root,
        [[second, right], [first, right], [[0; 32], left]],
    )
}

#[tokio::test]
async fn shorter_seed_fences_every_append_and_keeps_both_reader_pins() -> io::Result<()> {
    let (payload, root, proofs) = longer_release();
    let size = payload.len() as u64;
    for (length, crash_tail) in [
        (17, 0),
        (BLOCK, 0),
        (BLOCK + 17, 0),
        (2 * BLOCK, 0),
        (BLOCK + 17, 9),
        (2 * BLOCK + 11, 0),
    ] {
        let d = Device::new()?;
        let seed = &payload[..length];
        fs::write(d.pool.join("seed"), seed)?;
        let mut daemon = d.start(true).await?;
        let c = &d.client;
        let obj = c.adopt("tracker.a", "seed").await?;
        let bound = c.bind_if("tracker.b", &obj.object_id, &obj.sha256).await?;
        let pins = [c.pin("tracker.a").await?, c.pin("tracker.b").await?];
        let target = d.pool.join("target");
        let mut lease = c.reserve("receive", &target, size, &root).await?;
        let inode = target.metadata()?.ino();
        let blocked = (length - 1) / BLOCK;
        let at = blocked * BLOCK;
        for (block, proof) in payload.chunks(BLOCK).zip(&proofs).take(blocked) {
            lease = c
                .write("receive", &lease.epoch, lease.offset, block, proof)
                .await?;
        }
        assert_eq!(lease.offset, at as u64);
        if crash_tail > 0 {
            // A short write reached disk before the progress update. Stop
            // strictly before the incumbent's final byte, then reopen in place.
            drop(daemon);
            assert!(at + crash_tail < length);
            fs::OpenOptions::new()
                .write(true)
                .open(&target)?
                .write_all_at(&payload[at..at + crash_tail], at as u64)?;
            daemon = d.start(true).await?;
            let resumed = c.reserve("receive", &target, size, &root).await?;
            assert_ne!(resumed.epoch, lease.epoch);
            assert_eq!(resumed.object_id, lease.object_id);
            assert_eq!(resumed.offset, lease.offset);
            lease = resumed;
        }
        let block = &payload[at..(at + BLOCK).min(payload.len())];
        for _ in 0..2 {
            let result = c
                .write("receive", &lease.epoch, at as u64, block, &proofs[blocked])
                .await;
            assert_eq!(
                result.err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists),
                "incumbent length {length}, uncommitted bytes {crash_tail}"
            );
            assert_eq!(fs::read(&target)?, &payload[..at + crash_tail]);
            assert_eq!(target.metadata()?.ino(), inode);
            assert_eq!(fs::read_dir(&d.pool)?.count(), 3); // marker, seed, target
            assert_eq!(
                c.reserve("receive", &target, size, &root).await?.offset,
                lease.offset
            );
            for (file, owner) in pins.iter().zip(["tracker.a", "tracker.b"]) {
                assert_eq!(file.metadata()?.ino(), bound.inode);
                let mut actual = vec![0; length];
                file.read_exact_at(&mut actual, 0)?;
                assert_eq!(actual, seed);
                assert_eq!(c.inspect(owner).await?, bound);
            }
        }
        assert!(c.finish("receive", &lease.epoch).await.is_err());
        c.pause("receive", &lease.epoch).await?;
        let health = c.health().await?;
        assert_eq!((health.objects, health.bindings, health.writers), (1, 2, 0));
        drop(daemon);
    }
    Ok(())
}

#[tokio::test]
async fn complete_unfinished_claim_fences_matching_prefix_even_after_crash() -> io::Result<()> {
    let (payload, root, proofs) = longer_release();
    let incumbent = &payload[..BLOCK];
    let short_root = hex::encode(Sha256::digest(incumbent));
    for crash in [false, true] {
        let d = Device::new()?;
        let mut daemon = d.start(true).await?;
        let c = &d.client;
        let short = c
            .reserve("short", "short", BLOCK as u64, &short_root)
            .await?;
        if crash {
            // All bytes are present but the journal still has progress zero.
            drop(daemon);
            fs::OpenOptions::new()
                .write(true)
                .open(d.pool.join("short"))?
                .write_all_at(incumbent, 0)?;
            daemon = d.start(true).await?;
        } else {
            c.write("short", &short.epoch, 0, incumbent, &[]).await?;
        }
        let long = c
            .reserve("long", "long", payload.len() as u64, &root)
            .await?;
        let result = c.write("long", &long.epoch, 0, incumbent, &proofs[0]).await;
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(ErrorKind::AlreadyExists)
        );
        assert_eq!(d.pool.join("long").metadata()?.len(), 0);
        assert_eq!(fs::read(d.pool.join("short"))?, incumbent);
        assert_eq!(c.health().await?.objects, 0);
        let resumed = c
            .reserve("short", "short", BLOCK as u64, &short_root)
            .await?;
        c.write("short", &resumed.epoch, 0, incumbent, &[]).await?;
        assert_eq!(
            c.finish("short", &resumed.epoch).await?.object_id,
            short.object_id
        );
        drop(daemon);
    }
    Ok(())
}

#[tokio::test]
async fn resumed_append_ignores_matching_lengths_already_passed_on_disk() -> io::Result<()> {
    let (payload, root, proofs) = longer_release();
    let d = Device::new()?;
    let c = &d.client;
    let target = d.pool.join("target");
    let daemon = d.start(true).await?;
    let lease = c
        .reserve("receive", &target, payload.len() as u64, &root)
        .await?;
    let inode = target.metadata()?.ino();
    drop(daemon);
    // Nine bytes reached disk before the progress update. The five-byte
    // seed only appears afterwards, so it was never duplicated on disk.
    fs::OpenOptions::new()
        .write(true)
        .open(&target)?
        .write_all_at(&payload[..9], 0)?;
    fs::write(d.pool.join("seed"), &payload[..5])?;
    let _daemon = d.start(true).await?;
    let seed = c.adopt("tracker", "seed").await?;
    let mut resumed = c
        .reserve("receive", &target, payload.len() as u64, &root)
        .await?;
    assert_eq!(resumed.object_id, lease.object_id);
    assert_ne!(resumed.epoch, lease.epoch);
    assert_eq!(resumed.offset, 0);
    assert_eq!(fs::read(&target)?, &payload[..9]);
    for (block, proof) in payload.chunks(BLOCK).zip(&proofs) {
        resumed = c
            .write("receive", &resumed.epoch, resumed.offset, block, proof)
            .await?;
    }
    let complete = c.finish("receive", &resumed.epoch).await?;
    assert_eq!(complete.inode, inode);
    assert_eq!(fs::read(&target)?, payload);
    assert_eq!(c.inspect("tracker").await?, seed);
    assert_eq!(c.read("tracker", 0, 5).await?, &payload[..5]);
    Ok(())
}

#[tokio::test]
async fn equal_prefix_lengths_with_different_bytes_allow_completion() -> io::Result<()> {
    let (payload, root, proofs) = longer_release();
    let d = Device::new()?;
    let mut first = payload[..17].to_vec();
    first[16] ^= 1;
    let mut later = payload[..2 * BLOCK].to_vec();
    later[0] ^= 1; // the entire second block still matches
    fs::write(d.pool.join("first"), &first)?;
    fs::write(d.pool.join("later"), &later)?;
    let _daemon = d.start(true).await?;
    let c = &d.client;
    c.adopt("first", "first").await?;
    c.adopt("later", "later").await?;
    let mut lease = c
        .reserve("receive", "target", payload.len() as u64, &root)
        .await?;
    for (block, proof) in payload.chunks(BLOCK).zip(&proofs) {
        lease = c
            .write("receive", &lease.epoch, lease.offset, block, proof)
            .await?;
    }
    let complete = c.finish("receive", &lease.epoch).await?;
    assert_eq!(complete.pieces_root, root);
    assert_eq!(fs::read(d.pool.join("target"))?, payload);
    assert_eq!(fs::read(d.pool.join("first"))?, first);
    assert_eq!(fs::read(d.pool.join("later"))?, later);
    Ok(())
}

#[tokio::test]
async fn changed_active_prefix_blocks_the_final_append_before_disk() -> io::Result<()> {
    let d = Device::new()?;
    let bytes = vec![3; BLOCK + 11];
    let size = bytes.len() as u64;
    let root = hex::encode(monarr_metainfo::merkle::compute_single_piece_file_merkle_root(&bytes));
    let _daemon = d.start(true).await?;
    let c = &d.client;
    let writer = c.reserve("job", "target", size, &root).await?;
    let prefix = &bytes[..BLOCK];
    let tail = &bytes[BLOCK..];
    c.write(
        "job",
        &writer.epoch,
        0,
        prefix,
        &[Sha256::digest(tail).into()],
    )
    .await?;
    // A changed prefix and the valid shared tail could form a different
    // existing release. This fault fixture deliberately has no second file.
    let target = d.pool.join("target");
    let inode = target.metadata()?.ino();
    fs::OpenOptions::new()
        .write(true)
        .open(&target)?
        .write_all_at(&[4], 0)?;
    let before = fs::read(&target)?;
    assert_eq!(
        c.write(
            "job",
            &writer.epoch,
            BLOCK as u64,
            tail,
            &[Sha256::digest(prefix).into()]
        )
        .await
        .err()
        .unwrap()
        .kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read(&target)?, before);
    assert_eq!(target.metadata()?.ino(), inode);
    assert!(c.finish("job", &writer.epoch).await.is_err());
    assert_eq!(c.health().await?.objects, 0);
    Ok(())
}

#[tokio::test]
async fn source_appearing_mid_transfer_fences_the_last_append_before_disk() -> io::Result<()> {
    use monarr_metainfo::merkle::compute_single_piece_file_merkle_root;
    for len in [17, BLOCK + 17, BLOCK * 2] {
        let d = Device::new()?;
        let payload: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
        let root = hex::encode(compute_single_piece_file_merkle_root(&payload));
        let _daemon = d.start(true).await?;
        let c = &d.client;
        let lease = c.reserve("receive", "arrival", len as u64, &root).await?;
        let arrival = d.pool.join("arrival");
        let held = arrival.metadata()?.ino();
        let mut tail_proof = Vec::new();
        let at = if len > BLOCK {
            let first_proof = [Sha256::digest(&payload[BLOCK..]).into()];
            c.write("receive", &lease.epoch, 0, &payload[..BLOCK], &first_proof)
                .await?;
            tail_proof.push(Sha256::digest(&payload[..BLOCK]).into());
            BLOCK
        } else {
            0
        };
        // Simulate an operator restoring a previously unavailable original.
        // This is outside the supported ownership model. The observed conflict
        // must still prevent the broker from completing a second copy.
        let source = d.pool.join("restored");
        fs::write(&source, &payload)?;
        for _ in 0..2 {
            assert_eq!(
                c.write(
                    "receive",
                    &lease.epoch,
                    at as u64,
                    &payload[at..],
                    &tail_proof
                )
                .await
                .err()
                .unwrap()
                .kind(),
                ErrorKind::AlreadyExists
            );
            assert_eq!(arrival.metadata()?.ino(), held);
            assert_eq!(fs::read(&arrival)?, &payload[..at]);
            assert_eq!(fs::read(&source)?, payload);
            assert_eq!(fs::read_dir(&d.pool)?.count(), 3); // marker, prefix and restored source
            assert!(c.finish("receive", &lease.epoch).await.is_err());
            assert_eq!(c.health().await?.objects, 0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn reject_external_aliases_and_control_files_in_the_pool() -> io::Result<()> {
    let d = Device::new()?;
    let source = d.pool.join("seed");
    fs::write(&source, b"test")?;
    let exterior = d.temp.path().join("exterior");
    fs::hard_link(&source, &exterior)?;
    d.refuses(&d.pool, "outside-links").await?;
    assert!(!d.pool.join(".monarr-storage-pool").exists());
    assert_eq!(source.metadata()?.nlink(), 2);
    let d = Device::new()?;
    d.refuses(&d.pool, "pool/control").await?;
    assert!(!d.pool.join("control").exists());
    Ok(())
}

#[tokio::test]
async fn interrupted_write_rejects_modified_prefix_without_starting_over() -> io::Result<()> {
    let d = Device::new()?;
    let payload = vec![7u8; BLOCK + 1];
    let digest = monarr_metainfo::merkle::compute_single_piece_file_merkle_root(&payload);
    let tag = hex::encode(digest);
    let size = payload.len() as u64;
    let daemon = d.start(true).await?;
    let c = &d.client;
    let writer = c.reserve("job", "incomplete", size, &tag).await?;
    let proof = [Sha256::digest(&payload[BLOCK..]).into()];
    c.write("job", &writer.epoch, 0, &payload[..BLOCK], &proof)
        .await?;
    drop(daemon);
    let file = d.pool.join("incomplete");
    fs::write(&file, vec![4u8; BLOCK])?;
    let _daemon = d.start(true).await?;
    assert!(c.reserve("job", "incomplete", size, &tag).await.is_err());
    assert!(c.reserve("other", "other", size, &tag).await.is_err());
    assert_eq!(c.health().await?.writers, 0);
    assert_eq!(fs::read(&file)?, vec![4u8; BLOCK]);
    assert!(!d.pool.join("other").exists());
    Ok(())
}
