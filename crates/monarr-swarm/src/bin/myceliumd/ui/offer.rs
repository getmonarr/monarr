//! Private rescue terms. Keep signatures, the confirmation digest and all
//! member identifiers off screen, including on malformed replies.

use super::Request;
use crate::rewards::Command;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

pub(super) struct Preview {
    id: String,
    digest: String,
    deadline: i64,
}

impl Preview {
    pub(super) fn accept(self, id: &str, now: i64) -> Option<Request> {
        (self.id == id && now < self.deadline).then_some(Request::Rewards {
            command: Command::Accept {
                id: self.id,
                confirm: self.digest,
            },
        })
    }
}

#[derive(Deserialize)]
struct Terms {
    id: String,
    edition_id: String,
    info_hash_v1: String,
    size_bytes: u64,
    files: u32,
    file_index: Option<u32>,
    verified_at_acceptance: u32,
    rate_mbp_per_hour: u64,
    maximum_mbp: u64,
    limited: bool,
    batch: bool,
    qualified_at: i64,
    latest_qualification: i64,
    term_end: i64,
    valid_until: i64,
    confirmation_sha256: Option<String>,
}

#[derive(Deserialize)]
struct Reply {
    offer: Terms,
    accepted: bool,
    committed: bool,
    expired: bool,
    replayed: bool,
}

