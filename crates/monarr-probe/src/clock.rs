//! Exact clock conversion. Always rescale an absolute boundary. The duration
//! of the interval [a,b) is scale(b) - scale(a), never scale(b-a) on repeat.
use anyhow::{ensure, Result};
use containr::Timebase;

/// One tick is one microsecond in newly written files that need a new clock.
pub const MICROSECONDS: u32 = 1_000_000;
pub const MKV_TICK_NS: u64 = 1_000;

pub(crate) fn rescale(value: i64, base: Timebase, units: u32) -> Result<i64> {
    ensure!(
        base.num != 0 && base.den != 0 && units != 0,
        "invalid timebase"
    );
    let n = i128::from(value) * i128::from(base.num) * i128::from(units);
    let d = i128::from(base.den);
    Ok(i64::try_from((n + n.signum() * d / 2) / d)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_hour_clocks_keep_their_phase() {
        for (rate, step) in [
            (24, 1),
            (24_000, 1001),
            (30_000, 1001),
            (44_100, 1024),
            (48_000, 1024),
            (48_000, 1536),
        ] {
            let timebase = Timebase::from_timescale(rate);
            let end = i64::from(rate) * 7200;
            let mut last = 0i64;
            let mut total = 0i64;
            let mut peak = 0i64;
            let mut ts = 0;
            while ts < end {
                ts = (ts + step).min(end);
                let next = rescale(ts, timebase, MICROSECONDS).unwrap();
                total += next - last;
                last = next;
                peak = peak.max((total * i64::from(rate) - ts * i64::from(MICROSECONDS)).abs());
            }
            assert_eq!(total, 7_200_000_000, "clock {rate}/{step}");
            assert!(
                2 * peak <= i64::from(rate),
                "excessive rounding at {rate}/{step}"
            );
            assert_eq!(rescale(-end, timebase, MICROSECONDS).unwrap(), -total);
        }
    }
}
