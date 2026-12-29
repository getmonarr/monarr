//! Fresh-process speech benchmark. Time model loading and captioning or language detection.
//! Only run with trusted local programs, model, mono 16 kHz WAV and optional transcript.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

const USAGE: &str =
    "speech_benchmark --monarr FILE [--monarr-metal] [--baseline FILE] [--reference FILE ...] \
    [--metal-reference FILE] [--reference-veclib-threads N] --model FILE --audio FILE \
    (--text FILE | --detect-language) \
    [--language en] [--threads 2] [--runs 3] [--warmups 1] [--order balanced|rotate]\nSupply at least one reference. \
    CPU reference vecLib threads default to --threads.\nMonarr and the baseline request CPU. \
    --monarr-metal also runs the same --monarr executable on Metal and requires confirmation.\n\
    Language detection requires multilingual Base, exactly 30 seconds and the expected --language.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Monarr,
    MonarrMetal,
    CpuReference,
    MetalReference,
}

impl Kind {
    fn monarr_backend(self) -> Option<&'static str> {
        match self {
            Self::Monarr => Some("cpu"),
            Self::MonarrMetal => Some("metal"),
            Self::CpuReference | Self::MetalReference => None,
        }
    }

    fn model_arg(self) -> &'static str {
        if self.monarr_backend().is_some() {
            "speech-worker"
        } else {
            "-m"
        }
    }
}

struct Engine {
    label: String,
    kind: Kind,
    path: PathBuf,
    warmup_runs: Vec<Value>,
    runs: Vec<Value>,
}

enum Task {
    Captions(Vec<String>),
    Detect { pcm: Vec<u8> },
}

struct Bench {
    engines: Vec<Engine>,
    model: PathBuf,
    audio: PathBuf,
    task: Task,
    language: String,
    threads: String,
    reference_veclib_threads: String,
    runs: usize,
    warmups: usize,
    balanced: bool,
}

impl Bench {
    fn environment(&self, kind: Kind) -> BTreeMap<&str, &str> {
        let veclib = if kind == Kind::CpuReference {
            self.reference_veclib_threads.as_str()
        } else {
            "1"
        };
        let mut env = BTreeMap::from([
            ("PATH", ""),
            ("LC_ALL", "C"),
            ("RAYON_NUM_THREADS", self.threads.as_str()),
            ("OMP_NUM_THREADS", self.threads.as_str()),
            ("OPENBLAS_NUM_THREADS", self.threads.as_str()),
            // Monarr splits large matrices across Rayon. ggml submits a whole plane to BLAS.
            ("VECLIB_MAXIMUM_THREADS", veclib),
        ]);
        if let Some(backend) = kind.monarr_backend() {
            env.insert("MONARR_SPEECH_BACKEND", backend);
        }
        env
    }

    fn args_after_model(&self, kind: Kind) -> Vec<&str> {
        let detect = matches!(self.task, Task::Detect { .. });
        if kind.monarr_backend().is_some() {
            return vec![if detect { "detect" } else { &self.language }];
        }
        let mut args = vec!["-t", &self.threads, "-p", "1"];
        if kind == Kind::CpuReference {
            args.push("-ng");
        }
        if detect {
            args.extend(["--detect-language", "-f", "-"]);
            return args;
        }
        args.extend([
            "-l",
            &self.language,
            "-bs",
            "1",
            "-bo",
            "1",
            "-tp",
            "0",
            "-nf",
            "-osrt",
            "-of",
            "captions",
            "-f",
            "speech.wav",
        ]);
        args
    }
}