#[derive(Deserialize)]
struct Page {
    offers: Vec<Reply>,
    next: Option<String>,
    transfer_started: bool,
    posted: bool,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn utc(at: i64) -> Option<String> {
    Some(
        DateTime::<Utc>::from_timestamp(at, 0)?
            .format("%F %T UTC")
            .to_string(),
    )
}

fn progress(value: &Value, now: i64) -> Option<String> {
    use monarr_swarm::rewards::delivery::{Ribbon, ServiceView};
    if value["ok"] != true || value["private"] != true {
        return None;
    }
    let v: ServiceView = serde_json::from_value(value["progress"].clone()).ok()?;
    if !(v.as_of..v.valid_until).contains(&now) {
        return None;
    }
    let time = |n: i64| format!("{}h {:02}m {:02}s", n / 3600, n / 60 % 60, n % 60);
    let mut lines = vec![
        format!(
            "Your private service record  ·  {}  ·  refresh by {}",
            utc(v.as_of)?,
            utc(v.valid_until)?
        ),
        format!(
            "Confirmed {}  ·  {} qualifying weeks  ·  {} qualifying months",
            time(v.service.verified_seconds),
            v.qualifying_weeks,
            v.service.qualifying_months
        ),
        format!("Since Monday UTC  ·  {}", time(v.week_seconds)),
        format!(
            "15 days {}  ·  30 days {}  ·  180 days {}  ·  365 days {}",
            time(v.seconds_15d),
            time(v.seconds_30d),
            time(v.seconds_180d),
            time(v.seconds_365d)
        ),
    ];
    for year in v.years {
        lines.push(format!(
            "{} UTC  ·  {}",
            year.year,
            time(year.verified_seconds)
        ));
    }
    for ribbon in v.ribbons {
        lines.push(
            match ribbon {
                Ribbon::FirstWatch => "Earned  ·  First Watch",
                Ribbon::LongService => "Earned  ·  Long Service",
            }
            .into(),
        );
    }
    if v.first_watch_remaining_seconds > 0 {
        lines.push(format!(
            "First Watch  ·  {} left",
            time(v.first_watch_remaining_seconds)
        ));
    }
    if v.long_service_remaining_months > 0 {
        lines.push(format!(
            "Long Service  ·  {} more months with 24 hours each",
            v.long_service_remaining_months
        ));
    }
    Some(lines.join("\n"))
}

pub(super) fn display(
    request: &Request,
    value: &Value,
    now: i64,
    interactive: bool,
) -> Option<(String, Option<Preview>)> {
    let Request::Rewards { command } = request else {
        return None;
    };
    let (id, preview) = match command {
        Command::Progress {} => {
            let text = progress(value,now).unwrap_or_else(||
                "Private progress unavailable. Check your membership and refresh your signed record.".into());
            return Some((text, None));
        }
        Command::Offers { after } => {
            // Even a malformed list must never reach the raw JSON printer
            // or turn a previous offer preview into permission to sign.
            let text = if value["ok"] == true {
                serde_json::from_value::<Page>(value.clone())
                    .ok()
                    .and_then(|page| page.render(after.as_deref(), now))
                    .unwrap_or_else(|| "Could not verify this page. Refresh with ‘offers’.".into())
            } else {
                "Offers unavailable. Check your membership and reward access.".into()
            };
            return Some((text, None));
        }
        Command::Offer { id } => (id, true),
        Command::Accept { id, .. } | Command::Commitment { id } => (id, false),
        _ => return None,
    };
    if value["ok"] != true {
        // Never echo arbitrary contents of a malformed error field.
        let text = match value["error"].as_str() {
            Some("reward_preview_required") => "Review the current offer again before signing.",
            Some("reward_expired") => "Offer expired. Request fresh terms.",
            _ => "Could not verify this offer. Check your membership and reward access.",
        };
        return Some((text.into(), None));
    }
    let view = serde_json::from_value::<Reply>(value.clone())
        .ok()
        .and_then(|reply| reply.render(id, preview, now, interactive));
    Some(view.unwrap_or_else(|| {
        (
            "Could not verify the offer details. Review again.".into(),
            None,
        )
    }))
}

impl Terms {
    // The tier describes eligibility at the time of this quote. The
    // signed rate already reflects the tier and any edition split.
    fn summary(&self) -> Option<(String, String)> {
        if !crate::control::valid_id(&self.id)
            || !hex(&self.edition_id, 64)
            || !hex(&self.info_hash_v1, 40)
            || self.files == 0
            || self.size_bytes == 0
            || self.rate_mbp_per_hour == 0
            || self.maximum_mbp == 0
            || self.qualified_at <= 0
            || self.valid_until <= 0
            || self.latest_qualification < self.qualified_at
            || self.term_end <= self.latest_qualification
        {
            return None;
        }
        let file = match self.file_index {
            Some(i) if i < self.files => format!("File {} of {}", i + 1, self.files),
            Some(_) => return None,
            None if self.files > 1 => format!("One file in a {}-file edition", self.files),
            None => "Single file".into(),
        };
        let need = match self.verified_at_acceptance {
            0 => "Restoration tier · No verified seeders · 5× tier",
            1 => "Critical · Needs 4 more · 5× tier",
            2 => "Endangered · Needs 3 more · 4× tier",
            3 => "Vulnerable · Needs 2 more · 3× tier",
            4 => "Needs 1 more · 2× tier",
            _ => return None,
        };
        let status = format!(
            "{} of 5 verified seeders at offer · {need}",
            self.verified_at_acceptance
        );
        Some((file, status))
    }
}

impl Page {
    fn render(&self, after: Option<&str>, now: i64) -> Option<String> {
        if self.transfer_started || self.posted || self.offers.len() > 20 {
            return None;
        }
        if self.offers.is_empty() {
            return self
                .next
                .is_none()
                .then(|| "No active offers on this page.".into());
        }
        let mut lines = vec!["Rescue offers · Counts and tiers reflect the original offer. Current availability unknown.".into()];
        let mut previous = after.unwrap_or_default();
        for row in &self.offers {
            let q = &row.offer;
            let deadline = q.valid_until.min(q.term_end);
            if q.id.as_str() <= previous
                || row.replayed
                || row.committed
                || row.expired
                || q.confirmation_sha256.is_some()
                || now >= deadline
            {
                return None;
            }
            let (file, status) = q.summary()?;
            let state = if row.accepted {
                "Consent recorded"
            } else {
                "Review"
            };
            lines.push(format!(
                "\n{status}\n{file} · {} bytes · Torrent {}…\n\
                 {} mBP per verified hour · Maximum {} mBP · Offer deadline {}\n\
                 {state} · offer {}",
                q.size_bytes,
                &q.info_hash_v1[..16],
                q.rate_mbp_per_hour,
                q.maximum_mbp,
                utc(deadline)?,
                q.id
            ));
            previous = &q.id;
        }
        lines.push(
            "\nEnter ‘offer ID’ to inspect terms. Listing starts no request, transfer or payment."
                .into(),
        );
        if let Some(cursor) = &self.next {
            if cursor != previous {
                return None;
            }
            lines.push(format!("Next page · offers {cursor}"));
        }
        Some(lines.join("\n"))
    }
}

impl Reply {
    fn render(
        self,
        id: &str,
        preview: bool,
        now: i64,
        interactive: bool,
    ) -> Option<(String, Option<Preview>)> {
        let q = self.offer;
        if q.id != id {
            return None;
        }
        let (file, status) = q.summary()?;
        let batch = if q.batch {
            "Shared budget"
        } else {
            "Individual offer"
        };
        let limit = if q.limited {
            "reduced cap"
        } else {
            "full allowance"
        };
        let deadline = q.valid_until.min(q.term_end);
        let qualification = if q.qualified_at == q.latest_qualification {
            format!("Qualification time {}", utc(q.qualified_at)?)
        } else {
            format!(
                "Qualify from {} through {}",
                utc(q.qualified_at)?,
                utc(q.latest_qualification)?
            )
        };
        let cutoff =
            if preview && !self.accepted && !self.committed && !self.expired && now < deadline {
                "Accept before"
            } else {
                "Offer deadline"
            };
        let mut text = format!(
            "Rescue bonus   ·   {batch}   ·   {id}\n\
             Edition {}…   ·   Torrent {}…\n\
             {file}   ·   {} bytes\n{status}\nCurrent availability unknown.\n\
             Maximum {} mBP ({limit})   ·   {} mBP per verified hour\n\
             {cutoff} {}\n\
             {qualification}\n\
             Service ends by {}\n\
             Only verified seeding earns credit. Recovery or lost access can end earnings early.\n\
             No download, seeding job or payment starts here.",
            &q.edition_id[..20],
            &q.info_hash_v1[..16],
            q.size_bytes,
            q.maximum_mbp,
            q.rate_mbp_per_hour,
            utc(deadline)?,
            utc(q.term_end)?
        );
        if self.committed {
            text.push_str("\nFunding receipt verified. Check current permission and available service time before seeding.");
            if now >= q.term_end {
                text.push_str(" This term has ended.");
            }
        } else if self.accepted {
            text.push_str(if self.replayed {
                "\nConsent already recorded. No new signature is needed."
            } else {
                "\nConsent signed. The funding receipt still needs verification."
            });
        } else if self.expired || now >= deadline {
            text.push_str("\nOffer expired. Request fresh terms.");
        } else if preview && !interactive {
            text.push_str("\nReview in an interactive terminal to sign, or use the CLI with the exact confirmation digest.");
        } else if preview {
            let digest = q.confirmation_sha256.filter(|s| hex(s, 64))?;
            text.push_str(&format!("\nTo sign these terms, enter ‘accept {id} confirm’ next. Any other command cancels this preview."));
            return Some((
                text,
                Some(Preview {
                    id: q.id,
                    digest,
                    deadline,
                }),
            ));
        } else {
            return None;
        }
        Some((text, None))
    }
}

#[cfg(test)]
mod tests {
    use super::super::action;
    use super::*;
    use serde_json::json;

