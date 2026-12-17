//! Read a single, bounded archive stream from the confined helper. The
//! decoder receives no output path and neither its headers nor its final
//! status are sufficient by themselves to publish files.
use super::{
    check_relative, check_space, confined, media, policy, publish_unique, regular, sidecar,
    zip_split, Inventory, ZipSplit,
};
use monarr_archive::stream as wire;
use monarr_core::{config::UsenetConfig, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const BUFFER: usize = 128 * 1024;

pub(super) async fn extract(
    cfg: &UsenetConfig,
    dir: &Path,
    parts: &BTreeMap<usize, String>,
    root: &Path,
    inventory: &mut Inventory,
    cancel: &CancellationToken,
    protection: &mut crate::encrypted_zip::Job<'_>,
) -> Result<()> {
    let count = parts.len();
    if !(1..=wire::MAX_VOLUMES).contains(&count) {
        return Err(policy("native archive volume count exceeded"));
    }
    let mut input_bytes = 0u64;
    let seed = rand::random::<u64>();
    let split_seven = parts[&1].to_ascii_lowercase().ends_with(".7z.001");
    let split_zip = zip_split(&parts[&1]);
    let (operation, volume_name): (&str, fn(u64, usize) -> String) = match split_zip {
        Some(ZipSplit::Disk) => (wire::ZIP_OP, wire::zip_volume_name),
        Some(ZipSplit::Flat) => (wire::FLAT_ZIP_OP, wire::flat_zip_volume_name),
        None if split_seven => (wire::SEVEN_OP, wire::seven_volume_name),
        None => (wire::RAR_OP, wire::volume_name),
    };
    let rename = count > 1 || split_seven || split_zip.is_some();
    for (&index, name) in parts {
        if cancel.is_cancelled() {
            return Err(policy("Usenet processing cancelled"));
        }
        let path = dir.join(name);
        let bytes = regular(&path).await?;
        if bytes == 0 || bytes > wire::MAX_BYTES - input_bytes {
            return Err(policy("native archive input outside limits"));
        }
        input_bytes += bytes;
        // Only ever rename the disposable, PAR2-verified scratch copies.
        // The decoder must not infer siblings from a provider's filename.
        if rename {
            publish_unique(&path, &dir.join(volume_name(seed, index)))?;
        }
    }
    let first = volume_name(seed, 1);
    let number = count.to_string();
    let args: &[&str] = if count > 1 {
        &[operation, &first, &number]
    } else if rename {
        &[wire::OP, &first]
    } else {
        &[wire::OP, &parts[&1]]
    };
    let payload = cfg
        .processing
        .max_output_bytes
        .min(wire::MAX_BYTES)
        .saturating_sub(inventory.used)
        .min(input_bytes.saturating_mul(1000));
    let max_files = cfg.processing.max_files.min(wire::MAX_ENTRIES);
    let wire_limit = payload + super::STREAM_OVERHEAD;
    let token = cancel.child_token();
    let worker = cfg.processing.worker_dir.as_deref();
    let keys = if cfg.processing.encrypted_zip && args[1].to_ascii_lowercase().ends_with(".zip") {
        protection.keys(worker, dir, args, &token).await?
    } else {
        None
    };
    let encrypted = keys.is_some();
    let (mut writer, reader) = tokio::io::duplex(BUFFER * 2);
    let producer = async {
        let result = if let Some(keys) = keys {
            let open = [&[wire::AES_OPEN][..], args].concat();
            confined::run_keyed(worker, dir, &open, &keys, &mut writer, wire_limit, &token).await
        } else {
            confined::run(
                worker,
                "monarr-archive",
                dir,
                false,
                args,
                &mut writer,
                wire_limit,
                &token,
            )
            .await
        };
        drop(writer);
        result
    };
    run_stream(
        reader,
        root,
        inventory,
        (payload, max_files),
        encrypted,
        &token,
        producer,
    )
    .await
}

async fn run_stream(
    reader: impl AsyncRead + Unpin,
    root: &Path,
    inventory: &mut Inventory,
    (payload, max_files): (u64, usize),
    encrypted: bool,
    token: &CancellationToken,
    producer: impl std::future::Future<Output = Result<(std::process::ExitStatus, u64)>>,
) -> Result<()> {
    // Backpressure applies to both sandbox stdout and worker socket frames.
    // On parser failure cancel and await the producer so the worker cannot
    // outlive the private scratch directory.
    let consumer = async {
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => Err(policy("Usenet processing cancelled")),
            result = consume(reader, root, inventory, payload, max_files, token) => result,
        };
        if result.is_err() {
            token.cancel();
        }
        result
    };
    let (status, parsed) = tokio::join!(producer, consumer);
    if encrypted && status.as_ref().is_ok_and(|(exit, _)| !exit.success()) {
        return Err(policy(
            "encrypted ZIP authentication or decoding failed, inputs retained",
        ));
    }
    parsed?;
    if !status?.0.success() {
        return Err(policy("native archive verification failed"));
    }
    Ok(())
}

