//! Developer-only comparison using generated, two-second local files.
//! Run in release mode. See docs/MEDIA_BENCHMARK.md for the methodology.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File},
    path::Path,
    process::{Command, Output},
    time::Instant,
};

const WIDTHS: [(&str, &str); 2] = [("360p", "640x360"), ("1080p", "1920x1080")];
const FRAMES: u64 = 48;
const SECONDS: f64 = 2.0;
const RATE: usize = 48_000;
// Mark the first and last portions of the clip with a non-musical swept test
// signal. Silence in between exposes drift, codec delay and accidental mutes.
const SIGNAL: &str = "0.35*sin(2*PI*(270*t+440*t*t*t))*between(mod(t\\,1)\\,0.12\\,0.83)";

fn worker(task: &str, input: &str, output: &str) -> Result<()> {
    match task {
        "decode" => {
            let report = monarr_probe::verify::verify(File::open(input)?, || false)?;
            ensure!(
                report["audio_samples"].as_u64().unwrap_or_default() >= 95_000
                    && report["video_frames"] == FRAMES,
                "partial Rust decode: {report}"
            );
            println!("{report}");
        }
        "copy" => {
            let opts = monarr_probe::transcode::Options::new("copy", "mkv")?;
            let mut dst = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(output)?;
            monarr_probe::transcode::convert(File::open(input)?, &mut dst, &opts, || false)?;
        }
        "ac3" | "eac3" => {
            let mut audio = monarr_probe::audio::AudioEncoder::open(File::open(input)?, 0, 0.)?;
            ensure!(
                audio.sample_rate() == RATE as u32 && audio.channels() == 2,
                "unexpected AAC layout"
            );
            audio.write_adts(File::create_new(output)?)?;
        }
        "h264" => {
            let mut opts = monarr_probe::transcode::Options::new("h264", "mp4")?;
            opts.quality = Some(23);
            opts.preset = Some("veryfast".into());
            let mut dst = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(output)?;
            let count =
                monarr_probe::transcode::convert(File::open(input)?, &mut dst, &opts, || false)?;
            ensure!(count == FRAMES, "partial H.264 encode, {count} frames");
        }
        _ => bail!("unknown benchmark worker"),
    }
    Ok(())
}

fn run(cmd: &mut Command) -> Result<Output> {
    let out = cmd
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("running {cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn ff(bin: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(dir).args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-xerror",
        "-filter_threads",
        "1",
        "-filter_complex_threads",
        "1",
        "-threads",
        "1",
    ]);
    cmd
}

fn fixture(bin: &Path, dir: &Path, size: &str) -> Result<()> {
    let video = format!("testsrc2=size={size}:rate=24:duration=2");
    let audio = format!("aevalsrc={SIGNAL}|{SIGNAL}:s=48000:d=2");
    run(ff(bin, dir).args([
        "-f",
        "lavfi",
        "-i",
        &video,
        "-f",
        "lavfi",
        "-i",
        &audio,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-g",
        "24",
        "-threads:v",
        "1",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-threads:a",
        "1",
        "-fflags",
        "+bitexact",
        "-movflags",
        "+faststart",
        "input.mp4",
    ]))?;
    // Place the sweep in the centre channel. A downmix that throws away
    // dialogue and keeps only the front pair produces silence and fails.
    let surround = format!("aevalsrc=0|0|{SIGNAL}|0|0|0:c=5.1:s=48000:d=2");
    for codec in ["ac3", "eac3"] {
        run(ff(bin, dir).args([
            "-i",
            "input.mp4",
            "-f",
            "lavfi",
            "-i",
            &surround,
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "copy",
            "-c:a",
            codec,
            "-threads:a",
            "1",
            "-b:a",
            "384k",
            &format!("{codec}.mkv"),
        ]))?;
    }
    Ok(())
}

