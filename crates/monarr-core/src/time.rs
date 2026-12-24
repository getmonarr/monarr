//! Date arithmetic for amounts that come from settings, stored rows or remote pages.
//!
//! `DateTime - TimeDelta` and `TimeDelta::days(n)` panic when they overflow, and release
//! builds abort on panic. These helpers saturate instead, so an oversized retention window
//! means "keep everything" and an oversized delay means "far in the future".

use chrono::{DateTime, TimeDelta, Utc};

const SECS_PER_DAY: u64 = 86_400;
/// 9999-12-31T23:59:59Z, the last instant whose RFC 3339 form still sorts as text.
const LAST_SORTABLE_SECS: i64 = 253_402_300_799;

/// `now - secs`, never earlier than the Unix epoch.
pub fn utc_secs_ago(now: DateTime<Utc>, secs: u64) -> DateTime<Utc> {
    i64::try_from(secs)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|d| now.checked_sub_signed(d))
        .map_or(DateTime::UNIX_EPOCH, |t| t.max(DateTime::UNIX_EPOCH))
}

/// `now - days`, never earlier than the Unix epoch.
pub fn utc_days_ago(now: DateTime<Utc>, days: u64) -> DateTime<Utc> {
    utc_secs_ago(now, days.saturating_mul(SECS_PER_DAY))
}

/// `now + secs`, never later than the year 9999.
pub fn utc_secs_from(now: DateTime<Utc>, secs: u64) -> DateTime<Utc> {
    let last = DateTime::from_timestamp(LAST_SORTABLE_SECS, 0).unwrap_or(DateTime::<Utc>::MAX_UTC);
    i64::try_from(secs)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|d| now.checked_add_signed(d))
        .map_or(last, |t| t.min(last))
}

/// `now + days`, never later than the year 9999.
pub fn utc_days_from(now: DateTime<Utc>, days: u64) -> DateTime<Utc> {
    utc_secs_from(now, days.saturating_mul(SECS_PER_DAY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_amounts_match_plain_arithmetic() {
        let now = Utc::now();
        assert_eq!(utc_days_ago(now, 30), now - TimeDelta::days(30));
        assert_eq!(utc_secs_ago(now, 90), now - TimeDelta::seconds(90));
        assert_eq!(utc_days_from(now, 7), now + TimeDelta::days(7));
        assert_eq!(utc_secs_from(now, 60), now + TimeDelta::seconds(60));
    }

    #[test]
    fn oversized_amounts_saturate_instead_of_panicking() {
        let now = Utc::now();
        for days in [99_999_999, u64::from(u32::MAX), u64::MAX] {
            assert_eq!(utc_days_ago(now, days), DateTime::UNIX_EPOCH);
            let far = utc_days_from(now, days);
            assert!(far > now);
            assert!(far.to_rfc3339().starts_with("9999-12-31"));
        }
        assert_eq!(utc_secs_ago(now, u64::MAX), DateTime::UNIX_EPOCH);
        assert!(utc_secs_from(now, u64::MAX) > now);
    }
}
