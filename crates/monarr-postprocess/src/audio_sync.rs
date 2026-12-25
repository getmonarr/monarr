//! Match a single band-limited audio decode against disjoint subtitle
//! intervals. Compare exact frame rates and a bounded inferred clock rate.
//! Uncertain, clipped and ambiguous matches leave the sidecar intact.
use crate::sync_timeline::{
    check_inferred_fit, inferred_rate, rate_supported, render, timestamps, Fit, Timestamp,
    MAX_CUES, MAX_TIME, RATES, SEARCH_MS,
};
use monarr_core::{MonarrError, Result};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};

const FRAME_MS: i64 = 50;
const FRAMES_PER_SECOND: usize = 1000 / FRAME_MS as usize;
const FRAME_BYTES: usize = 8000 * 2 / FRAMES_PER_SECOND;

fn timeline(srt: &str) -> Result<Vec<Timestamp>> {
    if srt.len() > 1024 * 1024 || srt.lines().count() > 8 * MAX_CUES {
        return Err(MonarrError::Policy(
            "audio sync subtitle limit exceeded".into(),
        ));
    }
    let times = timestamps(srt)?;
    // Prefix scoring counts each frame once. Overlapping cues, too few
    // pauses and very short intervals produce unreliable energy matches.
    if times.len() < 10
        || times
            .as_chunks::<2>()
            .0
            .iter()
            .any(|cue| cue[1].ms - cue[0].ms < 200)
        || times[1..]
            .as_chunks::<2>()
            .0
            .iter()
            .any(|gap| gap[1].ms < gap[0].ms)
        || pauses(&times) < 4
    {
        return Err(MonarrError::Parse(
            "audio sync requires distinct, complete and ordered subtitle cues".into(),
        ));
    }
    Ok(times)
}

fn pauses(times: &[Timestamp]) -> usize {
    times[1..]
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|gap| gap[1].ms - gap[0].ms >= 300)
        .count()
}

async fn frame_energies(input: impl AsyncRead + Unpin, max_frames: usize) -> Result<Vec<u32>> {
    let mut reader = BufReader::new(input);
    let mut energies = Vec::with_capacity(max_frames);
    let mut buf = [0_u8; FRAME_BYTES];
    let mut filled = 0;
    loop {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            if filled % 2 != 0 {
                return Err(MonarrError::Parse("truncated 16-bit PCM".into()));
            }
            return Ok(energies);
        }
        if energies.len() >= max_frames {
            return Err(MonarrError::Policy("audio sync PCM limit exceeded".into()));
        }
        filled += n;
        if filled == buf.len() {
            let energy: u64 = buf
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| {
                    let sample = i64::from(i16::from_le_bytes([b[0], b[1]]));
                    (sample * sample) as u64
                })
                .sum();
            energies.push((energy / (FRAME_BYTES / 2) as u64) as u32);
            filled = 0;
        }
    }
}

