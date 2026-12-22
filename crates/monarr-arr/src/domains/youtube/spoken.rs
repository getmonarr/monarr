//! Local audio proof for a pinned Russian episode. The uploader, title and
//! container tags cannot establish which dub is actually in the selected stream.
use super::*;
use monarr_storage::StorageEngine;
use tokio::io::AsyncReadExt;

// Skip opening music and keep every 30-second window within the first episode
// even for uploads that append more episodes. Never run two models at once.
const STARTS: [u32; 6] = [103, 148, 200, 244, 293, 333];
// Quiet stories may have only a few lines between songs or sound effects.
// Only use these shifted cuts when the main sample is inconclusive. Overlap
// cannot turn the same line of dialogue into two independent votes.
const EXTRA: [u32; 9] = [40, 71, 123, 166, 184, 222, 265, 311, 359];
const WINDOW: u32 = 30;
static ONE_MODEL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn uncertain() -> MonarrError {
    MonarrError::Policy("Could not confirm spoken Russian on the episode's audio track.".into())
}

#[derive(Debug, PartialEq, Eq)]
enum Evidence {
    Russian,
    Other,
    Inconclusive,
}

fn confirmed(samples: &[(u32, Evidence)]) -> bool {
    if samples.iter().any(|(_, v)| *v == Evidence::Other) {
        return false;
    }
    let mut positive = samples
        .iter()
        .filter(|(_, v)| *v == Evidence::Russian)
        .map(|(offset, _)| *offset);
    let Some(first) = positive.next() else {
        return false;
    };
    let (low, high) = positive.fold((first, first), |(a, b), at| (a.min(at), b.max(at)));
    high - low >= WINDOW
}

// Require exactly one result per invocation. An invalid result is a failed
// check, not a low-confidence vote that can be discarded.
fn evidence(log: &[u8]) -> Result<Evidence> {
    let mut lines = std::str::from_utf8(log)
        .map_err(|_| uncertain())?
        .lines()
        .filter(|line| line.contains("auto-detected language"));
    let (lang, probability) = lines
        .next()
        .and_then(|line| {
            line.trim()
                .strip_prefix("whisper_full_with_state: auto-detected language: ")
        })
        .and_then(|line| line.strip_suffix(')'))
        .and_then(|line| line.split_once(" (p = "))
        .ok_or_else(uncertain)?;
    let p = probability.parse::<f64>().map_err(|_| uncertain())?;
    if lines.next().is_some()
        || !(2..=3).contains(&lang.len())
        || !lang.bytes().all(|c| c.is_ascii_lowercase())
        || !(0.0..=1.0).contains(&p)
    {
        return Err(uncertain());
    }
    Ok(match lang {
        "ru" if p >= 0.90 => Evidence::Russian,
        "ru" => Evidence::Inconclusive,
        _ if p >= 0.80 => Evidence::Other,
        _ => Evidence::Inconclusive,
    })
}

fn local_tool(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.kill_on_drop(true)
        .env_clear()
        .env("LC_ALL", "C")
        .env("OMP_NUM_THREADS", "2")
        .env("OPENBLAS_NUM_THREADS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in [
        "PATH",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd
}

fn decoder(ffmpeg: &Path) -> Command {
    let mut cmd = local_tool(ffmpeg);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm",
    ]);
    cmd
}

