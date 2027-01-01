//! Match a single band-limited audio decode against disjoint subtitle
//! intervals. Compare exact frame rates and a bounded inferred clock rate.
//! Uncertain, clipped and ambiguous matches leave the sidecar intact.
use crate::sync_timeline::{
    check_inferred_fit, inferred_rate, rate_supported, render, timestamps, Fit, Timestamp,
    MAX_CUES, MAX_TIME, RATES, SEARCH_MS,
};
use monarr_core::{MonarrError, Result};
use std::path::Path;

const FRAME_MS: i64 = 50;
const FRAMES_PER_SECOND: usize = 1000 / FRAME_MS as usize;
const MAX_MINOR_OVERLAP_MS: i64 = 2_000;
const MERGE_SHORT_CUE_GAP_MS: i64 = 100;
#[cfg(test)]
const FRAME_BYTES: usize = 8000 * 2 / FRAMES_PER_SECOND;

/// Parse and repair subtitle cues for audio sync:
/// returns `(raw_clamped_cues_for_rendering, merged_disjoint_cues_for_scoring)`.
fn prepare_timelines(srt: &str) -> Result<(Vec<Timestamp>, Vec<Timestamp>)> {
    if srt.len() > 1024 * 1024 || srt.lines().count() > 8 * MAX_CUES {
        return Err(MonarrError::Policy(
            "audio sync subtitle limit exceeded".into(),
        ));
    }
    let mut clamped = timestamps(srt)?;
    if clamped.len() < 10 {
        return Err(MonarrError::Parse(
            "audio sync requires distinct, complete and ordered subtitle cues".into(),
        ));
    }

    // Clamp minor timestamp overlaps (`cue[i].end > cue[i+1].start` up to 2s) while
    // rejecting severely unordered or overlapping cues.
    let cue_count = clamped.len() / 2;
    for i in 0..cue_count.saturating_sub(1) {
        let start = clamped[2 * i].ms;
        let end = clamped[2 * i + 1].ms;
        let next_start = clamped[2 * (i + 1)].ms;
        if next_start < start || end - next_start > MAX_MINOR_OVERLAP_MS {
            return Err(MonarrError::Parse(
                "audio sync requires distinct, complete and ordered subtitle cues".into(),
            ));
        }
        if end > next_start {
            if next_start > start {
                clamped[2 * i + 1].ms = next_start;
            } else {
                let split = (start + 1).min(MAX_TIME);
                clamped[2 * i + 1].ms = split;
                if clamped[2 * (i + 1) + 1].ms > split {
                    clamped[2 * (i + 1)].ms = split;
                }
            }
        }
    }

    // Merge touching or `<200ms` ultra-short cues across syllable micro-gaps (`<= 100ms`)
    // so prefix energy scoring never double-counts frames or rejects valid real-world SRTs.
    let mut merged: Vec<[Timestamp; 2]> = Vec::with_capacity(cue_count);
    for pair in clamped.as_chunks::<2>().0 {
        let cur_short = pair[1].ms - pair[0].ms < 200;
        if let Some(prev) = merged.last_mut() {
            let prev_short = prev[1].ms - prev[0].ms < 200;
            let gap = pair[0].ms - prev[1].ms;
            if gap < 0 || ((prev_short || cur_short) && gap <= MERGE_SHORT_CUE_GAP_MS) {
                if pair[1].ms > prev[1].ms {
                    prev[1] = pair[1].clone();
                }
                continue;
            }
        }
        merged.push([pair[0].clone(), pair[1].clone()]);
    }

    // If plenty of `>= 200ms` dialogue cues exist, filter isolated `< 200ms` flashes from
    // onset/scoring intervals while preserving them in `clamped` for final SRT rendering.
    let filtered: Vec<Timestamp> = merged
        .iter()
        .filter(|cue| cue[1].ms - cue[0].ms >= 200)
        .flat_map(|cue| [cue[0].clone(), cue[1].clone()])
        .collect();
    let scoring = if filtered.len() >= 10 && pauses(&filtered) >= 4 {
        filtered
    } else {
        // Compact tracks where one of the dialogue cues itself is `< 200ms`:
        // pad its scoring window to up to 200ms without crossing the next cue.
        for i in 0..merged.len() {
            let s = merged[i][0].ms;
            let e = merged[i][1].ms;
            if e - s < 200 {
                let cap = merged.get(i + 1).map_or(MAX_TIME, |next| next[0].ms);
                merged[i][1].ms = (s + 200).min(cap).max(e);
            }
        }
        merged.into_iter().flatten().collect()
    };

    if scoring.len() < 10 || pauses(&scoring) < 4 {
        return Err(MonarrError::Parse(
            "audio sync requires distinct, complete and ordered subtitle cues".into(),
        ));
    }
    Ok((clamped, scoring))
}

#[cfg(test)]
fn timeline(srt: &str) -> Result<Vec<Timestamp>> {
    Ok(prepare_timelines(srt)?.1)
}

fn pauses(times: &[Timestamp]) -> usize {
    times[1..]
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|gap| gap[1].ms - gap[0].ms >= 300)
        .count()
}