async fn consume(
    mut reader: impl AsyncRead + Unpin,
    root: &Path,
    inventory: &mut Inventory,
    mut remaining: u64,
    max_files: usize,
    cancel: &CancellationToken,
) -> Result<()> {
    let invalid = || policy("invalid or incomplete native archive stream");
    let mut magic = [0; wire::MAGIC.len()];
    reader.read_exact(&mut magic).await.map_err(|_| invalid())?;
    if &magic != wire::MAGIC {
        return Err(invalid());
    }
    let mut buffer = vec![0; BUFFER];
    let mut metadata = wire::MAX_METADATA;
    let mut entries = BTreeSet::new();
    let mut found = false;
    loop {
        let kind = reader.read_u8().await.map_err(|_| invalid())?;
        if kind == wire::END {
            if !found || reader.read(&mut buffer[..1]).await? != 0 {
                return Err(invalid());
            }
            return Ok(());
        }
        if !matches!(kind, wire::FILE | wire::DIR) || entries.len() >= max_files {
            return Err(invalid());
        }
        let len = usize::from(reader.read_u16().await.map_err(|_| invalid())?);
        let size = reader.read_u64().await.map_err(|_| invalid())?;
        if !(1..=2048).contains(&len) || (kind == wire::DIR && size != 0) {
            return Err(invalid());
        }
        metadata = metadata.checked_sub(11 + len as u64).ok_or_else(invalid)?;
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| policy("archive expansion limit exceeded"))?;
        let mut name = vec![0; len];
        reader.read_exact(&mut name).await.map_err(|_| invalid())?;
        let name = std::str::from_utf8(&name).map_err(|_| invalid())?;
        if !entries.insert(name.to_lowercase()) {
            return Err(policy("duplicate archive entry"));
        }
        if kind == wire::DIR {
            check_relative(name)?;
            continue;
        }
        found = true;
        if !media(name) && !sidecar(name) {
            // Unselected files still consume every budget, pass path checks
            // and must be decoded successfully. Never write them to disk.
            inventory.claim(name, max_files)?;
            let mut ignored = (&mut reader).take(size);
            if monarr_core::is_media_path(Path::new(name)) {
                super::check_media_prefix(&mut ignored, size).await?;
            }
            tokio::io::copy(&mut ignored, &mut tokio::io::sink()).await?;
            if ignored.limit() != 0 {
                return Err(invalid());
            }
            inventory.used += size;
            continue;
        }
        let path = inventory.target(root, name, max_files).await?;
        check_space(root, size)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await?;
        let mut sha = Sha256::new();
        let mut left = size;
        while left > 0 {
            let n = left.min(buffer.len() as u64) as usize;
            reader
                .read_exact(&mut buffer[..n])
                .await
                .map_err(|_| invalid())?;
            sha.update(&buffer[..n]);
            output.write_all(&buffer[..n]).await?;
            left -= n as u64;
        }
        output.flush().await?;
        inventory
            .record(
                name,
                output,
                &path,
                Some((size, hex::encode(sha.finalize()))),
                cancel,
            )
            .await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn frame(kind: u8, name: &[u8], size: u64, bytes: &[u8]) -> Vec<u8> {
        let mut frame = vec![kind];
        frame.extend((name.len() as u16).to_be_bytes());
        frame.extend(size.to_be_bytes());
        frame.extend(name);
        frame.extend(bytes);
        frame
    }

    #[tokio::test]
    async fn native_stream_refuses_unsafe_metadata_and_partial_or_excess_payloads() {
        let good = frame(wire::FILE, b"a.mkv", 3, b"abc");
        let end = [wire::END];
        let complete = |entries: &[u8]| [wire::MAGIC.as_slice(), entries, &end].concat();
        for (index, bytes) in [
            complete(&[]),
            complete(&frame(wire::DIR, b"dir", 0, b"")),
            complete(&frame(wire::DIR, b"dir", 3, b"bad")),
            complete(&frame(3, b"a.mkv", 1, b"x")),
            complete(&frame(wire::FILE, b"../escape.mkv", 1, b"x")),
            complete(&frame(wire::FILE, b"a//b.mkv", 1, b"x")),
            complete(&frame(wire::FILE, b"a.par2", 1, b"x")),
            complete(&frame(wire::FILE, b"nested.zip", 1, b"x")),
            complete(&frame(wire::FILE, b"nested.z100", 1, b"x")),
            complete(&frame(wire::FILE, b"nested.zip.001", 1, b"x")),
            complete(&frame(wire::FILE, b"bad\xff", 1, b"x")),
            complete(&frame(wire::FILE, b"disguised.mkv", 4, b"PK\x03\x04")),
            complete(&frame(wire::FILE, b"split.mkv", 4, b"PK\x07\x08")),
            complete(&frame(wire::FILE, b"sample.mkv", 4, b"PK\x03\x04")),
            complete(&frame(wire::FILE, b"empty.mkv", 0, b"")),
            complete(&frame(wire::FILE, b"huge.mkv", u64::MAX, b"")),
            complete(&frame(wire::FILE, b"short.mkv", 4, b"abc")),
            complete(&[good.clone(), frame(wire::FILE, b"A.MKV", 1, b"x")].concat()),
            complete(&[good.clone(), frame(wire::FILE, b"discard.nfo", 3, b"abc")].concat()),
            complete(
                &[
                    good.clone(),
                    frame(wire::DIR, b"b", 0, b""),
                    frame(wire::DIR, b"c", 0, b""),
                ]
                .concat(),
            ),
            [wire::MAGIC.as_slice(), &good].concat(),
            [complete(&good), vec![42]].concat(),
            [b"MNAR0002".as_slice(), &good, &end].concat(),
        ]
        .into_iter()
        .enumerate()
        {
            let stage = tempfile::tempdir().unwrap();
            let root = stage.path().canonicalize().unwrap();
            let mut inventory = Inventory::default();
            let result = consume(
                &bytes[..],
                &root,
                &mut inventory,
                5,
                2,
                &CancellationToken::new(),
            )
            .await;
            assert!(result.is_err(), "invalid stream {index} accepted");
        }
    }

    #[tokio::test]
    async fn native_stream_keeps_only_exact_media_and_sidecar_bytes() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path().canonicalize().unwrap();
        let mut inventory = Inventory::default();
        let movie = vec![0x45; BUFFER * 3 + 5];
        let bytes = [
            wire::MAGIC.to_vec(),
            frame(wire::DIR, b"Season 1", 0, b""),
            frame(wire::FILE, b"Season 1/a.mkv", movie.len() as u64, &movie),
            frame(wire::FILE, b"Season 1/a.srt", 3, b"srt"),
            frame(wire::FILE, b"sample.mkv", 4, b"skip"),
            frame(wire::FILE, b"info.nfo", 2, b"no"),
            vec![wire::END],
        ]
        .concat();
        let size = movie.len() as u64 + 9;
        consume(
            &bytes[..],
            &root,
            &mut inventory,
            size,
            5,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(inventory.used, size);
        assert_eq!(inventory.files.len(), 2);
        assert_eq!(inventory.files[0].2, hex::encode(Sha256::digest(&movie)));
        assert_eq!(fs::read(root.join("Season 1/a.mkv")).unwrap(), movie);
        assert_eq!(fs::read(root.join("Season 1/a.srt")).unwrap(), b"srt");
        assert!(!root.join("sample.mkv").exists());
        assert!(!root.join("info.nfo").exists());
    }

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_stream_rejects_late_non_zero_exit_after_complete_parse() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path().canonicalize().unwrap();
        let mut inventory = Inventory::default();
        let token = CancellationToken::new();
        let media_bytes = vec![0x42; 64];
        let stream = [
            wire::MAGIC.to_vec(),
            frame(
                wire::FILE,
                b"movie.mkv",
                media_bytes.len() as u64,
                &media_bytes,
            ),
            vec![wire::END],
        ]
        .concat();
        let (mut writer, reader) = tokio::io::duplex(BUFFER * 2);
        let producer = async {
            writer.write_all(&stream).await?;
            writer.flush().await?;
            drop(writer);
            Ok((exit_status(1), stream.len() as u64))
        };
        let err = run_stream(
            reader,
            &root,
            &mut inventory,
            (media_bytes.len() as u64, 4),
            false,
            &token,
            producer,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("native archive verification failed"),
            "unexpected error: {err}"
        );
        assert_eq!(inventory.used, media_bytes.len() as u64);
        assert_eq!(inventory.files.len(), 1);
        assert_eq!(
            inventory.files[0].2,
            hex::encode(Sha256::digest(&media_bytes))
        );
        assert_eq!(fs::read(root.join("movie.mkv")).unwrap(), media_bytes);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_stream_accepts_zero_exit_after_complete_parse() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path().canonicalize().unwrap();
        let mut inventory = Inventory::default();
        let token = CancellationToken::new();
        let media_bytes = vec![0x42; 64];
        let stream = [
            wire::MAGIC.to_vec(),
            frame(
                wire::FILE,
                b"movie.mkv",
                media_bytes.len() as u64,
                &media_bytes,
            ),
            vec![wire::END],
        ]
        .concat();
        let (mut writer, reader) = tokio::io::duplex(BUFFER * 2);
        let producer = async {
            writer.write_all(&stream).await?;
            writer.flush().await?;
            drop(writer);
            Ok((exit_status(0), stream.len() as u64))
        };
        run_stream(
            reader,
            &root,
            &mut inventory,
            (media_bytes.len() as u64, 4),
            false,
            &token,
            producer,
        )
        .await
        .unwrap();
        assert_eq!(inventory.used, media_bytes.len() as u64);
        assert_eq!(inventory.files.len(), 1);
        assert_eq!(
            inventory.files[0].2,
            hex::encode(Sha256::digest(&media_bytes))
        );
        assert_eq!(fs::read(root.join("movie.mkv")).unwrap(), media_bytes);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_stream_preserves_encrypted_error_on_non_zero_exit() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path().canonicalize().unwrap();
        let mut inventory = Inventory::default();
        let token = CancellationToken::new();
        let media_bytes = vec![0x42; 64];
        let stream = [
            wire::MAGIC.to_vec(),
            frame(
                wire::FILE,
                b"movie.mkv",
                media_bytes.len() as u64,
                &media_bytes,
            ),
            vec![wire::END],
        ]
        .concat();
        let (mut writer, reader) = tokio::io::duplex(BUFFER * 2);
        let producer = async {
            writer.write_all(&stream).await?;
            writer.flush().await?;
            drop(writer);
            Ok((exit_status(1), stream.len() as u64))
        };
        let err = run_stream(
            reader,
            &root,
            &mut inventory,
            (media_bytes.len() as u64, 4),
            true,
            &token,
            producer,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("encrypted ZIP authentication or decoding failed, inputs retained"),
            "unexpected error: {err}"
        );
        assert_eq!(inventory.used, media_bytes.len() as u64);
        assert_eq!(inventory.files.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_stream_cancels_large_producer_on_consumer_error() {
        let stage = tempfile::tempdir().unwrap();
        let root = stage.path().canonicalize().unwrap();
        let mut inventory = Inventory::default();
        let token = CancellationToken::new();
        let (mut writer, reader) = tokio::io::duplex(BUFFER * 2);
        let large_size = (BUFFER * 16) as u64;
        let producer = async {
            let chunk = vec![0x11; BUFFER];
            let res = tokio::select! {
                biased;
                _ = token.cancelled() => Err(policy("Usenet processing cancelled")),
                res = async {
                    writer.write_all(wire::MAGIC).await?;
                    writer
                        .write_all(&frame(wire::FILE, b"big.mkv", large_size, &[]))
                        .await?;
                    for _ in 0..16 {
                        writer.write_all(&chunk).await?;
                    }
                    writer.write_all(&[wire::END]).await?;
                    writer.flush().await?;
                    Ok((exit_status(0), large_size))
                } => res,
            };
            drop(writer);
            res
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream(
                reader,
                &root,
                &mut inventory,
                (16, 4),
                false,
                &token,
                producer,
            ),
        )
        .await
        .expect("bounded completion on consumer error");
        assert!(result.is_err());
        assert!(token.is_cancelled());
        assert!(inventory.files.is_empty());
        assert!(!root.join("big.mkv").exists());
    }
}
