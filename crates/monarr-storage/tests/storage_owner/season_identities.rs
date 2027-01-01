//! A later file in a season is known before it has a writer or a destination.
use super::*;
use monarr_metainfo::merkle::{
    compute_merkle_root_from_hashes, compute_single_piece_file_merkle_root,
};
use rusqlite::{Connection, OpenFlags};

#[tokio::test]
async fn later_episode_is_protected_across_restart_without_reserving_it() -> io::Result<()> {
    shared_prefix(Registration::Season).await
}

#[tokio::test]
async fn refused_direct_reservation_protects_the_episode_across_restart() -> io::Result<()> {
    shared_prefix(Registration::Direct).await
}

#[tokio::test]
async fn lost_episode_row_holds_both_longer_writers_after_restart() -> io::Result<()> {
    shared_prefix(Registration::LostEpisode).await
}

#[tokio::test]
async fn adopted_episode_guards_two_longer_writers_after_offline_damage() -> io::Result<()> {
    shared_prefix(Registration::DamagedObject).await
}

#[derive(PartialEq)]
enum Registration {
    Season,
    Direct,
    LostEpisode,
    DamagedObject,
}

async fn shared_prefix(kind: Registration) -> io::Result<()> {
    let d = Device::new()?;
    let c = &d.client;
    let daemon = d.start(true).await?;
    let (a, root_a, proof_a) = longer_release();
    let episode = &a[..2 * BLOCK];
    let length = episode.len() as u64;
    let root = hex::encode(compute_single_piece_file_merkle_root(episode));
    let digest = hex::encode(Sha256::digest(episode));
    let b = [episode, b"different ending"].concat();
    let root_b = hex::encode(compute_single_piece_file_merkle_root(&b));
    let mut proof_b = proof_a;
    let last = Sha256::digest(&b[episode.len()..]).into();
    let right = compute_merkle_root_from_hashes(&[last, [0; 32]]);
    proof_b[0][1] = right;
    proof_b[1][1] = right;

    let marker = d.pool.join(".monarr-storage-pool");
    let damaged = kind == Registration::DamagedObject;
    let daemon = if damaged {
        // Only the object table holds this identity. Simulate offline
        // corruption in place while an unrelated cross-seed stays intact.
        let old = d.pool.join("existing");
        fs::write(&old, episode)?;
        c.adopt("existing", "existing").await?;
        fs::write(d.pool.join("unrelated"), b"intact")?;
        let sibling = c.adopt("tracker.a", "unrelated").await?;
        c.bind_content(
            "tracker.b",
            sibling.size,
            &sibling.pieces_root,
            &sibling.sha256,
        )
        .await?;
        let generation = fs::read(&marker)?;
        c.protect_files(&[(length, root.clone())]).await?;
        assert_eq!(fs::read(&marker)?, generation);
        drop(daemon);
        fs::OpenOptions::new()
            .write(true)
            .open(&old)?
            .write_all_at(&[episode[0] ^ 1], 0)?;
        d.start(true).await?
    } else {
        daemon
    };
    if !damaged && kind != Registration::Direct {
        // A season can repeat an episode, including on an entire request replay.
        let plan = [
            (a.len() as u64, root_a.clone()),
            (length, root.clone()),
            (length, root.clone()),
        ];
        c.protect_files(&plan).await?;
        let generation = fs::read(&marker)?;
        c.protect_files(&plan).await?;
        assert_eq!(fs::read(&marker)?, generation);
        let health = c.health().await?;
        assert_eq!((health.objects, health.bindings, health.writers), (0, 0, 0));
        assert_eq!(fs::read_dir(&d.pool)?.count(), 1);
        assert_eq!(
            c.lookup_content(length, &root, &digest)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }
    // A pauses exactly at E. B is an unrelated transfer with the same header.
    let first = c.reserve("a", "a", a.len() as u64, &root_a).await?;
    let second = c.reserve("b", "b", b.len() as u64, &root_b).await?;
    for (i, block) in episode.chunks(BLOCK).enumerate() {
        c.write("a", &first.epoch, (i * BLOCK) as u64, block, &proof_a[i])
            .await?;
    }
    c.pause("a", &first.epoch).await?;
    c.write("b", &second.epoch, 0, &b[..BLOCK], &proof_b[0])
        .await?;
    let path_a = d.pool.join("a");
    let path_b = d.pool.join("b");
    let inode_a = path_a.metadata()?.ino();
    let before = path_b.metadata()?;
    if kind == Registration::Direct {
        // The first request for E collides with A. Recording this identity
        // must not allocate E, fence B or disturb A's existing bytes.
        let prior = fs::read(&marker)?;
        let mut protected = None;
        for _ in 0..2 {
            let refused = c.reserve("e", "e", length, &root).await;
            assert_eq!(
                refused.err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            let current = fs::read(&marker)?;
            assert_ne!(current, prior);
            assert_eq!(&current, protected.get_or_insert(current.clone()));
            assert!(!d.pool.join("e").exists());
            assert_eq!(c.health().await?.writers, 1);
            assert_eq!(fs::read(&path_a)?, episode);
        }
    }
    drop(daemon);
    if kind == Registration::LostEpisode {
        // Losing just E leaves a valid SQLite database, the longer file's
        // registration, every claim and the correct generation in the marker.
        // Without E, B could reproduce that entire file on its next append.
        let current = fs::read(&marker)?;
        assert_eq!(
            journal(&d)?
                .execute("DELETE FROM protected_files WHERE size=?1", [length])
                .map_err(io::Error::other)?,
            1
        );
        let _daemon = d.start(true).await?;
        let health = c.health().await?;
        assert!(!health.allow_writes);
        assert_eq!(health.write_hold.as_deref(), Some("protection_integrity"));
        for (owner, bytes, digest) in [("a", &a, &root_a), ("b", &b, &root_b)] {
            let denied = c.reserve(owner, owner, bytes.len() as u64, digest).await;
            assert_eq!(denied.err().map(|e| e.kind()), Some(ErrorKind::WouldBlock));
        }
        assert_eq!(fs::read(&marker)?, current);
        assert_eq!(fs::read(&path_a)?, episode);
        assert_eq!(fs::read(&path_b)?, &episode[..BLOCK]);
        return Ok(());
    }
    let _daemon = d.start(true).await?;
    let resumed = c.reserve("b", "b", b.len() as u64, &root_b).await?;
    assert_ne!(resumed.epoch, second.epoch);
    assert_eq!(resumed.offset, BLOCK as u64);
    let block = &episode[BLOCK..];
    for _ in 0..2 {
        let result = c
            .write("b", &resumed.epoch, resumed.offset, block, &proof_b[1])
            .await;
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(ErrorKind::AlreadyExists)
        );
        let after = path_b.metadata()?;
        assert_eq!(
            (after.ino(), after.modified()?),
            (before.ino(), before.modified()?)
        );
        assert_eq!(fs::read(&path_b)?, &episode[..BLOCK]);
        assert_eq!(fs::read(&path_a)?, episode);
    }
    let direct = c.reserve("e", "e", length, &root).await;
    assert_eq!(
        direct.err().map(|e| e.kind()),
        Some(ErrorKind::AlreadyExists)
    );
    assert!(!d.pool.join("e").exists());
    assert_eq!(fs::read_dir(&d.pool)?.count(), if damaged { 5 } else { 3 });

    // Once A advances past E, B can safely make progress again.
    let first = c.reserve("a", "a", a.len() as u64, &root_a).await?;
    c.write("a", &first.epoch, length, &a[episode.len()..], &proof_a[2])
        .await?;
    assert_eq!(c.finish("a", &first.epoch).await?.inode, inode_a);
    c.write("b", &resumed.epoch, resumed.offset, block, &proof_b[1])
        .await?;
    c.write(
        "b",
        &resumed.epoch,
        length,
        &b[episode.len()..],
        &proof_b[2],
    )
    .await?;
    assert_eq!(c.finish("b", &resumed.epoch).await?.inode, before.ino());
    if damaged {
        assert!(c.pin("existing").await.is_err());
        let inode = d.pool.join("unrelated").metadata()?.ino();
        for owner in ["tracker.a", "tracker.b"] {
            assert_eq!(c.pin(owner).await?.metadata()?.ino(), inode);
            assert_eq!(c.read(owner, 0, 6).await?, b"intact");
        }
        assert_eq!(fs::read_dir(&d.pool)?.count(), 5);
        assert_eq!(c.health().await?.writers, 0);
        return Ok(());
    }
    let e = c.reserve("e", "e", length, &root).await?;
    for (i, chunk) in episode.chunks(BLOCK).enumerate() {
        c.write("e", &e.epoch, (i * BLOCK) as u64, chunk, &proof_a[i][..1])
            .await?;
    }
    let complete = c.finish("e", &e.epoch).await?;
    assert_eq!(complete.sha256, digest);
    let shared = c.bind_content("tracker", length, &root, &digest).await?;
    assert_eq!(c.pin("e").await?.metadata()?.ino(), shared.inode);
    assert_eq!(c.pin("tracker").await?.metadata()?.ino(), shared.inode);
    assert_eq!(fs::read_dir(&d.pool)?.count(), 4);
    let health = c.health().await?;
    assert_eq!((health.objects, health.bindings, health.writers), (3, 4, 0));
    Ok(())
}

// Inspect only the stopped broker's journal. Include its committed WAL.
fn journal(d: &Device) -> io::Result<Connection> {
    Connection::open_with_flags(
        d.temp.path().join("state/payload.db").canonicalize()?,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(io::Error::other)
}

fn check_journal(d: &Device, version: u32, expected: &[(u64, String)]) -> io::Result<()> {
    let db = journal(d)?;
    let actual: u32 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(io::Error::other)?;
    assert_eq!(actual, version);
    let claims: u64 = db
        .query_row("SELECT COUNT(*) FROM claims", [], |r| r.get(0))
        .map_err(io::Error::other)?;
    assert_eq!(claims, 0);
    let mut stmt = db
        .prepare("SELECT size,tag FROM protected_files")
        .map_err(io::Error::other)?;
    let records = stmt
        .query_map([], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)))
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    assert_eq!(records.len(), expected.len());
    for (length, tag) in records {
        assert!(expected.iter().any(|(size, _)| *size == length));
        assert!(!expected.iter().any(|(_, raw)| *raw == tag));
    }
    Ok(())
}

