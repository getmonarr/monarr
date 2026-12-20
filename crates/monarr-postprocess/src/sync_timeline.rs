//! Shared SRT/WebVTT timing model for reference and audio alignment. Preserve all
//! original bytes outside the exact timing tokens that need correction.
use crate::subtitles::{
    format_srt_timestamp_ms, parse_srt_timestamp_ms, validate_subtitle_content,
    SidecarSubtitleFormat, MAX_SUBTITLE_BYTES,
};
use monarr_core::{MonarrError, Result};
use std::ops::Range;

mod webvtt;

pub(super) const MAX_CUES: usize = 4096;
pub(super) const MAX_TIME: i64 = 6 * 3_600_000;
pub(super) const SEARCH_MS: i64 = 60_000;

// Exact ratios between 24000/1001, 24 and 25 frames/s. Identity wins ties.
pub(super) const RATES: [(i64, i64); 7] = [
    (1, 1),
    (1000, 1001),
    (1001, 1000),
    (24, 25),
    (25, 24),
    (960, 1001),
    (1001, 960),
];

#[derive(Clone, Copy)]
pub(super) struct Fit {
    pub(super) rate: (i64, i64),
    pub(super) offset: i64,
    pub(super) score: f64,
}

impl Fit {
    pub(super) fn diverges(self, other: Self, first: i64, last: i64, margin_ms: i64) -> bool {
        [first, last]
            .iter()
            .any(|&t| (self.apply(t) - other.apply(t)).abs() >= margin_ms)
    }

    pub(super) fn apply(self, ms: i64) -> i64 {
        let (num, den) = self.rate;
        (ms * num + den / 2) / den + self.offset
    }
}

pub(super) struct Timestamp {
    pub(super) ms: i64,
    span: Range<usize>,
}

fn invalid() -> MonarrError {
    MonarrError::Parse("sync requires complete, ordered subtitle cues".into())
}

pub(super) fn is_webvtt(text: &str) -> bool {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .starts_with("WEBVTT")
}

fn timestamp(token: &str, pos: usize) -> Result<Timestamp> {
    let ms = parse_srt_timestamp_ms(token).ok_or_else(invalid)?;
    let hms = token.split([',', '.']).next().unwrap_or_default();
    if hms.split(':').skip(1).any(|v| v >= "60") || ms > MAX_TIME {
        return Err(invalid());
    }
    Ok(Timestamp {
        ms,
        span: pos..pos + token.len(),
    })
}

// The lenient display parser silently skips damaged blocks and trims text.
// Retain byte ranges into the original instead, including CRLF and cue settings.
pub(super) fn timestamps(srt: &str) -> Result<Vec<Timestamp>> {
    let times = if is_webvtt(srt) {
        webvtt::parse(srt)?
    } else {
        parse_timestamps(srt)?
    };
    if times.len() < 6 {
        return Err(invalid());
    }
    Ok(times)
}

fn parse_timestamps(srt: &str) -> Result<Vec<Timestamp>> {
    if srt.len() > MAX_SUBTITLE_BYTES
        || srt.contains(['\0', '\u{fffd}'])
        || srt.lines().any(|line| line.len() > 16 * 1024)
    {
        return Err(invalid());
    }
    validate_subtitle_content(srt, SidecarSubtitleFormat::Srt)?;
    enum State {
        Start,
        Number,
        Timing,
        Text,
    }
    let mut state = State::Start;
    let mut result = Vec::new();
    let content = srt.strip_prefix('\u{feff}').unwrap_or(srt);
    let mut pos = srt.len() - content.len();
    let mut previous = 0;
    for raw in content.split_inclusive('\n') {
        let line = raw.trim();
        state = match state {
            State::Start | State::Text if line.is_empty() => State::Start,
            State::Start if line.bytes().all(|b| b.is_ascii_digit()) => State::Number,
            State::Start | State::Number => {
                if result.len() >= 2 * MAX_CUES {
                    return Err(MonarrError::Policy("sync cue limit exceeded".into()));
                }
                let (left, right) = raw.split_once("-->").ok_or_else(invalid)?;
                let first = timestamp(left.trim(), pos + left.len() - left.trim_start().len())?;
                let token = right.split_whitespace().next().ok_or_else(invalid)?;
                let last = timestamp(token, pos + raw.len() - right.trim_start().len())?;
                if first.ms < previous || last.ms - first.ms < 100 || right.contains("-->") {
                    return Err(invalid());
                }
                previous = first.ms;
                result.extend([first, last]);
                State::Timing
            }
            State::Timing | State::Text if !line.is_empty() && !line.contains("-->") => State::Text,
            _ => return Err(invalid()),
        };
        pos += raw.len();
    }
    if !matches!(state, State::Start | State::Text) || result.is_empty() {
        return Err(invalid());
    }
    Ok(result)
}