async fn decode(bin: &str, video: &Path, seconds: i64, stream_index: u32) -> Result<Vec<u32>> {
    crate::subprocess::ensure_regular_file_nofollow(video)?;
    let mut cmd = crate::subprocess::sanitized_command(bin);
    let mut child = cmd
        .args([
            "-v",
            "error",
            "-xerror",
            "-nostdin",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            crate::subprocess::SAFE_FFPROBE_FORMAT_WHITELIST,
            "-i",
        ])
        .arg(std::path::absolute(video)?)
        .args([
            "-map",
            &format!("0:{stream_index}"),
            "-vn",
            "-sn",
            "-dn",
            "-af",
            "aresample=8000:async=1:first_pts=0,highpass=f=100,lowpass=f=3400",
            "-ac",
            "1",
            "-ar",
            "8000",
            "-t",
        ])
        .arg(seconds.to_string())
        .args(["-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut pg_guard = crate::subprocess::ProcessGroupGuard::new(&child);
    let pcm = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("FFmpeg pipe missing".into()))?;
    let target_frames = seconds as usize * FRAMES_PER_SECOND;
    // Allow brief FFmpeg aresample buffering slack past `-t <seconds>` before clamping.
    let mut energies =
        match frame_energies(pcm, target_frames.saturating_add(2 * FRAMES_PER_SECOND)).await {
            Ok(e) => e,
            Err(err) => {
                crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
                return Err(err);
            }
        };
    energies.truncate(target_frames);
    let status = match child.wait().await {
        Ok(s) => {
            pg_guard.disarm();
            s
        }
        Err(err) => {
            crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
            return Err(err.into());
        }
    };
    if !status.success() {
        return Err(MonarrError::Parse("FFmpeg audio extraction failed".into()));
    }
    Ok(energies)
}

// Estimate background and foreground levels without a single loud spike
// setting the threshold. The prefix sums count activity in constant time.
fn active_prefix(energies: &[u32]) -> Result<Vec<u32>> {
    if energies.len() < 5 * FRAMES_PER_SECOND {
        return Err(MonarrError::Parse(
            "insufficient audio for alignment".into(),
        ));
    }
    let mut values = energies.to_vec();
    let noise = *values.select_nth_unstable(energies.len() / 10).1;
    let peak = *values.select_nth_unstable(energies.len() * 9 / 10).1;
    if peak < 200 * 200 || peak < noise.saturating_mul(16) {
        return Err(MonarrError::Parse("insufficient audio contrast".into()));
    }
    let threshold = noise.saturating_mul(9).max(peak / 16).max(80 * 80);
    let mut prefix = Vec::with_capacity(energies.len() + 1);
    prefix.push(0);
    let mut count = 0;
    for &energy in energies {
        count += u32::from(energy >= threshold);
        prefix.push(count);
    }
    Ok(prefix)
}

fn frames(times: &[Timestamp], fit: Fit) -> Vec<(i64, i64)> {
    let frame = |ms| (fit.apply(ms) + FRAME_MS / 2) / FRAME_MS;
    times
        .as_chunks::<2>()
        .0
        .iter()
        .map(|cue| (frame(cue[0].ms), frame(cue[1].ms)))
        .collect()
}

fn duration(intervals: &[(i64, i64)]) -> i64 {
    intervals.iter().map(|(start, end)| end - start).sum()
}

// Clipping only affects the numerator. If the strongest match lies outside
// the media, reject it rather than forcing a different stretch to fit.
fn matches(active: &[u32], intervals: &[(i64, i64)], shift: i64) -> i64 {
    let count = |t: i64| active[(t + shift).clamp(0, active.len() as i64 - 1) as usize];
    i64::from(
        intervals
            .iter()
            .map(|&(start, end)| count(end) - count(start))
            .sum::<u32>(),
    )
}

async fn estimate(times: &[Timestamp], energies: &[u32], max_offset_ms: i64) -> Result<Fit> {
    let active = active_prefix(energies)?;
    let first = times[0].ms;
    let last = times[times.len() - 1].ms;
    let groups = pauses(times) + 1;
    let limit = max_offset_ms.clamp(0, SEARCH_MS) / FRAME_MS;
    let starts: Vec<_> = times
        .as_chunks::<2>()
        .0
        .iter()
        .map(|cue| cue[0].ms)
        .collect();
    // Recover transitions from silence without retaining the PCM or doing
    // a second decode. Excessive fragmentation rules out onset matching.
    let observed: Vec<_> = active
        .windows(2)
        .enumerate()
        .filter(|&(i, pair)| pair[1] > pair[0] && (i == 0 || active[i - 1] == pair[0]))
        .map(|(i, _)| i as i64 * FRAME_MS)
        .take(starts.len() * 5 / 4 + 1)
        .collect();
    // At most eight rates and 2,401 offsets per rate. One prefix sum
    // serves every candidate, independent of decoded audio duration.
    let mut candidates = Vec::new();
    for rate in RATES.into_iter().chain(inferred_rate(&starts, &observed)) {
        if !rate_supported(rate, groups, last - first) {
            continue;
        }
        let base = Fit {
            rate,
            offset: 0,
            score: 0.0,
        };
        let intervals = frames(times, base);
        let denominator = (duration(&intervals) + i64::from(*active.last().unwrap())) as f64;
        for shift in -limit..=limit {
            if shift % 32 == 0 {
                tokio::task::yield_now().await;
            }
            candidates.push(Fit {
                offset: shift * FRAME_MS,
                score: 2. * matches(&active, &intervals, shift) as f64 / denominator,
                ..base
            });
        }
    }
    let best = *candidates
        .iter()
        .max_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| (a.rate == (1, 1)).cmp(&(b.rate == (1, 1))))
                .then_with(|| b.offset.abs().cmp(&a.offset.abs()))
        })
        .unwrap();
    let ambiguous = candidates.iter().any(|&candidate| {
        // Retain the constant-offset ambiguity guards. A new rate must
        // improve on translation alone and resolve either end of the track.
        (best.diverges(candidate, first, last, 1000) && candidate.score >= best.score - 0.08)
            || (candidate.score >= best.score - 0.03
                && ((best.offset != 0 && candidate.offset == 0 && candidate.rate == best.rate)
                    || (best.rate != (1, 1) && candidate.rate == (1, 1))
                    || (best.rate != candidate.rate && best.diverges(candidate, first, last, 350))))
    });
    if best.score < 0.80
        || best.offset.abs() >= limit * FRAME_MS
        || ambiguous
        || best.apply(first) < 0
        || best.apply(last) > energies.len() as i64 * FRAME_MS
        || [first, last]
            .iter()
            .any(|&t| (best.apply(t) - t).abs() > max_offset_ms)
    {
        return Err(MonarrError::Policy(
            "audio alignment ambiguous, clipped or low confidence".into(),
        ));
    }
    check_inferred_fit(&starts, &observed, best)?;
    if best.rate != (1, 1) {
        // A central cluster of dialogue cannot justify stretching the
        // extremes of a film without support near its beginning and end.
        let intervals = frames(times, best);
        let n = intervals.len() / 3;
        for edge in [&intervals[..n], &intervals[intervals.len() - n..]] {
            if 3 * matches(&active, edge, 0) < 2 * duration(edge) {
                return Err(MonarrError::Policy("inconsistent audio sync drift".into()));
            }
        }
    }
    Ok(best)
}

