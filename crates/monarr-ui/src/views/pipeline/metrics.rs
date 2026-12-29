//! Queue values shared by the full transfer list and live transfer deltas.
use super::*;
use std::cmp::{Ordering, Reverse};

// These identify individual submissions, not groups of downloads. Preserve
// ordinary user tags such as "monarr-kids" and the exact marker for search.
fn job_tag(tag: &str) -> bool {
    let Some(id) = tag.strip_prefix("monarr-") else {
        return false;
    };
    if let Some(hex) = id.strip_prefix("handoff-") {
        return hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_hexdigit());
    }
    if let Some(seq) = id.strip_prefix("xseed-") {
        return seq.split_once('-').is_some_and(|(time, n)| {
            !time.is_empty()
                && !n.is_empty()
                && time.bytes().chain(n.bytes()).all(|c| c.is_ascii_digit())
        });
    }
    let uuid = id.strip_prefix("manual-").unwrap_or(id);
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verification {
    Loading,
    Verified,
    Verifying { pct_tenths: u16, mib_tenths: u32 },
    TagOnly,
    DownloadPending,
    ImportPending,
    Unverified,
    Unavailable,
}

fn active_verify_progress(row: &Value) -> Option<(u16, u32)> {
    let vp = row.get("monarr_verify_progress")?;
    let total = vp.get("total_bytes").and_then(Value::as_u64)?;
    if total == 0 {
        return None;
    }
    let done = vp
        .get("bytes_verified")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(total);
    let pct_tenths = ((u128::from(done) * 1000) / u128::from(total)) as u16;
    let mib = vp
        .get("mib_per_sec")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    let mib_tenths = (mib * 10.0).round().min(f64::from(u32::MAX)) as u32;
    Some((pct_tenths, mib_tenths))
}

fn verifying_label(pct_tenths: u16, mib_tenths: u32) -> String {
    let pct = (pct_tenths + 5) / 10;
    if mib_tenths >= 100 {
        crate::api::sbuf!("Verifying ", pct, "% · ", (mib_tenths + 5) / 10, " MiB/s")
    } else if mib_tenths > 0 {
        crate::api::sbuf!(
            "Verifying ",
            pct,
            "% · ",
            mib_tenths / 10,
            ".",
            mib_tenths % 10,
            " MiB/s"
        )
    } else {
        crate::api::sbuf!("Verifying ", pct, "%")
    }
}