fn options() -> Result<Bench> {
    let (mut monarr, mut baseline, mut model, mut audio, mut text) = (None, None, None, None, None);
    let mut references = Vec::new();
    let mut monarr_metal = false;
    let mut detect = false;
    let mut metal = None;
    let mut reference_veclib_threads = None;
    let mut balanced = true;
    let (mut runs, mut warmups, mut threads, mut language) = (3, 1, 2usize, "en".to_string());
    let mut args = env::args_os().skip(1);
    while let Some(key) = args.next() {
        if key == "--detect-language" {
            ensure!(!detect, USAGE);
            detect = true;
            continue;
        }
        if key == "--monarr-metal" {
            ensure!(!monarr_metal, USAGE);
            monarr_metal = true;
            continue;
        }
        let v = args.next().context(USAGE)?;
        let value = || v.to_str().context(USAGE);
        let file = || -> Result<PathBuf> {
            let path = fs::canonicalize(&v)?;
            ensure!(path.is_file(), "expected a regular file");
            Ok(path)
        };
        match key.to_str().context(USAGE)? {
            "--monarr" => monarr = Some(file()?),
            "--baseline" => baseline = Some(file()?),
            "--reference" => references.push(file()?),
            "--metal-reference" if metal.is_none() => metal = Some(file()?),
            "--reference-veclib-threads" => reference_veclib_threads = Some(value()?.parse()?),
            "--model" => model = Some(file()?),
            "--audio" => audio = Some(file()?),
            "--text" => text = Some(file()?),
            "--language" => language = value()?.to_owned(),
            "--threads" => threads = value()?.parse()?,
            "--runs" => runs = value()?.parse()?,
            "--warmups" => warmups = value()?.parse()?,
            "--order" => {
                balanced = match value()? {
                    "balanced" => true,
                    "rotate" => false,
                    _ => bail!(USAGE),
                }
            }
            _ => bail!(USAGE),
        }
    }
    ensure!(
        (1..=1000).contains(&runs) && warmups <= 1000 && (1..=64).contains(&threads),
        USAGE
    );
    ensure!(
        language.len() == 2 && language.bytes().all(|c| c.is_ascii_lowercase()),
        USAGE
    );
    ensure!(!references.is_empty() || metal.is_some(), USAGE);
    let reference_veclib_threads = reference_veclib_threads.unwrap_or(threads);
    ensure!((1..=64).contains(&reference_veclib_threads), USAGE);
    let mut engines = Vec::new();
    let mut add = |label: String, kind, path| {
        engines.push(Engine {
            label,
            kind,
            path,
            warmup_runs: Vec::new(),
            runs: Vec::new(),
        })
    };
    let monarr = monarr.context(USAGE)?;
    add("monarr".into(), Kind::Monarr, monarr.clone());
    if monarr_metal {
        add("monarr_metal".into(), Kind::MonarrMetal, monarr);
    }
    if let Some(old) = baseline {
        add("baseline".into(), Kind::Monarr, old);
    }
    for (i, path) in references.into_iter().enumerate() {
        add(
            if i == 0 {
                "reference".into()
            } else {
                format!("reference_{}", i + 1)
            },
            Kind::CpuReference,
            path,
        );
    }
    if let Some(path) = metal {
        add("reference_metal".into(), Kind::MetalReference, path);
    }
    let task = match (detect, text) {
        (true, None) => Task::Detect { pcm: Vec::new() },
        (false, Some(path)) => {
            let expected = words(&fs::read_to_string(path)?);
            ensure!(!expected.is_empty(), "empty reference transcript");
            Task::Captions(expected)
        }
        _ => bail!(USAGE),
    };
    Ok(Bench {
        engines,
        model: model.context(USAGE)?,
        audio: audio.context(USAGE)?,
        task,
        language,
        threads: threads.to_string(),
        reference_veclib_threads: reference_veclib_threads.to_string(),
        runs,
        warmups,
        balanced,
    })
}

fn hex(hash: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(hash.len() * 2);
    for byte in hash {
        write!(&mut out, "{byte:02x}").expect("write to string");
    }
    out
}

fn digest(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut f = fs::File::open(path)?;
    let mut buf = [0; 65536];
    loop {
        let count = f.read(&mut buf)?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
    }
    Ok(hex(&hasher.finalize()))
}

// Keep contractions as one word and ignore punctuation and letter case.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

// Levenshtein distance in words. Report insertions even if WER exceeds 100%.
fn errors(expected: &[String], actual: &[String]) -> usize {
    let mut costs: Vec<usize> = (0..=expected.len()).collect();
    for (j, observed) in actual.iter().enumerate() {
        let mut diagonal = costs[0];
        costs[0] = j + 1;
        for (i, word) in expected.iter().enumerate() {
            let cost =
                (diagonal + usize::from(word != observed)).min(1 + costs[i].min(costs[i + 1]));
            diagonal = costs[i + 1];
            costs[i + 1] = cost;
        }
    }
    costs[expected.len()]
}