async fn sample(ffmpeg: &Path, path: &Path, model: &Path, start: u32) -> Result<Evidence> {
    // Bound both the audio pipe and diagnostic stream. A partial final clip
    // cannot supply an independent vote.
    const PCM_BYTES: u64 = 30 * 16_000 * 2;
    const WAV_LIMIT: u64 = PCM_BYTES + 4096;
    let mut audio = decoder(ffmpeg)
        .arg("-ss")
        .arg(start.to_string())
        .arg("-i")
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-t",
            "30",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let cli = std::env::var_os("MONARR_WHISPER_CLI").unwrap_or_else(|| "whisper-cli".into());
    let mut whisper = local_tool(Path::new(&cli))
        .args(["-t", "2", "-m"])
        .arg(model)
        .args(["-l", "auto", "-dl", "-f", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut wav = audio.stdout.take().ok_or_else(uncertain)?.take(WAV_LIMIT);
    let mut input = whisper.stdin.take().ok_or_else(uncertain)?;
    let mut diagnostics = whisper.stderr.take().ok_or_else(uncertain)?.take(65537);
    let mut log = Vec::new();
    let (bytes, size) = tokio::try_join!(
        async move { tokio::io::copy(&mut wav, &mut input).await },
        diagnostics.read_to_end(&mut log)
    )?;
    if !(PCM_BYTES..WAV_LIMIT).contains(&bytes)
        || size > 65536
        || !audio.wait().await?.success()
        || !whisper.wait().await?.success()
    {
        return Err(uncertain());
    }
    evidence(&log)
}

async fn probe(ffmpeg: &Path, path: &Path) -> Result<(f64, bool)> {
    let output = monarr_probe::ffprobe(
        &ffmpeg.with_file_name("ffprobe"),
        path,
        monarr_probe::Profile::Metadata,
    )
    .await
    .map_err(|_| uncertain())?;
    let data: Value = serde_json::from_slice(&output.stdout).map_err(|_| uncertain())?;
    let streams = data["streams"].as_array().ok_or_else(uncertain)?;
    let duration = data["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| d.is_finite())
        .ok_or_else(uncertain)?;
    if !output.status.success()
        || streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .count()
            != 1
        || !streams
            .iter()
            .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
    {
        return Err(uncertain());
    }
    Ok((duration, wanted::matching_audio_only(&data, "ru")))
}

struct PartialRemux(PathBuf);

impl Drop for PartialRemux {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn verify(ffmpeg: &Path, path: &Path) -> Result<()> {
    let _guard = ONE_MODEL.lock().await;
    let model = std::env::var_os("MONARR_WHISPER_MODELS")
        .map(PathBuf::from)
        .map(|dir| dir.join("ggml-base.bin"))
        .filter(|p| p.is_absolute() && p.is_file())
        .ok_or_else(|| {
            MonarrError::Config(
                "Russian speech verification requires ggml-base.bin in MONARR_WHISPER_MODELS."
                    .into(),
            )
        })?;
    let original = StorageEngine::inspect_file(path)?;
    let (duration, tagged) = probe(ffmpeg, path).await?;
    let mut samples = Vec::with_capacity(STARTS.len() + EXTRA.len());
    for start in STARTS.into_iter().chain(EXTRA) {
        if f64::from(start + WINDOW) > duration {
            continue;
        }
        // Always finish the primary screen. Never use a second pass to
        // override clear evidence of a different language.
        if !STARTS.contains(&start) && confirmed(&samples) {
            break;
        }
        let result =
            tokio::time::timeout(Duration::from_secs(20), sample(ffmpeg, path, &model, start))
                .await
                .map_err(|_| uncertain())??;
        if result == Evidence::Other {
            return Err(MonarrError::Policy(
                "Conflicting speech language in the Russian episode.".into(),
            ));
        }
        samples.push((start, result));
    }
    if !confirmed(&samples) || StorageEngine::inspect_file(path)? != original {
        return Err(uncertain());
    }
    if tagged {
        return Ok(());
    }

    // Only rewrite fresh, private wanted media. In particular, receipt replay
    // may point at an installed library file, which must never be replaced.
    let dir = path.parent().ok_or_else(uncertain)?;
    if original.nlink != 1
        || !dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with("wanted-"))
        || dir
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            != Some(".staging")
        || std::fs::canonicalize(path)? != path
    {
        return Err(uncertain());
    }
    let format = match path.extension().and_then(|s| s.to_str()) {
        Some("mp4") => "mp4",
        Some("mkv") => "matroska",
        Some("webm") => "webm",
        _ => return Err(uncertain()),
    };
    let temp = PartialRemux(dir.join(format!(".speech-{}.part", Uuid::new_v4())));
    let status = decoder(ffmpeg)
        .args(["-n", "-i"])
        .arg(path)
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-metadata:s:a:0",
            "language=rus",
            "-f",
            format,
        ])
        .arg(&temp.0)
        .status()
        .await?;
    if !status.success() {
        return Err(uncertain());
    }
    let (length, corrected) = probe(ffmpeg, &temp.0).await?;
    if !corrected
        || (length - duration).abs() > 1.0
        || StorageEngine::inspect_file(path)? != original
        || std::fs::canonicalize(path)? != path
    {
        return Err(uncertain());
    }
    std::fs::rename(&temp.0, path)?;
    Ok(())
}

pub(super) async fn verify_russian(ffmpeg: &Path, path: &Path) -> Result<()> {
    let file = std::path::absolute(path)?;
    tokio::time::timeout(Duration::from_secs(180), verify(ffmpeg, &file))
        .await
        .map_err(|_| uncertain())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_confident_russian_votes_and_other_confident_speech_vetoes() {
        let detect = |result: &str| {
            evidence(
                format!(
                    "model loaded\nwhisper_full_with_state: auto-detected language: {result}\n"
                )
                .as_bytes(),
            )
            .unwrap()
        };
        let mut samples = vec![
            (103, detect("ru (p = 0.984082)")),
            (148, detect("ru (p = 0.899999)")),
            (200, detect("zh (p = 0.32)")),
        ];
        assert!(!confirmed(&samples));
        samples.push((123, detect("ru (p = 0.998000)")));
        assert!(!confirmed(&samples));
        samples.push((40, detect("ru (p = 0.900000)")));
        assert!(confirmed(&samples));
        samples.push((244, detect("en (p = 0.80)")));
        assert!(!confirmed(&samples));
        assert_eq!(detect("ko (p = 0.99)"), Evidence::Other);
    }

    #[test]
    fn missing_malformed_or_duplicate_detections_fail_closed() {
        let prefix = "whisper_full_with_state: auto-detected language: ru (p = ";
        for p in ["unknown", "-0.01", "NaN", "inf", "1.01"] {
            assert!(evidence(format!("{prefix}{p})").as_bytes()).is_err());
        }
        assert!(evidence(b"").is_err());
        assert!(evidence(format!("{prefix}1)\n{prefix}1)").as_bytes()).is_err());
    }
}