/// Short spans cannot reliably distinguish a small stretch from a shift.
pub(super) fn rate_supported(rate: (i64, i64), intervals: usize, span: i64) -> bool {
    rate == (1, 1) || (intervals >= 6 && (span * (rate.0 - rate.1) / rate.1).abs() >= 300)
}

// A new clock ratio requires one-to-one activity onsets throughout the
// recording. Discard unresolved pairs, including multiple starts in range.
fn matching_starts(source: &[i64], observed: &[i64], fit: Fit) -> Option<Vec<(i64, i64)>> {
    let mut pairs = Vec::with_capacity(source.len());
    let mut thirds = [0; 3];
    let span = source.last()? - source[0];
    let mut index = 0;
    for &x in source {
        let predicted = fit.apply(x);
        while index < observed.len() && observed[index] < predicted - 150 {
            index += 1;
        }
        let Some(&y) = observed.get(index) else { break };
        if y <= predicted + 150 && observed.get(index + 1).is_none_or(|&t| t > predicted + 150) {
            pairs.push((x, y));
            thirds[(3 * (x - source[0]) / (span + 1)) as usize] += 1;
            index += 1;
        }
    }
    (pairs.len() * 5 >= 4 * source.len().max(observed.len()) && thirds.iter().all(|&n| n >= 2))
        .then_some(pairs)
}

// Fit the slope with centered integer least squares. Keep enough precision
// for sub-ms rounding over six hours. With at most 4,096 onsets all cross
// products including the scale factor fit in i128.
fn slope(pairs: &[(i64, i64)]) -> (i64, i64) {
    let (mut sx, mut sy, mut xx, mut xy) = (0, 0, 0, 0);
    for &(x, y) in pairs {
        let (x, y) = (i128::from(x), i128::from(y));
        sx += x;
        sy += y;
        xx += x * x;
        xy += x * y;
    }
    let count = pairs.len() as i128;
    let variance = count * xx - sx * sx;
    let covariance = count * xy - sx * sy;
    const SCALE: i128 = 100_000_000;
    (
        ((covariance * SCALE + variance / 2) / variance) as i64,
        SCALE as i64,
    )
}

// Limit new rates to ±5%. Require at least 300 ms of measurable drift
// relative to every exact rate so clock noise cannot displace a known ratio.
pub(super) fn inferred_rate(source: &[i64], observed: &[i64]) -> Option<(i64, i64)> {
    let span = source.last()? - source[0];
    if span < 60_000 || source.len().min(observed.len()) < 10 {
        return None;
    }
    let mut proposal: Option<Fit> = None;
    // Try at most 16 anchors, allowing either track to miss a leading or
    // trailing cue. Only one consistent slope can enter the full search.
    let anchors = |v: &[i64]| {
        let n = v.len();
        [
            (v[0], v[n - 1]),
            (v[1], v[n - 1]),
            (v[0], v[n - 2]),
            (v[1], v[n - 2]),
        ]
    };
    for (a, b) in anchors(source) {
        for (c, d) in anchors(observed) {
            let (num, den) = (d - c, b - a);
            if den < span / 2 || 100 * (num - den).abs() > 6 * den {
                continue;
            }
            let mut fit = Fit {
                rate: (num, den),
                offset: 0,
                score: 0.0,
            };
            fit.offset = c - fit.apply(a);
            let Some(pairs) = matching_starts(source, observed, fit) else {
                continue;
            };
            let (num, den) = slope(&pairs);
            if 20 * (num - den).abs() > den
                || RATES
                    .iter()
                    .any(|&(p, q)| (span * num / den - span * p / q).abs() < 300)
            {
                continue;
            }
            fit.rate = (num, den);
            fit.offset = 0;
            fit.offset =
                pairs.iter().map(|&(x, y)| y - fit.apply(x)).sum::<i64>() / pairs.len() as i64;
            fit.score = pairs.len() as f64 / source.len() as f64;
            if let Some(other) = proposal {
                if fit.diverges(other, source[0], *source.last()?, 350) {
                    return None;
                }
                if fit.score <= other.score {
                    continue;
                }
            }
            proposal = Some(fit);
        }
    }
    proposal.map(|fit| fit.rate)
}

// Overlap scoring searches offsets independently. Recheck the onset
// evidence at the actual winning offset before editing any timestamps.
pub(super) fn check_inferred_fit(source: &[i64], observed: &[i64], fit: Fit) -> Result<()> {
    if !RATES.contains(&fit.rate)
        && (fit.score < 0.85 || matching_starts(source, observed, fit).is_none())
    {
        return Err(MonarrError::Policy(
            "inconsistent linear subtitle drift".into(),
        ));
    }
    Ok(())
}

