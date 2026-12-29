//! Bound the work that authorizes audiobook imports and reordered TV replacements.
//! A daemon child receives one already-open regular file on stdin, no paths,
//! credentials or helper binary names. A library caller uses the same decoder.
use anyhow::{ensure, Context, Result};
use containr::TrackKind;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Seek},
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt;

use crate::input::Input;

const MAX_REPORT: u64 = 128 * 1024;

/// Stream the demuxed audio payload in packet order. Container headers,
/// timestamps, tags, attachments and other tracks are outside the digest.
fn matroska_audio(file: File, cancel: &impl Fn() -> bool) -> Result<String> {
    let len = file.metadata()?.len();
    let mut input = Input::open(file)?;
    ensure!(matches!(input, Input::Mkv(_)), "expected Matroska");
    let mut tracks = input.tracks().iter().filter(|t| t.kind == TrackKind::Audio);
    let track = tracks.next().context("missing audio")?;
    ensure!(tracks.next().is_none(), "ambiguous audio");
    let (id, expected) = (track.id, track.sample_count);
    let mut bytes = 0u64;
    let mut count = 0;
    let mut digest = Sha256::new();
    for p in input.packets(id)? {
        let p = p?;
        ensure!(
            !cancel() && p.index == count && (1..=1024 * 1024).contains(&p.size),
            "cancelled or invalid Matroska audio packet"
        );
        let packet = input.read(&p)?;
        ensure!(
            !packet.is_empty() && packet.len() <= 1024 * 1024,
            "invalid decoded packet"
        );
        bytes = bytes
            .checked_add(packet.len() as u64)
            .context("oversized track")?;
        // Matroska header stripping may restore some bytes on each packet.
        ensure!(bytes <= len.saturating_mul(4), "excessive audio expansion");
        digest.update(&packet);
        count += 1;
    }
    ensure!(bytes > 0 && count == expected, "incomplete audio");
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(&mut hex, "{byte:02x}")?;
    }
    Ok(hex)
}

pub fn inspect(mut file: File, kind: &str, cancel: impl Fn() -> bool) -> Result<Value> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() > 0 && !cancel(),
        "invalid evidence input"
    );
    file.rewind()?;
    match kind {
        "mkv" => Ok(Value::String(matroska_audio(file, &cancel)?)),
        "mp3" | "m4b" => Ok(serde_json::to_value(crate::audio_part::decode_proof(
            file, kind, &cancel,
        )?)?),
        _ => anyhow::bail!("unknown evidence type"),
    }
}

fn revision(meta: &std::fs::Metadata) -> io::Result<(u64, u64, u64, std::time::SystemTime)> {
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    Ok((dev, ino, meta.len(), meta.modified()?))
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn execute(file: File, kind: &'static str, budget: Duration) -> io::Result<Value> {
    let exe = std::env::current_exe()?;
    if cfg!(any(test, not(unix))) || exe.file_stem().is_none_or(|s| s != "monarr") {
        let stop = Cancel(Arc::new(AtomicBool::new(false)));
        let flag = Arc::clone(&stop.0);
        let deadline = Instant::now() + budget;
        return tokio::task::spawn_blocking(move || {
            inspect(file, kind, || {
                flag.load(Ordering::Relaxed) || Instant::now() >= deadline
            })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        })
        .await
        .map_err(io::Error::other)?;
    }
    let mut child = tokio::process::Command::new(exe)
        .env_clear()
        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
        .env("TOKIO_WORKER_THREADS", "1")
        .args(["media-evidence", kind])
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut report = Vec::new();
    child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing worker output"))?
        .take(MAX_REPORT + 1)
        .read_to_end(&mut report)
        .await?;
    if report.len() as u64 > MAX_REPORT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized media evidence",
        ));
    }
    if !child.wait().await?.success() {
        let message = if matches!(kind, "m4b" | "mp3") && report == b"chapter_out_of_bounds\n" {
            "chapter ends after audio stream"
        } else {
            "native media verification declined"
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
    }
    serde_json::from_slice(&report)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid media evidence"))
}

pub(crate) async fn collect(path: &Path, kind: &'static str) -> io::Result<Value> {
    let budget = Duration::from_secs(if kind == "mkv" { 90 } else { 315 });
    let file = crate::regular_file(path)?;
    let before = revision(&file.metadata()?)?;
    let witness = file.try_clone()?;
    let report = tokio::time::timeout(budget, execute(file, kind, budget))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "native media verification timed out",
            )
        })??;
    let now = std::fs::symlink_metadata(path)?;
    if !now.is_file() || revision(&now)? != before || revision(&witness.metadata()?)? != before {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media changed during verification",
        ));
    }
    Ok(report)
}