    const ID: &str = "00000000000000000000000000000001";
    const NOW: i64 = 1_700_000_000;

    #[test]
    fn progress_renders_private_totals_without_arming_or_dumping_records() {
        let request = action("progress", None, NOW).unwrap();
        assert!(action("progress another-member", None, NOW).is_none());
        assert!(
            serde_json::from_value::<Command>(json!({"operation":"progress","id":ID})).is_err()
        );
        let mut r = json!({"ok":true,"private":true,"progress":{
            "as_of":NOW,"valid_until":NOW+1,
            "service":{"verified_seconds":86400,"first_watch_at":NOW,"qualifying_months":1,"long_service_at":null},
            "seconds_15d":86400,"seconds_30d":86400,"seconds_180d":86400,"seconds_365d":86400,
            "qualifying_weeks":1,"week_seconds":86400,"years":[{"year":2023,"verified_seconds":86400}],
            "ribbons":["FirstWatch"],"first_watch_remaining_seconds":0,"long_service_remaining_months":11
        }});
        let (text, preview) = display(&request, &r, NOW, true).unwrap();
        assert!(preview.is_none());
        assert!(text.contains("Earned  ·  First Watch") && text.contains("11 more months"));
        assert!(text.contains("2023 UTC  ·  24h") && text.contains("15 days 24h"));
        let held = display(&request, &r, NOW + 1, true).unwrap().0;
        assert!(!held.contains("24h"));
        r["progress"]["actor"] = json!("private-identifier");
        assert_eq!(display(&request, &r, NOW, true).unwrap().0, held);
        assert!(!held.contains("private-identifier"));
    }

