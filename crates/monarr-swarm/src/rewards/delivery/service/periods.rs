//! All windows share the union of acknowledged intervals. A member can
//! contribute to several releases at once but cannot acquire extra clock time.
use super::*;
use chrono::{DateTime, Datelike};
use std::collections::BTreeMap;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Annual {
    pub year: i32,
    pub verified_seconds: i64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Ribbon {
    LongService,
    FirstWatch,
}

/// The only record suitable for display. No claims, identifiers or signatures.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServiceView {
    pub as_of: i64,
    pub valid_until: i64,
    pub service: Progress,
    pub seconds_15d: i64,
    pub seconds_30d: i64,
    pub seconds_180d: i64,
    pub seconds_365d: i64,
    pub years: Vec<Annual>,
    pub qualifying_weeks: u32,
    pub week_seconds: i64,
    pub ribbons: Vec<Ribbon>,
    pub first_watch_remaining_seconds: i64,
    pub long_service_remaining_months: u32,
}

fn year(t: i64) -> Result<i32> {
    Ok(DateTime::from_timestamp(t, 0).ok_or(HELD)?.year())
}

// Unix time began on a Thursday. Week 0 starts Monday, 1969-12-29.
fn week(t: i64) -> i64 {
    (t.div_euclid(DAY) + 3).div_euclid(7)
}

impl ServiceView {
    pub(super) fn build(intervals: Vec<(i64, i64)>, as_of: i64, valid_until: i64) -> Result<Self> {
        if as_of <= 0 || valid_until <= as_of || valid_until - as_of > DAY {
            return Err(HELD);
        }
        let mut years = BTreeMap::from([(year(as_of)?, 0)]);
        let mut weeks = BTreeMap::new();
        let mut windows = [0; 4];
        let service = timeline::walk(intervals, |start, end| {
            if end > as_of {
                return Err(HELD);
            }
            *years.entry(year(start)?).or_default() += end - start;
            *weeks.entry(week(start)).or_insert(0) += end - start;
            for (seconds, days) in windows.iter_mut().zip([15, 30, 180, 365]) {
                *seconds += (end - start.max(as_of - days * DAY)).max(0);
            }
            Ok(())
        })?;
        let mut ribbons = Vec::new();
        if service.long_service_at.is_some() {
            ribbons.push(Ribbon::LongService);
        }
        if service.first_watch_at.is_some() {
            ribbons.push(Ribbon::FirstWatch);
        }
        Ok(Self {
            as_of,
            valid_until,
            first_watch_remaining_seconds: (DAY - service.verified_seconds).max(0),
            long_service_remaining_months: 12u32.saturating_sub(service.qualifying_months),
            service,
            seconds_15d: windows[0],
            seconds_30d: windows[1],
            seconds_180d: windows[2],
            seconds_365d: windows[3],
            years: years
                .into_iter()
                .map(|(year, verified_seconds)| Annual {
                    year,
                    verified_seconds,
                })
                .collect(),
            qualifying_weeks: weeks
                .values()
                .filter(|&&n| n >= DAY)
                .count()
                .try_into()
                .map_err(|_| HELD)?,
            week_seconds: weeks.get(&week(as_of)).copied().unwrap_or_default(),
            ribbons,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn start(y: i32, m: u32, d: u32) -> i64 {
        Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap().timestamp()
    }

    #[test]
    fn clips_rolling_windows_without_rounding_or_recounting() {
        let t = start(2025, 1, 1) + 123;
        let mut intervals = vec![(t - 10, t), (t - 5, t)];
        for days in [15, 30, 180, 365] {
            let at = t - days * DAY;
            intervals.extend([(at - 1, at + 1), (at - 1, at + 1)]);
        }
        let result = ServiceView::build(intervals, t, t + DAY).unwrap();
        assert_eq!(
            [
                result.seconds_15d,
                result.seconds_30d,
                result.seconds_180d,
                result.seconds_365d
            ],
            [11, 13, 15, 17]
        );
        assert_eq!(result.service.verified_seconds, 18);
        assert_eq!(result.first_watch_remaining_seconds, DAY - 18);
        assert_eq!(
            result.years,
            vec![
                Annual {
                    year: 2024,
                    verified_seconds: 8
                },
                Annual {
                    year: 2025,
                    verified_seconds: 10
                }
            ]
        );
        assert!(ServiceView::build(vec![(t - 5, t + 1)], t, t + 1).is_err());
    }

    #[test]
    fn monday_and_new_year_split_the_same_union() {
        let t = start(2024, 1, 1);
        let view = ServiceView::build(vec![(t - DAY, t), (t - 1, t + 5)], t + 5, t + 6).unwrap();
        assert_eq!(view.week_seconds, 5);
        assert_eq!(view.qualifying_weeks, 1);
        assert_eq!(view.service.first_watch_at, Some(t));
        assert_eq!(view.years[1].verified_seconds, 5);
        assert_eq!(view.ribbons, [Ribbon::FirstWatch]);
        let zero = ServiceView::build(vec![], t, t + 1).unwrap();
        assert_eq!(
            zero.years,
            [Annual {
                year: 2024,
                verified_seconds: 0
            }]
        );
        assert_eq!(zero.qualifying_weeks, 0);
        assert!(zero.ribbons.is_empty());
    }

    #[test]
    fn nonconsecutive_months_and_precedence() {
        let t = start(2026, 1, 1);
        let jobs = (1..=12)
            .map(|m| start(if m == 12 { 2025 } else { 2024 }, m, 1))
            .map(|d| (d, d + DAY))
            .collect();
        let view = ServiceView::build(jobs, t, t + DAY).unwrap();
        assert_eq!(view.ribbons, [Ribbon::LongService, Ribbon::FirstWatch]);
        assert_eq!(view.long_service_remaining_months, 0);
        assert_eq!(view.first_watch_remaining_seconds, 0);
        assert_eq!(view.service.verified_seconds, 12 * DAY);
        assert_eq!(view.week_seconds, 0);
    }
}
