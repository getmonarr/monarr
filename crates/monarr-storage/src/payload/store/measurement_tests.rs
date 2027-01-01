//! Exercise the actual owner, pool, and descriptor checks on a warm broker.
use super::*;
use std::time::{Duration, SystemTime};

const EPISODES: [&str; 3] = ["episode-a", "episode-b", "episode-c"];

fn dispatch(store: &mut Store, request: Request) -> io::Result<Reply> {
    let envelope = Envelope {
        protocol: PROTOCOL,
        expected_pool: Some(store.pool_id.clone()),
        request,
    };
    let (reply, data) = store.dispatch(envelope, &[])?;
    assert!(data.is_empty());
    Ok(reply)
}

fn inspect(name: &str) -> Request {
    Request::Inspect { owner: name.into() }
}

fn pin(name: &str) -> Request {
    Request::Pin { owner: name.into() }
}

fn object(store: &mut Store, request: Request) -> io::Result<Object> {
    let pinned = matches!(&request, Request::Pin { .. });
    match (pinned, dispatch(store, request)?) {
        (false, Reply::Object(object)) => Ok(object),
        (
            true,
            Reply::Pinned {
                object,
                file: Some(file),
            },
        ) => {
            let meta = file.metadata()?;
            assert_eq!(
                (meta.dev(), meta.ino(), meta.len()),
                (object.device, object.inode, object.size)
            );
            Ok(object)
        }
        _ => panic!("missing verified object or descriptor"),
    }
}

fn episodes(dir: &Path) -> io::Result<(Store, Vec<Object>)> {
    let pool = dir.join("pool");
    let state = dir.join("state");
    fs::DirBuilder::new().mode(0o700).create(&pool)?;
    let uid = pool.metadata()?.uid();
    for (i, name) in EPISODES.iter().enumerate() {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(pool.join(name))?;
        file.write_all_at(&vec![i as u8; BLOCK + i + 1], 0)?;
    }
    let mut store = Store::open(&state, &pool, false, uid)?;
    let mut originals = Vec::new();
    for name in EPISODES {
        originals.push(object(
            &mut store,
            Request::Adopt {
                owner: name.into(),
                path: name.into(),
            },
        )?);
    }
    let id = store.pool_id.clone();
    drop(store);
    let reopened = Store::open(&state, &pool, false, uid)?;
    assert_eq!(reopened.pool_id, id);
    assert_eq!(reopened.measurements, 0);
    Ok((reopened, originals))
}

#[test]
fn pending_link_survives_a_competing_season_and_household_request() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let (original, objects) = episodes(temp.path())?;
    let pool = temp.path().join("pool");
    let state = temp.path().join("state");
    let path = "episode-six";
    let first = &objects[0];
    let second = &objects[1];
    let link = |owner: &str, source: &Object, target: &str| Request::Bind {
        owner: owner.into(),
        object_id: source.object_id.clone(),
        expected_sha256: Some(source.sha256.clone()),
        link: Some(target.into()),
    };
    // Process loss after the intent commit, immediately before linkat.
    let owner = original.tag(3, b"household");
    let locator = original.tag(2, path.as_bytes());
    Store::put_binding(&original.conn, &owner, &first.object_id, &locator, true)?;
    // Before parent tracking was introduced a second interrupted import
    // could already exist. Neither should permanently lock out the other.
    Store::put_binding(
        &original.conn,
        &original.tag(3, b"older"),
        &objects[2].object_id,
        &original.tag(2, b"another-episode"),
        true,
    )?;
    drop(original);
    let mut store = Store::open(&state, &pool, true, pool.metadata()?.uid())?;
    assert!(dispatch(&mut store, inspect("household"))
        .is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
    for target in [
        path,
        "episode-six/season",
        "Episode-Six",
        "EPISODE-six/child",
    ] {
        assert!(dispatch(&mut store, link("season", second, target)).is_err());
        assert!(!pool.join(path).exists());
    }
    let reserve = Request::Reserve {
        owner: "fresh".into(),
        path: "episode-six/fresh".into(),
        size: 9,
        pieces_root: hex::encode(Sha256::digest(b"unrelated")),
    };
    assert!(dispatch(&mut store, reserve).is_err());
    assert!(!pool.join(path).exists());
    assert_eq!(store.health()?.writers, 0);
    assert_eq!(object(&mut store, pin(EPISODES[0]))?, *first);
    assert_eq!(object(&mut store, pin(EPISODES[1]))?, *second);
    let recovered = object(&mut store, link("household", first, path))?;
    assert_eq!(recovered.inode, first.inode);
    assert_eq!(recovered.bindings, 2);
    assert!(dispatch(&mut store, link("other", second, "new")).is_err());
    assert!(!pool.join("new").exists());
    let older = object(&mut store, link("older", &objects[2], "another-episode"))?;
    assert_eq!(older.inode, objects[2].inode);
    let shared = object(&mut store, link("season", first, path))?;
    assert_eq!(shared.inode, first.inode);
    assert_eq!(shared.bindings, 3);
    assert_eq!(pool.join(path).metadata()?.nlink(), 2);
    assert_eq!(object(&mut store, pin("household"))?, shared);
    assert_eq!(object(&mut store, pin(EPISODES[1]))?, *second);
    Ok(())
}