impl Verification {
    pub(super) fn from_value(row: &Value) -> Self {
        if verification::flag(row) == Some(true) {
            Self::Verified
        } else if let Some((pct_tenths, mib_tenths)) = active_verify_progress(row) {
            Self::Verifying {
                pct_tenths,
                mib_tenths,
            }
        } else if b_field(row, &["monarr_import_pending"]) {
            Self::ImportPending
        } else if verification::tagged(row) {
            Self::TagOnly
        } else if s_field(row, &["backend", "client"]) != "qbittorrent" {
            Self::Unavailable
        } else if norm_pct(f_field(row, &["progress"])) < 100.
            && arr_field(row, &["tags"])
                .iter()
                .filter_map(Value::as_str)
                .any(job_tag)
            && matches!(
                s_field(row, &["state"]),
                "downloading" | "queued" | "fetching_metadata" | "checking"
            )
        {
            Self::DownloadPending
        } else {
            Self::Unverified
        }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::Loading => "Checking the current verification status.",
            Self::Verified => "Monarr Verified · All selected media files match their recorded checksums.",
            Self::Verifying { .. } => "Byte checksum verification in progress.",
            Self::TagOnly => "The client has a prior verification tag. Monarr cannot confirm it for this transfer now.",
            Self::DownloadPending => "Verification is pending until the download completes.",
            Self::ImportPending => "Download complete. Library import and verification are still pending.",
            Self::Unverified => "No current verification for this transfer. This does not indicate file damage.",
            Self::Unavailable => "",
        }
    }

    pub(super) fn badge(self) -> Option<AnyView> {
        if let Self::Verifying {
            pct_tenths,
            mib_tenths,
        } = self
        {
            let title = crate::api::sbuf!(
                "Byte checksum verification in progress (",
                pct_tenths / 10,
                ".",
                pct_tenths % 10,
                "%)."
            );
            let label = verifying_label(pct_tenths, mib_tenths);
            return Some(d::span_kids_title(
                "queue-proof pending",
                title,
                vec![sk::icon(IconKind::Clock, 15), d::span_t("", label)],
            ));
        }
        let (class, icon, label) = match self {
            Self::Loading => ("queue-proof pending", IconKind::Clock, "Verifying"),
            Self::Verified => (
                "queue-proof monarr-verified",
                IconKind::Verified,
                "Verified",
            ),
            Self::Verifying { .. } => unreachable!(),
            Self::TagOnly => ("queue-proof", IconKind::Info, "Tag only"),
            Self::DownloadPending => ("queue-proof pending", IconKind::Clock, "Pending"),
            Self::ImportPending => ("queue-proof pending", IconKind::Clock, "Import pending"),
            Self::Unverified => ("queue-proof", IconKind::Help, "Unverified"),
            Self::Unavailable => return None,
        };
        Some(d::span_kids_title(
            class,
            self.description().into(),
            vec![sk::icon(icon, 15), d::span_t("", label.into())],
        ))
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct TransferRow {
    pub(super) key: String,
    pub(super) hash: String,
    pub(super) name: String,
    pub(super) tracker: String,
    pub(super) state: String,
    pub(super) client_state: String,
    pub(super) tracker_status: String,
    pub(super) backend: String,
    pub(super) backend_lower: String,
    pub(super) search_haystack: String,
    pub(super) instance_id: String,
    pub(super) category: String,
    pub(super) tags: Vec<String>,
    pub(super) badge_key: String,
    pub(super) verification: Verification,
    pub(super) is_private: bool,
    pub(super) pct: f64,
    pub(super) dl: u64,
    pub(super) ul: u64,
    pub(super) total_bytes: u64,
    pub(super) downloaded_bytes: u64,
    pub(super) uploaded_bytes: u64,
    pub(super) ratio: f64,
    pub(super) seed_secs: i64,
    pub(super) eta_secs: i64,
    pub(super) added_at: String,
    pub(super) last_activity_at: String,
    pub(super) completed_at: String,
    pub(super) save_path: String,
    pub(super) queue_position: Option<u64>,
    pub(super) num_seeds: Option<u64>,
    pub(super) num_complete: Option<u64>,
    pub(super) num_leechs: Option<u64>,
    pub(super) num_incomplete: Option<u64>,
    pub(super) availability: Option<f64>,
    pub(super) amount_left: Option<u64>,
    pub(super) time_active_secs: Option<i64>,
    pub(super) dl_limit_bps: Option<u64>,
    pub(super) up_limit_bps: Option<u64>,
    pub(super) ratio_limit: Option<f64>,
}

impl TransferRow {
    pub(super) fn from_value(t: &Value) -> Self {
        fn push_ascii_lower(out: &mut String, s: &str) {
            out.extend(s.chars().map(|c| c.to_ascii_lowercase()));
        }
        let hash = s_field(t, &["info_hash", "hash"]);
        let client = s_field(t, &["instance_id"]);
        let name = s_field(t, &["name"]);
        let tracker = s_field(t, &["tracker_domain", "tracker_host"]);
        let client_state = s_field(t, &["client_state"]);
        let backend = s_field(t, &["backend", "client"]);
        let category = s_field(t, &["category"]);
        let tags: Vec<String> = arr_field(t, &["tags"])
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect();
        let backend_lower = backend.to_ascii_lowercase();
        let tags_bytes: usize = tags.iter().map(|s| s.len() + 1).sum();
        let mut search_haystack = String::with_capacity(
            name.len()
                + hash.len()
                + tracker.len()
                + category.len()
                + client_state.len()
                + tags_bytes
                + 5,
        );
        for part in [name, hash, tracker, category, client_state] {
            push_ascii_lower(&mut search_haystack, part);
            search_haystack.push('\0');
        }
        for tag in &tags {
            push_ascii_lower(&mut search_haystack, tag);
            search_haystack.push('\0');
        }
        // Negative counts from the client mean unknown, distinct from zero.
        let count = |key: &str| t.get(key).and_then(Value::as_u64);
        let speed_limit = |key: &str| match t.get(key).and_then(Value::as_i64) {
            Some(-1 | 0) => Some(0),
            Some(n) => u64::try_from(n).ok(),
            None => None,
        };
        Self {
            key: crate::api::sbuf!(client, "\0", hash),
            hash: hash.to_string(),
            name: name.to_string(),
            tracker: tracker.to_string(),
            state: s_field(t, &["state"]).to_string(),
            client_state: client_state.to_string(),
            tracker_status: s_field(t, &["tracker_status"]).to_string(),
            backend: backend.to_string(),
            backend_lower,
            search_haystack,
            instance_id: client.to_string(),
            category: category.to_string(),
            badge_key: s_field(t, &["badge_key"]).to_string(),
            verification: if s_field(t, &["badge_key"]).is_empty() {
                Verification::from_value(t)
            } else {
                Verification::Loading
            },
            tags,
            is_private: b_field(t, &["is_private"]),
            pct: norm_pct(f_field(t, &["progress"])),
            dl: i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0) as u64,
            ul: i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0) as u64,
            total_bytes: i_field(t, &["total_bytes", "size_bytes", "total_size"]).max(0) as u64,
            downloaded_bytes: i_field(t, &["downloaded_bytes", "completed_bytes"]).max(0) as u64,
            uploaded_bytes: i_field(t, &["uploaded_bytes"]).max(0) as u64,
            ratio: f_field(t, &["ratio"]),
            seed_secs: i_field(t, &["seeding_time_secs", "seed_time_secs"]),
            eta_secs: i_field(t, &["eta_secs", "eta"]),
            added_at: s_field(t, &["added_at"]).to_string(),
            last_activity_at: s_field(t, &["last_activity_at"]).to_string(),
            completed_at: s_field(t, &["completed_at"]).to_string(),
            save_path: s_field(t, &["save_path"]).to_string(),
            queue_position: count("queue_position").filter(|&n| n > 0),
            num_seeds: count("num_seeds"),
            num_complete: count("num_complete"),
            num_leechs: count("num_leechs"),
            num_incomplete: count("num_incomplete"),
            availability: t
                .get("availability")
                .and_then(Value::as_f64)
                .filter(|&n| n >= 0.0),
            amount_left: count("amount_left"),
            time_active_secs: count("time_active_secs").and_then(|n| i64::try_from(n).ok()),
            dl_limit_bps: speed_limit("dl_limit_bps"),
            up_limit_bps: speed_limit("up_limit_bps"),
            ratio_limit: t
                .get("ratio_limit")
                .and_then(Value::as_f64)
                .filter(|&n| n == -1.0 || n >= 0.0),
        }
    }

    pub(super) fn eta(&self) -> Option<i64> {
        if (1..8_640_000).contains(&self.eta_secs) {
            return Some(self.eta_secs);
        }
        if self.dl == 0 || self.pct >= 100.0 {
            return None;
        }
        // Lifetime download totals can include discarded bytes or omit preexisting files.
        let left = self.amount_left.unwrap_or_else(|| {
            (self.total_bytes as f64 * ((100.0 - self.pct) / 100.0)).round() as u64
        });
        i64::try_from(left.div_ceil(self.dl))
            .ok()
            .filter(|&n| n > 0)
    }

    fn tag_labels(&self) -> impl Iterator<Item = &str> {
        self.tags
            .iter()
            .map(String::as_str)
            .filter(|tag| !tag.trim().is_empty() && !verification::is_tag(tag))
    }

    pub(super) fn visible_tags(&self) -> impl Iterator<Item = &str> {
        self.tag_labels().filter(|tag| !job_tag(tag))
    }

    pub(super) fn jobs(&self) -> impl Iterator<Item = &str> {
        self.tag_labels().filter(|tag| job_tag(tag))
    }

    pub(super) fn matches_search(&self, q_lower: &str) -> bool {
        if q_lower.is_empty() {
            return true;
        }
        if !q_lower.contains('\0') {
            return self.search_haystack.contains(q_lower);
        }
        self.name.to_ascii_lowercase().contains(q_lower)
            || self.hash.to_ascii_lowercase().contains(q_lower)
            || self.tracker.to_ascii_lowercase().contains(q_lower)
            || self.category.to_ascii_lowercase().contains(q_lower)
            || self.client_state.to_ascii_lowercase().contains(q_lower)
            || self
                .tags
                .iter()
                .any(|tg| tg.to_ascii_lowercase().contains(q_lower))
    }

    fn activity(&self) -> (u8, Reverse<u64>) {
        if self.dl > 0 || self.ul > 0 {
            return (0, Reverse(self.dl.saturating_add(self.ul)));
        }
        let rank = match transfer_bucket(&self.state, &self.client_state) {
            TransferBucket::Checking => 1,
            TransferBucket::Queued => 2,
            TransferBucket::StalledDl | TransferBucket::Error | TransferBucket::Downloading => 3,
            TransferBucket::Seeding => 4,
            TransferBucket::Paused => 5,
        };
        (rank, Reverse(0))
    }
}

