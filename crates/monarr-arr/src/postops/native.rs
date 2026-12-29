//! Keep CPU-intensive codec work outside the daemon. The worker is the same
//! Monarr executable, starts before DB/config setup, inherits no secrets and
//! receives the already-open file instead of an untrusted path.
use std::{path::Path, process::Stdio, time::Duration};

use monarr_core::{MonarrError, Result};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;

pub(super) async fn verify(
    path: &Path,
    expected: Option<f64>,
    limit: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<bool> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(MonarrError::Policy("media verification cancelled".into()));
    }
    let file = monarr_probe::regular_file_nofollow(path)?
        .ok_or_else(|| MonarrError::Storage("refusing symlink for media verification".into()))?;
    let before = file.metadata()?;
    let task = async {
        // Libraries can also be run by test harnesses or embedding binaries
        // with no Monarr subcommands.
        let exe = std::env::current_exe()?;
        if cfg!(any(test, not(unix))) || exe.file_stem().is_none_or(|s| s != "monarr") {
            let cancel = cancel.cloned();
            let start = std::time::Instant::now();
            return tokio::task::spawn_blocking(move || {
                monarr_probe::verify::verify(file, || {
                    start.elapsed() >= limit
                        || cancel.as_ref().is_some_and(CancellationToken::is_cancelled)
                })
                .map_err(std::io::Error::other)
            })
            .await
            .map_err(std::io::Error::other)?;
        }
        let mut child = Command::new(exe)
            .args(["media-verify", "-"])
            .env_clear()
            .stdin(Stdio::from(file))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("missing decode output"))?
            .take(2049)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > 2048 || !child.wait().await?.success() {
            return Err(std::io::Error::other("native decode declined"));
        }
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)
    };
    let timeout = tokio::time::timeout(limit, task);
    let result = if let Some(token) = cancel {
        tokio::select! {
            biased;
            _=token.cancelled()=>return Err(MonarrError::Policy("media verification cancelled".into())),
            r=timeout=>r,
        }
    } else {
        timeout.await
    };
    let report = match result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::debug!(error=%e,"native decoder could not verify every stream");
            return Ok(false);
        }
        Err(_) => {
            return Err(MonarrError::Storage(
                "inconclusive: native verification timed out".into(),
            ))
        }
    };
    let after = std::fs::symlink_metadata(path)?;
    if !after.is_file() || before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(MonarrError::Storage(
            "media changed during verification".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev() || before.ino() != after.ino() {
            return Err(MonarrError::Storage(
                "media replaced during verification".into(),
            ));
        }
    }
    let decoded = report["duration"].as_f64().unwrap_or(0.);
    Ok(report["decoder"] == "rust"
        && decoded > 0.
        && decoded.is_finite()
        && expected.is_none_or(|seconds| (decoded - seconds).abs() <= 0.5))
}

#[cfg(feature = "tdarr")]
#[derive(Debug)]
pub(super) struct Conversion {
    pub codec: String,
    pub quality: Option<u8>,
    pub preset: Option<String>,
    pub streams: Vec<usize>,
    container: String,
}

#[cfg(feature = "tdarr")]
impl Conversion {
    pub fn new(target: &Path, codec: &str) -> Option<Self> {
        let container = target.extension()?.to_str()?.to_ascii_lowercase();
        let codec = match codec {
            "libx264" | "h264" => "h264",
            "libx265" | "hevc" => "hevc",
            "libsvtav1" | "av1" => "av1",
            "libvpx-vp9" | "vp9" => "vp9",
            "copy" => "copy",
            _ => return None,
        };
        if !matches!(container.as_str(), "mp4" | "mkv") {
            return None;
        }
        Some(Self {
            container,
            codec: codec.into(),
            quality: None,
            preset: None,
            streams: Vec::new(),
        })
    }

    pub fn engine(&self) -> &'static str {
        if self.codec == "copy" {
            "rust_packet_copy"
        } else {
            "rust_video"
        }
    }

    /// The caller has already created a private staging directory. Never
    /// overwrite a path, even here. On a refusal drop our own partial output
    /// before the caller rechecks its claim and tries a compatibility tool.
    pub async fn run(
        &self,
        source: &Path,
        target: &Path,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if cancel.is_cancelled() {
            return Err(MonarrError::Policy("transcode cancelled".into()));
        }
        let input = monarr_probe::regular_file_nofollow(source)?
            .ok_or_else(|| MonarrError::Policy("refusing symlink transcode source".into()))?;
        let mut create = std::fs::OpenOptions::new();
        create.create_new(true).write(true).read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create.mode(0o600);
        }
        let output = create.open(target)?;
        let original = output.metadata()?;
        let exe = std::env::current_exe()?;
        let timeout = Duration::from_secs(6 * 3600);
        let token = cancel.child_token();
        let _stop = token.clone().drop_guard();
        let task = async {
            if cfg!(any(test, not(unix))) || exe.file_stem().is_none_or(|s| s != "monarr") {
                let mut opts = monarr_probe::transcode::Options::new(&self.codec, &self.container)
                    .map_err(std::io::Error::other)?;
                opts.preset = self.preset.clone();
                opts.quality = self.quality;
                opts.streams = self.streams.clone();
                return tokio::task::spawn_blocking(move || {
                    let mut output = output;
                    monarr_probe::transcode::convert(input, &mut output, &opts, || {
                        token.is_cancelled()
                    })
                    .map(|_| true)
                    .map_err(std::io::Error::other)
                })
                .await
                .map_err(std::io::Error::other)?;
            }
            let mut cmd = Command::new(exe);
            cmd.env_clear().args([
                "media-transcode",
                "-",
                "-",
                "--codec",
                &self.codec,
                "--container",
                &self.container,
            ]);
            if let Some(q) = self.quality {
                cmd.arg("--quality").arg(q.to_string());
            }
            if let Some(preset) = &self.preset {
                cmd.arg("--preset").arg(preset);
            }
            if !self.streams.is_empty() {
                cmd.arg("--streams").arg(
                    self.streams
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(","),
                );
            }
            let mut child = cmd
                .stdin(Stdio::from(input))
                .stdout(Stdio::from(output))
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            child.wait().await.map(|status| status.success())
        };
        let success = tokio::select! {
            biased;
            _=cancel.cancelled()=>return Err(MonarrError::Policy("transcode cancelled".into())),
            result=tokio::time::timeout(timeout,task)=>match result{
                Err(_)=>return Err(MonarrError::Storage("inconclusive: native transcode timed out".into())),
                Ok(Ok(ok))=>ok,
                Ok(Err(err))=>{
                    tracing::debug!(error=%err,"native conversion declined");
                    false
                }
            }
        };
        let meta = std::fs::symlink_metadata(target)?;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            original.dev() == meta.dev() && original.ino() == meta.ino()
        };
        #[cfg(not(unix))]
        let same = original.created().ok() == meta.created().ok();
        if !same || !meta.is_file() {
            return Err(MonarrError::Policy("conversion stage changed".into()));
        }
        if !success || meta.len() == 0 {
            std::fs::remove_file(target)?;
            return Ok(false);
        }
        Ok(true)
    }
}
