//! Local audio proof for a pinned Russian episode. The uploader, title and
//! container tags cannot establish which dub is actually in the selected stream.
use super::publication::ReviewedFile;
use super::*;
use monarr_probe::decode::{speech_checkpoint, speech_directory};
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

// One bounded worker response per complete window.
fn evidence(line: &str) -> Result<Evidence> {
    let (lang, p) = line
        .strip_suffix('\n')
        .filter(|_| line.len() <= 64)
        .and_then(|s| s.split_once(' '))
        .ok_or_else(uncertain)?;
    classify(lang, p.parse().map_err(|_| uncertain())?)
}

fn classify(lang: &str, p: f64) -> Result<Evidence> {
    if !(2..=3).contains(&lang.len())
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
fn reviewed_text(lang: &str, p: f64, transcript: &[u8]) -> Result<Evidence> {
    classify(lang, p)?;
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

fn window(samples: &[i16], start: u32) -> Result<&[i16]> {
    let lo = (start as usize).checked_mul(16_000).ok_or_else(uncertain)?;
    samples
        .get(lo..)
        .and_then(|tail| tail.get(..WINDOW as usize * 16_000))
        .ok_or_else(uncertain)
}

// A missing preferred precision can select another installed representation
// of the same model family. Never skip an invalid installed checkpoint.
fn verifier(dir: &Path, independent: bool) -> Result<PathBuf> {
    let keys: &[&str] = if independent {
        &[
            "large-v3-turbo-q5_0",
            "large-v3-turbo",
            "large-v3-turbo-q8_0",
            "large-v3-turbo-q5_1",
        ]
    } else {
        &["base", "base-q5_1", "base-q8_0", "base-q5_0"]
    };
    for key in keys {
        if (*key == "base" && dir.join("base.apr").symlink_metadata().is_ok())
            || dir
                .join(format!("ggml-{key}.bin"))
                .symlink_metadata()
                .is_ok()
        {
            return speech_checkpoint(dir, key)
                .map_err(|why| MonarrError::Config(format!("{key}: {why}")));
        }
    }
    let family = if independent {
        "Large v3 Turbo"
    } else {
        "Base"
    };
    Err(MonarrError::Config(format!(
        "Russian speech verification requires multilingual {family} weights in MONARR_WHISPER_MODELS."
    )))
}

fn native_worker(model: &Path, mode: &str) -> Result<tokio::process::Child> {
    Ok(Command::new(std::env::current_exe()?)
        .env_clear()
        .env("RAYON_NUM_THREADS", "2")
        .env("VECLIB_MAXIMUM_THREADS", "1")
        .env(
            "MONARR_SPEECH_BACKEND",
            monarr_probe::decode::speech_backend()
                .map_err(|why| MonarrError::Config(why.into()))?,
        )
        .arg("speech-worker")
        .arg(model)
        .arg(mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?)
}

async fn native_review(cut: &[i16], model: &Path) -> Result<Evidence> {
    use tokio::io::AsyncWriteExt;
    monarr_kernel::memory::check_model_headroom(monarr_probe::decode::TURBO_SPEECH_MIB)?;
    let mut worker = native_worker(model, "review")?;
    let mut input = worker.stdin.take().ok_or_else(uncertain)?;
    let bytes = cut.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    input.write_all(&bytes).await?;
    drop(input);
    let mut response = Vec::new();
    let len = worker
        .stdout
        .take()
        .ok_or_else(uncertain)?
        .take(16385)
        .read_to_end(&mut response)
        .await?;
    if len > 16384 || !worker.wait().await?.success() {
        return Err(uncertain());
    }
    let (language, p, transcript): (String, f64, String) =
        serde_json::from_slice(&response).map_err(|_| uncertain())?;
    if transcript.len() > 8192 {
        return Err(uncertain());
    }
    reviewed_text(&language, p, transcript.as_bytes())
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
        let file = path.to_owned();
        let stop = tokio_util::sync::CancellationToken::new();
        let _guard = stop.clone().drop_guard();
        let native = tokio::task::spawn_blocking(move || {
            let mut hash = Sha256::new();
            monarr_probe::decode::original_s32(
                &file,
                format.rate,
                format.channels,
                MAX_BYTES,
                |block| hash.update(block),
                || stop.is_cancelled(),
            )
            .map(|bytes| (bytes, hash.finalize()))
        })
        .await
        .map_err(|_| uncertain())?;
        if let Ok((bytes, digest)) = native {
            if !format.complete(bytes, expected, info.duration) {
                return Err(uncertain());
            }
            return Ok(hex::encode(digest));
        }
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

// Reuse one model process and at most 390 seconds of PCM for all short cuts.
// An unsuccessful worker or invalid response always fails the verification.
struct Detector {
    samples: Vec<i16>,
    worker: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: tokio::io::BufReader<tokio::process::ChildStdout>,
}

impl Detector {
    async fn open(ffmpeg: &Path, path: &Path, model: &Path) -> Result<Self> {
        monarr_kernel::memory::check_model_headroom(monarr_probe::decode::BASE_SPEECH_MIB)?;
        let file = path.to_owned();
        let stop = tokio_util::sync::CancellationToken::new();
        let _guard = stop.clone().drop_guard();
        let samples = tokio::task::spawn_blocking(move || {
            monarr_probe::decode::speech_prefix(&file, 390, || stop.is_cancelled())
        })
        .await
        .map_err(|_| uncertain())?;
        let samples = match samples {
            Ok(data) => data,
            Err(_) => {
                // Unsupported inputs still use the local decoder fallback.
                let mut child = decoder(ffmpeg)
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
                        "390",
                        "-c:a",
                        "pcm_s16le",
                        "-f",
                        "s16le",
                        "pipe:1",
                    ])
                    .stdout(Stdio::piped())
                    .spawn()?;
                let mut bytes = Vec::new();
                const LIMIT: u64 = 390 * 16000 * 2;
                let length = child
                    .stdout
                    .take()
                    .ok_or_else(uncertain)?
                    .take(LIMIT + 1)
                    .read_to_end(&mut bytes)
                    .await?;
                if length == 0
                    || length as u64 > LIMIT
                    || !length.is_multiple_of(2)
                    || !child.wait().await?.success()
                {
                    return Err(uncertain());
                }
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes)
                    .collect()
            }
        };
        monarr_kernel::memory::check_model_headroom(monarr_probe::decode::BASE_SPEECH_MIB)?;
        let mut worker = native_worker(model, "detect")?;
        let input = worker.stdin.take().ok_or_else(uncertain)?;
        let output = tokio::io::BufReader::new(worker.stdout.take().ok_or_else(uncertain)?);
        Ok(Self {
            samples,
            worker,
            input,
            output,
        })
    }

    async fn vote(&mut self, start: u32) -> Result<Evidence> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let cut = window(&self.samples, start)?;
        let bytes = cut.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        // The first vote also waits for the model to load. A contended CPU
        // can take over two minutes. The whole job still has a hard deadline.
        tokio::time::timeout(Duration::from_secs(240), async {
            self.input.write_all(&bytes).await?;
            let mut line = String::new();
            (&mut self.output).take(65).read_line(&mut line).await?;
            evidence(&line)
        })
        .await
        .map_err(|_| uncertain())?
    }

    async fn finish(mut self) -> Result<Vec<i16>> {
        drop(self.input);
        tokio::time::timeout(Duration::from_secs(5), async {
            if self.output.read(&mut [0]).await? != 0 || !self.worker.wait().await?.success() {
                return Err(uncertain());
            }
            Ok(self.samples)
        })
        .await
        .map_err(|_| uncertain())?
    }
}