    fn reply() -> Value {
        json!({
            "ok":true, "accepted":false, "committed":false, "expired":false, "replayed":false,
            "offer":{
                "id":ID, "edition_id":"ef".repeat(32), "info_hash_v1":"ab".repeat(20),
                "size_bytes":65678, "files":3, "file_index":1, "verified_at_acceptance":2,
                "rate_mbp_per_hour":167, "maximum_mbp":9, "limited":true, "batch":true,
                "qualified_at":NOW, "latest_qualification":NOW+120, "term_end":NOW+300,
                "valid_until":NOW+60, "confirmation_sha256":"dc".repeat(32),
                "unrelated":"private-member-data"
            }
        })
    }

    fn preview(r: &Value) -> (String, Option<Preview>) {
        display(
            &action(&format!("offer {ID}"), None, NOW).unwrap(),
            r,
            NOW,
            true,
        )
        .unwrap()
    }

    fn page() -> Value {
        let mut row = reply();
        row["offer"]
            .as_object_mut()
            .unwrap()
            .remove("confirmation_sha256");
        json!({"ok":true,"offers":[row],"next":null,"posted":false,"transfer_started":false})
    }

    fn listing(value: &Value) -> String {
        let request = action("offers", preview(&reply()).1, NOW).unwrap();
        let (text, pending) = display(&request, value, NOW, true).unwrap();
        assert!(action(&format!("accept {ID} confirm"), pending, NOW).is_none());
        assert!(!text.contains("private-member-data") && !text.contains('\u{001b}'));
        assert!(!text.contains(&"dc".repeat(32)) && !text.contains(&"ab".repeat(20)));
        assert!(!text.contains(&"ef".repeat(32)) && !text.contains(" confirm"));
        text
    }

    #[test]
    fn list_and_details_show_offer_tiers_without_multiplying_the_signed_amount() {
        for (h, name, tier) in [
            (0, "Restoration tier · No verified seeders", 5),
            (1, "Critical", 5),
            (2, "Endangered", 4),
            (3, "Vulnerable", 3),
            (4, "Needs 1 more", 2),
        ] {
            let mut list = page();
            list["offers"][0]["offer"]["verified_at_acceptance"] = json!(h);
            let mut terms = reply();
            terms["offer"]["verified_at_acceptance"] = json!(h);
            for text in [listing(&list), preview(&terms).0] {
                assert!(text.contains(&format!("{h} of 5 verified seeders at offer")));
                assert!(text.contains("Current availability unknown."));
                assert!(text.contains(name) && text.contains(&format!("{tier}× tier")));
                assert!(
                    text.contains("167 mBP per verified hour") && text.contains("Maximum 9 mBP")
                );
            }
        }
    }

    #[test]
    fn pages_allow_review_without_arming_consent_or_claiming_funding() {
        let mut p = page();
        p["next"] = json!(ID);
        p["offers"][0]["accepted"] = json!(true);
        let text = listing(&p);
        assert!(text.contains(&format!("Consent recorded · offer {ID}")));
        assert!(text.contains(&format!("Next page · offers {ID}")));
        assert!(!text.contains("Funding receipt verified"));
        let next = action(&format!("offers {ID}"), None, NOW).unwrap();
        assert!(matches!(&next, Request::Rewards {
            command: Command::Offers { after: Some(cursor) }
        } if cursor == ID));
        let (text, _) = display(&next, &p, NOW, true).unwrap();
        assert!(text.contains("Could not verify")); // Never repeat or go backwards.
        assert!(action("offers invalid", None, NOW).is_none());
        assert!(action(&format!("offers {ID} confirm"), None, NOW).is_none());
        p["offers"] = json!([]);
        p["next"] = Value::Null;
        assert!(listing(&p).contains("No active offers"));
        assert!(!listing(&p).contains("Restoration tier"));
    }