fn reference(bin: &Path, dir: &Path, task: &str, input: &str, output: &str) -> Command {
    let mut cmd = ff(bin, dir);
    if matches!(task, "ac3" | "eac3") {
        cmd.args(["-drc_scale", "0"]);
    }
    cmd.args(["-i", input, "-threads", "1"]);
    match task {
        "decode" => cmd.args([
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-progress",
            "pipe:1",
            "-f",
            "null",
            "-",
        ]),
        "copy" => cmd.args(["-map", "0", "-c", "copy", output]),
        "ac3" | "eac3" => cmd.args([
            "-map", "0:a:0", "-ac", "2", "-c:a", "aac", "-b:a", "192k", "-f", "adts", output,
        ]),
        "h264" => cmd.args([
            "-map",
            "0",
            "-c:v",
            "libx264",
            "-crf",
            "23",
            "-preset",
            "veryfast",
            "-threads:v",
            "1",
            "-c:a",
            "copy",
            "-movflags",
            "+faststart",
            output,
        ]),
        _ => unreachable!(),
    };
    cmd
}

// Both implementations start in a fresh process. Peak RSS is measured
// independently of the fixture generator, validator, and coordinating process.
fn measure(cmd: &Command, dir: &Path, task: &str, engine: &str, output: &str) -> Result<Value> {
    let mut wrapper = Command::new("/usr/bin/time");
    if cfg!(target_os = "macos") {
        wrapper.arg("-lp");
    } else if cfg!(target_os = "linux") {
        wrapper.args(["-f", "user %U\nsys %S\n%M maximum resident set size"]);
    } else {
        bail!("benchmark requires macOS time or GNU time on Linux");
    }
    wrapper
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("RAYON_NUM_THREADS", "1")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    let start = Instant::now();
    let result = run(&mut wrapper)?;
    let elapsed = start.elapsed().as_secs_f64();
    let stderr = String::from_utf8_lossy(&result.stderr);
    let seconds = |prefix| {
        stderr
            .lines()
            .find_map(|line| line.strip_prefix(prefix)?.trim().parse::<f64>().ok())
            .context("missing /usr/bin/time CPU data")
    };
    let cpu = seconds("user ")? + seconds("sys ")?;
    let rss = stderr
        .lines()
        .find(|line| line.ends_with("maximum resident set size"))
        .and_then(|line| line.split_whitespace().next()?.parse::<u64>().ok())
        .context("missing /usr/bin/time peak RSS")?;
    let rss_bytes = if cfg!(target_os = "macos") {
        rss
    } else {
        rss * 1024
    };
    let size = if task == "decode" {
        if engine == "ffmpeg" {
            let progress = String::from_utf8_lossy(&result.stdout);
            ensure!(
                progress.contains("progress=end")
                    && progress
                        .lines()
                        .filter_map(|line| line.strip_prefix("frame="))
                        .next_back()
                        == Some("48"),
                "incomplete reference decode"
            );
        }
        0
    } else {
        let n = fs::metadata(dir.join(output))?.len();
        ensure!(n > 0, "empty output");
        n
    };
    Ok(
        json!({"wall_s":elapsed,"cpu_s":cpu,"realtime_x":SECONDS/elapsed,"peak_rss_bytes":rss_bytes,
        "output_bytes":size,"args":cmd.get_args().map(|v|v.to_string_lossy()).collect::<Vec<_>>()}),
    )
}

fn packet_hashes(bin: &Path, dir: &Path, file: &str) -> Result<Vec<String>> {
    let out = run(ff(bin, dir).args([
        "-i",
        file,
        "-map",
        "0:v",
        "-map",
        "0:a",
        "-c",
        "copy",
        "-f",
        "streamhash",
        "-hash",
        "sha256",
        "pipe:1",
    ]))?;
    let lines = String::from_utf8(out.stdout)?
        .lines()
        .map(String::from)
        .collect::<Vec<_>>();
    ensure!(
        lines.len() == 2
            && lines[0].starts_with("0,v,SHA256=")
            && lines[1].starts_with("1,a,SHA256="),
        "missing packet hashes"
    );
    Ok(lines)
}