async fn automatic(
    ffmpeg: &Path,
    path: &Path,
    model: &Path,
    duration: f64,
    original: &FileIdentity,
) -> Result<()> {
    let mut classifier = Detector::open(ffmpeg, path, model).await?;
    let mut samples = Vec::with_capacity(STARTS.len() + EXTRA.len());
    while let Some(start) = next_cut(&samples, duration) {
        let result = classifier.vote(start).await?;
        samples.push((start, result));
    }
    let pcm = classifier.finish().await?;
    if let Some(start) = disputed_window(&samples)? {
        let large = verifier(model.parent().ok_or_else(uncertain)?, true)?;
        if StorageEngine::inspect_file(path)? != *original {
            return Err(uncertain());
        }
        let decision = tokio::time::timeout(
            Duration::from_secs(240),
            native_review(window(&pcm, start)?, &large),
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
    model: &Path,
    review: Option<&super::SpeechReview>,
) -> Result<Option<ReviewedFile>> {
    let guard = monarr_probe::decode::SPEECH_WORKER.lock().await;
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
        let mut classifier = Detector::open(ffmpeg, path, model).await?;
        let mut conflicts = Vec::new();
        for start in STARTS.into_iter().chain(EXTRA) {
            if f64::from(start + WINDOW) > info.duration {
                return Err(uncertain());
            }
            let result = classifier.vote(start).await?;
            if result == Evidence::Other {
                conflicts.push(start);
            }
        }
        drop(classifier.finish().await?);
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
        automatic(ffmpeg, path, model, info.duration, &original).await?;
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
    let (temp, native) = {
        let input = path.to_owned();
        let stop = tokio_util::sync::CancellationToken::new();
        let _guard = stop.clone().drop_guard();
        tokio::time::timeout(
            Duration::from_secs(120),
            tokio::task::spawn_blocking(move || {
                let copied = monarr_probe::decode::copy_with_audio_language(
                    &input,
                    &temp.0,
                    *b"rus",
                    || stop.is_cancelled(),
                )?;
                Ok::<_, std::io::Error>((temp, copied))
            }),
        )
        .await
        .map_err(|_| uncertain())?
        .map_err(|_| uncertain())??
    };
    if !native {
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
    let directory = speech_directory(cfg!(feature = "native-speech"))
        .map_err(|why| MonarrError::Config(why.into()))?;
    let model = verifier(&directory, false)?;
    // Include waiting for the model queue in the overall review timeout.
    let timeout = Duration::from_secs(1200);
    tokio::time::timeout(timeout, verify(ffmpeg, &file, &model, review))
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
        let detect = |result: &str| evidence(&format!("{result}\n")).unwrap();
        let mut samples = vec![
            (103, detect("ru 0.984082")),
            (148, detect("ru 0.899999")),
            (200, detect("zh 0.32")),
        ];
        assert!(!confirmed(&samples));
        samples.push((123, detect("ru 0.998000")));
        assert!(!confirmed(&samples));
        samples.push((40, detect("ru 0.900000")));
        assert!(confirmed(&samples));
        samples.push((244, detect("en 0.80")));
        assert!(!confirmed(&samples));
        assert_eq!(detect("ko 0.99"), Evidence::Other);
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
        let check =
            |lang: &str, p: f64, text: &str| reviewed_text(lang, p, text.as_bytes()).unwrap();
        let good = "Куда же мы пойдём сегодня?";
        assert_eq!(check("ru", 0.998270, good), Evidence::Russian);
        for wrong in [
            "",
            "Ах ах ах ах ах",
            "Играет весёлая музыка на улице",
            "Всем спасибо за просмотр",
            "Куда же мы пойдём? 歌",
            "Куда же мы пойдём сегодня? Stop",
        ] {
            assert_eq!(check("ru", 0.998270, wrong), Evidence::Other);
        }
        assert_eq!(check("ru", 0.979999, good), Evidence::Other);
        assert_eq!(check("zh", 0.998270, good), Evidence::Other);
        assert!(reviewed_text("", 1., good.as_bytes()).is_err());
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
        for p in ["unknown", "-0.01", "NaN", "inf", "1.01"] {
            assert!(evidence(&format!("ru {p}\n")).is_err());
        }
        for line in ["", "ru 1", "ru 1\nru 1\n", "en 1 extra\n"] {
            assert!(evidence(line).is_err());
        }
    }
}
