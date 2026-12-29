//! A change of edition can move a whole scene by seconds. Accept a split
//! only when two or more independent runs of consecutive dialogue establish
//! their own clocks. Never interpolate, drop or manufacture a missing cue.
use super::{replace_times, slope, Fit, Timestamp, RATES, SEARCH_MS};
use monarr_core::{MonarrError, Result};

type Cue = (i64, i64);
const MIN_RUN: usize = 5;
const MAX_SECTIONS: usize = 12;
const TOLERANCE: i64 = 100;

struct Section {
    fit: Fit,
    count: usize,
    overlap: i64,
    duration: i64,
}

// Starting from a matched onset, each endpoint narrows the possible clock
// ratios. Once the bounds no longer intersect, the next cue starts a new
// section. Each endpoint can carry up to TOLERANCE of independent jitter.
fn run_len(source: &[Cue], observed: &[Cue]) -> usize {
    let (a, b) = (source[0].0, observed[0].0);
    let (mut low, mut high) = (0.95_f64, 1.05_f64);
    for (i, (&(start, end), &(x, y))) in source.iter().zip(observed).enumerate() {
        for (u, v) in [(start - a, x - b), (end - a, y - b)] {
            if u > 0 {
                low = low.max((v - 2 * TOLERANCE) as f64 / u as f64);
                high = high.min((v + 2 * TOLERANCE) as f64 / u as f64);
                if low > high {
                    return i;
                }
            }
        }
    }
    source.len().min(observed.len())
}

fn fit_run(source: &[Cue], observed: &[Cue]) -> Option<Section> {
    let count = run_len(source, observed);
    if count < MIN_RUN {
        return None;
    }
    let source = &source[..count];
    let span = source.last()?.1 - source[0].0;
    // A row of identical, regularly repeated cues has no distinctive anchor.
    let mut gaps = source.windows(2).map(|p| p[1].0 - p[0].1);
    let shortest = gaps.clone().min()?;
    if span < 12_000 || gaps.all(|g| g - shortest < 350) {
        return None;
    }
    let pairs: Vec<_> = source
        .iter()
        .zip(observed)
        .flat_map(|(&(s, e), &(x, y))| [(s, x), (e, y)])
        .collect();
    let inferred = (count >= 6 && span >= 30_000).then(|| slope(&pairs));
    let mut best = None;
    let mut least = i64::MAX;
    for rate in RATES.into_iter().chain(inferred) {
        if 20 * (rate.0 - rate.1).abs() > rate.1 {
            continue;
        }
        let mut fit = Fit {
            rate,
            score: 0.,
            offset: 0,
        };
        let mut shifts: Vec<_> = pairs.iter().map(|&(x, y)| y - fit.apply(x)).collect();
        fit.offset = *shifts.select_nth_unstable(count).1;
        let error = shifts.iter().map(|x| (x - fit.offset).abs()).max()?;
        // Prefer an exact film/TV ratio over a fitted clock within 1 ms.
        if error <= TOLERANCE && error + 1 < least {
            least = error;
            best = Some(fit);
        }
    }
    let mut fit = best?;
    let (mut overlap, mut duration, mut reference) = (0, 0, 0);
    for (&(s, e), &(x, y)) in source.iter().zip(observed) {
        let (a, b) = (fit.apply(s), fit.apply(e));
        overlap += (b.min(y) - a.max(x)).max(0);
        duration += b - a;
        reference += y - x;
    }
    fit.score = (2 * overlap) as f64 / (duration + reference) as f64;
    (fit.score >= 0.92).then_some(Section {
        fit,
        count,
        overlap,
        duration,
    })
}

pub(super) type Alignment = (String, i64, f64);

/// A strong majority must not drag a shorter scene along with it. When
/// onset counts agree, two consecutive complete cues backing a different
/// offset are enough to veto a single-clock edit, even if they cannot
/// justify publishing a separate clock.
pub(crate) fn guard_global(times: &[Timestamp], observed: &[Cue], fit: Fit) -> Result<()> {
    if times.len() != 2 * observed.len() {
        return Ok(());
    }
    let mut previous: Option<i64> = None;
    for (cue, &(start, end)) in times.as_chunks::<2>().0.iter().zip(observed) {
        let offset = start - fit.apply(cue[0].ms);
        let end_offset = end - fit.apply(cue[1].ms);
        if offset.abs() < 600 || (offset - end_offset).abs() > 2 * TOLERANCE {
            previous = None;
            continue;
        }
        if previous.is_some_and(|last| (last - offset).abs() <= 2 * TOLERANCE) {
            return Err(MonarrError::Policy(
                "unresolved subtitle timing change".into(),
            ));
        }
        previous = Some(offset);
    }
    Ok(())
}

/// Both tracks must have complete observed evidence for every source cue.
/// Extra dialogue in the reference may fall *between* sections. Keep skipped
/// activity in the score and refuse ambiguous local matches.
pub(crate) fn align_sections(
    text: &str,
    times: &[Timestamp],
    observed: &[Cue],
    max_shift: i64,
) -> Result<Option<Alignment>> {
    let n = times.len() / 2;
    if n < MIN_RUN * 2 || observed.len() < n || observed.len() > n * 5 / 4 {
        return Ok(None);
    }
    let source: Vec<_> = times
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (p[0].ms, p[1].ms))
        .collect();
    if source.windows(2).any(|p| p[0].1 > p[1].0) {
        return Ok(None);
    }
    let mut fixes: Vec<Fit> = Vec::with_capacity(n);
    let (mut begin, mut runs, mut overlap, mut duration) = (0, 0, 0, 0);
    while fixes.len() < n {
        let i = fixes.len();
        if runs == MAX_SECTIONS || n - i < MIN_RUN {
            return Ok(None);
        }
        let first = source[i].0;
        let mut chosen = None;
        for j in begin..=observed.len() - MIN_RUN {
            let delta = observed[j].0 - first;
            if delta < -SEARCH_MS {
                continue;
            }
            if delta > SEARCH_MS {
                break;
            }
            if let Some(run) = fit_run(&source[i..], &observed[j..]) {
                if chosen.is_some() {
                    return Ok(None);
                }
                chosen = Some((j, run));
            }
        }
        let Some((j, run)) = chosen else {
            return Ok(None);
        };
        if let Some(previous) = fixes.last() {
            if run.fit.apply(first) < previous.apply(source[i - 1].1) {
                return Err(MonarrError::Policy("overlapping sync sections".into()));
            }
            if !previous.diverges(run.fit, first, source[i + run.count - 1].1, 400) {
                return Ok(None);
            }
        }
        fixes.resize(i + run.count, run.fit);
        begin = j + run.count;
        overlap += run.overlap;
        duration += run.duration;
        runs += 1;
    }
    if runs < 2 {
        return Ok(None);
    }
    let reference: i64 = observed.iter().map(|&(a, b)| b - a).sum();
    let score = (2 * overlap) as f64 / (duration + reference) as f64;
    if score < 0.88 {
        return Err(MonarrError::Policy(
            "low confidence across subtitle sections".into(),
        ));
    }
    let out = replace_times(text, times, max_shift.min(SEARCH_MS), |index, t| {
        fixes[index / 2].apply(t)
    })?;
    Ok(Some((out, fixes[0].offset, score)))
}
