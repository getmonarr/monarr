//! Local audio proof for a pinned Russian episode. The uploader, title and
//! container tags cannot establish which dub is actually in the selected stream.
use super::publication::ReviewedFile;
use super::*;
use monarr_storage::{FileIdentity, StorageEngine};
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

// Dialogue often continues immediately after a positive window. Sample
// either side of that passage before searching farther away. Keep a hard
// bound on work and never follow a long upload into the next story.
fn next_cut(samples: &[(u32, Evidence)], duration: f64) -> Option<u32> {
    let fresh = |start: &u32| {
        (40..=360).contains(start)
            && f64::from(start + WINDOW) <= duration
            && !samples.iter().any(|(old, _)| old == start)
    };
    if let Some(at) = STARTS.into_iter().find(fresh) {
        return Some(at);
    }
    if confirmed(samples)
        || samples.iter().any(|(_, v)| *v == Evidence::Other)
        || samples.len() >= STARTS.len() + EXTRA.len() + 4
    {
        return None;
    }
    let adjacent = samples
        .iter()
        .rev()
        .filter(|(_, v)| *v == Evidence::Russian)
        .flat_map(|(at, _)| [at + WINDOW, at.saturating_sub(WINDOW)]);
    adjacent.chain(EXTRA).find(fresh)
}

// Require exactly one result per invocation. An invalid result is a failed
// check, not a low-confidence vote that can be discarded.
fn detection(log: &[u8]) -> Result<(&str, f64)> {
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
    Ok((lang, p))
}

fn evidence(log: &[u8]) -> Result<Evidence> {
    let (lang, p) = detection(log)?;
    Ok(match lang {
        "ru" if p >= 0.90 => Evidence::Russian,
        "ru" => Evidence::Inconclusive,
        _ if p >= 0.80 => Evidence::Other,
        _ => Evidence::Inconclusive,
    })
}

// The short classifier sometimes assigns a character voice a different
// language. Escalate a single disputed window only after the complete primary
// screen. The disputed audio cannot count towards the three supporting cuts.
fn disputed_window(samples: &[(u32, Evidence)]) -> Result<Option<u32>> {
    let conflict =
        || MonarrError::Policy("Conflicting speech language in the Russian episode.".into());
    let mut disputed = samples.iter().filter(|(_, v)| *v == Evidence::Other);
    let Some(&(at, _)) = disputed.next() else {
        return Ok(None);
    };
    if disputed.next().is_some() || !STARTS.contains(&at) {
        return Err(conflict());
    }
    let mut last: Option<u32> = None;
    let mut count = 0;
    for &(offset, ref vote) in samples {
        if *vote == Evidence::Russian
            && STARTS.contains(&offset)
            && offset.abs_diff(at) >= WINDOW
            && last.is_none_or(|p| offset >= p + WINDOW)
        {
            count += 1;
            last = Some(offset);
        }
    }
    if count < 3 {
        return Err(conflict());
    }
    Ok(Some(at))
}