#[tokio::test]
async fn changed_protections_keep_both_seed_readers_but_never_accept_resealing() -> io::Result<()> {
    for damage in [
        "DELETE FROM protected_files WHERE size=4",
        "UPDATE protected_files SET tag=lower(hex(zeroblob(32))) WHERE size=4",
        "UPDATE protected_files SET size=12 WHERE size=4",
        "INSERT INTO protected_files VALUES(9,lower(hex(zeroblob(32))))",
        "DROP TABLE protected_files",
        "UPDATE pool SET protection_seal=zeroblob(32)",
        "ALTER TABLE pool DROP COLUMN protection_seal",
        "PRAGMA user_version=3",
        "PRAGMA user_version=2",
    ] {
        let d = Device::new()?;
        let c = &d.client;
        let seed = b"healthy incumbent";
        fs::write(d.pool.join("seed"), seed)?;
        let daemon = d.start(true).await?;
        let source = c.adopt("tracker.a", "seed").await?;
        c.bind("tracker.b", &source.object_id).await?;
        let plan = [
            (4, hex::encode(Sha256::digest(b"next"))),
            (5, hex::encode(Sha256::digest(b"later"))),
        ];
        c.protect_files(&plan).await?;
        let pool = c.health().await?.pool_id;
        let marker = d.pool.join(".monarr-storage-pool");
        let current = fs::read(&marker)?;
        drop(daemon);

        journal(&d)?
            .execute_batch(damage)
            .map_err(io::Error::other)?;
        let _daemon = d.start(true).await?;
        let health = c.health().await?;
        assert!(!health.allow_writes, "{damage}");
        assert_eq!(
            health.write_hold.as_deref(),
            Some("protection_integrity"),
            "{damage}"
        );
        assert!(c.seal_v3(&pool).await.is_err(), "{damage}");
        assert!(c.protect_files(&plan).await.is_err(), "{damage}");
        assert!(c.detach("tracker.a").await.is_err(), "{damage}");
        assert!(
            c.reserve("next", "next", 4, &plan[0].1).await.is_err(),
            "{damage}"
        );
        for owner in ["tracker.a", "tracker.b"] {
            assert_eq!(c.pin(owner).await?.metadata()?.ino(), source.inode);
            assert_eq!(c.read(owner, 0, seed.len() as u32).await?, seed);
        }
        assert_eq!(fs::read(&marker)?, current);
        assert_eq!(fs::read_dir(&d.pool)?.count(), 2);
    }
    Ok(())
}