fn stereo(bin: &Path, dir: &Path, input: &str) -> Result<Vec<f32>> {
    let mut cmd = ff(bin, dir);
    if input.ends_with(".mkv") {
        cmd.args(["-drc_scale", "0"]);
    }
    let out = run(cmd.args([
        "-i", input, "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-f", "f32le", "pipe:1",
    ]))?;
    ensure!(
        out.stdout.len().is_multiple_of(8) && (95_000..=100_000).contains(&(out.stdout.len() / 8)),
        "unexpected stereo duration"
    );
    Ok(out
        .stdout
        .as_chunks::<8>()
        .0
        .iter()
        .map(|p| {
            let l = f32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let r = f32::from_le_bytes([p[4], p[5], p[6], p[7]]);
            (l + r) * 0.5
        })
        .collect())
}

fn audio_check(bin: &Path, dir: &Path, source: &[f32], output: &str) -> Result<Value> {
    let result = stereo(bin, dir, output)?;
    let mut correlation = 0.;
    let mut delay = 0isize;
    // Search across both marker regions. A raw AAC file has no MP4 edit
    // list to compensate encoder priming. Report that displacement explicitly.
    for offset in -2048isize..=2048 {
        let mut xy = 0.;
        let mut xx = 0.;
        let mut yy = 0.;
        for i in (2048..source.len().min(result.len()) - 2048).step_by(27) {
            let x = f64::from(source[i]);
            let y = f64::from(result[(i as isize + offset) as usize]);
            xy += x * y;
            xx += x * x;
            yy += y * y;
        }
        let score = xy / (xx * yy).sqrt();
        if score > correlation {
            correlation = score;
            delay = offset;
        }
    }
    ensure!(
        correlation > 0.70 && delay.abs() < 2048,
        "audio content mismatch or excessive delay ({correlation}, {delay})"
    );
    let (mut signal, mut error, mut power) = (0., 0., 0.);
    for (i, &sample) in source.iter().enumerate() {
        if let Some(&v) = result.get((i as isize + delay) as usize) {
            let x = f64::from(sample);
            let y = f64::from(v);
            signal += x * x;
            power += y * y;
            error += (x - y) * (x - y);
        }
    }
    Ok(
        json!({"correlation":correlation,"delay_samples":delay,"delay_ms":delay as f64/48.,
        "delay_us": (delay as f64 * 1_000_000. / RATE as f64).round() as i64,
        "snr_db":10.*(signal/error).log10(),"level_change_db":10.*(power/signal).log10(),
        "duration_samples":result.len(),
        "duration_us":(result.len() as u64 * 1_000_000 + RATE as u64 / 2) / RATE as u64,
        "duration_ms":result.len() as f64/48.}),
    )
}

fn picture_check(bin: &Path, dir: &Path, output: &str) -> Result<Value> {
    let out=run(ff(bin,dir).args(["-v","info","-i",output,"-threads","1","-i","input.mp4",
        "-filter_complex","[0:v]setpts=PTS-STARTPTS[v0];[1:v]setpts=PTS-STARTPTS[v1];[v0][v1]psnr=stats_file=psnr.log:shortest=1",
        "-an","-threads","1","-f","null","-"]))?;
    let log = String::from_utf8_lossy(&out.stderr);
    let psnr = log
        .lines()
        .rev()
        .find_map(|line| {
            line.split_once("average:")?
                .1
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
        })
        .context("missing PSNR")?;
    let stats = dir.join("psnr.log");
    let frames = fs::read_to_string(&stats)?.lines().count();
    fs::remove_file(stats)?;
    ensure!(
        frames as u64 == FRAMES && psnr > 10.,
        "failed video validation ({frames} frames, {psnr} dB)"
    );
    Ok(json!({"frames":frames,"psnr_db":psnr}))
}