// Only accept an independently transcribed, high-confidence Russian result
// on the same cut. Do not force a language or record the transcript.
fn reviewed(log: &[u8], transcript: &[u8]) -> Result<Evidence> {
    let (lang, p) = detection(log)?;
    if lang != "ru" || p < 0.98 {
        return Ok(Evidence::Other);
    }
    let text = std::str::from_utf8(transcript)
        .map_err(|_| uncertain())?
        .to_lowercase();
    if !text.chars().all(|c| {
        matches!(
            c,
            'а'..='я' | 'ё' | '.' | ',' | '?' | '!' | ':' | '-' | '—' | '–' | '«' | '»' | '…'
        ) || c.is_whitespace()
    }) || [
        "музык",
        "субтитр",
        "продолжение следует",
        "редактор",
        "подпис",
        "аплодисмент",
        "смех",
        "благодарим за просмотр",
        "спасибо за просмотр",
        "реклам",
        "перевод",
        "заставк",
        "песн",
        "звучит",
    ]
    .iter()
    .any(|v| text.contains(v))
    {
        return Ok(Evidence::Other);
    }
    let words: std::collections::HashSet<_> = text
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| w.chars().count() >= 2)
        .collect();
    Ok(if words.len() >= 4 {
        Evidence::Russian
    } else {
        Evidence::Other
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

async fn sample(
    ffmpeg: &Path,
    path: &Path,
    model: &Path,
    start: u32,
    review: bool,
) -> Result<Evidence> {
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
    let mut cmd = local_tool(Path::new(&cli));
    cmd.args(["-t", "2", "-m"]).arg(model).args(["-l", "auto"]);
    if review {
        // With stdin as input, whisper-cli inherits "-" as its output
        // basename and suppresses the console transcript. Supply a basename
        // without enabling any file output. Only the bounded pipe is read.
        cmd.args(["-nt", "-of", "review", "-bs", "1", "-bo", "1"]);
    } else {
        cmd.arg("-dl");
    }
    let mut whisper = cmd
        .args(["-f", "-"])
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut wav = audio.stdout.take().ok_or_else(uncertain)?.take(WAV_LIMIT);
    let mut input = whisper.stdin.take().ok_or_else(uncertain)?;
    let mut diagnostics = whisper.stderr.take().ok_or_else(uncertain)?.take(65537);
    let mut output = whisper.stdout.take().ok_or_else(uncertain)?.take(8193);
    let mut transcript = Vec::new();
    let mut log = Vec::new();
    let (bytes, size, length) = tokio::try_join!(
        async move { tokio::io::copy(&mut wav, &mut input).await },
        diagnostics.read_to_end(&mut log),
        output.read_to_end(&mut transcript)
    )?;
    if !(PCM_BYTES..WAV_LIMIT).contains(&bytes)
        || size > 65536
        || length > 8192
        || !audio.wait().await?.success()
        || !whisper.wait().await?.success()
    {
        return Err(uncertain());
    }
    if review {
        reviewed(&log, &transcript)
    } else {
        evidence(&log)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AudioFormat {
    rate: u32,
    channels: u32,
}

impl AudioFormat {
    fn from_stream(stream: &Value) -> Option<Self> {
        let rate = stream["sample_rate"].as_str()?.parse().ok()?;
        let channels = u32::try_from(stream["channels"].as_u64()?).ok()?;
        (rate > 0 && channels > 0).then_some(Self { rate, channels })
    }

    fn complete(self, bytes: u64, expected: u64, duration: f64) -> bool {
        let frame = u64::from(self.channels) * 4;
        let seconds = (bytes / frame) as f64 / f64::from(self.rate);
        bytes > 0
            && bytes.is_multiple_of(frame)
            && (seconds - expected as f64).abs() <= 3.0
            && (seconds - duration).abs() <= 3.0
    }
}

struct Probe {
    duration: f64,
    tagged: bool,
    audio: Option<AudioFormat>,
}

async fn probe(ffmpeg: &Path, path: &Path) -> Result<Probe> {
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
    let mut tracks = streams.iter().filter(|s| s["codec_type"] == "audio");
    let track = tracks.next().ok_or_else(uncertain)?;
    if !output.status.success()
        || tracks.next().is_some()
        || !streams
            .iter()
            .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
    {
        return Err(uncertain());
    }
    Ok(Probe {
        duration,
        tagged: wanted::matching_audio_only(&data, "ru"),
        audio: AudioFormat::from_stream(track),
    })
}

// Bind listening to the entire selected track. Do not downmix or resample
// here: two different dubs must not share a review through their preview.
async fn pcm_digest(ffmpeg: &Path, path: &Path, info: &Probe, expected: u64) -> Result<String> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    let format = info.audio.ok_or_else(uncertain)?;
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut decoder = decoder(ffmpeg)
            .arg("-i")
            .arg(path)
            .args([
                "-map",
                "0:a:0",
                "-vn",
                "-c:a",
                "pcm_s32le",
                "-f",
                "s32le",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut pcm = decoder.stdout.take().ok_or_else(uncertain)?;
        let mut buffer = vec![0; 64 * 1024];
        let mut bytes = 0;
        let mut hash = Sha256::new();
        loop {
            let n = pcm.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            if bytes > MAX_BYTES {
                return Err(uncertain());
            }
            hash.update(&buffer[..n]);
        }
        if !decoder.wait().await?.success() || !format.complete(bytes, expected, info.duration) {
            return Err(uncertain());
        }
        Ok(hex::encode(hash.finalize()))
    })
    .await
    .map_err(|_| uncertain())?
}

struct PartialRemux(PathBuf);

impl Drop for PartialRemux {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn automatic(
    ffmpeg: &Path,
    path: &Path,
    model: &Path,
    duration: f64,
    original: &FileIdentity,
) -> Result<()> {
    let mut samples = Vec::with_capacity(STARTS.len() + EXTRA.len());
    while let Some(start) = next_cut(&samples, duration) {
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            sample(ffmpeg, path, model, start, false),
        )
        .await
        .map_err(|_| uncertain())??;
        samples.push((start, result));
    }
    if let Some(start) = disputed_window(&samples)? {
        let large = model.with_file_name("ggml-large-v3-turbo-q5_0.bin");
        if !large.is_file() || StorageEngine::inspect_file(path)? != *original {
            return Err(uncertain());
        }
        let decision = tokio::time::timeout(
            Duration::from_secs(240),
            sample(ffmpeg, path, &large, start, true),
        )
        .await
        .map_err(|_| uncertain())??;
        if decision != Evidence::Russian {
            return Err(MonarrError::Policy(
                "Conflicting speech language in the Russian episode.".into(),
            ));
        }
        // Exclude this cut entirely from the positive count.
        samples.retain(|(at, _)| *at != start);
    }
    if !confirmed(&samples) {
        return Err(uncertain());
    }
    Ok(())
}

fn staging_dir<'a>(path: &'a Path, original: &FileIdentity) -> Result<&'a Path> {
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
    Ok(dir)
}

async fn checked_pcm(
    ffmpeg: &Path,
    path: &Path,
    info: &Probe,
    identity: &FileIdentity,
    expected: u64,
    digest: &str,
) -> Result<ReviewedFile> {
    staging_dir(path, identity)?;
    if StorageEngine::inspect_file(path)? != *identity {
        return Err(uncertain());
    }
    let before = ReviewedFile::capture(path).await?;
    let actual = pcm_digest(ffmpeg, path, info, expected).await?;
    let after = ReviewedFile::capture(path).await?;
    staging_dir(path, identity)?;
    if before != after || actual != digest || StorageEngine::inspect_file(path)? != *identity {
        return Err(uncertain());
    }
    Ok(after)
}

async fn verify(
    ffmpeg: &Path,
    path: &Path,
    review: Option<&super::SpeechReview>,
) -> Result<Option<ReviewedFile>> {
    let guard = ONE_MODEL.lock().await;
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
    let info = probe(ffmpeg, path).await?;
    let listened = if let Some(review) = review {
        staging_dir(path, &original)?;
        let expected = review.duration();
        if (info.duration - expected as f64).abs() > 3.0 {
            return Err(uncertain());
        }
        // A listener must hear every flagged passage, even if an earlier cut
        // would have stopped automatic verification. A failed cut is fatal.
        let mut conflicts = Vec::new();
        for start in STARTS.into_iter().chain(EXTRA) {
            if f64::from(start + WINDOW) > info.duration {
                return Err(uncertain());
            }
            let result = tokio::time::timeout(
                Duration::from_secs(20),
                sample(ffmpeg, path, &model, start, false),
            )
            .await
            .map_err(|_| uncertain())??;
            if result == Evidence::Other {
                conflicts.push(start);
            }
        }
        drop(guard);
        conflicts.sort_unstable();
        let digest = pcm_digest(ffmpeg, path, &info, expected).await?;
        staging_dir(path, &original)?;
        if StorageEngine::inspect_file(path)? != original {
            return Err(uncertain());
        }
        review
            .listen(path, &digest, &conflicts, info.tagged)
            .await?;
        let checked = checked_pcm(ffmpeg, path, &info, &original, expected, &digest).await?;
        if info.tagged {
            return Ok(Some(checked));
        }
        Some((expected, digest))
    } else {
        automatic(ffmpeg, path, &model, info.duration, &original).await?;
        None
    };
    if StorageEngine::inspect_file(path)? != original {
        return Err(uncertain());
    }
    if info.tagged {
        return Ok(None);
    }
    let dir = staging_dir(path, &original)?;
    let format = match path.extension().and_then(|s| s.to_str()) {
        Some("mp4") => "mp4",
        Some("mkv") => "matroska",
        Some("webm") => "webm",
        _ => return Err(uncertain()),
    };
    let temp = PartialRemux(dir.join(format!(".speech-{}.part", Uuid::new_v4())));
    let mut remux_cmd = decoder(ffmpeg);
    remux_cmd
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
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(120), remux_cmd.status())
        .await
        .map_err(|_| uncertain())??;
    if !status.success() {
        return Err(uncertain());
    }
    let remux = probe(ffmpeg, &temp.0).await?;
    if !remux.tagged || (remux.duration - info.duration).abs() > 1.0 {
        return Err(uncertain());
    }
    let reviewed_output = if let Some((expected, digest)) = listened {
        let output = StorageEngine::inspect_file(&temp.0)?;
        if remux.audio != info.audio || (remux.duration - expected as f64).abs() > 3.0 {
            return Err(uncertain());
        }
        checked_pcm(ffmpeg, &temp.0, &remux, &output, expected, &digest).await?;
        Some((expected, digest, output))
    } else {
        None
    };
    if StorageEngine::inspect_file(path)? != original || std::fs::canonicalize(path)? != path {
        return Err(uncertain());
    }
    std::fs::rename(&temp.0, path)?;
    if let Some((expected, digest, output)) = reviewed_output {
        // Rename may update ctime. Capture the publication binding on the
        // final staged name, after verifying the temporary copy separately.
        return checked_pcm(ffmpeg, path, &remux, &output, expected, &digest)
            .await
            .map(Some);
    }
    Ok(None)
}