pub(crate) async fn align(
    bin: &str,
    video: &Path,
    srt: &str,
    max_offset_ms: i64,
    stream_index: u32,
) -> Result<(String, i64, f64)> {
    let times = timeline(srt)?;
    let max_offset_ms = max_offset_ms.clamp(0, SEARCH_MS);
    let seconds = (times[times.len() - 1].ms + max_offset_ms + 999).min(MAX_TIME) / 1000;
    let energies = decode(bin, video, seconds, stream_index).await?;
    let fit = estimate(&times, &energies, max_offset_ms).await?;
    let aligned = render(srt, &times, fit, max_offset_ms)?;
    if aligned.0.len() > 1024 * 1024 {
        return Err(MonarrError::Policy(
            "aligned audio sync subtitle exceeds size limit".into(),
        ));
    }
    Ok(aligned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SubtitleSyncEngine, SyncMode};
    use monarr_core::config::SubtitlesModuleConfig;
    use monarr_kernel::{ContainerMemoryBudget, SharedAdmissionController};
    use tokio::process::Command;

    const SRT: &str = "1\n00:00:03,000 --> 00:00:04,000\nHello\n\n2\n00:00:06,000 --> 00:00:08,000\nHow are you?\n\n3\n00:00:10,000 --> 00:00:11,000\nGood.\n\n4\n00:00:15,000 --> 00:00:17,000\nAnd you?\n\n5\n00:00:19,000 --> 00:00:20,000\nFine.\n";

    fn activity(shift_ms: i64) -> Vec<u32> {
        let mut energies = vec![0; 24 * FRAMES_PER_SECOND];
        for (start, end) in [(3, 4), (6, 8), (10, 11), (15, 17), (19, 20)] {
            let index = |s: i64| ((s * 1000 + shift_ms) / FRAME_MS) as usize;
            energies[index(start)..index(end)].fill(1_000_000);
        }
        energies
    }

    #[tokio::test]
    async fn signed_offsets_and_rejection_of_unreliable_matches() {
        let cues = timeline(SRT).unwrap();
        for offset in [1250, -1250, 0] {
            let fit = estimate(&cues, &activity(offset), 5000).await.unwrap();
            assert_eq!(fit.offset, offset);
            assert_eq!(fit.rate, (1, 1));
            assert_eq!(fit.score, 1.);
        }
        for offset in [1250, -1250] {
            assert!(estimate(&cues, &activity(offset), 1000).await.is_err());
        }
        assert!(estimate(&cues, &activity(1250), 500).await.is_err());
        assert!(estimate(&cues, &activity(1250), 1250).await.is_err());
        assert!(estimate(&cues, &vec![0; 500], 5000).await.is_err());
        assert!(estimate(&cues, &vec![1_000_000; 500], 5000).await.is_err());
        let unrelated: Vec<_> = (0..500)
            .map(|i| if i % 2 == 0 { 0 } else { 1_000_000 })
            .collect();
        assert!(estimate(&cues, &unrelated, 5000).await.is_err());
    }

    fn dialogue(count: usize, from: i64, to: i64, offset_ms: i64) -> (String, Vec<u32>) {
        use crate::subtitles::format_srt_timestamp_ms;
        use std::fmt::Write;
        let mut srt = String::from("\u{feff}");
        let mut energies = Vec::new();
        let mut start = 4000;
        let convert = |t: i64| ((t * from) as f64 / to as f64).round() as i64 + offset_ms;
        for i in 0..count as i64 {
            let end = start + 950 + 50 * ((i * 19 + 3) % 17);
            let a = convert(start);
            let b = convert(end);
            write!(
                srt,
                "{}\r\n{} --> {} X1:77\r\n  <i>¿Qué?</i>  \r\n\r\n",
                i + 11,
                format_srt_timestamp_ms(a),
                format_srt_timestamp_ms(b)
            )
            .unwrap();
            energies.resize(((a + 25) / 50) as usize, 0);
            energies.resize(((b + 25) / 50) as usize, 1_000_000);
            start += 4200 + 50 * ((i * i * 37 + 21) % 107);
        }
        energies.resize(energies.len() + 200, 0);
        (srt, energies)
    }

    #[tokio::test]
    async fn matches_six_audio_rates_with_signed_offsets_and_respects_end_shift() {
        let (source, _) = dialogue(144, 1, 1, 0);
        let times = timeline(&source).unwrap();
        // Use frame counts over 1001 s so exact half-milliseconds round up.
        let (film, cinema, pal) = (24_000, 24_024, 25_025);
        for (from, to, offset) in [
            (film, cinema, -1100),
            (cinema, film, 650),
            (cinema, pal, 0),
            (pal, cinema, -800),
            (film, pal, 900),
            (pal, film, 1200),
        ] {
            let (expected, energy) = dialogue(144, from, to, offset);
            let fit = estimate(&times, &energy, 60_000).await.unwrap();
            assert_eq!(fit.offset, offset, "{from} -> {to}");
            assert_eq!(fit.score, 1.);
            let (result, _, _) = render(&source, &times, fit, 60_000).unwrap();
            assert_eq!(result, expected, "{from} -> {to}");
            if from == cinema && to == pal {
                assert!(estimate(&times, &energy, 5000).await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn matches_nonstandard_drift_and_checks_both_ends() {
        let (source, _) = dialogue(144, 1, 1, 0);
        let times = timeline(&source).unwrap();
        for (from, offset) in [(1013, -650), (981, 0)] {
            let (expected, energy) = dialogue(144, from, 1000, offset);
            let fit = estimate(&times, &energy, 60_000).await.unwrap();
            assert_eq!(fit.offset, offset);
            assert!(fit.score > 0.98);
            for (t, wanted) in times.iter().zip(timeline(&expected).unwrap()) {
                assert!((fit.apply(t.ms) - wanted.ms).abs() <= FRAME_MS);
            }
            assert!(estimate(&times, &energy, 5000).await.is_err());
        }
    }

    #[tokio::test]
    async fn refuses_repeated_audio_and_drift_missing_early_evidence() {
        use crate::subtitles::format_srt_timestamp_ms;
        let stamp = format_srt_timestamp_ms;
        let mut energy = vec![0; 1800];
        let mut periodic = String::new();
        for i in 1..21 {
            let start = i * 4000;
            periodic.push_str(&format!(
                "{i}\n{} --> {}\nRepeat\n\n",
                stamp(start),
                stamp(start + 1000)
            ));
            energy[start as usize / 50..start as usize / 50 + 20].fill(1_000_000);
        }
        assert!(estimate(&timeline(&periodic).unwrap(), &energy, 5000)
            .await
            .is_err());

        // Very strong global match, with a missing opening section.
        let (original, _) = dialogue(100, 1, 1, 0);
        let (_, mut energy) = dialogue(100, 24, 25, 0);
        let (_, opening) = dialogue(18, 24, 25, 0);
        energy[..opening.len()].fill(0);
        assert!(estimate(&timeline(&original).unwrap(), &energy, 60_000)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn malformed_subtitles_and_pcm_rejected() {
        assert!(timeline(&format!("{SRT}\n6\nbroken\nThis cue must survive\n")).is_err());
        assert!(timeline(&SRT.replace("00:00:03,000", "00:00:05,000")).is_err());
        assert!(frame_energies(&[1_u8][..], 1).await.is_err());
        assert!(frame_energies(&[0_u8; FRAME_BYTES + 2][..], 1)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn decode_tolerates_small_resampler_slack_and_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("slack.mkv");
        std::fs::write(&video, b"fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.path().join("fake-ffmpeg.sh");
            // Emit 1 second + 4 bytes of PCM silence to simulate resampler overrun.
            std::fs::write(&script, "#!/bin/sh\nhead -c 16004 /dev/zero\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let energies = decode(script.to_str().unwrap(), &video, 1, 0)
                .await
                .unwrap();
            assert_eq!(energies.len(), FRAMES_PER_SECOND);
        }
    }

    fn write_bursts(path: &Path, frames: &[u32]) {
        let bytes = (frames.len() * FRAME_BYTES) as u32;
        let mut wave = Vec::from(b"RIFF".as_slice());
        wave.extend_from_slice(&(bytes + 36).to_le_bytes());
        wave.extend_from_slice(
            b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data",
        );
        wave.extend_from_slice(&bytes.to_le_bytes());
        for &energy in frames {
            for index in 0..FRAME_BYTES / 2 {
                let sample: i16 = if energy == 0 {
                    0
                } else if index % 16 < 8 {
                    5000
                } else {
                    -5000
                };
                wave.extend_from_slice(&sample.to_le_bytes());
            }
        }
        std::fs::write(path, wave).unwrap();
    }

    #[tokio::test]
    async fn audio_wait_timeout_preserves_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        let sidecar = dir.path().join("Film.en.srt");
        std::fs::write(&video, b"fixture").unwrap();
        std::fs::write(&sidecar, SRT).unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let _held = admission.acquire_subtitle_transcode().await.unwrap();
        let result = SubtitleSyncEngine::new(
            admission,
            budget,
            &SubtitlesModuleConfig::default(),
            "no-ffmpeg",
        )
        .with_mode(SyncMode::RustAudioOnly)
        .with_timeout(std::time::Duration::from_millis(10))
        .sync_sidecar(&video, &sidecar, None)
        .await;
        assert_eq!(result.error.as_deref(), Some("audio sync timed out"));
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), SRT);
    }

    #[tokio::test]
    #[ignore = "generated multilingual fixtures require ffmpeg and ffprobe on PATH"]
    async fn selects_language_across_embedded_text_and_audio_without_consuming_a_second_permit() {
        use crate::{shift_srt_timestamps, EmbeddedTrackExtractor};
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let video = root.join("Movie.mkv");
        let sidecar = root.join("Movie.es-MX.srt");
        let en = root.join("en.wav");
        let es = root.join("es.wav");
        write_bursts(&en, &activity(-1250));
        write_bursts(&es, &activity(1250));
        fs::write(root.join("en.srt"), shift_srt_timestamps(SRT, -500)).unwrap();
        fs::write(root.join("es.srt"), shift_srt_timestamps(SRT, 1750)).unwrap();
        // Interleave media types. Spanish audio is absolute stream 2 and
        // subtitle 3, neither the MKV TrackNumber nor the type ordinal.
        let mux = Command::new("ffmpeg")
            .current_dir(root)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-i",
                "en.wav",
                "-i",
                "en.srt",
                "-i",
                "es.wav",
                "-i",
                "es.srt",
                "-map",
                "0",
                "-map",
                "1",
                "-map",
                "2",
                "-map",
                "3",
                "-c:a",
                "flac",
                "-c:s",
                "srt",
                "-metadata:s:0",
                "language=eng",
                "-metadata:s:1",
                "language=eng",
                "-metadata:s:2",
                "language=spa",
                "-metadata:s:3",
                "language=spa",
                "Movie.mkv",
            ])
            .status()
            .await
            .unwrap();
        assert!(mux.success());
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let db = monarr_db::Database::open(&root.join("tracks.db")).unwrap();
        let engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_embedded_extractor(EmbeddedTrackExtractor::new(db, admission, "ffmpeg".into()))
        .with_ffprobe_bin("no-ffprobe-needed-for-mkv")
        .with_timeout(std::time::Duration::from_secs(10));
        for (mode, index, expected) in [
            (SyncMode::RustRefOnly, None, 1750),
            (SyncMode::RustAudioOnly, None, 1250),
            (SyncMode::RustAudioOnly, Some(0), -1250),
        ] {
            fs::write(&sidecar, SRT).unwrap();
            let mut choice = engine.clone().with_mode(mode);
            if let Some(i) = index {
                choice = choice.with_audio_stream_index(i);
            }
            let result = choice.sync_sidecar(&video, &sidecar, None).await;
            assert_eq!(result.sync_offset_ms, Some(expected), "{result:?}");
            assert_eq!(
                fs::read_to_string(&sidecar).unwrap(),
                shift_srt_timestamps(SRT, expected)
            );
        }
        let audio = engine.with_mode(SyncMode::RustAudioOnly);
        fs::write(&sidecar, SRT).unwrap();
        let refused = audio
            .clone()
            .with_audio_stream_index(1)
            .sync_sidecar(&video, &sidecar, None)
            .await;
        assert!(!refused.synced);
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), SRT);
        // The MOV/PCM layout needs the bounded reference inventory.
        let mov = root.join("Movie.mov");
        assert!(Command::new("ffmpeg")
            .current_dir(root)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-i",
                "Movie.mkv",
                "-map",
                "0:a",
                "-c:a",
                "pcm_s16le",
                "Movie.mov"
            ])
            .status()
            .await
            .unwrap()
            .success());
        assert!(!audio.sync_sidecar(&mov, &sidecar, None).await.synced);
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), SRT);
        let result = audio
            .with_ffprobe_bin("ffprobe")
            .sync_sidecar(&mov, &sidecar, None)
            .await;
        assert_eq!(result.sync_offset_ms, Some(1250), "{result:?}");
    }

    #[tokio::test]
    #[ignore = "generated audio fixture requires ffmpeg on PATH"]
    async fn audio_sync_ffmpeg_aligns_bursts_and_preserves_sidecar_on_silence() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("Example.wav");
        let sidecar = dir.path().join("Example.en.srt");
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_bins("monarr-no-alass", "monarr-no-ffsubsync")
        .with_ffsubsync_policy(true, false);
        write_bursts(&audio, &activity(1250));
        std::fs::write(&sidecar, SRT).unwrap();
        let outcome = engine.sync_sidecar(&audio, &sidecar, None).await;
        assert!(outcome.synced, "{outcome:?}");
        assert_eq!(outcome.sync_engine, "rust_audio");
        assert_eq!(outcome.sync_offset_ms, Some(1250));
        let aligned = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(aligned, crate::subtitles::shift_srt_timestamps(SRT, 1250));
        let (source, _) = dialogue(15, 1, 1, 0);
        let (expected, energy) = dialogue(15, 24, 25, 0);
        write_bursts(&audio, &energy);
        std::fs::write(&sidecar, &source).unwrap();
        let outcome = engine.sync_sidecar(&audio, &sidecar, None).await;
        assert!(outcome.synced, "{outcome:?}");
        assert_eq!(outcome.sync_engine, "rust_audio");
        assert_eq!(outcome.sync_offset_ms, Some(0));
        let aligned = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(aligned, expected);

        let engine = engine.with_mode(SyncMode::parse("rust_audio"));
        let vtt_sidecar = dir.path().join("Example.en.vtt");
        let vtt = |s: &str| {
            s.replace('\u{feff}', "WEBVTT\r\n\r\n")
                .replace(',', ".")
                .replace("X1:77", "line:80% align:center")
        };
        std::fs::write(&vtt_sidecar, vtt(&source)).unwrap();
        let outcome = engine.sync_sidecar(&audio, &vtt_sidecar, None).await;
        assert!(outcome.synced, "{outcome:?}");
        assert_eq!(
            std::fs::read_to_string(&vtt_sidecar).unwrap(),
            vtt(&expected)
        );
        std::fs::remove_file(vtt_sidecar).unwrap();

        // Match the same audio with the exact sidecar in both byte orders.
        for little in [true, false] {
            let encode = |s: &str| {
                s.replace("¿Qué?", "¿Qué? 你好 🐈")
                    .encode_utf16()
                    .flat_map(|unit| {
                        if little {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        }
                    })
                    .collect::<Vec<_>>()
            };
            std::fs::write(&sidecar, encode(&source)).unwrap();
            let outcome = engine.sync_sidecar(&audio, &sidecar, None).await;
            assert!(outcome.synced, "{outcome:?}");
            assert_eq!(std::fs::read(&sidecar).unwrap(), encode(&expected));
        }
        let (expected, drifted) = dialogue(15, 1013, 1000, -650);
        write_bursts(&audio, &drifted);
        std::fs::write(&sidecar, &source).unwrap();
        let outcome = engine.sync_sidecar(&audio, &sidecar, None).await;
        assert!(outcome.synced, "{outcome:?}");
        let aligned = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(aligned.matches("  <i>¿Qué?</i>  \r\n\r\n").count(), 15);
        for (t, wanted) in timeline(&aligned)
            .unwrap()
            .iter()
            .zip(timeline(&expected).unwrap())
        {
            assert!((t.ms - wanted.ms).abs() <= FRAME_MS);
        }

        write_bursts(&audio, &vec![0; 24 * FRAMES_PER_SECOND]);
        let result = engine.sync_sidecar(&audio, &sidecar, None).await;
        assert!(!result.synced);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), aligned);

        write_bursts(&audio, &energy);
        std::fs::write(&sidecar, &source).unwrap();
        let held = admission.acquire_subtitle_transcode().await.unwrap();
        let mut sync = Box::pin(engine.sync_sidecar(&audio, &sidecar, None));
        tokio::select! {
            biased;
            _ = &mut sync => panic!("bypassed subtitle admission"),
            _ = std::future::ready(()) => {}
        }
        let edited = source.replace("\r\n", "\n");
        std::fs::write(&sidecar, &edited).unwrap();
        drop(held);
        let result = sync.await;
        assert!(!result.synced);
        assert!(result.error.unwrap().contains("changed during sync"));
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), edited);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