#[tokio::test]
async fn audited_v3_upgrade_is_explicit_pool_specific_and_cannot_run_twice() -> io::Result<()> {
    let d = Device::new()?;
    let c = &d.client;
    let seed = b"existing seed";
    fs::write(d.pool.join("seed"), seed)?;
    let daemon = d.start(true).await?;
    let pool = c.health().await?.pool_id;
    let file = c.adopt("seed", "seed").await?;
    let marker = d.pool.join(".monarr-storage-pool");
    let previous = fs::read(&marker)?;
    assert!(c.seal_v3(&pool).await.is_err());
    // Fully reusable v2 requests stay on the original generation.
    c.protect_files(&[(file.size, file.pieces_root)]).await?;
    assert_eq!(fs::read(&marker)?, previous);
    let root = hex::encode(Sha256::digest(b"next"));
    let w = c.reserve("pending", "pending", 4, &root).await?;
    let inode = d.pool.join("pending").metadata()?.ino();
    drop(daemon);
    // Reproduce a v3 journal with one registered identity and an existing
    // allocation, without ever editing a v4 seal.
    journal(&d)?
        .execute_batch(
            "INSERT INTO protected_files SELECT size,tag FROM claims;
         PRAGMA user_version=3;",
        )
        .map_err(io::Error::other)?;
    let legacy = fs::read(&marker)?;
    let daemon = d.start(false).await?;
    assert!(c.seal_v3(&pool).await.is_err());
    assert_eq!(c.read("seed", 0, seed.len() as u32).await?, seed);
    drop(daemon);
    let daemon = d.start(true).await?;
    let health = c.health().await?;
    assert_eq!(health.write_hold.as_deref(), Some("legacy_protections"));
    assert!(!health.allow_writes);
    assert!(c.protect_files(&[(4, root.clone())]).await.is_err());
    assert!(c.reserve("pending", "pending", 4, &root).await.is_err());
    assert!(Client::new(&d.socket)
        .seal_v3(&"0".repeat(32))
        .await
        .is_err());
    assert_eq!(fs::read(&marker)?, legacy);
    let reader = c.pin("seed").await?;
    let result = Command::new(env!("CARGO_BIN_EXE_monarr-storaged"))
        .arg("--socket")
        .arg(&d.socket)
        .arg("seal-v3")
        .arg(&pool)
        .output()?;
    assert!(result.status.success(), "{:?}", result.stderr);
    let health: monarr_storage::payload::Health = serde_json::from_slice(&result.stdout)?;
    assert_eq!(health.pool_id, pool);
    assert!(health.allow_writes && health.write_hold.is_none());
    let sealed = fs::read(&marker)?;
    assert_ne!(legacy, sealed);
    assert!(c.seal_v3(&pool).await.is_err());
    assert_eq!(reader.metadata()?.ino(), file.inode);
    assert_eq!(fs::read(&marker)?, sealed);
    drop(daemon);
    let _daemon = d.start(true).await?;
    assert!(c.seal_v3(&pool).await.is_err());
    c.protect_files(&[(4, root.clone())]).await?;
    let resumed = c.reserve("pending", "pending", 4, &root).await?;
    assert_ne!(w.epoch, resumed.epoch);
    assert_eq!(d.pool.join("pending").metadata()?.ino(), inode);
    assert_eq!(
        c.pin("seed").await?.metadata()?.ino(),
        reader.metadata()?.ino()
    );
    assert_eq!(fs::read(&marker)?, sealed);
    Ok(())
}

