//! Invoked in the caption job's private working directory and resource lease.
use anyhow::{ensure, Result};
use std::{
    fs,
    io::{self, BufReader, Read, Write},
    path::Path,
};
mod decoder;
mod encoder;
mod ggml;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod gpu;
mod math;
mod matrix;
mod model;
use model::{Model, Weights};

const HZ: u64 = 16_000;

fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3600000,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

// Keep the clock in samples across all cuts. Only round an absolute boundary
// to milliseconds when serializing it to SRT.
fn cue_millis(first: u64, count: u64, local: usize) -> u64 {
    let sample = first + (local as u64).min(count);
    (sample * 1000 + HZ / 2) / HZ
}

// The Linux launcher checks host and cgroup headroom before starting
// the worker. On Apple Silicon both processors share physical memory.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn check_memory(bytes: u64) -> Result<()> {
    let mut system =
        sysinfo::System::new().map_err(|_| anyhow::anyhow!("memory information unavailable"))?;
    system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
    let available = system.total_memory().saturating_sub(system.used_memory());
    ensure!(
        available >= bytes + (512 << 20),
        "insufficient memory for speech"
    );
    Ok(())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn cpu_workspace(width: usize, layers: usize) -> u64 {
    (width * (12 * encoder::STEPS + 2 * layers * (encoder::STEPS + 512))) as u64 * 4
}

pub fn run(model: &Path, language: &str) -> Result<()> {
    ensure!(
        matches!(language, "detect" | "review")
            || (language.len() == 2 && language.bytes().all(|b| b.is_ascii_lowercase())),
        "invalid language"
    );
    let backend = monarr_probe::decode::speech_backend().map_err(anyhow::Error::msg)?;
    ensure!(
        matches!(language, "detect" | "review")
            || whisper_apr::detection::SUPPORTED_LANGUAGES.contains(&language),
        "unsupported transcription language"
    );
    let file = monarr_probe::regular_file_nofollow(model)?
        .ok_or_else(|| anyhow::anyhow!("invalid speech model"))?;
    let filename = model
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let profile = monarr_probe::decode::SpeechModel::from_filename(filename)
        .ok_or_else(|| anyhow::anyhow!("unsupported speech model"))?;
    let len = file.metadata()?.len();
    ensure!(
        (64..=profile.max_bytes).contains(&len),
        "invalid speech model size"
    );
    ensure!(
        language != "detect" || profile.kind == 2,
        "multilingual Base model required"
    );
    ensure!(
        language != "review" || profile.kind == 12,
        "independent Turbo verifier model required"
    );
    let detect = language == "detect";
    let ggml = model.extension().is_some_and(|s| s == "bin");
    let mut engine = {
        let reader = file.take(len + 1);
        let weights = if ggml {
            let mode = match (detect, backend) {
                (true, _) => ggml::Load::Languages,
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                (false, "auto" | "metal") => ggml::Load::Compact {
                    fallback: backend == "auto",
                },
                _ => ggml::Load::Full,
            };
            ggml::load(BufReader::new(reader), filename, mode)?
        } else {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                let schema = ggml::schema(
                    profile.width,
                    profile.encoder_layers,
                    profile.decoder_layers,
                    profile.mels,
                    profile.tokens,
                );
                let workspace = cpu_workspace(profile.width, profile.decoder_layers);
                check_memory(ggml::storage_bytes(&schema, 0) + workspace.max(len))?;
            }
            let mut reader = reader;
            let mut data = vec![0; usize::try_from(len)?];
            reader.read_exact(&mut data)?;
            ensure!(reader.read(&mut [0])? == 0, "speech model size changed");
            Weights::apr(&data, profile)?
        };
        ensure!(
            detect || !weights.vocab.is_empty(),
            "missing speech vocabulary"
        );
        decoder::Engine::new(Model::new(weights, profile, detect)?, backend)?
    };
    if matches!(language, "detect" | "review") {
        return classify(
            &mut engine,
            io::stdin().lock(),
            io::stdout().lock(),
            language == "review",
        );
    }
    let mut audio = hound::WavReader::open("speech.wav")?;
    let spec = audio.spec();
    ensure!(
        spec.channels == 1
            && spec.sample_rate == 16000
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "expected mono 16 kHz PCM"
    );
    let mut samples = audio.samples::<i16>().peekable();
    let mut out = fs::File::create_new("captions.srt")?;
    let mut offset = 0u64;
    let mut cues = 0;
    const WINDOW: usize = 30 * HZ as usize;
    let mut chunk = Vec::with_capacity(WINDOW);
    let mut retry = false;
    loop {
        for sample in samples.by_ref().take(WINDOW - chunk.len()) {
            chunk.push(f32::from(sample?) / 32768.);
        }
        if chunk.is_empty() {
            break;
        }
        let mut segments = engine.transcribe(&chunk, language)?;
        let more = samples.peek().is_some();
        let advance = window_advance(&chunk, &mut segments, more, retry);
        retry = !more || advance < WINDOW / 2;
        let count = advance as u64;
        for seg in segments {
            let text = seg.text.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                continue;
            }
            ensure!(seg.end >= seg.start, "invalid speech timestamps");
            let start = cue_millis(offset, count, seg.start);
            let end = cue_millis(offset, count, seg.end);
            if end <= start {
                continue;
            }
            cues += 1;
            writeln!(
                out,
                "{cues}\n{} --> {}\n{text}\n",
                timestamp(start),
                timestamp(end)
            )?;
        }
        offset += count;
        chunk.drain(..advance);
    }
    ensure!(cues > 0, "no speech detected");
    Ok(())
}

