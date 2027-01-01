//! Personal service counts elapsed UTC seconds once across all eligible jobs.
//! Inputs are authenticated by the caller. No wall clock or ledger is needed here.
use super::{Progress, Result, DAY, HELD};
use chrono::{DateTime, Datelike};

/// Return the instant the counter first reached 24 hours, even if the
/// evidence ends later. Service intervals exclude their right endpoint.
fn accrue(counter: &mut i64, start: i64, duration: i64) -> Result<Option<i64>> {
    let before = *counter;
    *counter = before.checked_add(duration).ok_or(HELD)?;
    if before < DAY && *counter >= DAY {
        return Ok(Some(start.checked_add(DAY - before).ok_or(HELD)?));
    }
    Ok(None)
}

pub(super) fn summarize(intervals: Vec<(i64, i64)>) -> Result<Progress> {
    walk(intervals, |_, _| Ok(()))
}

pub(super) fn walk(
    mut intervals: Vec<(i64, i64)>,
    mut visit: impl FnMut(i64, i64) -> Result<()>,
) -> Result<Progress> {
    let mut progress = Progress {
        verified_seconds: 0,
        first_watch_at: None,
        qualifying_months: 0,
        long_service_at: None,
    };
    let mut through = 0;
    let mut month = None;
    let mut month_seconds = 0;
    intervals.sort_unstable();
    for (start, end) in intervals {
        if start <= 0
            || !(1..=DAY).contains(&end.checked_sub(start).ok_or(HELD)?)
            || DateTime::from_timestamp(end, 0).is_none()
        {
            return Err(HELD);
        }
        // Sorted starts let us discard the covered prefix of each interval.
        // Nested intervals must never move the coverage boundary backwards.
        let mut at = start.max(through);
        if at >= end {
            continue;
        }
        through = end;
        while at < end {
            let date = DateTime::from_timestamp(at, 0).ok_or(HELD)?;
            let current = (date.year(), date.month());
            if month != Some(current) {
                month = Some(current);
                month_seconds = 0;
            }
            // Split at UTC midnight. A one-day record needs at most two
            // spans, even across a leap day, month end or year boundary.
            let duration = (end - at).min(DAY - at % DAY);
            if let Some(earned) = accrue(&mut progress.verified_seconds, at, duration)? {
                progress.first_watch_at = Some(earned);
            }
            if let Some(earned) = accrue(&mut month_seconds, at, duration)? {
                progress.qualifying_months =
                    progress.qualifying_months.checked_add(1).ok_or(HELD)?;
                if progress.qualifying_months == 12 {
                    progress.long_service_at = Some(earned);
                }
            }
            visit(at, at + duration)?;
            at += duration;
        }
    }
    Ok(progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    const HOUR: i64 = DAY / 24;

    fn midnight(year: i32, month: u32, day: u32) -> i64 {
        Utc.with_ymd_and_hms(year, month, day, 0, 0, 0)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn concurrent_jobs_and_duplicates_cannot_accelerate_first_watch() {
        let t = midnight(2026, 1, 6);
        let mut jobs = vec![(t, t + 8 * HOUR); 3];
        let first = summarize(jobs.clone()).unwrap();
        assert_eq!(first.verified_seconds, 8 * HOUR);
        assert_eq!(first.first_watch_at, None);
        jobs.extend([
            (t + 20 * HOUR, t + 28 * HOUR - 1),
            (t + 12 * HOUR, t + 16 * HOUR),
            (t + HOUR, t + 2 * HOUR),
            (t + 4 * HOUR, t + 12 * HOUR),
        ]);
        let short = summarize(jobs.clone()).unwrap();
        assert_eq!(short.verified_seconds, DAY - 1);
        assert_eq!(short.first_watch_at, None);
        assert_eq!(short.qualifying_months, 0);
        jobs.push((t + 27 * HOUR, t + 31 * HOUR));
        let full = summarize(jobs.clone()).unwrap();
        assert_eq!(full.verified_seconds, 27 * HOUR);
        assert_eq!(full.first_watch_at, Some(t + 28 * HOUR));
        assert_eq!(full.qualifying_months, 1);
        jobs.reverse();
        assert_eq!(summarize(jobs).unwrap(), full);
    }

    #[test]
    fn leap_day_service_splits_at_march_midnight() {
        let feb = midnight(2024, 2, 1);
        let leap = midnight(2024, 2, 29);
        let march = midnight(2024, 3, 1);
        let crossing = (leap + 12 * HOUR, march + 12 * HOUR);
        let alone = summarize(vec![crossing]).unwrap();
        assert_eq!(alone.first_watch_at, Some(crossing.1));
        assert_eq!(alone.qualifying_months, 0);
        let mut jobs = vec![
            crossing,
            (feb, feb + 12 * HOUR),
            (march + DAY, march + DAY + 12 * HOUR - 1),
        ];
        let short = summarize(jobs.clone()).unwrap();
        assert_eq!(short.verified_seconds, 2 * DAY - 1);
        assert_eq!(short.first_watch_at, Some(march));
        assert_eq!(short.qualifying_months, 1);
        jobs.push((march + DAY + 12 * HOUR - 1, march + DAY + 12 * HOUR));
        assert_eq!(summarize(jobs).unwrap().qualifying_months, 2);
    }

    #[test]
    fn long_service_counts_nonconsecutive_months_once_across_years() {
        let mut jobs = Vec::new();
        for year in 2014..2025 {
            let jan = midnight(year, 1, 1);
            jobs.extend([(jan, jan + DAY), (jan + DAY, jan + 2 * DAY)]);
        }
        let t = midnight(2025, 1, 1);
        let goal = t + 2 * DAY;
        jobs.extend([(t, t + 8 * HOUR), (t + 32 * HOUR, goal - 1)]);
        let almost = summarize(jobs.clone()).unwrap();
        assert_eq!(almost.qualifying_months, 11);
        assert_eq!(almost.long_service_at, None);
        jobs.push((goal - 1, goal));
        let earned = summarize(jobs.clone()).unwrap();
        assert_eq!(earned.qualifying_months, 12);
        assert_eq!(earned.long_service_at, Some(goal));
        let later = midnight(2026, 5, 1);
        jobs.extend([(later, later + DAY), (goal - 1, goal + HOUR)]);
        jobs.reverse();
        let more = summarize(jobs).unwrap();
        assert_eq!(more.qualifying_months, 13);
        assert_eq!(more.long_service_at, Some(goal));
        assert_eq!(more.first_watch_at, Some(midnight(2014, 1, 2)));
    }

    #[test]
    fn reject_invalid_or_unrepresentable_evidence_even_when_already_covered() {
        let last = DateTime::<Utc>::MAX_UTC.timestamp();
        assert_eq!(
            summarize(vec![(last - 1, last)]).unwrap().verified_seconds,
            1
        );
        for bad in [
            (-1, 1),
            (0, 1),
            (2, 2),
            (4, 3),
            (1, 2 + DAY),
            (1, i64::MIN),
            (i64::MIN, i64::MAX),
            (i64::MAX - 1, i64::MAX),
            (last, last + 1),
        ] {
            assert_eq!(summarize(vec![(1, DAY), bad]), Err(HELD));
        }
        assert_eq!(
            summarize(Vec::new()).unwrap(),
            Progress {
                verified_seconds: 0,
                first_watch_at: None,
                qualifying_months: 0,
                long_service_at: None,
            }
        );
    }
}