async fn decode(video: &Path, seconds: i64, stream_index: u32) -> Result<Vec<u32>> {
    let input = video.to_owned();
    let cancel = tokio_util::sync::CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let native = tokio::task::spawn_blocking(move || {
        monarr_probe::decode::energies(&input, stream_index, seconds as u64, || {
            cancel.is_cancelled()
        })
    })
    .await
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    native.map_err(|_| MonarrError::Parse("unsupported or invalid sync audio stream".into()))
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
    let mut out = Vec::with_capacity(times.len() / 2);
    let mut prev_end = i64::MIN;
    for cue in times.as_chunks::<2>().0 {
        let start = frame(cue[0].ms).max(prev_end);
        let end = frame(cue[1].ms).max(start);
        prev_end = end;
        out.push((start, end));
    }
    out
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

// Join brief gaps inside a syllable and discard short impulses. The
// original activity remains available for the global overlap search.
fn speech_intervals(active: &[u32]) -> Vec<(i64, i64)> {
    let mut cues: Vec<(i64, i64)> = Vec::new();
    for (i, pair) in active.windows(2).enumerate() {
        if pair[1] == pair[0] {
            continue;
        }
        let start = i as i64 * FRAME_MS;
        if let Some(last) = cues.last_mut().filter(|x| start - x.1 <= 100) {
            last.1 = start + FRAME_MS;
        } else {
            if cues.len() > MAX_CUES * 5 / 4 {
                return Vec::new();
            }
            cues.push((start, start + FRAME_MS));
        }
    }
    cues.retain(|(s, e)| e - s >= 200);
    cues
}

#[cfg(test)]
async fn estimate(times: &[Timestamp], energies: &[u32], max_offset_ms: i64) -> Result<Fit> {
    estimate_active(times, &active_prefix(energies)?, max_offset_ms).await
}

async fn estimate_active(times: &[Timestamp], active: &[u32], max_offset_ms: i64) -> Result<Fit> {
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
                score: 2. * matches(active, &intervals, shift) as f64 / denominator,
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
        || best.apply(last) > (active.len() - 1) as i64 * FRAME_MS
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
            if 3 * matches(active, edge, 0) < 2 * duration(edge) {
                return Err(MonarrError::Policy("inconsistent audio sync drift".into()));
            }
        }
    }
    Ok(best)
}