    #[test]
    fn malformed_or_stale_pages_are_withheld_without_exposing_private_details() {
        for (path, bad) in [
            ("/next", json!("\u{001b}c")),
            ("/posted", json!(true)),
            ("/transfer_started", json!(true)),
            ("/offers/0", reply()), // Single-offer approval token on a read-only page.
            ("/offers/0/offer/verified_at_acceptance", json!(5)),
            ("/offers/0/offer/valid_until", json!(NOW)),
            ("/offers/0/offer/id", json!("\u{001b}c")),
            ("/offers/0/offer/info_hash_v1", json!("bad")),
            ("/offers/0/committed", json!(true)),
            ("/offers/0/expired", json!(true)),
        ] {
            let mut p = page();
            *p.pointer_mut(path).unwrap() = bad;
            let text = listing(&p);
            assert!(text.contains("Could not verify") && !text.contains(ID));
        }
        let denied = json!({"ok":false, "error":"private-member-data"});
        assert!(listing(&denied).contains("Offers unavailable"));
        assert!(!preview(&denied).0.contains("private-member-data"));
    }

    #[test]
    fn piped_panel_input_cannot_accept_an_unseen_offer() {
        let request = action(&format!("offer {ID}"), None, NOW).unwrap();
        let (text, pending) = display(&request, &reply(), NOW, false).unwrap();
        assert!(text.contains("interactive terminal"));
        assert!(action(&format!("accept {ID} confirm"), pending, NOW).is_none());
    }

    #[test]
    fn immediate_confirmation_only_binds_displayed_terms() {
        let command = format!("accept {ID} confirm");
        let (text, mut pending) = preview(&reply());
        for public in [
            "File 2 of 3",
            "Maximum 9 mBP (reduced cap)",
            "167 mBP per verified hour",
            "Accept before 2023-11-14 22:14:20 UTC",
            "Service ends by 2023-11-14 22:18:20 UTC",
            &command,
        ] {
            assert!(text.contains(public));
        }
        for private in [
            "private-member-data",
            &"dc".repeat(32),
            &"ef".repeat(32),
            &"ab".repeat(20),
        ] {
            assert!(!text.contains(private));
        }
        let Some(Request::Rewards {
            command: Command::Accept { id, confirm },
        }) = action(&command, pending.take(), NOW + 59)
        else {
            panic!("missing acceptance")
        };
        assert_eq!(id, ID);
        assert_eq!(confirm, "dc".repeat(32));
        assert!(action(&command, pending.take(), NOW).is_none());
        assert!(action(&command, preview(&reply()).1, NOW + 60).is_none());
        assert!(action(&format!("accept {ID}"), preview(&reply()).1, NOW).is_none());
        assert!(action(
            &format!("accept {} confirm", "ff".repeat(16)),
            preview(&reply()).1,
            NOW
        )
        .is_none());
        let mut other = preview(&reply()).1;
        assert!(action("authenticate", other.take(), NOW).is_some());
        assert!(action(&command, other.take(), NOW).is_none());
    }

    #[test]
    fn malformed_or_expired_replies_cannot_arm_consent_or_dump_documents() {
        for (field, bad) in [
            ("id", json!("55".repeat(16))),
            ("confirmation_sha256", Value::Null),
            ("edition_id", json!("\u{001b}c")),
            ("file_index", json!(3)),
            ("valid_until", json!(NOW)),
            ("term_end", json!(NOW)),
        ] {
            let mut v = reply();
            v["offer"][field] = bad;
            let (text, pending) = preview(&v);
            assert!(pending.is_none());
            assert!(!text.contains("private-member-data") && !text.contains('\u{001b}'));
        }
        let mut v = reply();
        v["expired"] = json!(true);
        assert!(preview(&v).1.is_none());
    }

    #[test]
    fn accepted_and_historical_terms_never_prompt_for_a_second_signature() {
        let mut v = reply();
        v["accepted"] = json!(true);
        v["offer"]["confirmation_sha256"] = Value::Null;
        let (message, pending) = preview(&v);
        assert!(pending.is_none() && message.contains("Consent signed"));
        v["replayed"] = json!(true);
        assert!(preview(&v).0.contains("already recorded"));
        v["committed"] = json!(true);
        v["expired"] = json!(true);
        let receipt = action(&format!("commitment {ID}"), None, NOW + 301).unwrap();
        let (message, pending) = display(&receipt, &v, NOW + 301, true).unwrap();
        assert!(pending.is_none());
        assert!(message.contains("Funding receipt verified") && message.contains("term has ended"));
        assert!(!message.contains("Accept before"));
    }
}