fn benchmark(bin: &Path, hd: bool, reference_first: bool) -> Result<Value> {
    let order = if reference_first {
        ["ffmpeg", "rust"]
    } else {
        ["rust", "ffmpeg"]
    };
    let version = String::from_utf8(run(Command::new(bin).arg("-version"))?.stdout)?;
    let mut rows = Vec::new();
    for (label, size) in WIDTHS.into_iter().take(if hd { 2 } else { 1 }) {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fixture(bin, root, size)?;
        let original = packet_hashes(bin, root, "input.mp4")?;
        for (task, input, ext) in [
            ("decode", "input.mp4", "none"),
            ("copy", "input.mp4", "mkv"),
            ("ac3", "ac3.mkv", "aac"),
            ("eac3", "eac3.mkv", "aac"),
            ("h264", "input.mp4", "mp4"),
        ] {
            if label == "1080p" && matches!(task, "ac3" | "eac3") {
                continue;
            }
            let mut row = json!({"resolution":label,"task":task,"source_bytes":fs::metadata(root.join(input))?.len()});
            for engine in order {
                let output = format!("{task}-{engine}.{ext}");
                let cmd = if engine == "rust" {
                    let mut worker = Command::new(env::current_exe()?);
                    worker.args(["--worker", task, input, &output]);
                    worker
                } else {
                    reference(bin, root, task, input, &output)
                };
                eprintln!("{label} {task} {engine}");
                row[engine] = measure(&cmd, root, task, engine, &output)?;
            }
            // Validate after both timings, so the second implementation does
            // not benefit from a just-completed quality or packet analysis.
            let samples = if matches!(task, "ac3" | "eac3") {
                stereo(bin, root, input)?
            } else {
                Vec::new()
            };
            for engine in order {
                let output = format!("{task}-{engine}.{ext}");
                row[engine]["validation"] = match task {
                    "decode" => json!({"frames":FRAMES}),
                    "copy" => {
                        let actual = packet_hashes(bin, root, &output)?;
                        ensure!(
                            actual == original,
                            "packet copy changed payloads in {engine}"
                        );
                        json!({"stream_sha256":actual})
                    }
                    "h264" => {
                        let hashes = packet_hashes(bin, root, &output)?;
                        ensure!(hashes[1] == original[1], "video encode changed audio");
                        let mut check = picture_check(bin, root, &output)?;
                        check["audio_sha256"] = json!(hashes[1]);
                        check
                    }
                    _ => audio_check(bin, root, &samples, &output)?,
                };
            }
            eprintln!(
                "{label} {task} verified. Rust {:.4}s, FFmpeg {:.4}s",
                row["rust"]["wall_s"].as_f64().unwrap_or_default(),
                row["ffmpeg"]["wall_s"].as_f64().unwrap_or_default()
            );
            rows.push(row);
        }
    }
    Ok(
        json!({"platform":format!("{}-{}",env::consts::OS,env::consts::ARCH),
        "debug_assertions":cfg!(debug_assertions),"ffmpeg":version.lines().next(),"threads":1,"order":order,"seconds":SECONDS,"results":rows}),
    )
}

fn main() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if let [worker_flag, task, input, output] = args.as_slice() {
        if worker_flag == "--worker" {
            return worker(task, input, output);
        }
    }
    ensure!(
        args.first().is_some_and(|s| s == "--ffmpeg")
            && args.len() >= 2
            && args[2..]
                .iter()
                .all(|arg| matches!(arg.as_str(), "--1080p" | "--reference-first")),
        "usage: media_benchmark --ffmpeg /absolute/path/to/ffmpeg [--1080p] [--reference-first]"
    );
    let reference = fs::canonicalize(&args[1])?;
    ensure!(reference.is_file(), "reference executable required");
    println!(
        "{}",
        serde_json::to_string_pretty(&benchmark(
            &reference,
            args.iter().any(|arg| arg == "--1080p"),
            args.iter().any(|arg| arg == "--reference-first")
        )?)?
    );
    Ok(())
}