pub(crate) async fn align(
    video: &Path,
    srt: &str,
    max_offset_ms: i64,
    stream_index: u32,
) -> Result<(String, i64, f64)> {
    let (render_times, scoring_times) = prepare_timelines(srt)?;
    let max_offset_ms = max_offset_ms.clamp(0, SEARCH_MS);
    let last_ms = render_times[render_times.len() - 1]
        .ms
        .max(scoring_times[scoring_times.len() - 1].ms);
    let seconds = (last_ms + max_offset_ms + 999).min(MAX_TIME) / 1000;
    let energies = decode(video, seconds, stream_index).await?;
    let active = active_prefix(&energies)?;
    let speech = speech_intervals(&active);
    let aligned = if let Some(split) =
        crate::sync_timeline::align_sections(srt, &render_times, &speech, max_offset_ms)?
    {
        let corrected = timestamps(&split.0)?;
        if corrected.last().unwrap().ms > energies.len() as i64 * FRAME_MS {
            return Err(MonarrError::Policy("clipped audio sync section".into()));
        }
        split
    } else {
        let fit = estimate_active(&scoring_times, &active, max_offset_ms).await?;
        crate::sync_timeline::guard_global(&scoring_times, &speech, fit)?;
        render(srt, &render_times, fit, max_offset_ms)?
    };
    if aligned.0.len() > 1024 * 1024 {
        return Err(MonarrError::Policy(
            "aligned audio sync subtitle exceeds size limit".into(),
        ));
    }
    Ok(aligned)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{SubtitleSyncEngine, SyncMode};
    use monarr_core::config::SubtitlesModuleConfig;
    use monarr_kernel::{ContainerMemoryBudget, SharedAdmissionController};
    use tokio::process::Command;

    pub(crate) const SRT: &str = "1\n00:00:03,000 --> 00:00:04,000\nHello\n\n2\n00:00:06,000 --> 00:00:08,000\nHow are you?\n\n3\n00:00:10,000 --> 00:00:11,000\nGood.\n\n4\n00:00:15,000 --> 00:00:17,000\nAnd you?\n\n5\n00:00:19,000 --> 00:00:20,000\nFine.\n";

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
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("truncated.wav");
        std::fs::write(&audio, b"RIFF").unwrap();
        assert!(decode(&audio, 10, 0).await.is_err());
    }

    pub(crate) fn write_sync_fixture(path: &Path) {
        write_bursts(path, &activity(1500));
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
    async fn subtitle_sync_recovers_audio_cuts_and_speed_changes_without_external_tools() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("cut.wav");
        let sidecar = dir.path().join("cut.es.srt");
        let (source, _) = dialogue(24, 1, 1, 0);
        let (first, mut samples) = dialogue(24, 1, 1, 1250);
        let (second, tail) = dialogue(24, 24, 25, 16_000);
        let first = first.split("23\r\n").next().unwrap();
        let second = second.split_once("23\r\n").unwrap().1;
        let expected = format!("{first}23\r\n{second}");
        let boundary = timeline(&source).unwrap()[24].ms as usize / 50;
        samples.truncate(boundary);
        samples.extend_from_slice(&tail[boundary..]);
        write_bursts(&audio, &samples);
        std::fs::write(&sidecar, &source).unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget),
            budget,
            &SubtitlesModuleConfig::default(),
        )
        .with_mode(SyncMode::RustAudioOnly);
        let result = engine.sync_sidecar(&audio, &sidecar, None).await;
        assert_eq!(result.sync_offset_ms, Some(1250), "{result:?}");
        let actual = std::fs::read_to_string(&sidecar).unwrap();
        for (t, want) in timeline(&actual)
            .unwrap()
            .iter()
            .zip(timeline(&expected).unwrap())
        {
            assert!(
                (t.ms - want.ms).abs() <= FRAME_MS,
                "{} vs {}",
                t.ms,
                want.ms
            );
        }
        assert_eq!(actual.matches("¿Qué?").count(), 24);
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
        let result = SubtitleSyncEngine::new(admission, budget, &SubtitlesModuleConfig::default())
            .with_mode(SyncMode::RustAudioOnly)
            .with_timeout(std::time::Duration::from_millis(10))
            .sync_sidecar(&video, &sidecar, None)
            .await;
        assert_eq!(result.error.as_deref(), Some("audio sync timed out"));
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), SRT);
    }

    #[tokio::test]
    #[ignore = "uses FFmpeg solely to generate a multilingual MKV fixture"]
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
        let engine =
            SubtitleSyncEngine::new(admission.clone(), budget, &SubtitlesModuleConfig::default())
                .with_embedded_extractor(EmbeddedTrackExtractor::new(db, admission))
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
    }

    #[tokio::test]
    async fn native_audio_sync_aligns_bursts_and_preserves_sidecar_on_silence() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("Example.wav");
        let sidecar = dir.path().join("Example.en.srt");
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget,
            &SubtitlesModuleConfig {
                allow_audio_sync: true,
                ..Default::default()
            },
        );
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
        assert_eq!(outcome.sync_engine, "rust_audio");
        std::fs::remove_file(vtt_sidecar).unwrap();
        let engine = engine.with_mode(SyncMode::parse("rust_audio"));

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

    #[tokio::test]
    async fn aligns_sub_200ms_and_slightly_overlapping_srt_cues_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("OverlapShort.wav");
        let sidecar = dir.path().join("OverlapShort.en.srt");
        // Cue 1 slightly overlaps Cue 1b (`04,120 > 04,000`), Cue 1b is `< 200ms` (`140ms`),
        // and Cue 3b is an isolated `< 100ms` (`80ms`) exclamation flash.
        let messy_srt = "\
1\n00:00:03,000 --> 00:00:04,120\nHello\n\n\
2\n00:00:04,000 --> 00:00:04,140\nthere!\n\n\
3\n00:00:06,000 --> 00:00:08,180\nHow are you?\n\n\
4\n00:00:08,000 --> 00:00:08,150\nhm?\n\n\
5\n00:00:10,000 --> 00:00:11,000\nGood.\n\n\
6\n00:00:12,500 --> 00:00:12,580\nOh!\n\n\
7\n00:00:15,000 --> 00:00:17,000\nAnd you?\n\n\
8\n00:00:19,000 --> 00:00:20,000\nFine.\n";

        write_bursts(&audio, &activity(1250));
        std::fs::write(&sidecar, messy_srt).unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let engine = SubtitleSyncEngine::new(
            admission,
            budget,
            &SubtitlesModuleConfig {
                allow_audio_sync: true,
                ..Default::default()
            },
        )
        .with_mode(SyncMode::RustAudioOnly);

        let outcome = engine.sync_sidecar(&audio, &sidecar, None).await;
        assert!(
            outcome.synced,
            "expected messy SRT to align cleanly: {outcome:?}"
        );
        assert_eq!(outcome.sync_offset_ms, Some(1250));

        let aligned = std::fs::read_to_string(&sidecar).unwrap();
        // Every original cue line (including `<200ms` cues) is preserved, and all overlaps are repaired.
        for text in [
            "Hello",
            "there!",
            "How are you?",
            "hm?",
            "Good.",
            "Oh!",
            "And you?",
            "Fine.",
        ] {
            assert!(
                aligned.contains(text),
                "missing cue text '{text}' in:\n{aligned}"
            );
        }
        let parsed = timestamps(&aligned).unwrap();
        assert_eq!(parsed.len(), 16);
        for cue in parsed.as_chunks::<2>().0 {
            assert!(cue[1].ms > cue[0].ms, "cue must have positive duration");
        }
        for gap in parsed[1..].as_chunks::<2>().0 {
            assert!(
                gap[1].ms >= gap[0].ms,
                "rendered SRT must clamp minor overlaps: prev_end={} > next_start={}",
                gap[0].ms,
                gap[1].ms
            );
        }
    }
}