fn cmp_text(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

pub(super) fn compare(a: &TransferRow, b: &TransferRow, col: &str) -> Ordering {
    match col {
        "activity" => a
            .activity()
            .cmp(&b.activity())
            .then_with(|| cmp_text(&a.name, &b.name)),
        "position" => a.queue_position.cmp(&b.queue_position),
        "size" => a.total_bytes.cmp(&b.total_bytes),
        "progress" => a.pct.total_cmp(&b.pct),
        "state" => a
            .state
            .cmp(&b.state)
            .then_with(|| a.client_state.cmp(&b.client_state)),
        "seeds" => (a.num_seeds, a.num_complete).cmp(&(b.num_seeds, b.num_complete)),
        "peers" => (a.num_leechs, a.num_incomplete).cmp(&(b.num_leechs, b.num_incomplete)),
        "down" => a.dl.cmp(&b.dl),
        "up" => a.ul.cmp(&b.ul),
        "eta" => a
            .eta()
            .unwrap_or(i64::MAX)
            .cmp(&b.eta().unwrap_or(i64::MAX)),
        "ratio" => a.ratio.total_cmp(&b.ratio),
        "category" => cmp_text(&a.category, &b.category),
        "tags" => a.visible_tags().cmp(b.visible_tags()),
        "tracker" => cmp_text(&a.tracker, &b.tracker),
        "uploaded" => a.uploaded_bytes.cmp(&b.uploaded_bytes),
        "downloaded" => a.downloaded_bytes.cmp(&b.downloaded_bytes),
        "remaining" => a.amount_left.cmp(&b.amount_left),
        "availability" => a
            .availability
            .partial_cmp(&b.availability)
            .unwrap_or(Ordering::Equal),
        "seed_time" => a.seed_secs.cmp(&b.seed_secs),
        "active_time" => a.time_active_secs.cmp(&b.time_active_secs),
        "added" => a.added_at.cmp(&b.added_at),
        "completed" => a.completed_at.cmp(&b.completed_at),
        "last_active" => a.last_activity_at.cmp(&b.last_activity_at),
        "save_path" => cmp_text(&a.save_path, &b.save_path),
        "instance" => cmp_text(&a.instance_id, &b.instance_id),
        "backend" => a.backend.cmp(&b.backend),
        "client_state" => cmp_text(&a.client_state, &b.client_state),
        "tracker_status" => cmp_text(&a.tracker_status, &b.tracker_status),
        "dl_limit" => a.dl_limit_bps.cmp(&b.dl_limit_bps),
        "up_limit" => a.up_limit_bps.cmp(&b.up_limit_bps),
        "ratio_limit" => a
            .ratio_limit
            .partial_cmp(&b.ratio_limit)
            .unwrap_or(Ordering::Equal),
        "hash" => a.hash.cmp(&b.hash),
        "private" => a.is_private.cmp(&b.is_private),
        _ => cmp_text(&a.name, &b.name),
    }
}

fn swarm(connected: Option<u64>, total: Option<u64>) -> String {
    let current = connected.map_or_else(|| "—".into(), |n| n.to_string());
    match total {
        Some(n) => crate::api::sbuf!(current, " (", n, ")"),
        None => current,
    }
}

fn limit_text(limit: Option<u64>) -> String {
    match limit {
        Some(0) => "∞".into(),
        Some(n) => fmt_speed(n),
        None => "—".into(),
    }
}

pub(super) fn cell_text(r: &TransferRow, col: &str) -> String {
    str_or_dash(match col {
        "name" => r.name.clone(),
        "position" => r.queue_position.map(|n| n.to_string()).unwrap_or_default(),
        "size" => fmt_bytes(r.total_bytes),
        "progress" => crate::api::sbuf!(fmt_fixed1(r.pct), "%"),
        "state" => transfer_status_visual(&r.state, &r.client_state).2,
        "seeds" => swarm(r.num_seeds, r.num_complete),
        "peers" => swarm(r.num_leechs, r.num_incomplete),
        "down" => fmt_speed(r.dl),
        "up" => fmt_speed(r.ul),
        "eta" => r.eta().map(fmt_duration).unwrap_or_default(),
        "ratio" => fmt_fixed2(r.ratio),
        "category" if r.category.trim().is_empty() => "Uncategorized".into(),
        "category" => r.category.clone(),
        "tags" => r.visible_tags().collect::<Vec<_>>().join(", "),
        "tracker" => r.tracker.clone(),
        "uploaded" => fmt_bytes(r.uploaded_bytes),
        "downloaded" => fmt_bytes(r.downloaded_bytes),
        "remaining" => r.amount_left.map(fmt_bytes).unwrap_or_default(),
        "availability" => r.availability.map(fmt_fixed2).unwrap_or_default(),
        "seed_time" => fmt_duration(r.seed_secs),
        "active_time" => r.time_active_secs.map(fmt_duration).unwrap_or_default(),
        "added" => short_iso_time(&r.added_at),
        "completed" => short_iso_time(&r.completed_at),
        "last_active" => short_iso_time(&r.last_activity_at),
        "save_path" => r.save_path.clone(),
        "instance" => r.instance_id.clone(),
        "backend" => r.backend.clone(),
        "client_state" => r.client_state.clone(),
        "tracker_status" => r.tracker_status.clone(),
        "dl_limit" => limit_text(r.dl_limit_bps),
        "up_limit" => limit_text(r.up_limit_bps),
        "ratio_limit" => match r.ratio_limit {
            Some(-1.0) => "∞".into(),
            Some(n) => fmt_fixed2(n),
            None => String::new(),
        },
        "hash" => r.hash.clone(),
        "private" => if r.is_private { "Yes" } else { "No" }.into(),
        _ => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_labels_remain_readable_without_losing_submission_ids() {
        let job = "monarr-99999999-1234-4000-9000-111111111111";
        let row = TransferRow::from_value(&json!({
            "tags": [job, "ptp-native", "monarr-kids", "cross-seed"], "category": "cross-seed"
        }));
        assert_eq!(cell_text(&row, "category"), "cross-seed");
        assert_eq!(
            cell_text(&row, "tags"),
            "ptp-native, monarr-kids, cross-seed"
        );
        assert_eq!(row.jobs().collect::<Vec<_>>(), [job]);
        assert_eq!(row.tags[0], job);
        assert!(job_tag(
            "monarr-manual-99999999-1234-4000-9000-111111111111"
        ));
        assert!(job_tag("monarr-handoff-0123456789abcdef0123456789abcdef"));
        assert!(job_tag("monarr-xseed-1720000000000000000-10"));
        assert!(!job_tag("monarr-xseed-2026-special"));
        assert!(!job_tag("monarr-99999999-1234-4000-9000-11111111111z"));
        assert_eq!(
            cell_text(&TransferRow::from_value(&json!({})), "category"),
            "Uncategorized"
        );
    }

    #[test]
    fn completed_transfers_need_server_evidence_for_import_and_verification() {
        let mut row = json!({
            "backend": "qbittorrent", "state": "downloading", "progress": 0.8,
            "tags": ["monarr-99999999-1234-4000-9000-111111111111"]
        });
        assert_eq!(
            Verification::from_value(&row),
            Verification::DownloadPending
        );
        row["state"] = json!("seeding");
        row["progress"] = json!(1);
        row["monarr_verified"] = json!(false);
        assert_eq!(Verification::from_value(&row), Verification::Unverified);
        row["monarr_import_pending"] = json!(true);
        assert_eq!(Verification::from_value(&row), Verification::ImportPending);
        row["monarr_verify_progress"] = json!({
            "phase": "staging_hash",
            "bytes_verified": 2714471258_u64,
            "total_bytes": 5585331810_u64,
            "mib_per_sec": 907.39
        });
        assert_eq!(
            Verification::from_value(&row),
            Verification::Verifying {
                pct_tenths: 485,
                mib_tenths: 9074,
            }
        );
        assert_eq!(verifying_label(485, 9074), "Verifying 49% · 907 MiB/s");
        assert_eq!(verifying_label(485, 66), "Verifying 49% · 6.6 MiB/s");
        assert_eq!(verifying_label(0, 0), "Verifying 0%");
        row.as_object_mut()
            .unwrap()
            .remove("monarr_verify_progress");
        row["monarr_import_pending"] = json!(false);
        row["tags"] = json!(["✓ Monarr Verified"]);
        assert_eq!(Verification::from_value(&row), Verification::TagOnly);
        row["monarr_verified"] = json!(true);
        row["monarr_verify_progress"] = json!({
            "phase": "reverify",
            "bytes_verified": 100,
            "total_bytes": 1000,
            "mib_per_sec": 500.0
        });
        assert_eq!(Verification::from_value(&row), Verification::Verified);
    }

    #[test]
    fn swarm_and_limits_distinguish_missing_zero_and_unlimited() {
        let r = TransferRow::from_value(&json!({
            "num_seeds": 0, "num_complete": 15, "num_leechs": -1, "num_incomplete": null,
            "amount_left": 0, "availability": -1.0, "time_active_secs": 7200,
            "dl_limit_bps": 0, "ratio_limit": -1, "eta_secs": 8640000,
            "tags": ["✓ Monarr Verified", "tv", "archive"]
        }));
        assert_eq!(cell_text(&r, "seeds"), "0 (15)");
        assert_eq!(cell_text(&r, "remaining"), "0 B");
        assert_eq!(cell_text(&r, "active_time"), "2h 0m");
        assert_eq!(cell_text(&r, "dl_limit"), "∞");
        assert_eq!(cell_text(&r, "ratio_limit"), "∞");
        for key in ["peers", "availability", "up_limit", "eta", "position"] {
            assert_eq!(cell_text(&r, key), "—");
        }
        assert_eq!(cell_text(&r, "tags"), "tv, archive");
        assert_eq!(r.verification, Verification::TagOnly);
    }

    #[test]
    fn numeric_sort_uses_connected_counts_and_effective_eta() {
        let a = TransferRow::from_value(&json!({
            "num_leechs": 10, "num_incomplete": 11, "download_rate_bps": 50,
            "amount_left": 500, "total_bytes": 2000, "eta_secs": 8640000
        }));
        let b = TransferRow::from_value(&json!({
            "num_leechs": 2, "num_incomplete": 20, "download_rate_bps": 200,
            "eta_secs": 8, "amount_left": 6000
        }));
        assert_eq!(cell_text(&a, "eta"), "10s");
        assert_eq!(cell_text(&b, "eta"), "8s");
        assert_eq!(compare(&a, &b, "eta"), Ordering::Greater);
        assert_eq!(compare(&a, &b, "peers"), Ordering::Greater);
        assert_eq!(compare(&a, &b, "down"), Ordering::Less);
        assert_eq!(compare(&a, &b, "activity"), Ordering::Greater);
    }

    #[test]
    fn search_haystack_matches_all_fields_without_cross_field_leaks() {
        let row = TransferRow::from_value(&json!({
            "name": "Example.Show.S01E01",
            "info_hash": "AbCdEf123456",
            "tracker_domain": "Tracker.Example",
            "category": "TV-HD",
            "client_state": "stalledUP",
            "backend": "qBittorrent",
            "tags": ["PrivateTag", "Archive"]
        }));
        assert_eq!(row.backend_lower, "qbittorrent");
        assert!(row.matches_search(""));
        assert!(row.matches_search("example.show"));
        assert!(row.matches_search("abcdef123456"));
        assert!(row.matches_search("tracker.example"));
        assert!(row.matches_search("tv-hd"));
        assert!(row.matches_search("stalledup"));
        assert!(row.matches_search("privatetag"));
        assert!(row.matches_search("archive"));
        // NUL delimiter prevents matching across field boundaries.
        assert!(!row.matches_search("e01abcdef"));
    }
}
