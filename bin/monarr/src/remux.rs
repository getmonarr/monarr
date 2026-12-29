//! Offline packet copy. Stage beside the requested output and never overwrite a library file.
use anyhow::{ensure, Result};
use std::path::Path;

/// Resource ceilings apply only to the short-lived worker, never the daemon.
#[cfg(unix)]
pub fn limit_worker() -> Result<()> {
    #[cfg(target_os = "linux")]
    crate::worker_limits::apply(2 * 1024 * 1024 * 1024)?;
    Ok(())
}

pub fn transcode(
    input: &Path,
    output: &Path,
    opts: &monarr_probe::transcode::Options,
) -> Result<()> {
    stage_conversion(input, output, opts, true)
}

pub fn run(input: &Path, output: &Path) -> Result<()> {
    let container = output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let opts = monarr_probe::transcode::Options::new("copy", &container)?;
    // A pure remux can preserve valid tracks for which no decoder is installed.
    stage_conversion(input, output, &opts, false)
}

fn stage_conversion(
    input: &Path,
    output: &Path,
    opts: &monarr_probe::transcode::Options,
    verify: bool,
) -> Result<()> {
    ensure!(!output.try_exists()?, "output already exists");
    let file = monarr_probe::regular_file_nofollow(input)?
        .ok_or_else(|| anyhow::anyhow!("refusing symlink input"))?;
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut stage = tempfile::NamedTempFile::new_in(dir)?;
    monarr_probe::transcode::convert(file, stage.as_file_mut(), opts, || false)?;
    let report = if verify {
        Some(monarr_probe::verify::verify(
            stage.as_file().try_clone()?,
            || false,
        )?)
    } else {
        None
    };
    stage.as_file().sync_all()?;
    stage.persist_noclobber(output)?;
    if let Some(report) = report {
        println!("{report}");
    }
    Ok(())
}

pub fn export(input: &Path, output: &Path, audio_track: Option<usize>) -> Result<()> {
    let mut stage = tempfile::NamedTempFile::new_in(
        output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    match output.extension().and_then(|e| e.to_str()) {
        Some(kind @ ("wav" | "aac")) => {
            let track = audio_track.unwrap_or(1);
            ensure!(
                (1..=64).contains(&track),
                "choose an audio track from 1 to 64"
            );
            if kind == "aac" {
                let file = monarr_probe::regular_file_nofollow(input)?
                    .ok_or_else(|| anyhow::anyhow!("expected a regular audio input"))?;
                monarr_probe::audio::AudioEncoder::open(file, track - 1, 0.)?
                    .write_adts(stage.as_file_mut())?;
            } else {
                monarr_probe::decode::speech_wav(input, track - 1, stage.as_file_mut(), || false)
                    .map_err(anyhow::Error::from_boxed)?;
            }
        }
        Some("h264") => {
            ensure!(audio_track.is_none(), "raw AVC does not contain audio");
            monarr_probe::decode::intra_avc(input, stage.as_file_mut())
                .map_err(anyhow::Error::from_boxed)?;
        }
        _ => anyhow::bail!("choose .wav, .aac or .h264 output"),
    }
    stage.as_file().sync_all()?;
    stage.persist_noclobber(output)?;
    Ok(())
}
