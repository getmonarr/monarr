//! Match dialogue activity, independent of the subtitle language. Only edit
//! timestamp tokens and only when a single plausible timeline wins.
use crate::sync_timeline::{
    check_inferred_fit, inferred_rate, rate_supported, render, timestamps, Fit, Timestamp, RATES,
    SEARCH_MS,
};
use monarr_core::{MonarrError, Result};
use std::ops::Range;

const MIN_SCORE: f64 = 0.65;
const AMBIGUITY_MARGIN: f64 = 0.025;

type Interval = Range<i64>;

// Merge simultaneous dialogue so overlap never counts a millisecond twice.
fn activity(times: &[Timestamp]) -> Result<Vec<Interval>> {
    let mut intervals: Vec<Interval> = Vec::new();
    for pair in times.as_chunks::<2>().0 {
        if let Some(last) = intervals.last_mut().filter(|v| pair[0].ms <= v.end) {
            last.end = last.end.max(pair[1].ms);
        } else {
            intervals.push(pair[0].ms..pair[1].ms);
        }
    }
    if intervals.len() < 3 {
        return Err(MonarrError::Parse(
            "insufficient distinct reference sync intervals".into(),
        ));
    }
    Ok(intervals)
}

fn duration(track: &[Interval]) -> i64 {
    track.iter().map(|v| v.end - v.start).sum()
}

