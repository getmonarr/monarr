/// SABnzbd's file age uses the largest whole unit, measured in UTC. A
/// future posting has negative whole days, just like Python timedelta.
pub(super) fn file_age(posted_at: Option<i64>, now: i64) -> String {
    let Some(seconds) = posted_at.and_then(|posted| now.checked_sub(posted)) else {
        return "-".to_owned();
    };
    let days = seconds.div_euclid(86_400);
    if days != 0 {
        format!("{days}d")
    } else if seconds >= 3_600 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}m", seconds / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::file_age;

    #[test]
    fn sab_file_age_matches_5_1_3_boundaries() {
        let now = 1_700_000_000;
        for (elapsed, expected) in [
            (-86_401, "-2d"),
            (-86_400, "-1d"),
            (-1, "-1d"),
            (0, "0m"),
            (59, "0m"),
            (60, "1m"),
            (3_599, "59m"),
            (3_600, "1h"),
            (86_399, "23h"),
            (86_400, "1d"),
            (172_800, "2d"),
        ] {
            assert_eq!(file_age(Some(now - elapsed), now), expected);
        }
        assert_eq!(file_age(None, now), "-");
    }
}