pub(super) fn render(
    target_srt: &str,
    times: &[Timestamp],
    fit: Fit,
    max_offset_ms: i64,
) -> Result<(String, i64, f64)> {
    if fit.offset.abs() > max_offset_ms {
        return Err(MonarrError::Policy("sync exceeds offset limit".into()));
    }
    let out = replace_times(target_srt, times, max_offset_ms, |_, ms| fit.apply(ms))?;
    Ok((out, fit.offset, fit.score))
}

/// ALASS 2.0 rejects position settings after the end timestamp. Remove
/// them only from the helper's private copy, never from the original cues.
pub(super) fn alass_input(srt: &str) -> Result<String> {
    let times = parse_timestamps(srt)?;
    let mut cleaned = String::with_capacity(srt.len());
    let mut cursor = 0;
    for end in times.iter().skip(1).step_by(2) {
        cleaned.push_str(&srt[cursor..end.span.end]);
        let tail = &srt[end.span.end..];
        cursor = end.span.end + tail.find(['\r', '\n']).ok_or_else(invalid)?;
    }
    cleaned.push_str(&srt[cursor..]);
    Ok(cleaned)
}

/// A helper may rewrap lines or change encoding. Accept only the timings
/// for a complete, ordered set of corresponding cues, never its text.
pub(super) fn align_external(
    target: &str,
    candidate: &str,
    max_offset_ms: i64,
) -> Result<(String, i64)> {
    fn words<'a>(srt: &'a str, end: &Timestamp) -> impl Iterator<Item = &'a str> {
        srt[end.span.end..]
            .lines()
            .skip(1)
            .take_while(|line| !line.trim().is_empty())
            .flat_map(str::split_whitespace)
    }
    let times = parse_timestamps(target)?;
    let proposed = parse_timestamps(candidate)?;
    if times.len() != proposed.len()
        || times
            .iter()
            .zip(&proposed)
            .skip(1)
            .step_by(2)
            .any(|(a, b)| words(target, a).ne(words(candidate, b)))
    {
        return Err(MonarrError::Policy(
            "sync tool changed subtitle cues".into(),
        ));
    }
    let out = replace_times(target, &times, max_offset_ms, |i, _| proposed[i].ms)?;
    let mut offsets: Vec<_> = times
        .iter()
        .zip(proposed)
        .step_by(2)
        .map(|(a, b)| b.ms - a.ms)
        .collect();
    offsets.sort_unstable();
    Ok((out, offsets[offsets.len() / 2]))
}

fn replace_times(
    target_srt: &str,
    times: &[Timestamp],
    max_offset_ms: i64,
    corrected: impl Fn(usize, i64) -> i64,
) -> Result<String> {
    let mut out = String::with_capacity(target_srt.len());
    let vtt = is_webvtt(target_srt);
    let mut cursor = 0;
    for (index, t) in times.iter().enumerate() {
        let aligned = corrected(index, t.ms);
        if !(0..=MAX_TIME).contains(&aligned) || (aligned - t.ms).abs() > max_offset_ms {
            return Err(MonarrError::Policy(
                "sync exceeds timestamp or shift limits".into(),
            ));
        }
        if aligned != t.ms {
            out.push_str(&target_srt[cursor..t.span.start]);
            let mut stamp = format_srt_timestamp_ms(aligned);
            if vtt {
                stamp.replace_range(8..9, ".");
                if t.span.len() == 9 && aligned < 3_600_000 {
                    stamp.replace_range(..3, "");
                }
            }
            out.push_str(&stamp);
            cursor = t.span.end;
        }
    }
    out.push_str(&target_srt[cursor..]);
    if out.len() > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(
            "aligned subtitle exceeds size limit".into(),
        ));
    }
    if vtt {
        // Expanding a short timestamp past an hour or shrinking a short cue
        // can violate line or duration bounds even with a valid input.
        webvtt::parse(&out)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_movies_longer_than_three_hours_up_to_six_hours() {
        let srt = "\
1
00:00:05,000 --> 00:00:07,000
Opening

2
03:30:10,000 --> 03:30:12,000
Extended cut

3
05:59:58,000 --> 05:59:59,500
Credits
";
        let parsed = timestamps(srt).expect("should parse cues up to 6h");
        assert_eq!(parsed.len(), 6);
        assert_eq!(parsed[2].ms, 3 * 3_600_000 + 30 * 60_000 + 10_000);
        assert_eq!(parsed[5].ms, 5 * 3_600_000 + 59 * 60_000 + 59_500);

        let over_limit = srt.replace(
            "05:59:58,000 --> 05:59:59,500",
            "06:00:00,000 --> 06:00:01,500",
        );
        assert!(timestamps(&over_limit).is_err());
    }
}
