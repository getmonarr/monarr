use std::collections::BTreeMap;

const DAY: i64 = monarr_swarm_econ::SECS_PER_DAY;
const HOUR: i64 = monarr_swarm_econ::SECS_PER_HOUR;
const WEEK: i64 = 7 * DAY;
// An offer can qualify up to 72 hours after acceptance, then serve seven days.
const MAX_TERM: i64 = 3 * DAY + WEEK;

/// Maximum sum of capped liabilities over seven days starting at any UTC second.
/// Each term is (inclusive start, exclusive finish, hourly mBP, optional mBP cap).
/// Leave division by 3,600 to the caller so no fractional liability is lost.
pub(super) fn capped_peak(windows: &[(i64, i64, i64, Option<i64>)]) -> Option<i64> {
    let mut changes = BTreeMap::<i64, i128>::new();
    for &(start, finish, hourly, cap) in windows {
        if start <= 0
            || finish <= start
            || finish - start > MAX_TERM
            || hourly <= 0
            || cap.is_some_and(|v| v <= 0)
        {
            return None;
        }
        let rate = i128::from(hourly);
        let full = rate * i128::from((finish - start).min(WEEK));
        let limit = cap.map_or(full, |v| full.min(i128::from(v) * i128::from(HOUR)));
        let whole = i64::try_from(limit / rate).ok()?;
        let partial = limit % rate;

        // The moving window [t, t + WEEK) first touches the term at
        // t = start - WEEK. Its cost rises for `whole` seconds, then by
        // exactly `partial` on the next tick. Mirror those steps at the
        // end. Between these events the sum is linear on integer seconds.
        let first = start - WEEK;
        for (at, delta) in [
            (first, rate),
            (first + whole, partial - rate),
            (first + whole + 1, -partial),
            (finish - whole - 1, -partial),
            (finish - whole, partial - rate),
            (finish, rate),
        ] {
            if delta == 0 {
                continue;
            }
            let change = changes.entry(at).or_default();
            *change = change.checked_add(delta)?;
        }
    }

    let mut previous = -WEEK;
    let mut slope = 0i128;
    let mut total = 0i128;
    let mut maximum = 0i128;
    for (at, change) in changes {
        let elapsed = i128::from(at) - i128::from(previous);
        total = total.checked_add(slope.checked_mul(elapsed)?)?;
        maximum = maximum.max(total);
        slope = slope.checked_add(change)?;
        previous = at;
    }
    i64::try_from(maximum).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peak(terms: &[(i64, i64, i64)]) -> Option<i64> {
        let uncapped: Vec<_> = terms.iter().map(|&(s, e, r)| (s, e, r, None)).collect();
        capped_peak(&uncapped)
    }

    fn draws(mut seed: u64) -> impl FnMut(u64) -> i64 {
        move |limit| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((seed >> 24) % limit) as i64
        }
    }

    #[test]
    fn capped_renewal_peak_occurs_on_either_side_of_a_fractional_second() {
        // 3,600 / 2,500 = 1.44 seconds. Depending on the adjacent rate,
        // one or two seconds of the capped term make the largest total.
        for (rate, premium) in [(1400, 1100), (1000, 1600)] {
            let old = (DAY, DAY + WEEK, 2500, Some(1));
            let new = (DAY + WEEK, DAY + 2 * WEEK, rate, None);
            let expected = Some(rate * WEEK + premium);
            assert_eq!(capped_peak(&[old, new]), expected);
            let old = (DAY, DAY + WEEK, rate, None);
            let new = (DAY + WEEK, DAY + 2 * WEEK, 2500, Some(1));
            assert_eq!(capped_peak(&[old, new]), expected);
        }
    }

    #[test]
    fn caps_are_positive_and_applied_before_narrowing_the_result() {
        for cap in [0, -1, i64::MIN] {
            assert_eq!(capped_peak(&[(1, 2, 1, Some(cap))]), None);
        }
        assert_eq!(capped_peak(&[(1, 3, i64::MAX, Some(1))]), Some(HOUR));
        assert_eq!(
            capped_peak(&[(1, 2, i64::MAX, Some(i64::MAX))]),
            Some(i64::MAX)
        );
        assert_eq!(capped_peak(&[(1, 3, i64::MAX, Some(i64::MAX))]), None);
    }

    #[test]
    fn mixed_caps_match_every_integer_start_near_renewal() {
        let mut draw = draws(0xaced_1212);
        for _ in 0..128 {
            let origin = 1 + draw(WEEK as u64);
            let mut terms = Vec::new();
            for _ in 0..32 {
                let left = draw(128);
                let right = left + 1 + draw(128 - left as u64);
                let (start, end) = match draw(3) {
                    0 => (left, right),
                    1 => (WEEK + left, WEEK + right),
                    _ => (left, WEEK + draw(129)),
                };
                let rate = 1 + draw(12_000);
                let cap = match draw(4) {
                    0 => None,
                    1 => Some(1),
                    _ => Some(1 + draw(256)),
                };
                terms.push((origin + start, origin + end, rate, cap));
            }
            // Before origin no term can lose coverage, and after origin+128
            // no term can gain it. Check every second between those bounds.
            let expected = (origin..=origin + 128)
                .map(|t| {
                    terms
                        .iter()
                        .map(|&(start, end, rate, cap)| {
                            let seconds = (end.min(t + WEEK) - start.max(t)).max(0);
                            (seconds * rate).min(cap.map_or(i64::MAX, |v| v * HOUR))
                        })
                        .sum::<i64>()
                })
                .max();
            assert_eq!(capped_peak(&terms), expected, "{terms:?}");
        }
    }

    #[test]
    fn adjacent_terms_share_a_boundary_without_double_counting() {
        assert_eq!(peak(&[]), Some(0));
        assert_eq!(peak(&[(3, 5, 11), (1, 3, 7)]), Some(36));
        let terms = [(1, WEEK + 1, 300), (WEEK + 1, 2 * WEEK + 1, 500)];
        assert_eq!(peak(&terms), Some(500 * WEEK));
    }

    #[test]
    fn delayed_qualification_can_reserve_ten_days_but_only_seven_count_at_once() {
        let pending = (1, 1 + 10 * DAY, 1117);
        assert_eq!(peak(&[pending]), Some(1117 * WEEK));
        let late = (1 + 9 * DAY, 1 + 10 * DAY, 700);
        assert_eq!(peak(&[pending, late]), Some(1117 * WEEK + 700 * DAY));
        assert_eq!(peak(&[(1, 2 + 10 * DAY, 1117)]), None);
    }

    #[test]
    fn simultaneous_holders_and_renewals_count_every_commitment() {
        let mut terms = vec![(DAY, DAY + WEEK, 4_467); 5];
        assert_eq!(peak(&terms), Some(3_752_280 * 3600));
        terms.extend([(DAY + WEEK, DAY + 2 * WEEK, 4_467); 5]);
        assert_eq!(peak(&terms), Some(3_752_280 * 3600));
        terms.push((DAY + WEEK - 1, DAY + WEEK + 1, 1));
        assert_eq!(peak(&terms), Some(3_752_280 * 3600 + 2));
    }

    #[test]
    fn maximum_crosses_midnight_and_cannot_be_found_by_daily_snapshots() {
        let start = 30 * DAY + DAY / 2 + 17;
        let end = start + WEEK;
        let terms = [
            (start - DAY, start, 1),
            (start, start + DAY, 5),
            (end - DAY, end, 7),
            (end, end + DAY, 2),
        ];
        assert_eq!(peak(&terms), Some(12 * DAY));
    }

    #[test]
    fn rejects_invalid_terms_and_unrepresentable_peaks() {
        for bad in [
            (0, 1, 1),
            (i64::MIN, i64::MAX, 1),
            (1, 1, 1),
            (2, 1, 1),
            (1, MAX_TERM + 2, 1),
            (1, 2, 0),
            (1, 2, -1),
            (1, 3, i64::MAX),
        ] {
            assert_eq!(peak(&[bad]), None);
        }
        let first = (1, 2, i64::MAX);
        let last = (i64::MAX - 1, i64::MAX, i64::MAX);
        assert_eq!(peak(&[first, last]), Some(i64::MAX));
        assert_eq!(peak(&[first, (1, 2, 1)]), None);
    }

    #[test]
    fn randomized_terms_match_exhaustive_window_intersections() {
        // All boundaries lie on this shifted grid and a week spans an
        // integer number of steps. Testing every grid start is exact.
        const STEP: i64 = WEEK / 84;
        let mut draw = draws(0xadd5_eed1);
        for _ in 0..128 {
            let origin = 1 + draw(STEP as u64);
            let terms: Vec<_> = (0..1 + draw(32))
                .map(|_| {
                    let start = origin + draw(253) * STEP;
                    let end = start + (1 + draw(120)) * STEP;
                    (start, end, 1 + draw(12_000))
                })
                .collect();
            let expected = (0..=252)
                .map(|i| {
                    let t = origin + i * STEP;
                    terms
                        .iter()
                        .map(|&(start, end, rate)| (end.min(t + WEEK) - start.max(t)).max(0) * rate)
                        .sum::<i64>()
                })
                .max();
            assert_eq!(peak(&terms), expected, "{terms:?}");
        }
    }
}