// Commit through the last complete cue. If an utterance touches the right
// edge, give it the next window's context before publishing it. Bound the
// overlap so pathological timestamps cannot keep the worker on one phrase.
fn window_advance(samples: &[f32], cues: &mut Vec<decoder::Cue>, more: bool, retry: bool) -> usize {
    let len = samples.len();
    let Some(last) = cues.last() else { return len };
    let end = last.end.min(len);
    if more && end >= len / 2 {
        if end == len && cues.len() >= 2 {
            let previous = cues[cues.len() - 2].end;
            // After a long pause the previous cue can be too far back.
            // Restart at the last opening timestamp in that case.
            let resume = if previous < len / 2 {
                last.start
            } else {
                previous
            };
            if (len / 2..len).contains(&resume) {
                cues.pop();
                return resume;
            }
        }
        return end;
    }

    // Some models predict end-of-text several seconds before the recording
    // ends. Give uncaptioned audio one more pass. Ignore up to 100 ms of
    // trailing consonants and require a 100 ms block within 20 dB of the
    // recording's mean energy. A quiet tail never incurs a second encode.
    const BLOCK: usize = HZ as usize / 10;
    if !retry && end > 0 && len - end >= 5 * BLOCK {
        let power = |data: &[f32]| math::dot(data, data) / data.len() as f32;
        let threshold = power(samples) * 0.01;
        if samples[end + BLOCK..]
            .as_chunks::<BLOCK>()
            .0
            .iter()
            .any(|block| power(block) > threshold)
        {
            return end;
        }
    }
    len
}

// Fixed-size windows on a private, bounded pipe. Reuse the model for the
// entire episode and never expose audio or a transcript in diagnostic output.
fn classify(
    engine: &mut decoder::Engine,
    mut input: impl Read,
    mut output: impl Write,
    review: bool,
) -> Result<()> {
    const WINDOW: usize = 30 * HZ as usize * 2;
    let mut bytes = vec![0u8; WINDOW];
    for _ in 0..19 {
        if input.read(&mut bytes[..1])? == 0 {
            break;
        }
        input.read_exact(&mut bytes[1..])?;
        let samples = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| f32::from(i16::from_le_bytes([p[0], p[1]])) / 32768.)
            .collect::<Vec<_>>();
        let (language, p, transcript) = engine.window(&samples, |window| {
            let (language, p) = window.detect()?;
            ensure!(
                (2..=3).contains(&language.len())
                    && language.bytes().all(|c| c.is_ascii_lowercase())
                    && (0.0..=1.0).contains(&p),
                "invalid detection"
            );
            // Never prompt a conflicting or ambiguous cut to produce Russian.
            let transcript = if review && language == "ru" && p >= 0.98 {
                window
                    .transcribe(samples.len(), &language)?
                    .into_iter()
                    .map(|cue| cue.text)
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                String::new()
            };
            Ok((language, p, transcript))
        })?;
        if review {
            ensure!(transcript.len() <= 8192, "oversized review transcript");
            serde_json::to_writer(&mut output, &(language, p, transcript))?;
            output.flush()?;
            return Ok(());
        }
        writeln!(output, "{language} {p}")?;
        output.flush()?;
    }
    ensure!(!review, "missing disputed window");
    Ok(())
}