fn milliseconds(t: &str) -> Result<u64> {
    let parts: Vec<_> = t.trim().split([':', ',']).collect();
    ensure!(parts.len() == 4 && parts[3].len() == 3, "invalid cue time");
    let n = parts
        .iter()
        .map(|x| x.parse::<u64>())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        n[0] < 10000 && n[1] < 60 && n[2] < 60 && n[3] < 1000,
        "invalid cue range"
    );
    Ok(((n[0] * 60 + n[1]) * 60 + n[2]) * 1000 + n[3])
}

fn score(srt: &str, expected: &[String], duration_ms: u64) -> Result<Value> {
    let (mut count, mut last, mut overlaps, mut invalid) = (0, 0, 0, 0);
    let mut actual = Vec::new();
    for block in srt
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .split("\n\n")
    {
        if block.trim().is_empty() {
            continue;
        }
        let mut lines = block.trim().lines();
        lines
            .next()
            .context("missing cue index")?
            .trim()
            .parse::<usize>()?;
        let (start, end) = lines
            .next()
            .and_then(|v| v.split_once(" --> "))
            .context("missing cue times")?;
        let (start, end) = (milliseconds(start)?, milliseconds(end)?);
        overlaps += usize::from(start < last);
        invalid += usize::from(end <= start);
        last = last.max(end);
        count += 1;
        for line in lines {
            actual.extend(words(line));
        }
    }
    let wrong = errors(expected, &actual);
    Ok(json!({
        "words": actual.len(),
        "word_errors": wrong,
        "wer": wrong as f64 / expected.len() as f64,
        "transcript_sha256": hex(&Sha256::digest(actual.join(" "))),
        "cues": count,
        "last_ms": last,
        "overshoot_ms": last.saturating_sub(duration_ms),
        "invalid_cues": invalid,
        "overlaps": overlaps,
        "timing_valid": count > 0 && invalid == 0 && overlaps == 0 && last <= duration_ms
    }))
}

fn resource_usage(stderr: &str, rss_unit_bytes: u64) -> Result<(f64, u64)> {
    let time = |key| {
        stderr
            .lines()
            .rev()
            .find_map(|s| s.strip_prefix(key)?.trim().parse::<f64>().ok())
            .context("missing time data")
    };
    let cpu = time("user ")? + time("sys ")?;
    let rss = stderr
        .lines()
        .rev()
        .find(|s| s.ends_with("maximum resident set size"))
        .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
        .and_then(|n| n.checked_mul(rss_unit_bytes))
        .context("missing peak RSS")?;
    Ok((cpu, rss))
}

#[cfg(any(target_os = "macos", test))]
fn mac_counters(stderr: &str, row: &mut Value) {
    // Only read the resource table after time -lp's final system CPU line.
    for line in stderr.lines().rev().take_while(|s| !s.starts_with("sys ")) {
        let Some((n, label)) = line.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        let key = match label.trim() {
            "involuntary context switches" => "involuntary_context_switches",
            "instructions retired" => "instructions_retired",
            "cycles elapsed" => "cycles_elapsed",
            _ => continue,
        };
        if let Ok(value) = n.parse::<u64>() {
            row[key] = json!(value);
        }
    }
}

fn monarr_metal_selected(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|line| line == "monarr-speech-backend=metal")
}

// whisper.cpp can continue with CPU inference after a failed GPU initialization.
fn metal_selected(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let Some(device) = line
            .strip_prefix("whisper_backend_init_gpu: using ")
            .and_then(|s| s.strip_suffix(" backend"))
        else {
            return false;
        };
        // The v1.9.6 device name is MTL0. Older builds use Metal.
        device
            .strip_prefix("MTL")
            .or_else(|| device.strip_prefix("Metal"))
            .is_some_and(|id| id.bytes().all(|c| c.is_ascii_digit()))
    }) && !stderr.contains("whisper_backend_init_gpu: failed to initialize")
}