// A sweep over two disjoint timelines costs O(target + reference), including
// the fine pass. Keep out-of-range speech in the denominator.
fn overlap(target: &[Interval], reference: &[Interval], offset: i64) -> i64 {
    let (mut i, mut j, mut total) = (0, 0, 0);
    while i < target.len() && j < reference.len() {
        let a = &target[i];
        let b = &reference[j];
        let end = a.end + offset;
        total += (end.min(b.end) - (a.start + offset).max(b.start)).max(0);
        if end < b.end {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

fn candidates(target: &[Interval], reference: &[Interval], rate: (i64, i64)) -> Vec<Fit> {
    let base = Fit {
        rate,
        offset: 0,
        score: 0.0,
    };
    let scaled: Vec<_> = target
        .iter()
        .map(|v| base.apply(v.start)..base.apply(v.end))
        .collect();
    let denom = (duration(&scaled) + duration(reference)) as f64;
    let score = |offset| Fit {
        offset,
        score: 2.0 * overlap(&scaled, reference, offset) as f64 / denom,
        ..base
    };
    let compare = |a: &Fit, b: &Fit| a.score.total_cmp(&b.score);
    // At most 1,201 coarse offsets and two bounded refinements per rate.
    let coarse: Vec<_> = (-SEARCH_MS..=SEARCH_MS).step_by(100).map(score).collect();
    let peak = coarse.iter().copied().max_by(compare).unwrap();
    let runner = coarse
        .into_iter()
        .filter(|v| (v.offset - peak.offset).abs() >= 750)
        .max_by(compare);
    std::iter::once(peak)
        .chain(runner)
        .map(|mut best| {
            for step in [10, 1] {
                let start = (best.offset - step * 10).max(-SEARCH_MS);
                let end = (best.offset + step * 10).min(SEARCH_MS);
                best = (start..=end)
                    .step_by(step as usize)
                    .map(score)
                    .max_by(compare)
                    .unwrap();
            }
            best
        })
        .collect()
}

fn choose_fit(target: &[Interval], reference: &[Interval]) -> Result<Fit> {
    let first = target[0].start;
    let last = target[target.len() - 1].end;
    let starts: Vec<_> = target.iter().map(|v| v.start).collect();
    let observed: Vec<_> = reference.iter().map(|v| v.start).collect();
    let mut fits = Vec::new();
    for rate in RATES.into_iter().chain(inferred_rate(&starts, &observed)) {
        if !rate_supported(rate, target.len().min(reference.len()), last - first) {
            continue;
        }
        fits.extend(candidates(target, reference, rate));
    }
    let mut best = fits[0];
    for &fit in &fits {
        if fit.score > best.score {
            best = fit;
        }
    }
    if best.score < MIN_SCORE {
        return Err(MonarrError::Policy("low reference sync confidence".into()));
    }
    // Two nearly equal peaks are safe only when they predict nearly the same
    // timestamps at *both* ends. This also catches repeated dialogue patterns.
    for fit in &fits {
        if fit.score >= best.score - AMBIGUITY_MARGIN && best.diverges(*fit, first, last, 350) {
            return Err(MonarrError::Policy("ambiguous reference sync".into()));
        }
    }
    // If the data cannot resolve a small stretch, leave the rate alone.
    if fits[0].score >= MIN_SCORE && best.score - fits[0].score <= AMBIGUITY_MARGIN {
        best = fits[0];
    }
    check_inferred_fit(&starts, &observed, best)?;
    // The best sample can lie at the search boundary even if the actual
    // peak is beyond it. Never clamp a larger shift to a still-credible edge.
    if best.offset.abs() == SEARCH_MS {
        let scaled: Vec<_> = target
            .iter()
            .map(|v| best.apply(v.start)..best.apply(v.end))
            .collect();
        if overlap(&scaled, reference, best.offset.signum()) >= overlap(&scaled, reference, 0) {
            return Err(MonarrError::Policy(
                "reference sync outside search window".into(),
            ));
        }
    }
    if best.rate != (1, 1) {
        // A strong central section alone cannot justify stretching both ends.
        let split = target.len() / 2;
        for half in [&target[..split], &target[split..]] {
            let scaled: Vec<_> = half
                .iter()
                .map(|v| best.apply(v.start)..best.apply(v.end))
                .collect();
            if overlap(&scaled, reference, 0) * 2 < duration(&scaled) {
                return Err(MonarrError::Policy(
                    "inconsistent reference sync drift".into(),
                ));
            }
        }
    }
    Ok(best)
}

/// Return retimed SRT or WebVTT, time-zero offset in milliseconds and Dice confidence.
/// Every timestamp must remain in bounds after applying drift and offset.
pub fn align_srt_to_reference(
    target_srt: &str,
    reference_srt: &str,
    max_offset_ms: i64,
) -> Result<(String, i64, f64)> {
    let times = timestamps(target_srt)?;
    let target = activity(&times)?;
    let reference = activity(&timestamps(reference_srt)?)?;
    let observed: Vec<_> = reference.iter().map(|cue| (cue.start, cue.end)).collect();
    if let Some(aligned) =
        crate::sync_timeline::align_sections(target_srt, &times, &observed, max_offset_ms)?
    {
        return Ok(aligned);
    }
    let fit = choose_fit(&target, &reference)?;
    crate::sync_timeline::guard_global(&times, &observed, fit)?;
    render(target_srt, &times, fit, max_offset_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitles::format_srt_timestamp_ms;
    use crate::{SubtitleSyncEngine, SyncMode};
    use monarr_core::config::SubtitlesModuleConfig;
    use monarr_kernel::{ContainerMemoryBudget, SharedAdmissionController};
    use std::fs;
    use tempfile::tempdir;

    const STARTS: &[i64] = &[
        10_000, 19_125, 97_850, 231_000, 439_750, 491_200, 525_200, 702_350, 832_150, 997_990,
    ];

    fn track(starts: &[i64], length: i64, rate: f64, offset: i64) -> String {
        let stamp = |ms| format_srt_timestamp_ms((ms as f64 * rate).round() as i64 + offset);
        starts
            .iter()
            .enumerate()
            .map(|(i, &ms)| {
                format!(
                    "{}\r\n{} --> {} X1:120\r\n<i>¡Holá!</i>  \r\nNext line\r\n\r\n",
                    i + 11,
                    stamp(ms),
                    stamp(ms + length)
                )
            })
            .collect()
    }

    #[test]
    fn recovers_exact_rates_with_positive_and_negative_offsets_preserving_text() {
        let source = track(STARTS, 2210, 1.0, 0);
        let film = 24_000.0 / 1001.0;
        for (from, to, shift) in [
            (film, 24.0, 300),
            (24.0, film, -1028),
            (24.0, 25.0, 1757),
            (25.0, 24.0, -915),
            (film, 25.0, 2400),
            (25.0, film, 1735),
            (24.0, 24.0, -5000),
        ] {
            let expected = track(STARTS, 2210, from / to, shift);
            let reference = expected.replace("¡Holá!", "Bonjour");
            let (result, offset, score) =
                align_srt_to_reference(&source, &reference, 60_000).unwrap();
            assert_eq!(offset, shift, "{from} -> {to}");
            assert_eq!(result, expected, "{from} -> {to}");
            assert_eq!(score, 1.0);
        }
    }

    #[test]
    fn tolerates_missing_and_jittered_reference_cues_without_copying_them() {
        let source = track(STARTS, 2200, 1.0, 0);
        let expected = track(STARTS, 2200, 25.0 / 24.0, -433);
        let mut reference_starts = STARTS.to_vec();
        reference_starts.remove(4);
        reference_starts[2] += 250;
        let reference = track(&reference_starts, 2200, 25.0 / 24.0, -433);
        let (result, offset, score) = align_srt_to_reference(&source, &reference, 60_000).unwrap();
        assert_eq!(result, expected);
        assert_eq!(offset, -433);
        assert!((0.90..0.95).contains(&score));
    }

    #[test]
    fn recovers_linear_clock_error_with_an_unmatched_opening_cue() {
        let starts: Vec<_> = [2_000]
            .iter()
            .chain(STARTS)
            .map(|t| t / 100 * 100)
            .collect();
        let source = track(&starts, 2200, 1.0, 0);
        for (rate, shift) in [(1.02, -1327), (0.97, 0)] {
            let expected = track(&starts, 2200, rate, shift);
            let reference = track(&starts[1..], 2200, rate, shift).replace("¡Holá!", "Salut");
            let (result, offset, score) =
                align_srt_to_reference(&source, &reference, 60_000).unwrap();
            assert_eq!(result, expected);
            assert_eq!(offset, shift);
            assert!(score > 0.95);
            assert!(align_srt_to_reference(&source, &reference, 10_000).is_err());
        }
    }

    #[test]
    fn subtitle_sync_applies_cuts_only_when_both_sides_have_evidence() {
        let source = format!(
            "{}{}",
            track(&STARTS[..5], 2000, 1., 0),
            track(&STARTS[5..], 2000, 1., 0)
        );
        let edited = format!(
            "{}{}",
            track(&STARTS[..5], 2000, 1.0, 1000),
            track(&STARTS[5..], 2000, 1.0, 10_000)
        );
        let (result, offset, score) = align_srt_to_reference(&source, &edited, 60_000).unwrap();
        assert_eq!(offset, 1000);
        assert_eq!(score, 1.);
        assert_eq!(result, edited);
        assert!(align_srt_to_reference(&source, &edited, 9_999).is_err());
        let inserted = track(&[470_000], 1_000, 1., 0);
        let reference = format!(
            "{}{}{}",
            track(&STARTS[..5], 2000, 1., 1000),
            inserted,
            track(&STARTS[5..], 2000, 1., 10_000)
        );
        assert_eq!(
            align_srt_to_reference(&source, &reference, 60_000)
                .unwrap()
                .0,
            edited
        );

        let short_tail = format!(
            "{}{}",
            track(&STARTS[..8], 2000, 1., 1000),
            track(&STARTS[8..], 2000, 1., 10_000)
        );
        assert!(align_srt_to_reference(&source, &short_tail, 60_000).is_err());
        let excessive = track(STARTS, 2000, 0.945, 0);
        assert!(align_srt_to_reference(&source, &excessive, 60_000).is_err());

        // Every onset supports the same clock, yet the activity durations
        // disagree enough to make this inferred rate unsafe to publish.
        let too_short = track(STARTS, 1200, 1.02, 500);
        assert!(align_srt_to_reference(&source, &too_short, 60_000).is_err());
    }

    #[test]
    fn rejects_weak_periodic_malformed_and_out_of_range_timelines() {
        let source = track(STARTS, 2000, 1.0, 0);
        let periodic = track(&[5000, 10000, 15000, 20000, 25000, 30000], 2000, 1.0, 0);
        let repeated = format!(
            "{periodic}{}",
            track(&[35000, 40000, 45000, 50000, 55000, 60000], 2000, 1.0, 0)
        );
        let error = align_srt_to_reference(&periodic, &repeated, 60_000).unwrap_err();
        assert!(error.to_string().contains("ambiguous"), "{error}");
        assert!(align_srt_to_reference(&source, &track(STARTS, 200, 1.0, 0), 60_000).is_err());
        for damaged in [
            source.replacen("00:00:10", "00:00:70", 1),
            source.replacen("00:00:10", "00:00:13", 1),
            source.replacen("-->", "->", 1),
            format!("{source}22\r\n"),
            format!("{source}22\r\n07:00:00,000 --> 07:00:01,000\r\nlate"),
        ] {
            assert!(align_srt_to_reference(&damaged, &source, 60_000).is_err());
        }
        let drift = track(STARTS, 2000, 25.0 / 24.0, 0);
        assert!(align_srt_to_reference(&source, &drift, 10_000).is_err());
        let past_edge = track(STARTS, 2000, 1.0, 60_200);
        assert!(align_srt_to_reference(&source, &past_edge, 60_000).is_err());
        let clipped = track(&STARTS[1..], 2000, 1.0, -12_000);
        assert!(align_srt_to_reference(&source, &clipped, 60_000).is_err());
    }

    #[test]
    fn webvtt_short_timestamps_cross_hours_without_exceeding_limits() {
        let source = "WEBVTT\n\n59:05.000 --> 59:06.000\na\n\n59:27.000 --> 59:29.000\nb\n\n59:59.000 --> 59:59.500\nc";
        let shifted = "WEBVTT\n\n59:06.000 --> 59:07.000\na\n\n59:28.000 --> 59:30.000\nb\n\n01:00:00.000 --> 01:00:00.500\nc";
        assert_eq!(
            align_srt_to_reference(source, shifted, 1000).unwrap().0,
            shifted
        );
        assert!(align_srt_to_reference(source, shifted, 999).is_err());
        let timing = "59:59.000 --> 59:59.500";
        let full_line = source.replace(timing, &format!("{timing:<16384}"));
        assert!(align_srt_to_reference(&full_line, shifted, 1000).is_err());
    }

    #[tokio::test]
    async fn webvtt_reference_preserves_ids_notes_settings_and_refuses_unsafe_edits() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        let sidecar = dir.path().join("Film.es.vtt");
        fs::write(&video, b"fixture").unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget),
            budget,
            &SubtitlesModuleConfig::default(),
        )
        .with_mode(SyncMode::RustRefOnly);
        let vtt = |srt: &str| {
            let body = srt
                .trim_end_matches("\r\n")
                .replace(',', ".")
                .replace("\r\n00:", "\r\n")
                .replace(" --> ", "\t-->  ")
                .replacen("11\r\n", "quién-東京\r\n", 1)
                .replace(
                    "X1:120",
                    "line:-1,start position:40.5%,center size:75% align:left vertical:rl",
                )
                .replace("Next line", "<v María>🌈, 00:10.000\t");
            format!("\u{feff}WEBVTT Demo\r\n\r\nNOTE timings\r\n00:10.000\r\n\r\n{body}")
        };
        let source = track(STARTS, 1750, 1.0, 0);
        let reference = track(STARTS, 1750, 24.0 / 25.0, 1500);
        let target = vtt(&source);
        let expected = vtt(&reference);
        assert_eq!(
            align_srt_to_reference(&source, &expected, 60_000)
                .unwrap()
                .0,
            reference
        );
        fs::write(&sidecar, &target).unwrap();
        let outcome = engine
            .clone()
            .with_mode(SyncMode::Auto)
            .sync_sidecar(&video, &sidecar, Some(&reference))
            .await;
        assert_eq!(outcome.sync_engine, "rust_ref");
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), expected);
        for reference in [&reference, &expected] {
            fs::write(&sidecar, &target).unwrap();
            let outcome = engine.sync_sidecar(&video, &sidecar, Some(reference)).await;
            assert_eq!(outcome.sync_offset_ms, Some(1500), "{outcome:?}");
            assert_eq!(fs::read_to_string(&sidecar).unwrap(), expected);
        }
        let mut invalid = vec![
            source.into_bytes(),
            target.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            vec![0xff, 0xff, 0xff],
        ];
        for (from, to) in [
            (
                "Demo",
                "Demo\r\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000",
            ),
            ("00:10.000\t", "00:10,000\t"),
            ("00:10.000\t", "00:60.000\t"),
            ("align:left", "align:left align:right"),
            ("size:75%", "size:100.01%"),
            ("line:-1", "region:region1"),
            ("quién-東京", "STYLE"),
            ("¡Holá!", "<00:10.200>¡Holá!"),
            ("Demo", "<html>"),
        ] {
            invalid.push(target.replacen(from, to, 1).into_bytes());
        }
        for bytes in invalid {
            fs::write(&sidecar, &bytes).unwrap();
            let outcome = engine
                .sync_sidecar(&video, &sidecar, Some(&reference))
                .await;
            assert!(!outcome.synced, "{outcome:?}");
            assert_eq!(fs::read(&sidecar).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn sync_reference_preserves_bom_byte_order_and_multilingual_dialogue() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        let sidecar = dir.path().join("Film.es.srt");
        fs::write(&video, b"fixture").unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget),
            budget,
            &SubtitlesModuleConfig::default(),
        )
        .with_mode(SyncMode::RustRefOnly);
        let reference = track(STARTS, 1750, 24.0 / 25.0, 1500);
        let multilingual = |text: String| {
            format!(
                "\u{feff}{}",
                text.replace("Next line", "  東京 🌈 ¿Que\u{301}? \t")
            )
            .trim_end_matches("\r\n")
            .to_owned()
        };
        let target = multilingual(track(STARTS, 1750, 1.0, 0));
        let expected = multilingual(reference.clone());
        let little = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let big = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<_>>()
        };
        for (input, result) in [
            (target.as_bytes().to_vec(), expected.as_bytes().to_vec()),
            (little(&target), little(&expected)),
            (big(&target), big(&expected)),
        ] {
            fs::write(&sidecar, input).unwrap();
            let outcome = engine
                .sync_sidecar(&video, &sidecar, Some(&reference))
                .await;
            assert_eq!(outcome.sync_offset_ms, Some(1500), "{outcome:?}");
            assert_eq!(fs::read(&sidecar).unwrap(), result);
        }

        for damaged in [
            [little(&target), vec![0x00]].concat(),       // odd byte count
            [big(&target), vec![0xd8, 0x00]].concat(),    // lone high surrogate
            [little(&target), vec![0x00, 0xdc]].concat(), // lone low surrogate
            [target.as_bytes(), &[0xff]].concat(),
            little(target.trim_start_matches('\u{feff}')), // no byte order
            little(&target.replace("東京", "\0")),
            big(&target.replace("東京", "\u{fffd}")),
            big(&target.replace("東京", "\u{feff}")),
            target.replace("東京", "\u{1b}").into_bytes(),
            vec![0xff, 0xfe, 0, 0, 0x41, 0, 0, 0], // UTF-32LE
        ] {
            fs::write(&sidecar, &damaged).unwrap();
            let outcome = engine
                .sync_sidecar(&video, &sidecar, Some(&reference))
                .await;
            assert!(!outcome.synced, "{outcome:?}");
            assert_eq!(fs::read(&sidecar).unwrap(), damaged);
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_sync_checks_media_and_preserves_private_permissions_on_direct_paths() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        let sidecar = dir.path().join("Film.es.srt");
        let source = track(STARTS, 1750, 1., 0);
        let reference = track(STARTS, 1750, 1., 1500);
        fs::write(&sidecar, &source).unwrap();
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600)).unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget),
            budget,
            &SubtitlesModuleConfig::default(),
        );
        symlink(&sidecar, &video).unwrap();
        assert!(
            !engine
                .sync_sidecar(&video, &sidecar, Some(&reference))
                .await
                .synced
        );
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), source);
        fs::remove_file(&video).unwrap();
        fs::write(&video, b"fixture").unwrap();
        assert!(
            engine
                .sync_sidecar(&video, &sidecar, Some(&reference))
                .await
                .synced
        );
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), reference);
        assert_eq!(
            sidecar.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn engine_falls_back_to_native_and_refuses_concurrent_byte_edits() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        let sidecar = dir.path().join("Film.es.srt");
        let source = track(STARTS, 1750, 1.0, 0);
        let expected = track(STARTS, 1750, 24.0 / 25.0, 1500);
        let reference = expected.replace("¡Holá!", "Hello");
        fs::write(&video, b"fixture").unwrap();
        fs::write(&sidecar, &source).unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let engine =
            SubtitleSyncEngine::new(admission.clone(), budget, &SubtitlesModuleConfig::default())
                .with_mode(SyncMode::Auto);
        let out = engine
            .sync_sidecar(&video, &sidecar, Some(&reference))
            .await;
        assert!(out.synced, "{out:?}");
        assert_eq!(out.sync_engine, "rust_ref");
        assert_eq!(out.sync_offset_ms, Some(1500));
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), expected);

        let engine = engine.with_mode(SyncMode::RustRefOnly);
        fs::write(&sidecar, &source).unwrap();
        let held = admission.acquire_subtitle_transcode().await.unwrap();
        let mut sync = Box::pin(engine.sync_sidecar(&video, &sidecar, Some(&reference)));
        tokio::select! {
            biased;
            _ = &mut sync => panic!("bypassed subtitle admission"),
            _ = std::future::ready(()) => {}
        }
        let edited = source.replace("\r\n", "\n");
        fs::write(&sidecar, &edited).unwrap();
        drop(held);
        let out = sync.await;
        assert!(!out.synced);
        assert!(out.error.unwrap().contains("changed during sync"));
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), edited);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
