//! A fresh grant from a fast host can arrive before its signed start.
//! Retain that response for a short, bounded interval. Never move the
//! verifier's clock forward or extend any credential's validity.
use super::*;

const MAX_WAIT: Duration = Duration::from_secs(3);

fn delay(now: DateTime<Utc>, issued: DateTime<Utc>, end: DateTime<Utc>) -> Option<Duration> {
    if issued.date_naive() != now.date_naive() || issued.max(now) >= end {
        return None;
    }
    let wait = (issued - now).to_std().unwrap_or_default();
    (wait <= MAX_WAIT).then_some(wait)
}

pub(crate) async fn await_issue(issued: DateTime<Utc>, end: DateTime<Utc>) -> bool {
    let Some(wait) = delay(Utc::now(), issued, end) else {
        return false;
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    // Sleep is monotonic. Re-read UTC to catch clock corrections, expiry
    // and suspension over midnight. A second wait must not extend the cap.
    delay(Utc::now(), issued, end) == Some(Duration::ZERO)
}

pub(super) async fn await_lease(raw: &SecretString, requested_day: Option<u64>) -> bool {
    // This untrusted hint can only delay checking a response. The original
    // package still has to pass the full enrollment and quorum verifier.
    #[derive(Deserialize)]
    struct Slot<'a> {
        lease: &'a str,
    }
    let Ok(slot) = serde_json::from_str::<Slot<'_>>(raw.expose_secret()) else {
        return false;
    };
    let Ok(lease) = SwarmStandingLease::decode(slot.lease) else {
        return false;
    };
    let day = lease.issued_at.timestamp().div_euclid(86_400);
    Some(lease.operational_epoch_day) == requested_day
        && u64::try_from(day).ok() == requested_day
        && await_issue(lease.issued_at, lease.expires_at).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as Span;

    #[test]
    fn same_day_only_and_never_extend_the_issued_window() {
        let midnight = DateTime::from_timestamp(21_000 * 86_400, 0).unwrap();
        let now = midnight + Span::hours(5);
        let end = now + Span::hours(1);
        let last = midnight - Span::seconds(1);
        let limit = now + Span::seconds(3);
        assert_eq!(delay(now, now, end), Some(Duration::ZERO));
        assert_eq!(delay(now, limit, end), Some(MAX_WAIT));
        assert_eq!(delay(now, limit + Span::nanoseconds(1), end), None);
        assert_eq!(delay(now, limit, limit), None);
        assert_eq!(delay(end, now, end), None);
        assert_eq!(delay(last, midnight, end), None);
        assert_eq!(delay(midnight, last, end), None);
    }
}