// Monarr returns a single language vote on stdout. whisper.cpp logs its
// detection to stderr and exits before text generation in detection mode.
fn detection(native: bool, stdout: &[u8], stderr: &str, expected: &str) -> Result<Value> {
    let (language, confidence) = if native {
        std::str::from_utf8(stdout)?
            .trim()
            .split_once(' ')
            .context("missing worker language vote")?
    } else {
        ensure!(stdout.is_empty(), "unexpected output in detection mode");
        let mut votes = stderr.lines().filter_map(|line| {
            line.strip_prefix("whisper_full_with_state: auto-detected language: ")?
                .strip_suffix(')')?
                .split_once(" (p = ")
        });
        let vote = votes.next().context("missing reference language vote")?;
        ensure!(votes.next().is_none(), "multiple reference language votes");
        vote
    };
    let p = confidence.parse::<f64>()?;
    ensure!(language == expected, "incorrect detected language");
    ensure!((0.0..=1.0).contains(&p), "invalid confidence");
    Ok(json!({"language": language, "confidence": p}))
}

fn measure(b: &Bench, engine: &Engine, seconds: f64) -> Result<Value> {
    let mut scratch = tempfile::Builder::new();
    scratch.prefix("monarr-speech-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = scratch.tempdir()?;
    let mut cmd = Command::new("/usr/bin/time");
    let native = engine.kind.monarr_backend().is_some();
    match &b.task {
        Task::Captions(_) => {
            fs::copy(&b.audio, dir.path().join("speech.wav"))?;
            cmd.stdin(Stdio::null()).stdout(Stdio::null());
        }
        Task::Detect { pcm } => {
            // Both detectors read the same samples from stdin. Only the CLI
            // needs the WAV header. Prepare both streams outside the timer.
            let input = dir.path().join("input");
            if native {
                fs::write(&input, pcm)?;
            } else {
                fs::copy(&b.audio, &input)?;
            }
            cmd.stdin(fs::File::open(input)?).stdout(Stdio::piped());
        }
    }
    let rss_unit_bytes = if cfg!(target_os = "macos") {
        cmd.arg("-lp");
        1
    } else if cfg!(target_os = "linux") {
        cmd.args(["-f", "\nuser %U\nsys %S\n%M maximum resident set size"]);
        1024
    } else {
        bail!("requires macOS time or GNU time on Linux")
    };
    cmd.current_dir(dir.path())
        .env_clear()
        .envs(b.environment(engine.kind))
        .arg(&engine.path)
        .arg(engine.kind.model_arg())
        .arg(&b.model)
        .args(b.args_after_model(engine.kind));
    let start = Instant::now();
    let output = cmd.output()?;
    let wall = start.elapsed().as_secs_f64();
    // Child output may contain private transcripts or filesystem paths.
    ensure!(
        output.status.success(),
        "{} failed ({})",
        engine.label,
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    if engine.kind == Kind::MonarrMetal {
        ensure!(
            monarr_metal_selected(&stderr),
            "monarr_metal did not confirm a Metal backend"
        );
    } else if engine.kind == Kind::MetalReference {
        ensure!(
            metal_selected(&stderr),
            "reference_metal did not confirm a Metal backend"
        );
    }
    let (cpu, rss) = resource_usage(&stderr, rss_unit_bytes)?;
    let mut row = match &b.task {
        Task::Captions(expected) => {
            let srt =
                fs::read_to_string(dir.path().join("captions.srt")).context("missing captions")?;
            score(&srt, expected, (seconds * 1000.).round() as u64)?
        }
        Task::Detect { .. } => detection(native, &output.stdout, &stderr, &b.language)?,
    };
    row["wall_seconds"] = json!(wall);
    row["cpu_seconds"] = json!(cpu);
    row["rtf"] = json!(wall / seconds);
    row["cpu_rtf"] = json!(cpu / seconds);
    row["peak_rss_bytes"] = json!(rss);
    #[cfg(target_os = "macos")]
    mac_counters(&stderr, &mut row);
    Ok(row)
}

fn median(rows: &[Value], key: &str) -> f64 {
    let mut values: Vec<_> = rows.iter().map(|v| v[key].as_f64().unwrap()).collect();
    values.sort_by(f64::total_cmp);
    (values[(values.len() - 1) / 2] + values[values.len() / 2]) * 0.5
}

// A Williams design pairs every engine with every possible immediate
// predecessor within a round. Use n rounds for even n, or n rotations plus
// their reversals for odd n. Warmups have their own schedule.
fn balanced_index(count: usize, round: usize, position: usize) -> usize {
    let reverse = count % 2 == 1 && (round / count) % 2 == 1;
    let column = if reverse {
        count - 1 - position
    } else {
        position
    };
    let offset = if column % 2 == 1 {
        column.div_ceil(2)
    } else {
        count - column / 2
    };
    (round + offset) % count
}

fn main() -> Result<()> {
    if env::args_os().nth(1).is_some_and(|v| v == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut b = options()?;
    let mut wav = hound::WavReader::open(&b.audio)?;
    let spec = wav.spec();
    ensure!(
        spec.channels == 1
            && spec.sample_rate == 16000
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int
            && wav.duration() > 0,
        "expected mono 16 kHz PCM16"
    );
    let seconds = f64::from(wav.duration()) / 16000.;
    if matches!(b.task, Task::Detect { .. }) {
        ensure!(
            wav.duration() == 480_000,
            "detection needs exactly 30 seconds"
        );
    }
    let mut pcm = Sha256::new();
    for sample in wav.samples::<i16>() {
        let bytes = sample?.to_le_bytes();
        pcm.update(bytes);
        if let Task::Detect { pcm } = &mut b.task {
            pcm.extend_from_slice(&bytes);
        }
    }
    let first_reference = b
        .engines
        .iter()
        .find(|e| e.kind.monarr_backend().is_none())
        .context(USAGE)?;
    let mut report = json!({
        "host": {"os": env::consts::OS, "arch": env::consts::ARCH},
        "order": if b.balanced { "balanced" } else { "rotate" },
        "harness_sha256": digest(&env::current_exe()?)?,
        "seconds": seconds,
        "language": b.language,
        "threads": b.threads.parse::<usize>()?,
        "environment": b.environment(Kind::Monarr),
        "reference_args_after_model": b.args_after_model(first_reference.kind),
        "reference_veclib_threads": b.reference_veclib_threads.parse::<usize>()?,
        "runs": b.runs,
        "warmups": b.warmups,
        "model_sha256": digest(&b.model)?,
        "wav_sha256": digest(&b.audio)?,
        "pcm_sha256": hex(&pcm.finalize()),
        "engines": {}
    });
    let metric = match &b.task {
        Task::Captions(expected) => {
            report["task"] = json!("transcribe");
            report["expected_words"] = json!(expected.len());
            report["expected_sha256"] = json!(hex(&Sha256::digest(expected.join(" "))));
            "wer"
        }
        Task::Detect { .. } => {
            report["task"] = json!("detect");
            "confidence"
        }
    };
    let count = b.engines.len();
    for round in 0..b.warmups + b.runs {
        for position in 0..count {
            let i = if b.balanced {
                balanced_index(
                    count,
                    round.checked_sub(b.warmups).unwrap_or(round),
                    position,
                )
            } else {
                (round + position) % count
            };
            let mut row = measure(&b, &b.engines[i], seconds)?;
            row["position"] = json!(position + 1);
            if round >= b.warmups {
                row["round"] = json!(round + 1 - b.warmups);
                b.engines[i].runs.push(row);
            } else {
                row["round"] = json!(round + 1);
                b.engines[i].warmup_runs.push(row);
            }
        }
    }
    for engine in &b.engines {
        let mut summary = json!({});
        for key in [
            "wall_seconds",
            "cpu_seconds",
            "rtf",
            "cpu_rtf",
            metric,
            "peak_rss_bytes",
        ] {
            summary[key] = json!(median(&engine.runs, key));
        }
        report["engines"][&engine.label] = json!({
            "program_sha256": digest(&engine.path)?,
            "environment": b.environment(engine.kind),
            "arg_before_model": engine.kind.model_arg(),
            "args_after_model": b.args_after_model(engine.kind),
            "gpu_requested": matches!(engine.kind, Kind::MonarrMetal | Kind::MetalReference),
            "median": summary,
            "warmup_runs": engine.warmup_runs,
            "runs": engine.runs
        });
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_positions_and_predecessors_in_each_complete_block() {
        for n in 2..=7 {
            let repeats = 1 + n % 2;
            let mut positions = vec![vec![0; n]; n];
            let mut pairs = positions.clone();
            for r in 0..n * repeats {
                let order: Vec<_> = (0..n).map(|p| balanced_index(n, r, p)).collect();
                for (p, &index) in order.iter().enumerate() {
                    positions[index][p] += 1;
                }
                for w in order.windows(2) {
                    pairs[w[0]][w[1]] += 1;
                }
            }
            for i in 0..n {
                assert_eq!(positions[i], vec![repeats; n]);
                for j in 0..n {
                    assert_eq!(pairs[i][j], if i == j { 0 } else { repeats });
                }
            }
        }
    }

    #[test]
    fn detection_requires_one_correct_vote_without_transcription() {
        let line = "whisper_full_with_state: auto-detected language: en (p = 0.9)\n";
        assert_eq!(
            detection(false, b"", line, "en").unwrap(),
            detection(true, b"en 0.9\n", "", "en").unwrap()
        );
        assert!(detection(false, b"words", line, "en").is_err());
        assert!(detection(false, b"", &line.repeat(2), "en").is_err());
        assert!(detection(true, b"en NaN", "", "en").is_err());
        assert!(detection(true, b"fr 0.9", "", "en").is_err());
    }

    #[test]
    fn monarr_requires_its_own_exact_metal_marker() {
        let marker = "monarr-speech-backend=metal";
        assert!(monarr_metal_selected(&format!("log\n{marker}\nsys 0.1\n")));
        assert!(!monarr_metal_selected(&format!("log {marker}\n")));
        assert!(!monarr_metal_selected(&format!("{marker} fallback\n")));
        assert!(!monarr_metal_selected("monarr-speech-backend=cpu"));
        assert!(!monarr_metal_selected(
            "whisper_backend_init_gpu: using MTL0 backend"
        ));
        assert!(!metal_selected(marker));
    }

    #[test]
    fn refuses_silent_metal_fallback() {
        let selected = "whisper_backend_init_gpu: using MTL0 backend\n";
        assert!(metal_selected(selected));
        assert!(metal_selected(
            "whisper_backend_init_gpu: using Metal backend"
        ));
        assert!(!metal_selected(
            "whisper_backend_init_gpu: using CUDA0 backend"
        ));
        assert!(!metal_selected("whisper_backend_init_gpu: no GPU found"));
        assert!(!metal_selected(&format!(
            "{selected}whisper_backend_init_gpu: failed to initialize MTL0 backend"
        )));
    }

    #[test]
    fn reads_child_cpu_and_peak_bytes() -> Result<()> {
        let gnu = "user 99\nworker log\nuser 2.25\nsys 0.50\n65536 maximum resident set size\n";
        let mac = "real 1.80\nuser 2.25\nsys 0.50\n    67108864  maximum resident set size\n";
        assert_eq!(resource_usage(gnu, 1024)?, (2.75, 67_108_864));
        assert_eq!(resource_usage(mac, 1)?, (2.75, 67_108_864));
        Ok(())
    }

    #[test]
    fn optional_mac_counters_ignore_child_logs_and_missing_fields() {
        let mut row = json!({});
        mac_counters(
            "999  cycles elapsed\nsys 0.29\n 79  voluntary context switches\n",
            &mut row,
        );
        assert_eq!(row, json!({}));
        mac_counters("sys 0.29\n 13686  involuntary context switches\n 12562226271  instructions retired\n 9467906895  cycles elapsed\n", &mut row);
        assert_eq!(
            row,
            json!({
                "involuntary_context_switches": 13686,
                "instructions_retired": 12562226271u64,
                "cycles_elapsed": 9467906895u64
            })
        );
    }

    #[test]
    fn score_preserves_errors_and_overlong_reference() -> Result<()> {
        let report = score(
            "\u{feff}1\r\n00:00:00,000 --> 00:00:03,250\r\nDON’T, stop stop.\r\n",
            &words("Don't stop!"),
            3100,
        )?;
        assert_eq!(report["word_errors"], 1);
        assert_eq!(report["wer"], 0.5);
        assert_eq!(report["overshoot_ms"], 150);
        assert_eq!(report["timing_valid"], false);
        assert_eq!(errors(&words("always keep this"), &words("keep that")), 2);
        Ok(())
    }
}