#[tokio::test]
async fn seal_for_an_old_generation_cannot_authorize_the_same_registered_set() -> io::Result<()> {
    let d = Device::new()?;
    let c = &d.client;
    let daemon = d.start(true).await?;
    let root = hex::encode(Sha256::digest(b"next"));
    c.protect_files(&[(4, root.clone())]).await?;
    drop(daemon);
    let old: Vec<u8> = journal(&d)?
        .query_row("SELECT protection_seal FROM pool", [], |r| r.get(0))
        .map_err(io::Error::other)?;
    let daemon = d.start(true).await?;
    c.reserve("next", "next", 4, &root).await?;
    drop(daemon);
    journal(&d)?
        .execute("UPDATE pool SET protection_seal=?1", [old])
        .map_err(io::Error::other)?;
    let _daemon = d.start(true).await?;
    let health = c.health().await?;
    assert_eq!(health.write_hold.as_deref(), Some("protection_integrity"));
    assert!(c.reserve("next", "next", 4, &root).await.is_err());
    assert_eq!(d.pool.join("next").metadata()?.len(), 0);
    Ok(())
}

#[tokio::test]
async fn failed_generation_update_rolls_back_registration_and_seal_together() -> io::Result<()> {
    let d = Device::new()?;
    let c = &d.client;
    let marker = d.pool.join(".monarr-storage-pool");
    let first = [(4, hex::encode(Sha256::digest(b"next")))];
    let other = [(5, hex::encode(Sha256::digest(b"later")))];
    let daemon = d.start(true).await?;
    c.protect_files(&first).await?;
    let previous = fs::read(&marker)?;
    drop(daemon);
    // Abort after the seal update but before committing the generation.
    journal(&d)?
        .execute_batch(
            "CREATE TRIGGER reject_generation BEFORE UPDATE OF generation ON pool
         BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .map_err(io::Error::other)?;
    let daemon = d.start(true).await?;
    assert!(c.protect_files(&other).await.is_err());
    assert!(c.reserve("other", "other", 5, &other[0].1).await.is_err());
    assert!(!d.pool.join("other").exists());
    drop(daemon);
    check_journal(&d, 4, &first)?;
    assert_eq!(fs::read(&marker)?, previous);
    journal(&d)?
        .execute_batch("DROP TRIGGER reject_generation")
        .map_err(io::Error::other)?;
    let _daemon = d.start(true).await?;
    assert!(c.health().await?.allow_writes);
    c.protect_files(&first).await?;
    assert_eq!(fs::read(&marker)?, previous);
    c.protect_files(&other).await?;
    assert_ne!(fs::read(&marker)?, previous);
    Ok(())
}

#[tokio::test]
async fn protection_is_atomic_bounded_and_requires_writable_storage() -> io::Result<()> {
    let d = Device::new()?;
    let c = &d.client;
    let daemon = d.start(false).await?;
    let marker = d.pool.join(".monarr-storage-pool");
    let original = fs::read(&marker)?;
    let batch: Vec<_> = (0u8..100)
        .map(|i| (16, hex::encode(Sha256::digest([i; 16]))))
        .collect();
    let denied = c.protect_files(&batch[..1]).await;
    assert_eq!(denied.unwrap_err().kind(), ErrorKind::PermissionDenied);
    drop(daemon);
    check_journal(&d, 2, &[])?;

    let daemon = d.start(true).await?;
    assert!(c.protect_files(&[]).await.is_err());
    assert!(c.protect_files(&vec![batch[0].clone(); 101]).await.is_err());
    for invalid in [
        (0, "aa".repeat(32)),
        ((2u64 << 40) + 1, "aa".repeat(32)), // one byte over the file limit
        (4, "a".repeat(63)),
        (4, "xy".repeat(32)),
    ] {
        assert!(c.protect_files(&[batch[0].clone(), invalid]).await.is_err());
    }
    assert_eq!(fs::read(&marker)?, original);
    drop(daemon);
    check_journal(&d, 2, &[])?;

    let daemon = d.start(true).await?;
    c.protect_files(&batch).await?;
    let next = fs::read(&marker)?;
    assert_ne!(next, original);
    drop(daemon);
    check_journal(&d, 4, &batch)?;
    let _daemon = d.start(true).await?;
    c.protect_files(&batch).await?;
    c.protect_files(&batch[..1]).await?;
    assert_eq!(fs::read(&marker)?, next);
    assert_eq!(fs::read_dir(&d.pool)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn losing_only_season_registrations_holds_writes_but_preserves_seed_reads() -> io::Result<()>
{
    let d = Device::new()?;
    let c = &d.client;
    let seed = b"live cross-seed";
    fs::write(d.pool.join("seed"), seed)?;
    let daemon = d.start(true).await?;
    let source = c.adopt("tracker.a", "seed").await?;
    c.bind("tracker.b", &source.object_id).await?;
    drop(daemon);
    let state = d.temp.path().join("state");
    let old = d.temp.path().join("old");
    fs::DirBuilder::new().mode(0o700).create(&old)?;
    let backup = old.canonicalize()?.join("payload.db");
    journal(&d)?
        .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .map_err(io::Error::other)?;
    fs::set_permissions(backup, fs::Permissions::from_mode(0o600))?;
    fs::copy(state.join("lookup.key"), old.join("lookup.key"))?;
    let daemon = d.start(true).await?;
    let plan = [(4, hex::encode(Sha256::digest(b"next")))];
    c.protect_files(&plan).await?;
    let marker = d.pool.join(".monarr-storage-pool");
    let current = fs::read(&marker)?;
    drop(daemon);

    // No writer was created between the two journal generations.
    let newer = d.temp.path().join("newer");
    fs::rename(&state, &newer)?;
    fs::rename(&old, &state)?;
    let daemon = d.start(true).await?;
    let health = c.health().await?;
    assert!(!health.allow_writes);
    assert_eq!(
        health.write_hold.as_deref(),
        Some("journal_marker_mismatch")
    );
    assert_eq!(
        c.protect_files(&plan).await.unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    let denied = c.reserve("new", "new", 4, &plan[0].1).await;
    assert_eq!(denied.err().map(|e| e.kind()), Some(ErrorKind::WouldBlock));
    assert!(!d.pool.join("new").exists());
    for owner in ["tracker.a", "tracker.b"] {
        assert_eq!(c.pin(owner).await?.metadata()?.ino(), source.inode);
        assert_eq!(c.read(owner, 0, seed.len() as u32).await?, seed);
    }
    assert_eq!(fs::read(&marker)?, current);
    drop(daemon);
    fs::rename(&state, &old)?;
    fs::rename(&newer, &state)?;
    let _daemon = d.start(true).await?;
    assert!(c.health().await?.allow_writes);
    c.protect_files(&plan).await?;
    assert_eq!(fs::read(&marker)?, current);
    Ok(())
}
