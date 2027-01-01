//! Two different downloads can both pass through a complete third file.
use super::*;
use monarr_metainfo::merkle::compute_single_piece_file_merkle_root;

enum LastSeed {
    Different,
    Matching,
    ChangedInPlace,
}

#[tokio::test]
async fn interrupted_append_distinguishes_many_complete_seeds_with_matching_tails() -> io::Result<()>
{
    many_complete_seeds(LastSeed::Different).await
}

#[tokio::test]
async fn interrupted_append_stops_at_a_late_matching_seed_before_writing() -> io::Result<()> {
    many_complete_seeds(LastSeed::Matching).await
}

#[tokio::test]
async fn actual_matching_seed_blocks_append_despite_a_different_recorded_tag() -> io::Result<()> {
    many_complete_seeds(LastSeed::ChangedInPlace).await
}

async fn many_complete_seeds(last: LastSeed) -> io::Result<()> {
    let (data, root, proofs) = longer_release();
    let at = 2 * BLOCK;
    let visible = at + 9;
    let end = data.len() - 1;
    let d = Device::new()?;
    let c = &d.client;
    let daemon = d.start(true).await?;
    // All 27 shorter seeds match every byte of the proposed append up
    // to their respective ends. Eliminate them in different parts of the
    // existing prefix, including its nine-byte interior and crash tail.
    let mut seeds = Vec::new();
    for length in visible + 1..=end {
        let name = format!("seed-{length}");
        let mut bytes = data[..length].to_vec();
        if length != end || !matches!(last, LastSeed::Matching) {
            let index = [0, BLOCK + 4, visible - 1][length % 3];
            // Keep the seeds distinct even at all earlier cut points.
            bytes[index] ^= (length - visible) as u8;
        }
        fs::write(d.pool.join(&name), &bytes)?;
        let object = c.adopt(&name, &name).await?;
        seeds.push((name, object, bytes));
    }
    let (owner, seed, _) = &seeds[0];
    c.bind_if("tracker.b", &seed.object_id, &seed.sha256)
        .await?;
    let pins = [c.pin(owner).await?, c.pin("tracker.b").await?];
    let target = d.pool.join("target");
    let size = data.len() as u64;
    let writer = c.reserve("receive", &target, size, &root).await?;
    let inode = target.metadata()?.ino();
    for (i, block) in data[..at].chunks(BLOCK).enumerate() {
        c.write(
            "receive",
            &writer.epoch,
            (i * BLOCK) as u64,
            block,
            &proofs[i],
        )
        .await?;
    }
    drop(daemon);
    fs::OpenOptions::new()
        .write(true)
        .open(&target)?
        .write_all_at(&data[at..visible], at as u64)?;
    if matches!(last, LastSeed::ChangedInPlace) {
        // A same-length change on the original inode invalidates the
        // recorded identity while the broker is stopped.
        let (name, object, bytes) = seeds.last_mut().unwrap();
        assert_ne!(
            object.pieces_root,
            hex::encode(compute_single_piece_file_merkle_root(&data[..end]))
        );
        let index = bytes.iter().zip(&data).position(|(a, b)| a != b).unwrap();
        bytes[index] = data[index];
        fs::OpenOptions::new()
            .write(true)
            .open(d.pool.join(name.as_str()))?
            .write_all_at(&bytes[index..=index], index as u64)?;
    }
    let _restarted = d.start(true).await?;
    let retry = c.reserve("receive", &target, size, &root).await?;
    assert_eq!(retry.object_id, writer.object_id);
    assert_eq!(retry.offset, at as u64);
    let before = target.metadata()?.modified()?;
    for _ in 0..2 {
        let result = c
            .write(
                "receive",
                &retry.epoch,
                retry.offset,
                &data[at..],
                &proofs[2],
            )
            .await;
        if matches!(last, LastSeed::Different) {
            assert_eq!(result?.offset, size);
            assert_eq!(fs::read(&target)?, data);
        } else {
            assert_eq!(
                result.err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            assert_eq!(target.metadata()?.modified()?, before);
            assert_eq!(fs::read(&target)?, data[..visible]);
        }
        assert_eq!(target.metadata()?.ino(), inode);
        assert_eq!(fs::read_dir(&d.pool)?.count(), seeds.len() + 2);
    }
    if matches!(last, LastSeed::Different) {
        assert_eq!(c.finish("receive", &retry.epoch).await?.inode, inode);
    } else {
        c.pause("receive", &retry.epoch).await?;
    }
    for (name, object, bytes) in &seeds {
        let path = d.pool.join(name);
        assert_eq!(path.metadata()?.ino(), object.inode);
        assert_eq!(fs::read(path)?, *bytes);
    }
    let (_, seed, expected) = &seeds[0];
    for pin in pins {
        assert_eq!(pin.metadata()?.ino(), seed.inode);
        let mut got = vec![0; expected.len()];
        pin.read_exact_at(&mut got, 0)?;
        assert_eq!(got, *expected);
    }
    Ok(())
}

#[tokio::test]
async fn paused_and_interrupted_longer_downloads_protect_a_known_short_release() -> io::Result<()> {
    for cut in [BLOCK, 17] {
        exercise(cut, true).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_header_with_a_different_short_release_is_allowed() -> io::Result<()> {
    exercise(BLOCK, false).await
}

async fn exercise(cut: usize, matching: bool) -> io::Result<()> {
    let (a, root_a, proofs) = longer_release();
    let header = &a[..BLOCK];
    let b = [header, b"other"].concat();
    let root_b = hex::encode(compute_single_piece_file_merkle_root(&b));
    let proof_b = [Sha256::digest(&b[BLOCK..]).into()];
    let mut short = a[..cut].to_vec();
    if !matching {
        short[0] ^= 1;
    }
    let short_root = hex::encode(Sha256::digest(&short));
    let d = Device::new()?;
    let mut daemon = d.start(true).await?;
    let c = &d.client;
    let pending = c.reserve("short", "short", cut as u64, &short_root).await?;
    c.pause("short", &pending.epoch).await?;
    let mut first = c.reserve("first", "first", a.len() as u64, &root_a).await?;
    let mut second = c
        .reserve("second", "second", b.len() as u64, &root_b)
        .await?;
    let live = d.pool.join("first");
    let other = d.pool.join("second");
    let before = other.metadata()?;
    if cut == BLOCK {
        first = c
            .write("first", &first.epoch, 0, header, &proofs[0])
            .await?;
    } else {
        // Simulate an interrupted write after the bytes reached the file,
        // before any journal progress was recorded.
        drop(daemon);
        let file = fs::OpenOptions::new().write(true).open(&live)?;
        file.write_all_at(&a[..cut], 0)?;
        file.sync_data()?;
        drop(file);
        daemon = d.start(true).await?;
        second = c
            .reserve("second", "second", b.len() as u64, &root_b)
            .await?;
    }
    if matching {
        if cut == BLOCK {
            c.pause("first", &first.epoch).await?;
        }
        let direct = c.reserve("short", "short", cut as u64, &short_root).await;
        assert_eq!(
            direct.err().map(|e| e.kind()),
            Some(ErrorKind::AlreadyExists)
        );
        for _ in 0..2 {
            let result = c.write("second", &second.epoch, 0, header, &proof_b).await;
            assert_eq!(
                result.err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            let after = other.metadata()?;
            assert_eq!(
                (after.ino(), after.len(), after.modified()?),
                (before.ino(), 0, before.modified()?)
            );
            assert_eq!(fs::read(&live)?, short);
            assert_eq!(d.pool.join("short").metadata()?.len(), 0);
            assert_eq!(fs::read_dir(&d.pool)?.count(), 4);
        }
        // Once the first download passes the boundary, the other may
        // advance. A retry of the interrupted block appends only its tail.
        first = c.reserve("first", "first", a.len() as u64, &root_a).await?;
        if cut < BLOCK {
            first = c
                .write("first", &first.epoch, 0, header, &proofs[0])
                .await?;
        }
        first = c
            .write(
                "first",
                &first.epoch,
                BLOCK as u64,
                &a[BLOCK..2 * BLOCK],
                &proofs[1],
            )
            .await?;
    }
    c.write("second", &second.epoch, 0, header, &proof_b)
        .await?;
    c.write(
        "second",
        &second.epoch,
        BLOCK as u64,
        &b[BLOCK..],
        &[Sha256::digest(header).into()],
    )
    .await?;
    c.finish("second", &second.epoch).await?;
    assert_eq!(fs::read(&other)?, b);
    assert_eq!(other.metadata()?.ino(), before.ino());
    c.pause("first", &first.epoch).await?;
    let pending = c.reserve("short", "short", cut as u64, &short_root).await?;
    c.write("short", &pending.epoch, 0, &short, &[]).await?;
    c.finish("short", &pending.epoch).await?;
    assert_eq!(c.health().await?.writers, 0);
    drop(daemon);
    Ok(())
}

#[tokio::test]
async fn unconfirmed_tail_protects_the_last_committed_episode() -> io::Result<()> {
    for tail in [9, BLOCK] {
        unconfirmed_tail(BLOCK, tail, BLOCK, true, true).await?;
        unconfirmed_tail(BLOCK, tail, BLOCK, false, true).await?;
    }
    // A physically complete last block can still be ahead of the journal.
    unconfirmed_tail(2 * BLOCK, 37, 2 * BLOCK, true, true).await
}

#[tokio::test]
async fn unconfirmed_tail_protects_an_interior_boundary_only_for_matching_bytes() -> io::Result<()>
{
    unconfirmed_tail(BLOCK, 151, BLOCK + 100, false, true).await?;
    unconfirmed_tail(BLOCK, 151, BLOCK + 100, false, false).await
}

async fn unconfirmed_tail(
    committed: usize,
    extra: usize,
    boundary: usize,
    direct: bool,
    matches: bool,
) -> io::Result<()> {
    let (a, root_a, proofs) = longer_release();
    let mut episode = a[..boundary].to_vec();
    if !matches {
        episode[0] ^= 1;
    }
    let episode_root = hex::encode(compute_single_piece_file_merkle_root(&episode));
    let b = if direct {
        episode.clone()
    } else {
        [&a[..boundary], b"different"].concat()
    };
    let root_b = hex::encode(compute_single_piece_file_merkle_root(&b));
    let d = Device::new()?;
    let c = &d.client;
    let seed = b"unrelated incumbent seed";
    fs::write(d.pool.join("seed"), seed)?;
    let daemon = d.start(true).await?;
    let object = c.adopt("tracker.a", "seed").await?;
    c.bind_if("tracker.b", &object.object_id, &object.sha256)
        .await?;
    let pins = [c.pin("tracker.a").await?, c.pin("tracker.b").await?];
    if !direct {
        // Earlier registered lengths have different bytes. The ordered
        // scan must also check the matching boundary later in the block.
        let mut lengths: Vec<_> = (committed + 1..boundary)
            .map(|n| (n as u64, hex::encode([0x42; 32])))
            .collect();
        lengths.push((boundary as u64, episode_root));
        c.protect_files(&lengths).await?;
    }
    let first = c.reserve("first", "first", a.len() as u64, &root_a).await?;
    c.reserve("second", "second", b.len() as u64, &root_b)
        .await?;
    let source = d.pool.join("first");
    let other = d.pool.join("second");
    let source_inode = source.metadata()?.ino();
    let other_inode = other.metadata()?.ino();
    for (i, block) in a[..committed].chunks(BLOCK).enumerate() {
        c.write("first", &first.epoch, (i * BLOCK) as u64, block, &proofs[i])
            .await?;
    }
    drop(daemon);
    // Model a short append or a full write without a progress commit.
    fs::OpenOptions::new()
        .write(true)
        .open(&source)?
        .write_all_at(&a[committed..committed + extra], committed as u64)?;
    let _restarted = d.start(true).await?;
    let second = c
        .reserve("second", "second", b.len() as u64, &root_b)
        .await?;
    let mut proof = Vec::new();
    let at = if boundary > BLOCK {
        c.write(
            "second",
            &second.epoch,
            0,
            &b[..BLOCK],
            &[Sha256::digest(&b[BLOCK..]).into()],
        )
        .await?;
        proof.push(Sha256::digest(&b[..BLOCK]).into());
        BLOCK
    } else {
        if b.len() > BLOCK {
            proof.push(Sha256::digest(&b[BLOCK..]).into());
        }
        0
    };
    let next = &b[at..b.len().min(at + BLOCK)];
    if matches {
        let before = other.metadata()?.modified()?;
        for _ in 0..2 {
            let refused = c
                .write("second", &second.epoch, at as u64, next, &proof)
                .await;
            assert_eq!(
                refused.err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            assert_eq!(other.metadata()?.modified()?, before);
            assert_eq!(fs::read(&other)?, b[..at]);
            assert_eq!(fs::read(&source)?, a[..committed + extra]);
        }
        // Verify and sync the existing tail in place, even if no bytes
        // remain to write. This is the only operation releasing the hold.
        let first = c.reserve("first", "first", a.len() as u64, &root_a).await?;
        assert_eq!(first.offset, committed as u64);
        c.write(
            "first",
            &first.epoch,
            first.offset,
            &a[committed..a.len().min(committed + BLOCK)],
            &proofs[committed / BLOCK],
        )
        .await?;
        c.pause("first", &first.epoch).await?;
    }
    c.write("second", &second.epoch, at as u64, next, &proof)
        .await?;
    if at + next.len() < b.len() {
        c.write(
            "second",
            &second.epoch,
            BLOCK as u64,
            &b[BLOCK..],
            &[Sha256::digest(&b[..BLOCK]).into()],
        )
        .await?;
    }
    c.finish("second", &second.epoch).await?;
    assert_eq!(fs::read(&other)?, b);
    assert_eq!(other.metadata()?.ino(), other_inode);
    assert_eq!(source.metadata()?.ino(), source_inode);
    assert_eq!(fs::read_dir(&d.pool)?.count(), 4);
    for pin in pins {
        assert_eq!(pin.metadata()?.ino(), object.inode);
        let mut got = [0; b"unrelated incumbent seed".len()];
        pin.read_exact_at(&mut got, 0)?;
        assert_eq!(&got, seed);
    }
    Ok(())
}