#[test]
fn unresolved_names_hold_only_their_directory_across_restart() -> io::Result<()> {
    for writing in [false, true] {
        let temp = tempfile::tempdir()?;
        let (mut store, objects) = episodes(temp.path())?;
        let pool = temp.path().join("pool");
        let state = temp.path().join("state");
        let path = "Season/Épisode";
        let dest = store.prepare_destination(Path::new(path))?;
        let parent = dest.parent_inode()?;
        let owner = store.tag(3, b"original");
        let locator = store.tag(2, path.as_bytes());
        let root = Sha256::digest(b"new episode");
        let link = |slot: &str, source: &Object, target: &str| Request::Bind {
            owner: slot.into(),
            object_id: source.object_id.clone(),
            expected_sha256: Some(source.sha256.clone()),
            link: Some(target.into()),
        };
        if writing {
            // Simulate the durable claim immediately before O_EXCL.
            let tag = store.content_key(11, &root.into());
            let tx = store.conn.transaction().map_err(db)?;
            tx.execute(
                "INSERT INTO claims(owner,id,size,tag,locator,chain)
                 VALUES(?1,?2,11,?3,?4,zeroblob(32))",
                params![owner, random_id(), tag, locator],
            )
            .map_err(db)?;
            Store::remember_parent(&tx, &owner, &locator, parent)?;
            tx.commit().map_err(db)?;
        } else {
            store.begin_link(&owner, &objects[0].object_id, &locator, parent)?;
        }
        drop(dest);
        drop(store);
        let mut store = Store::open(&state, &pool, true, pool.metadata()?.uid())?;
        assert!(store
            .guard_creation(pool.metadata()?.ino(), Some((&owner, &locator)))
            .is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
        // Never treat a corrupt directory index as proof that a target is free.
        store
            .conn
            .execute("UPDATE pending_parents SET parent='invalid'", [])
            .map_err(db)?;
        assert!(
            dispatch(&mut store, link("other", &objects[1], "Outside/next"))
                .is_err_and(|e| e.kind() == ErrorKind::WouldBlock)
        );
        assert!(!pool.join("Outside").exists());
        Store::remember_parent(&store.conn, &owner, &locator, parent)?;
        // No extra name even when the absent leaf would be a directory.
        for alias in [
            "Season/ÉPISODE",
            "Season/E\u{301}pisode",
            "Season/épisode/other",
        ] {
            assert!(dispatch(&mut store, link("other", &objects[1], alias))
                .is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
            assert!(dispatch(
                &mut store,
                Request::Reserve {
                    owner: "incoming".into(),
                    path: alias.into(),
                    size: 5,
                    pieces_root: hex::encode(Sha256::digest(b"other")),
                }
            )
            .is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
        }
        assert_eq!(fs::read_dir(pool.join("Season"))?.count(), 0);
        assert_eq!(object(&mut store, pin(EPISODES[0]))?, objects[0]);
        let outside = object(&mut store, link("other", &objects[1], "Outside/next"))?;
        assert_eq!(outside.inode, objects[1].inode);
        if writing {
            dispatch(
                &mut store,
                Request::Reserve {
                    owner: "original".into(),
                    path: path.into(),
                    size: 11,
                    pieces_root: hex::encode(root),
                },
            )?;
            assert_eq!(pool.join(path).metadata()?.len(), 0);
        } else {
            let recovered = object(&mut store, link("original", &objects[0], path))?;
            assert_eq!(recovered.inode, objects[0].inode);
        }
        let next = object(&mut store, link("next", &objects[2], "Season/next"))?;
        assert_eq!(next.inode, objects[2].inode);
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM pending_parents", [], |r| r.get(0))
            .map_err(db)?;
        assert_eq!(count, 0);
    }
    Ok(())
}

#[test]
fn alternating_episodes_measure_once_and_keep_owner_and_pool_checks() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut store, expected) = episodes(temp.path())?;
    let [a, b, c] = EPISODES;
    for (request, i, count) in [
        (inspect(a), 0, 1),
        (pin(b), 1, 2),
        (pin(a), 0, 2),
        (inspect(c), 2, 3),
        (inspect(a), 0, 3),
        (inspect(b), 1, 3),
        (pin(c), 2, 3),
    ] {
        assert_eq!(object(&mut store, request)?, expected[i]);
        assert_eq!(store.measurements, count);
    }
    for i in [0, 1, 0, 2, 1, 2, 0] {
        assert_eq!(object(&mut store, pin(EPISODES[i]))?, expected[i]);
        assert_eq!(store.measurements, 3);
    }

    let name = a;
    let mut wrong = store.pool_id.clone();
    wrong.replace_range(..1, if wrong.starts_with('0') { "1" } else { "0" });
    for request in [pin(name), inspect(name)] {
        let envelope = Envelope {
            protocol: PROTOCOL,
            expected_pool: Some(wrong.clone()),
            request,
        };
        assert!(store
            .dispatch(envelope, &[])
            .is_err_and(|e| e.kind() == ErrorKind::PermissionDenied));
    }
    let detached = object(&mut store, Request::Detach { owner: name.into() })?;
    assert_eq!(detached.bindings, 0);
    for request in [pin(name), inspect(name)] {
        assert!(dispatch(&mut store, request).is_err_and(|e| e.kind() == ErrorKind::NotFound));
    }
    let rebound = object(
        &mut store,
        Request::Bind {
            owner: name.into(),
            object_id: expected[0].object_id.clone(),
            expected_sha256: Some(expected[0].sha256.clone()),
            link: None,
        },
    )?;
    assert_eq!(rebound, expected[0]);
    assert_eq!(object(&mut store, pin(name))?, expected[0]);
    Ok(())
}

#[test]
fn warm_measurements_reject_same_size_damage_and_replaced_inode() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut store, expected) = episodes(temp.path())?;
    for (i, name) in EPISODES.iter().enumerate() {
        assert_eq!(object(&mut store, pin(name))?, expected[i]);
    }
    assert_eq!(store.measurements, 3);
    let pool = temp.path().join("pool");
    let file = OpenOptions::new()
        .write(true)
        .open(pool.join(EPISODES[0]))?;
    let before = file.metadata()?;
    file.write_all_at(&[99], 0)?;
    // Force a distinct modification time even on coarse timestamp filesystems.
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800))?;
    let after = file.metadata()?;
    assert_eq!((before.ino(), before.len()), (after.ino(), after.len()));
    assert_ne!(before.modified()?, after.modified()?);
    drop(file);
    for request in [inspect(EPISODES[0]), pin(EPISODES[0])] {
        assert!(dispatch(&mut store, request).is_err_and(|e| e.kind() == ErrorKind::InvalidData));
    }
    assert_eq!(store.measurements, 4);

    // Create an empty, distinct inode and retire the original before
    // generating identical synthetic bytes. No second payload is staged.
    let empty = temp.path().join("empty");
    let replacement = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&empty)?;
    assert_ne!(replacement.metadata()?.ino(), expected[1].inode);
    fs::rename(&empty, pool.join(EPISODES[1]))?;
    replacement.write_all_at(&[1; BLOCK + 2], 0)?;
    drop(replacement);
    for request in [pin(EPISODES[1]), inspect(EPISODES[1])] {
        assert!(dispatch(&mut store, request).is_err_and(|e| e.kind() == ErrorKind::InvalidData));
    }
    assert_eq!(object(&mut store, inspect(EPISODES[2]))?, expected[2]);
    assert_eq!(store.measurements, 4);
    Ok(())
}