pub(super) async fn verify_russian(
    ffmpeg: &Path,
    path: &Path,
    review: Option<&super::SpeechReview>,
) -> Result<Option<ReviewedFile>> {
    let file = std::path::absolute(path)?;
    let timeout = Duration::from_secs(if review.is_some() { 1200 } else { 420 });
    tokio::time::timeout(timeout, verify(ffmpeg, &file, review))
        .await
        .map_err(|_| uncertain())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listening_requires_complete_audio_at_the_original_rate_and_channel_count() {
        let stream = json!({"sample_rate":"48000","channels":2});
        let format = AudioFormat::from_stream(&stream).unwrap();
        let second = 48_000 * 2 * 4;
        assert!(format.complete(439 * second, 439, 439.1));
        assert!(format.complete(436 * second, 439, 439.0));
        assert!(!format.complete(439 * second - 1, 439, 439.0));
        assert!(!format.complete(435 * second, 439, 439.0));
        assert!(!format.complete(443 * second, 439, 439.0));
        assert!(!format.complete(439 * second / 2, 439, 439.0));
        assert!(AudioFormat::from_stream(&json!({"sample_rate":"0","channels":2})).is_none());
    }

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
    fn only_one_disputed_cut_with_three_independent_primary_confirmations() {
        use Evidence::*;
        let mut samples = vec![
            (103, Russian),
            (148, Russian),
            (166, Russian),
            (200, Inconclusive),
            (244, Other),
            (265, Russian),
        ];
        assert!(disputed_window(&samples).is_err());
        samples.push((333, Russian));
        assert_eq!(disputed_window(&samples).unwrap(), Some(244));
        samples.push((359, Other));
        assert!(disputed_window(&samples).is_err());
    }
    #[test]
    fn independent_review_requires_confident_unprompted_dialogue() {
        let check = |detect: &str, text: &str| {
            reviewed(
                format!("whisper_full_with_state: auto-detected language: {detect}\n").as_bytes(),
                text.as_bytes(),
            )
            .unwrap()
        };
        let good = "Куда же мы пойдём сегодня?";
        let ru = "ru (p = 0.998270)";
        assert_eq!(check(ru, good), Evidence::Russian);
        for wrong in [
            "",
            "Ах ах ах ах ах",
            "Играет весёлая музыка на улице",
            "Всем спасибо за просмотр",
            "Куда же мы пойдём? 歌",
            "Куда же мы пойдём сегодня? Stop",
        ] {
            assert_eq!(check(ru, wrong), Evidence::Other);
        }
        assert_eq!(check("ru (p = 0.979999)", good), Evidence::Other);
        assert_eq!(check("zh (p = 0.998270)", good), Evidence::Other);
        assert!(reviewed(b"", good.as_bytes()).is_err());
    }

    #[test]
    fn disjoint_continuation_waits_for_every_primary_cut_and_respects_vetoes() {
        use Evidence::*;
        let mut votes = vec![
            (103, Russian),
            (148, Inconclusive),
            (200, Inconclusive),
            (244, Inconclusive),
            (293, Inconclusive),
        ];
        assert_eq!(next_cut(&votes, 430.), Some(333));
        votes.push((333, Inconclusive));
        assert_eq!(next_cut(&votes, 430.), Some(133));
        votes.push((133, Inconclusive));
        assert_eq!(next_cut(&votes, 430.), Some(73));
        votes.push((73, Other));
        assert_eq!(next_cut(&votes, 430.), None);
        assert!(!confirmed(&votes));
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
