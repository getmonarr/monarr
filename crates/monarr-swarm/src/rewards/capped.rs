use super::*;

#[test]
fn cap_limits_cumulative_earnings_without_resetting_fractional_time() {
    // 38 mBP/hour takes 95 seconds for the first whole unit. Split that
    // time around the daily usage reset, then run past a three-unit cap.
    let start = DAY - 90;
    let total = |at| cumulative_bonus_mbp(38, at - start, Some(3)).unwrap();
    assert_eq!(total(DAY), 0);
    assert_eq!(total(DAY + 4), 0);
    assert_eq!(total(DAY + 5), 1);
    assert_eq!(total(DAY + 3600) - total(DAY + 5), 2);
    assert_eq!(total(start + 7 * DAY) - total(DAY + 3600), 0);
    assert_eq!(cumulative_bonus_mbp(38, HOUR, None), Ok(38));
}

#[test]
fn cap_uses_the_selected_hourly_share_for_its_seven_day_upper_bound() {
    for rate in [19, 38] {
        let full = 168 * rate;
        for invalid in [i64::MIN, -1, 0, full + 1, i64::MAX] {
            assert_eq!(cumulative_bonus_mbp(rate, 0, Some(invalid)), Err(INVALID));
        }
        assert_eq!(cumulative_bonus_mbp(rate, HOUR, Some(full)), Ok(rate));
        assert_eq!(cumulative_bonus_mbp(rate, 7 * DAY, Some(full)), Ok(full));
        assert!(cumulative_bonus_mbp(rate, -1, Some(full)).is_err());
        assert!(cumulative_bonus_mbp(rate, 7 * DAY + 1, Some(full)).is_err());
    }
    assert_eq!(cumulative_bonus_mbp(0, HOUR, Some(1)), Err(INVALID));
}