// Full multilingual models share the same first 99 language tokens.
// Detection-only Base keeps those rows and the preceding start token.
fn language_rows(tokens: usize) -> Result<std::ops::Range<usize>> {
    match tokens {
        100 => Ok(1..100),
        51865 | 51866 => Ok(50259..50358),
        _ => anyhow::bail!("invalid Whisper vocabulary"),
    }
}

fn language_vote(logits: &[f32]) -> Result<(String, f32)> {
    let languages = whisper_apr::detection::SUPPORTED_LANGUAGES;
    ensure!(languages.len() == 99, "unexpected language table");
    let mut scores = logits[language_rows(logits.len())?].to_vec();
    // Include the relocated v3 Cantonese token in the language softmax.
    // Omitting it can inflate confidence in a different language.
    if logits.len() == 51866 {
        scores.push(logits[51865]);
    }
    ensure!(
        scores.iter().all(|v| v.is_finite()),
        "invalid language logits"
    );
    let (index, peak) = scores
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .ok_or_else(|| anyhow::anyhow!("missing language logits"))?;
    let p = 1. / scores.iter().map(|score| (score - peak).exp()).sum::<f32>();
    let language = languages.get(index).copied().unwrap_or("yue");
    Ok((language.to_owned(), p))
}

#[test]
fn speech_votes_use_all_language_tokens_without_task_or_timestamps() {
    let mut logits = vec![0.; 51865];
    logits[50263] = 12.;
    logits[50359] = 42.;
    logits[51864] = 32.;
    let (language, p) = language_vote(&logits).unwrap();
    assert_eq!(language, "ru");
    assert!(p > 0.99);
    assert_eq!(language_vote(&logits[50258..50358]).unwrap(), (language, p));
    logits.push(18.);
    assert_eq!(language_vote(&logits).unwrap().0, "yue");
    logits[50259] = f32::NAN;
    assert!(language_vote(&logits).is_err());
}

#[test]
fn speech_cue_boundaries_keep_absolute_samples() {
    let first = 60 * 60 * HZ + 7;
    assert_eq!(cue_millis(first, 1, 0), 3_600_000);
    assert_eq!(cue_millis(first, 1, 480_000), 3_600_001);
    assert_eq!(cue_millis(first + 1, 30 * HZ, 0), 3_600_001);
}

#[test]
fn incomplete_window_retries_only_uncommitted_audio() {
    let cue = |start, end| decoder::Cue {
        start,
        end,
        text: "words".into(),
    };
    let mut audio = vec![0.25; 480_000];
    let mut cues = vec![cue(0, 400_000)];
    assert_eq!(window_advance(&audio, &mut cues, false, false), 400_000);
    assert_eq!(window_advance(&audio, &mut cues, false, true), 480_000);
    audio[400_000..].fill(0.001);
    assert_eq!(window_advance(&audio, &mut cues, false, false), 480_000);
    cues.push(cue(400_000, 480_000));
    assert_eq!(window_advance(&audio, &mut cues, true, false), 400_000);
    assert_eq!(cues.len(), 1);
    let mut spaced = vec![cue(0, 80_000), cue(288_000, 480_000)];
    assert_eq!(window_advance(&audio, &mut spaced, true, false), 288_000);
    assert_eq!(spaced.len(), 1);
    assert_eq!(
        window_advance(&audio, &mut Vec::new(), true, false),
        480_000
    );
}
