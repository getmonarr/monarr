use crate::files::Directory;
use chrono::{DateTime, Utc};
use monarr_swarm_crypto::certs::SwarmOperationalEpochSummary;
use serde::Deserialize;
use zeroize::Zeroizing;

#[derive(Deserialize)]
struct Source {
    epoch_source: Option<String>,
}

pub(crate) struct Daily {
    day: u64,
    pub(crate) document: Zeroizing<Vec<u8>>,
}

#[derive(Clone, Copy)]
pub(crate) struct Pin {
    day: u64,
    digest: blake3::Hash,
}

impl Daily {
    pub(crate) fn pin(&self) -> Pin {
        Pin {
            day: self.day,
            digest: blake3::hash(&self.document),
        }
    }
}

impl Pin {
    pub(crate) fn check(&self, files: &Directory, now: DateTime<Utc>) -> Option<()> {
        if i64::try_from(self.day).ok()? != now.timestamp().div_euclid(86400) {
            return None;
        }
        (blake3::hash(&files.epoch(self.day).ok()?) == self.digest).then_some(())
    }
}

/// A missing or unreadable local source must never fall back to another day
/// or allow the other party to choose the key. The full parser in Plan also
/// rejects unknown fields, duplicate fields and mixed schedules.
pub(crate) fn read(
    files: &Directory,
    policy: &[u8],
    now: DateTime<Utc>,
) -> Result<Option<Daily>, ()> {
    let source: Source = serde_json::from_slice(policy).map_err(|_| ())?;
    match source.epoch_source.as_deref() {
        None if !files.shared_day() => Ok(None),
        Some("daily") => {
            let day = u64::try_from(now.timestamp().div_euclid(86400)).map_err(|_| ())?;
            Ok(Some(Daily {
                day,
                document: files.epoch(day).map_err(|_| ())?,
            }))
        }
        _ => Err(()),
    }
}

// Governance removals must still reach the member if the day's file is
// missing or broken. No hint installs anything or changes the epoch pin.
pub(crate) fn current_hint(
    files: &Directory,
    policy: &[u8],
    swarm: &str,
    now: DateTime<Utc>,
) -> Option<(u64, u32)> {
    match read(files, policy, now).ok()? {
        Some(daily) => {
            let summary: Next = serde_json::from_slice(&daily.document).ok()?;
            if daily.day != summary.epoch.day {
                return None;
            }
            hint(&daily.document, swarm, now)
        }
        None => hint(policy, swarm, now),
    }
}

// Parse separately from the signed history. An unusable epoch must never
// suppress a removal. No key material is deserialized into these structs.
#[derive(Deserialize)]
struct Schedule {
    epoch: SwarmOperationalEpochSummary,
    next_epoch: Option<Next>,
}

#[derive(Deserialize)]
struct Next {
    epoch: SwarmOperationalEpochSummary,
}

// This only prompts a renewal. The selected key, summary and roster still
// require independent verification at issuance and installation.
pub(super) fn hint(policy: &[u8], swarm: &str, now: DateTime<Utc>) -> Option<(u64, u32)> {
    let schedule: Schedule = serde_json::from_slice(policy).ok()?;
    let today = u64::try_from(now.timestamp().div_euclid(86400)).ok()?;
    let base = schedule.epoch;
    if base.swarm_id_hex != swarm {
        return None;
    }
    let selected = if base.day == today {
        base
    } else if base.day.checked_add(1) == Some(today) {
        schedule.next_epoch?.epoch
    } else {
        return None;
    };
    (selected.swarm_id_hex == swarm
        && selected.day == today
        && selected.issued_at <= now
        && selected.issued_at.date_naive() == now.date_naive()
        && !selected.quorum_sigs.is_empty())
    .then_some((today, selected.rev))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::{json, Value};
    use uuid::Uuid;

    #[test]
    fn hint_follows_the_current_utc_summary_only() {
        let swarm = "ab".repeat(32);
        let midnight = DateTime::from_timestamp(21001 * 86400, 0).unwrap();
        let before = midnight - Duration::seconds(1);
        let id = Uuid::new_v4();
        let summary = |day: u64, rev: u32, at: DateTime<Utc>| {
            json!({
                "swarm_id_hex":swarm,"day":day,"rev":rev,"issued_at":at,
                "committed_cert_ids":[id],"revealed_cert_ids":[id],
                "epoch_beacon_hex":"aa".repeat(32),
                "quorum_sigs":[{"signer_cert_id":id,"alg":"ed25519-v1","signature_b64":"fixture"}]
            })
        };
        let policy = json!({
            "epoch":summary(21000, 11, before),
            "next_epoch":{"epoch":summary(21001, 0, midnight)},
        });
        let read = |policy: &Value, now| hint(&serde_json::to_vec(policy).unwrap(), &swarm, now);
        assert_eq!(read(&policy, before), Some((21000, 11)));
        assert_eq!(read(&policy, midnight), Some((21001, 0)));
        assert_eq!(read(&policy, midnight + Duration::days(1)), None);
        assert_eq!(read(&json!({"epoch":policy["epoch"]}), midnight), None);
        for (path, changed) in [
            ("/next_epoch/epoch/issued_at", json!(before)),
            (
                "/next_epoch/epoch/issued_at",
                json!(midnight + Duration::seconds(1)),
            ),
            ("/next_epoch/epoch/swarm_id_hex", json!("cd".repeat(32))),
            ("/next_epoch/epoch/day", json!(21002)),
            ("/next_epoch/epoch/rev", json!("9\r\nsecret")),
            ("/next_epoch/epoch/quorum_sigs", json!([])),
            ("/epoch/day", json!(20999)),
        ] {
            let mut bad = policy.clone();
            *bad.pointer_mut(path).unwrap() = changed;
            assert_eq!(read(&bad, midnight), None, "{path}");
        }
    }
}
