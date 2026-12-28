//! Unified tracker seeding protection logic, plain-English policy summaries,
//! and inline create/edit workbench with live audit impact preview.
use crate::api::{
    arr_field, b_field, f_field, fmt_fixed0, fmt_fixed1, fmt_fixed2, i_field, s_field, spawn_req_cb,
};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq};
use crate::views::overview::count;
use leptos::prelude::*;
use std::sync::Arc;

pub(super) const RULES_ENDPOINT: &str = "/api/v1/guardian/rules/tracker";
const BUCKET_LABELS: [&str; 6] = ["< 24h", "1–3d", "3–5d", "5–7d", "7–30d", "30d+"];
const DURATION_PRESETS: [(f64, &str); 5] = [
    (24.0, "24h · 1d"),
    (72.0, "72h · 3d"),
    (120.0, "120h · 5d"),
    (168.0, "168h · 7d"),
    (336.0, "336h · 14d"),
];

#[derive(Clone, Copy, Debug)]
pub(super) struct TrackerPreset {
    pub label: &'static str,
    pub domain: &'static str,
    pub display_name: &'static str,
    pub hours: f64,
    pub ratio: f64,
    pub enforce_hnr: bool,
    pub protect_bonus: bool,
}

pub(super) const BUILTIN_PRESETS: &[TrackerPreset] = &[
    TrackerPreset {
        label: "BTN (landof.tv)",
        domain: "landof.tv",
        display_name: "BTN",
        hours: 120.0,
        ratio: 999.0,
        enforce_hnr: true,
        protect_bonus: true,
    },
    TrackerPreset {
        label: "PTP (passthepopcorn.me)",
        domain: "passthepopcorn.me",
        display_name: "PTP",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: true,
        protect_bonus: true,
    },
    TrackerPreset {
        label: "BHD (beyond-hd.me)",
        domain: "beyond-hd.me",
        display_name: "BHD",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: true,
        protect_bonus: false,
    },
    TrackerPreset {
        label: "HDBits (hdbits.org)",
        domain: "hdbits.org",
        display_name: "HDBits",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: true,
        protect_bonus: false,
    },
    TrackerPreset {
        label: "MTV (morethantv.me)",
        domain: "morethantv.me",
        display_name: "MTV",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: true,
        protect_bonus: false,
    },
    TrackerPreset {
        label: "Blutopia (blutopia.cc)",
        domain: "blutopia.cc",
        display_name: "Blutopia",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: true,
        protect_bonus: false,
    },
    TrackerPreset {
        label: "Aither (aither.cc)",
        domain: "aither.cc",
        display_name: "Aither",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: true,
        protect_bonus: false,
    },
    TrackerPreset {
        label: "RED (redacted.sh)",
        domain: "redacted.sh",
        display_name: "RED",
        hours: 0.0,
        ratio: 0.6,
        enforce_hnr: false,
        protect_bonus: false,
    },
    TrackerPreset {
        label: "OPS (orpheus.network)",
        domain: "orpheus.network",
        display_name: "OPS",
        hours: 72.0,
        ratio: 1.0,
        enforce_hnr: false,
        protect_bonus: false,
    },
];

/// BTN sets its own floor per release kind (24h episode / 120h season pack).
/// The audit does not identify release kind, so counts under 120h are a minimum.
pub(super) fn own_floor(domain: &str) -> Option<(f64, f64)> {
    let host = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    ["broadcasthe.net", "landof.tv"]
        .iter()
        .any(|d| host == *d || host.ends_with(&crate::api::fmt_pre(".", d)))
        .then_some((24.0, 120.0))
}

pub(super) fn is_btn_domain(domain: &str) -> bool {
    own_floor(domain).is_some()
}

pub(super) fn domain_matches(rule_domain: &str, entry_host: &str) -> bool {
    let rule = rule_domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let host = entry_host.trim().trim_end_matches('.').to_ascii_lowercase();
    !rule.is_empty()
        && !host.is_empty()
        && (host == rule
            || host.ends_with(&crate::api::fmt_pre(".", &rule))
            || (own_floor(&host).is_some() && own_floor(&rule).is_some()))
}

pub(super) fn effective_ratio(domain: &str, ratio: f64) -> f64 {
    if is_btn_domain(domain) {
        ratio.max(1.0)
    } else if ratio <= 0.0 {
        f64::INFINITY
    } else {
        ratio
    }
}

pub(super) fn owes(hours: f64, ratio: f64, domain: &str, min_hours: f64, min_ratio: f64) -> bool {
    let floor = own_floor(domain);
    let eff_hours = floor.map_or(min_hours.max(0.0), |(least, _)| min_hours.max(least));
    let eff_ratio = if floor.is_some() {
        min_ratio.max(1.0)
    } else {
        min_ratio.max(0.0)
    };
    hours < eff_hours && (eff_ratio <= 0.0 || ratio < eff_ratio)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Dot {
    pub hours: f64,
    pub ratio: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct BucketSummary {
    pub label: &'static str,
    pub total: usize,
    pub owing: usize,
    pub pct_of_max: f64,
    pub held_pct: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TrackerAuditStats {
    pub domain: String,
    pub dots: Vec<Dot>,
    pub total: usize,
    pub buckets: [usize; 6],
    pub complete: bool,
    pub hnr_enforced: bool,
}

fn bucket_index(hours: f64) -> usize {
    if hours < 24.0 {
        0
    } else if hours < 72.0 {
        1
    } else if hours < 120.0 {
        2
    } else if hours < 168.0 {
        3
    } else if hours < 720.0 {
        4
    } else {
        5
    }
}

impl TrackerAuditStats {
    pub(super) fn from_audit(domain: &str, audit: &Value) -> Self {
        let mut dots = Vec::new();
        let mut buckets = [0usize; 6];
        for entry in arr_field(audit, &["entries"]) {
            if s_field(entry, &["classification"]) == "active_downloading" {
                continue;
            }
            if domain_matches(domain, s_field(entry, &["tracker_domain"])) {
                let hours = f_field(entry, &["seed_time_hours"]).max(0.0);
                let ratio = f_field(entry, &["ratio"]);
                buckets[bucket_index(hours)] += 1;
                dots.push(Dot { hours, ratio });
            }
        }
        let total = dots.len();
        Self {
            domain: domain.to_string(),
            dots,
            total,
            buckets,
            complete: super::guardian::complete_audit(audit),
            hnr_enforced: audit.get("hnr_enforced").and_then(Value::as_bool) != Some(false),
        }
    }

    pub(super) fn owing_count(&self, min_hours: f64, min_ratio: f64) -> usize {
        self.dots
            .iter()
            .filter(|d| owes(d.hours, d.ratio, &self.domain, min_hours, min_ratio))
            .count()
    }

    pub(super) fn bucket_split(&self, min_hours: f64, min_ratio: f64) -> Vec<BucketSummary> {
        let mut owing_buckets = [0usize; 6];
        for dot in &self.dots {
            if owes(dot.hours, dot.ratio, &self.domain, min_hours, min_ratio) {
                owing_buckets[bucket_index(dot.hours)] += 1;
            }
        }
        let max_total = self.buckets.iter().copied().max().unwrap_or(0).max(1) as f64;
        (0..6)
            .map(|idx| {
                let total = self.buckets[idx];
                let owing = owing_buckets[idx];
                BucketSummary {
                    label: BUCKET_LABELS[idx],
                    total,
                    owing,
                    pct_of_max: (total as f64 / max_total) * 100.0,
                    held_pct: if total == 0 {
                        0.0
                    } else {
                        (owing as f64 / total as f64) * 100.0
                    },
                }
            })
            .collect()
    }
}

pub(super) fn trim_num(v: f64) -> String {
    let text = fmt_fixed2(v);
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub(super) fn long(hours: f64) -> String {
    let days = hours / 24.0;
    if hours < 1.0 {
        "no time".into()
    } else if hours < 48.0 {
        crate::api::fmt_suf(&(hours.round() as i64), " hours")
    } else if (days - days.round()).abs() < 0.01 {
        crate::api::fmt_suf(&count(days.round() as u64), " days")
    } else {
        let whole = days.floor();
        crate::api::sbuf!(
            whole as i64,
            " days ",
            (hours - whole * 24.0).round() as i64,
            " hours"
        )
    }
}

fn duration_badge(hours: f64) -> String {
    if hours < 1.0 {
        "0h (no time)".into()
    } else if hours < 48.0 {
        crate::api::fmt_suf(&trim_num(hours), " hours")
    } else {
        crate::api::sbuf!(long(hours), " (", trim_num(hours), "h)")
    }
}

pub(super) fn format_min_goal(
    domain: &str,
    min_seed_hours: f64,
    min_ratio: f64,
    enforce_hnr: bool,
) -> (String, String) {
    if !enforce_hnr {
        return (
            "HnR floor disabled".into(),
            "Transfers are not held for minimum time or ratio".into(),
        );
    }
    let dur = duration_badge(min_seed_hours);
    if is_btn_domain(domain) {
        if min_ratio >= 999.0 {
            (
                crate::api::fmt_suf(&dur, " · Time required"),
                "Ratio floor 999 disables 1:1 early exit".into(),
            )
        } else if min_ratio <= 1.0 {
            (
                crate::api::fmt_suf(&dur, " or ratio ≥ 1.00 (BTN minimum)"),
                "BTN requires 24h for episodes and 120h for season packs, or 1:1 ratio".into(),
            )
        } else {
            (
                crate::api::sbuf!(dur, " or ratio ≥ ", fmt_fixed2(min_ratio)),
                "BTN also enforces its 24h episode / 120h season-pack floor".into(),
            )
        }
    } else if min_ratio <= 0.0 {
        (
            crate::api::fmt_suf(&dur, " · Time only"),
            "No ratio early-exit threshold configured".into(),
        )
    } else {
        (
            crate::api::sbuf!(dur, " or ratio ≥ ", fmt_fixed2(min_ratio)),
            "Whichever minimum goal is reached first".into(),
        )
    }
}

pub(super) fn format_after_min(
    protect_bonus: bool,
    max_seed_days: Option<f64>,
    max_ratio: Option<f64>,
    max_inactive_days: Option<f64>,
) -> (String, String) {
    if protect_bonus {
        return (
            "Keep seeding (Permaseed)".into(),
            "Protected for bonus points; never auto-removed".into(),
        );
    }
    let mut caps = Vec::new();
    if let Some(d) = max_seed_days {
        caps.push(crate::api::fmt_suf(&fmt_fixed1(d), "d max"));
    }
    if let Some(r) = max_ratio {
        caps.push(crate::api::fmt_wrap("ratio ", &fmt_fixed2(r), " max"));
    }
    if let Some(i) = max_inactive_days {
        caps.push(crate::api::fmt_suf(&fmt_fixed0(i), "d idle max"));
    }
    if caps.is_empty() {
        (
            "No upper cap".into(),
            "Eligible for manual review once minimum is met".into(),
        )
    } else {
        (
            caps.join(" · "),
            "Eligible for manual review after minimum or cap".into(),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TrackerRuleDraft {
    pub id: String,
    pub tracker_domain: String,
    pub display_name: String,
    pub tracker_tag: String,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    pub max_seed_days: Option<f64>,
    pub max_ratio: Option<f64>,
    pub max_inactive_days: Option<f64>,
    pub enforce_hnr: bool,
    pub protect_bonus_points: bool,
    pub delete_policy: String,
    pub priority: i32,
    pub enabled: bool,
}

impl TrackerRuleDraft {
    pub(super) fn new_empty() -> Self {
        Self {
            id: String::new(),
            tracker_domain: String::new(),
            display_name: String::new(),
            tracker_tag: String::new(),
            min_seed_hours: 72.0,
            min_ratio: 1.0,
            max_seed_days: None,
            max_ratio: None,
            max_inactive_days: None,
            enforce_hnr: true,
            protect_bonus_points: false,
            delete_policy: "safe_hardlink".into(),
            priority: 10,
            enabled: true,
        }
    }

    pub(super) fn from_preset(p: &TrackerPreset) -> Self {
        Self {
            id: String::new(),
            tracker_domain: p.domain.into(),
            display_name: p.display_name.into(),
            tracker_tag: String::new(),
            min_seed_hours: p.hours,
            min_ratio: p.ratio,
            max_seed_days: None,
            max_ratio: None,
            max_inactive_days: None,
            enforce_hnr: p.enforce_hnr,
            protect_bonus_points: p.protect_bonus,
            delete_policy: "safe_hardlink".into(),
            priority: 10,
            enabled: true,
        }
    }

    pub(super) fn from_record(record: &Value) -> Self {
        let domain = s_field(record, &["tracker_domain"]).to_string();
        let display_name = s_field(record, &["display_name"]).to_string();
        let del = s_field(record, &["delete_policy"]);
        Self {
            id: s_field(record, &["id"]).to_string(),
            display_name: if display_name.is_empty() {
                domain.clone()
            } else {
                display_name
            },
            tracker_domain: domain,
            tracker_tag: s_field(record, &["tracker_tag"]).to_string(),
            min_seed_hours: f_field(record, &["min_seed_hours"]).max(0.0),
            min_ratio: f_field(record, &["min_ratio"]).max(0.0),
            max_seed_days: record.get("max_seed_days").and_then(Value::as_f64),
            max_ratio: record.get("max_ratio").and_then(Value::as_f64),
            max_inactive_days: record.get("max_inactive_days").and_then(Value::as_f64),
            enforce_hnr: b_field(record, &["enforce_hnr"]),
            protect_bonus_points: b_field(record, &["protect_bonus_points"]),
            delete_policy: if del.is_empty() {
                "safe_hardlink".into()
            } else {
                del.into()
            },
            priority: i_field(record, &["priority"]) as i32,
            enabled: b_field(record, &["enabled"]),
        }
    }

    pub(super) fn to_payload(&self, base: &Value) -> Value {
        let mut record = if base.is_object() {
            base.clone()
        } else {
            json!({})
        };
        let domain = self.tracker_domain.trim().to_ascii_lowercase();
        let display = {
            let trimmed = self.display_name.trim();
            if trimmed.is_empty() {
                domain.clone()
            } else {
                trimmed.to_string()
            }
        };
        let tag_val = {
            let trimmed = self.tracker_tag.trim();
            if trimmed.is_empty() {
                Value::Null
            } else {
                json!(trimmed)
            }
        };
        if let Some(fields) = record.as_object_mut() {
            fields.insert("id".into(), json!(self.id.trim()));
            fields.insert("tracker_domain".into(), json!(domain));
            fields.insert("display_name".into(), json!(display));
            fields.insert("tracker_tag".into(), tag_val);
            fields.insert("min_seed_hours".into(), json!(self.min_seed_hours));
            fields.insert("min_ratio".into(), json!(self.min_ratio));
            fields.insert("max_seed_days".into(), json!(self.max_seed_days));
            fields.insert("max_ratio".into(), json!(self.max_ratio));
            fields.insert("max_inactive_days".into(), json!(self.max_inactive_days));
            fields.insert("enforce_hnr".into(), json!(self.enforce_hnr));
            fields.insert(
                "protect_bonus_points".into(),
                json!(self.protect_bonus_points),
            );
            fields.insert("delete_policy".into(), json!(self.delete_policy));
            fields.insert("priority".into(), json!(self.priority));
            fields.insert("enabled".into(), json!(self.enabled));
            fields.remove("updated_at");
        }
        record
    }

    pub(super) fn is_weaker_than(&self, saved: &Self, global_hnr_enforced: bool) -> bool {
        if !global_hnr_enforced || !saved.enabled {
            return false;
        }
        if !self.enabled {
            return true;
        }
        if saved.enforce_hnr && !self.enforce_hnr {
            return true;
        }
        if saved.protect_bonus_points && !self.protect_bonus_points {
            return true;
        }
        if saved.enforce_hnr {
            let hours_lower = self.min_seed_hours + 1e-6 < saved.min_seed_hours;
            let ratio_lower = effective_ratio(&saved.tracker_domain, self.min_ratio) + 1e-6
                < effective_ratio(&saved.tracker_domain, saved.min_ratio);
            if hours_lower || ratio_lower {
                return true;
            }
        }
        false
    }
}

/// Logarithmic time scale so early days remain as adjustable as later months.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Scale {
    pub most: f64,
}

impl Scale {
    pub(super) fn new(stats: &TrackerAuditStats, hours: f64) -> Self {
        let longest = stats.dots.iter().map(|d| d.hours).fold(0.0, f64::max);
        Self {
            most: longest.max(hours * 2.0).max(24.0 * 30.0) * 1.05,
        }
    }

    pub(super) fn at(self, hours: f64) -> f64 {
        ((hours.max(0.0) / 6.0 + 1.0).ln() / (self.most / 6.0 + 1.0).ln()).clamp(0.0, 1.0)
    }

    pub(super) fn hours(self, at: f64) -> f64 {
        let raw = ((self.most / 6.0 + 1.0).powf(at.clamp(0.0, 1.0)) - 1.0) * 6.0;
        let step = match raw {
            r if r < 72.0 => 1.0,
            r if r < 24.0 * 14.0 => 12.0,
            r if r < 24.0 * 90.0 => 24.0,
            _ => 24.0 * 7.0,
        };
        (raw / step).round() * step
    }

    pub(super) fn nudge(self, hours: f64, by: f64) -> f64 {
        let start = self.at(hours);
        (1..=200)
            .map(|n| self.hours(start + by * f64::from(n) / 1000.0))
            .find(|next| (next - hours) * by > 0.01)
            .unwrap_or(hours)
    }
}

/// Plain-English live impact readout for a draft tracker rule against audited transfers.
pub(super) fn told(
    stats: &TrackerAuditStats,
    saved: &TrackerRuleDraft,
    draft: &TrackerRuleDraft,
) -> (String, String) {
    if !stats.hnr_enforced {
        return (
            "Global HnR protection is off.".into(),
            "No rule holds transfers until HnR enforcement is enabled again.".into(),
        );
    }
    if !draft.enabled {
        return (
            "This rule is paused, so it protects nothing.".into(),
            "Enable it below to protect matching transfers.".into(),
        );
    }
    if !draft.enforce_hnr {
        return if draft.protect_bonus_points {
            (
                "HnR floor is off, Permaseed is active.".into(),
                "Transfers stay protected for bonus points even without a minimum time or ratio."
                    .into(),
            )
        } else {
            (
                "HnR and Permaseed are both off.".into(),
                "Matching transfers will not be held by this rule.".into(),
            )
        };
    }
    let now = stats.owing_count(saved.min_seed_hours, saved.min_ratio);
    let then = stats.owing_count(draft.min_seed_hours, draft.min_ratio);
    let least =
        own_floor(&draft.tracker_domain).is_some_and(|(_, most)| draft.min_seed_hours < most);
    let main = match (then, least) {
        (0, false) => "Every audited transfer has met the minimum.".to_string(),
        (n, _) => crate::api::sbuf!(
            if least { "At least " } else { "" },
            count(n as u64),
            " still under minimum."
        ),
    };
    let same = (draft.min_seed_hours - saved.min_seed_hours).abs() < 0.01
        && (draft.min_ratio - saved.min_ratio).abs() < 0.001;
    let rest = if same {
        let met = count(stats.total.saturating_sub(then) as u64);
        if draft.protect_bonus_points {
            crate::api::fmt_wrap("The other ", &met, " met minimum (kept by Permaseed).")
        } else {
            crate::api::fmt_wrap("The other ", &met, " met minimum.")
        }
    } else if then > now {
        let diff = then - now;
        crate::api::sbuf!(
            count(diff as u64),
            " more ",
            if diff == 1 { "transfer" } else { "transfers" },
            " would be held."
        )
    } else if then < now {
        let diff = now - then;
        crate::api::sbuf!(
            if least { "Up to " } else { "" },
            count(diff as u64),
            " fewer ",
            if diff == 1 { "transfer" } else { "transfers" },
            " would be held."
        )
    } else {
        "The same transfers as today.".into()
    };
    (main, rest)
}

#[derive(Debug, PartialEq)]
pub(super) enum Refresh {
    /// Only audited transfers moved on. Keep the user's draft untouched.
    Hold,
    /// Server rule changed beneath the draft. Rebase baseline so weakening stays guarded.
    Rebase,
    /// Draft matches server rule or rule was deleted.
    Settle,
}

pub(super) fn refresh(
    shown_record: &Value,
    next_record: Option<&Value>,
    draft: &TrackerRuleDraft,
    dirty: bool,
) -> Refresh {
    if !dirty {
        return Refresh::Settle;
    }
    let Some(next) = next_record else {
        return Refresh::Settle;
    };
    let next_draft = TrackerRuleDraft::from_record(next);
    if next_draft == *draft {
        Refresh::Settle
    } else if next == shown_record {
        Refresh::Hold
    } else {
        Refresh::Rebase
    }
}

/// Immediately reflect a saved tracker rule in local state while refresh completes.
pub(super) fn put(rules: &mut Value, record: &Value) {
    let id = s_field(record, &["id"]).to_string();
    let domain = s_field(record, &["tracker_domain"]).to_ascii_lowercase();
    let Some(all) = rules.as_object_mut() else {
        return;
    };
    let list = all
        .entry("tracker_rules".to_string())
        .or_insert_with(|| json!([]));
    let Some(arr) = list.as_array_mut() else {
        return;
    };
    if let Some(slot) = arr.iter_mut().find(|r| {
        (!id.is_empty() && s_field(r, &["id"]) == id)
            || (!domain.is_empty()
                && s_field(r, &["tracker_domain"]).to_ascii_lowercase() == domain)
    }) {
        *slot = record.clone();
    } else {
        arr.push(record.clone());
    }
}

fn parse_opt_f64_str(raw: &str) -> Result<Option<f64>, &'static str> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let v = t
        .parse::<f64>()
        .map_err(|_| "Enter a valid non-negative number")?;
    if !v.is_finite() || v < 0.0 {
        return Err("Optional thresholds must be 0 or greater");
    }
    Ok(Some(v))
}

fn fmt_opt_f64(v: Option<f64>) -> String {
    v.map(trim_num).unwrap_or_default()
}

/// Inline create/edit editor for a single Tracker Protection Rule.
pub(super) fn tracker_rule_editor(
    app: AppState,
    rules: RwSignal<Value>,
    audit: RwSignal<Value>,
    initial_record: Value,
    is_create: bool,
    on_close: Callback<()>,
) -> AnyView {
    let init_draft = if is_create {
        TrackerRuleDraft::new_empty()
    } else {
        TrackerRuleDraft::from_record(&initial_record)
    };
    let baseline_record = RwSignal::new(initial_record);
    let baseline = RwSignal::new(init_draft.clone());
    let draft_id = init_draft.id.clone();

    let f_domain = RwSignal::new(init_draft.tracker_domain.clone());
    let f_display = RwSignal::new(init_draft.display_name.clone());
    let f_tag = RwSignal::new(init_draft.tracker_tag.clone());
    let f_hours = RwSignal::new(trim_num(init_draft.min_seed_hours));
    let f_ratio = RwSignal::new(trim_num(init_draft.min_ratio));
    let f_max_seed_days = RwSignal::new(fmt_opt_f64(init_draft.max_seed_days));
    let f_max_ratio = RwSignal::new(fmt_opt_f64(init_draft.max_ratio));
    let f_max_inactive = RwSignal::new(fmt_opt_f64(init_draft.max_inactive_days));
    let f_enforce_hnr = RwSignal::new(init_draft.enforce_hnr);
    let f_protect_bonus = RwSignal::new(init_draft.protect_bonus_points);
    let f_delete_policy = RwSignal::new(init_draft.delete_policy.clone());
    let f_priority = RwSignal::new(init_draft.priority.to_string());
    let f_enabled = RwSignal::new(init_draft.enabled);
    let busy = d::sig_bool(false);

    let apply_draft = move |d_val: &TrackerRuleDraft| {
        f_domain.set(d_val.tracker_domain.clone());
        f_display.set(d_val.display_name.clone());
        f_tag.set(d_val.tracker_tag.clone());
        f_hours.set(trim_num(d_val.min_seed_hours));
        f_ratio.set(trim_num(d_val.min_ratio));
        f_max_seed_days.set(fmt_opt_f64(d_val.max_seed_days));
        f_max_ratio.set(fmt_opt_f64(d_val.max_ratio));
        f_max_inactive.set(fmt_opt_f64(d_val.max_inactive_days));
        f_enforce_hnr.set(d_val.enforce_hnr);
        f_protect_bonus.set(d_val.protect_bonus_points);
        f_delete_policy.set(d_val.delete_policy.clone());
        f_priority.set(d_val.priority.to_string());
        f_enabled.set(d_val.enabled);
    };

    let current_draft = Memo::new(move |_| {
        let base = baseline.get();
        let hours = f_hours
            .get()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
            .unwrap_or(base.min_seed_hours);
        let ratio = f_ratio
            .get()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..=9_999.0).contains(v))
            .unwrap_or(base.min_ratio);
        let prio = f_priority
            .get()
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|v| (0..=10_000).contains(v))
            .unwrap_or(base.priority);
        TrackerRuleDraft {
            id: base.id,
            tracker_domain: f_domain.get(),
            display_name: f_display.get(),
            tracker_tag: f_tag.get(),
            min_seed_hours: hours,
            min_ratio: ratio,
            max_seed_days: parse_opt_f64_str(&f_max_seed_days.get()).ok().flatten(),
            max_ratio: parse_opt_f64_str(&f_max_ratio.get()).ok().flatten(),
            max_inactive_days: parse_opt_f64_str(&f_max_inactive.get()).ok().flatten(),
            enforce_hnr: f_enforce_hnr.get(),
            protect_bonus_points: f_protect_bonus.get(),
            delete_policy: f_delete_policy.get(),
            priority: prio,
            enabled: f_enabled.get(),
        }
    });

    // Keep baseline race-safe when background refresh updates the server rule during edit.
    if !is_create {
        let rule_id = draft_id.clone();
        Effect::new(move |_| {
            let next_record = rules.with(|all| {
                arr_field(all, &["tracker_rules"])
                    .iter()
                    .find(|r| {
                        let rid = s_field(r, &["id"]);
                        (!rule_id.is_empty() && rid == rule_id)
                            || s_field(r, &["tracker_domain"])
                                .eq_ignore_ascii_case(&f_domain.get_untracked())
                    })
                    .cloned()
            });
            let shown = baseline_record.get_untracked();
            let cur = current_draft.get_untracked();
            let dirty = cur != baseline.get_untracked();
            match refresh(&shown, next_record.as_ref(), &cur, dirty) {
                Refresh::Hold => {}
                Refresh::Rebase => {
                    if let Some(nr) = next_record {
                        let next_base = TrackerRuleDraft::from_record(&nr);
                        baseline_record.set(nr);
                        baseline.set(next_base);
                    }
                }
                Refresh::Settle => {
                    if let Some(nr) = next_record {
                        let next_base = TrackerRuleDraft::from_record(&nr);
                        if baseline.get_untracked() != next_base {
                            baseline_record.set(nr);
                            baseline.set(next_base.clone());
                            apply_draft(&next_base);
                        }
                    }
                }
            }
        });
    }

    let stats = Memo::new(move |_| {
        let dom = f_domain.get();
        audit.with(|a| Arc::new(TrackerAuditStats::from_audit(&dom, a)))
    });
    let scale = Memo::new(move |_| {
        let hrs = current_draft.get().min_seed_hours;
        stats.with(|s| Scale::new(s, hrs))
    });
    let changed = Memo::new(move |_| is_create || current_draft.get() != baseline.get());
    let weaker = Memo::new(move |_| {
        !is_create && {
            let saved = baseline.get();
            let draft = current_draft.get();
            let global_hnr = stats.with(|s| s.hnr_enforced);
            draft.is_weaker_than(&saved, global_hnr)
        }
    });
    let impact_words = Memo::new(move |_| {
        let saved = baseline.get();
        let draft = current_draft.get();
        stats.with(|s| told(s, &saved, &draft))
    });

    let save_action = move || {
        let dom_clean = f_domain.get_untracked().trim().to_ascii_lowercase();
        if dom_clean.is_empty() {
            app.toast("warn", "Enter a tracker domain (e.g. broadcasthe.net)");
            return;
        }
        let min_h = match f_hours.get_untracked().trim().parse::<f64>() {
            Ok(v) if v.is_finite() && (0.0..=100_000.0).contains(&v) => v,
            _ => {
                app.toast(
                    "warn",
                    "Minimum seed hours must be a number between 0 and 100,000",
                );
                return;
            }
        };
        let min_r = match f_ratio.get_untracked().trim().parse::<f64>() {
            Ok(v) if v.is_finite() && (0.0..=9_999.0).contains(&v) => v,
            _ => {
                app.toast("warn", "Minimum ratio must be a number between 0 and 9,999");
                return;
            }
        };
        let max_sd = match parse_opt_f64_str(&f_max_seed_days.get_untracked()) {
            Ok(v) => v,
            Err(msg) => {
                app.toast("warn", msg);
                return;
            }
        };
        let max_r = match parse_opt_f64_str(&f_max_ratio.get_untracked()) {
            Ok(v) => v,
            Err(msg) => {
                app.toast("warn", msg);
                return;
            }
        };
        let max_inact = match parse_opt_f64_str(&f_max_inactive.get_untracked()) {
            Ok(v) => v,
            Err(msg) => {
                app.toast("warn", msg);
                return;
            }
        };
        let prio = match super::parse_req_i64(
            &f_priority.get_untracked(),
            "Priority",
            Some(0),
            Some(10_000),
        ) {
            Ok(v) => v as i32,
            Err(msg) => {
                app.toast("warn", msg);
                return;
            }
        };
        let mut draft = current_draft.get_untracked();
        draft.tracker_domain = dom_clean;
        draft.min_seed_hours = min_h;
        draft.min_ratio = min_r;
        draft.max_seed_days = max_sd;
        draft.max_ratio = max_r;
        draft.max_inactive_days = max_inact;
        draft.priority = prio;

        let base_val = baseline_record.get_untracked();
        let saved = baseline.get_untracked();
        let global_hnr = stats.with_untracked(|s| s.hnr_enforced);
        let payload = draft.to_payload(&base_val);

        if !is_create && draft.is_weaker_than(&saved, global_hnr) {
            let (main, rest) = impact_words.get_untracked();
            let extra = if !draft.enabled {
                " This pauses the entire rule until re-enabled."
            } else if saved.protect_bonus_points && !draft.protect_bonus_points {
                " Permaseed bonus-point protection will be turned off."
            } else if saved.enforce_hnr && !draft.enforce_hnr {
                " Active HnR enforcement will be turned off."
            } else {
                ""
            };
            app.danger_confirm.set(Some(DangerConfirmReq {
                title: "Weaken seeding protection?".into(),
                subtitle: if draft.display_name.trim().is_empty() {
                    draft.tracker_domain.clone()
                } else {
                    draft.display_name.clone()
                },
                blast_summary: crate::api::sbuf!(main, " ", rest, extra),
                confirm_label: "Save rule".into(),
                ack_label: Some(
                    "I understand this change reduces seeding protection for matching transfers."
                        .into(),
                ),
                endpoint: RULES_ENDPOINT.into(),
                method: "POST".into(),
                payload,
                on_done_msg: "Tracker rule saved".into(),
            }));
            return;
        }

        let sent = payload.clone();
        spawn_req_cb(
            app,
            "POST",
            RULES_ENDPOINT.into(),
            Some(payload),
            Some(busy),
            "Failed to save tracker rule",
            Box::new(move |_| {
                let _ = rules.try_update(|all| put(all, &sent));
                app.toast("ok", "Tracker rule saved");
                app.trigger_refresh();
                on_close.run(());
            }),
        );
    };

    let presets_bar = if is_create {
        let btns: Vec<AnyView> = BUILTIN_PRESETS
            .iter()
            .copied()
            .map(|preset| {
                let dom_cmp = preset.domain;
                d::btn_pressed_dyn(
                    "chip",
                    "",
                    Box::new(move || f_domain.get().trim().eq_ignore_ascii_case(dom_cmp)),
                    preset.label.to_string(),
                    Box::new(move || {
                        let d_val = TrackerRuleDraft::from_preset(&preset);
                        apply_draft(&d_val);
                    }),
                )
            })
            .collect();
        d::details_box("subbox", "field-label", d::text("Fill in the rule from a tracker preset"),
            vec![d::p_s("field-hint", "Choosing a preset replaces the entries in this form. Review the tracker’s current requirements before saving."),
                d::el_role("guard-presets","group","Tracker presets".into(),false,btns)])
    } else {
        d::empty()
    };

    let impact_panel = d::dyn_v(move || {
        let st = stats.get();
        if st.total == 0 {
            return d::el_role(
                "guard-impact empty",
                "status",
                String::new(),
                false,
                vec![d::text(
                    "No audited transfers currently match this tracker.",
                )],
            );
        }
        let draft = current_draft.get();
        let (main, rest) = impact_words.get();
        let is_weak = weaker.get();
        let floor_note = own_floor(&draft.tracker_domain)
            .filter(|&(_, season)| draft.min_seed_hours < season)
            .map(|(ep, season)| {
                crate::api::sbuf!(
                    "BTN always requires ",
                    long(ep),
                    " for an episode and ",
                    long(season),
                    " for a season pack, regardless of a lower value here."
                )
            });
        let incomplete_note = (!st.complete)
            .then_some("The last audit was incomplete, so more transfers may be affected.");
        let bars: Vec<AnyView> = st
            .bucket_split(draft.min_seed_hours, draft.min_ratio)
            .into_iter()
            .map(|b| {
                let title = crate::api::sbuf!(
                    b.label,
                    ": ",
                    b.total,
                    " total, ",
                    b.owing,
                    " under minimum"
                );
                let count_txt = if b.total == 0 {
                    "0".to_string()
                } else {
                    count(b.total as u64)
                };
                let bar_h = if b.total == 0 {
                    0.0
                } else {
                    ((b.pct_of_max / 100.0).sqrt() * 100.0).max(12.0)
                };
                d::el_title(
                    "guard-bucket",
                    title,
                    vec![
                        d::span_t("guard-bucket-count num", count_txt),
                        crate::components::dom::el1(
                            "guard-bucket-track",
                            bucket_bar(bar_h, b.held_pct, b.owing > 0),
                        ),
                        d::span_t("guard-bucket-lbl", b.label.into()),
                    ],
                )
            })
            .collect();
        let mut head_kids = vec![
            d::strong_t(main),
            d::text(" "),
            d::span_t(if is_weak { "wrong-text" } else { "" }, rest),
        ];
        if let Some(n) = floor_note {
            head_kids.push(d::span_t("guard-impact-note", n));
        }
        if let Some(n) = incomplete_note {
            head_kids.push(d::span_t("guard-impact-note wrong-text", n.into()));
        }
        d::el_role(
            if is_weak {
                "guard-impact warn"
            } else {
                "guard-impact"
            },
            "status",
            String::new(),
            false,
            vec![
                d::el("guard-impact-head", head_kids),
                d::el_role(
                    "guard-buckets",
                    "",
                    "Seed age distribution".into(),
                    false,
                    bars,
                ),
                crate::components::dom::el4(
                    "guard-bucket-legend",
                    d::span_t("guard-swatch held", String::new()),
                    crate::components::dom::span_s("", "Under minimum"),
                    d::span_t("guard-swatch met", String::new()),
                    crate::components::dom::span_s("", "Met minimum"),
                ),
            ],
        )
    });

    let duration_chips: Vec<AnyView> = DURATION_PRESETS
        .into_iter()
        .map(|(hrs, lbl)| {
            d::btn_pressed_dyn(
                "chip",
                "",
                Box::new(move || (current_draft.get().min_seed_hours - hrs).abs() < 0.01),
                lbl.to_string(),
                Box::new(move || f_hours.set(trim_num(hrs))),
            )
        })
        .collect();

    let domain_field = if is_create {
        d::field_input_ty(
            "Tracker domain (required)",
            "text",
            "broadcasthe.net",
            f_domain,
        )
    } else {
        locked_rule_field(
            "Tracker Domain",
            f_domain,
            "Locked because rules are keyed by tracker domain.",
        )
    };

    let ratio_helper = move || {
        let dom = f_domain.get();
        if is_btn_domain(&dom) {
            "On BTN, 999 disables 1:1 early exit (time required). Values ≤ 1 use BTN's 1:1 minimum."
        } else {
            "0 means time only (no ratio early exit). Above 0, meeting time OR ratio meets the requirement."
        }
        .to_string()
    };

    let ratio_btns = crate::components::dom::el3(
        "guard-presets",
        d::btn("btn xs", "Time only", move || {
            let target = if is_btn_domain(&f_domain.get_untracked()) {
                "999"
            } else {
                "0"
            };
            f_ratio.set(target.into());
        }),
        d::btn("btn xs", "Ratio 1.0", move || f_ratio.set("1".into())),
        d::btn("btn xs", "Ratio 2.0", move || f_ratio.set("2".into())),
    );

    let identity = d::el2(
        "two-col",
        domain_field,
        d::field_input_ty(
            "Display name (optional)",
            "text",
            "Defaults to domain",
            f_display,
        ),
    );
    let id_kids = vec![
        crate::components::dom::el2(
            "two-col",
            d::field_input_ty("Tracker Tag (optional)", "text", "e.g. btn", f_tag),
            d::num_field("Priority (lower runs first)", "0", "1", "10", f_priority),
        ),
        crate::components::dom::el3(
            "three-col",
            d::num_field(
                "Max Seed Days (optional)",
                "0",
                "0.5",
                "No cap",
                f_max_seed_days,
            ),
            d::num_field("Max Ratio (optional)", "0", "0.1", "No cap", f_max_ratio),
            d::num_field(
                "Max Inactive Days (optional)",
                "0",
                "1",
                "No cap",
                f_max_inactive,
            ),
        ),
        d::show_if(
            move || f_protect_bonus.get(),
            || {
                crate::components::dom::span_s(
                    "field-hint",
                    "Upper caps only apply when Permaseed is off.",
                )
            },
        ),
    ];

    let mut foot_actions = vec![d::btn_dyn(
        move || "btn primary",
        move || busy.get() || (!is_create && !changed.get()),
        move || {
            if busy.get() {
                "Saving…"
            } else if is_create {
                "Create Tracker Rule"
            } else {
                "Save Changes"
            }
            .to_string()
        },
        save_action,
    )];
    if !is_create {
        foot_actions.push(d::btn_dyn(
            move || "btn",
            move || busy.get() || !changed.get(),
            move || "Reset".to_string(),
            move || {
                let saved = baseline.get_untracked();
                apply_draft(&saved);
            },
        ));
    }
    foot_actions.push(d::btn_dyn(
        move || "btn ghost",
        move || busy.get(),
        move || "Cancel".to_string(),
        move || on_close.run(()),
    ));

    d::el_role(
        "guard-rule-editor stack",
        "region",
        if is_create {
            "Add tracker protection rule"
        } else {
            "Edit tracker protection rule"
        }
        .into(),
        false,
        vec![
            presets_bar,
            identity,
            impact_panel,
            crate::components::dom::el4(
                "guard-editor-section stack",
                crate::components::dom::div_s(
                    "guard-editor-title",
                    "Minimum sharing time or ratio",
                ),
                d::el_role(
                    "guard-presets",
                    "group",
                    "Duration presets".into(),
                    false,
                    duration_chips,
                ),
                crate::components::dom::el2(
                    "guard-goal-grid",
                    crate::components::dom::el2(
                        "field",
                        d::label_for("", "Min Seed Hours".into()),
                        crate::components::dom::el2(
                            "guard-inline-num",
                            dec_num_input("100000", "Minimum seed hours", f_hours),
                            d::span_dyn(
                                "field-hint num",
                                Box::new(move || {
                                    crate::api::fmt_pre(
                                        "= ",
                                        &long(current_draft.get().min_seed_hours),
                                    )
                                }),
                            ),
                        ),
                    ),
                    crate::components::dom::el2(
                        "field",
                        d::label_for("", "Min Ratio".into()),
                        crate::components::dom::el2(
                            "guard-inline-num",
                            dec_num_input("9999", "Minimum ratio", f_ratio),
                            ratio_btns,
                        ),
                    ),
                ),
                crate::components::dom::el2(
                    "guard-slider-row",
                    seed_range_slider(scale, current_draft, f_hours),
                    d::span_dyn("field-hint", Box::new(ratio_helper)),
                ),
            ),
            crate::components::dom::el3(
                "guard-editor-section stack",
                crate::components::dom::div_s("guard-editor-title", "Protections & removal policy"),
                crate::components::dom::el3(
                    "guard-checks",
                    check_card(
                        "Enforce hit-and-run protection",
                        "Hold transfers until minimum seed time or ratio is met",
                        f_enforce_hnr,
                    ),
                    check_card(
                        "Protect bonus points (Permaseed)",
                        "Keep seeding indefinitely after minimum is met",
                        f_protect_bonus,
                    ),
                    check_card(
                        "Rule enabled",
                        "Apply this rule during audits and cleanup checks",
                        f_enabled,
                    ),
                ),
                d::field_select(
                    "Removal Policy",
                    f_delete_policy,
                    &[
                        (
                            "safe_hardlink",
                            "Safe Hardlink — preserve shared library files",
                        ),
                        ("torrent_only", "Torrent Entry Only — keep all disk files"),
                    ],
                ),
            ),
            d::details_box_open(
                "guard-editor-section stack",
                "field-label",
                !is_create,
                d::text("Tracker tag, priority and optional limits"),
                id_kids,
            ),
            crate::components::dom::el2(
                "guard-editor-foot",
                crate::components::dom::el1(
                    "guard-editor-status",
                    d::dyn_v(move || {
                        if !changed.get() {
                            crate::components::dom::span_s("field-hint", "No unsaved changes.")
                        } else if weaker.get() {
                            crate::components::dom::span_s(
                                "wrong-text",
                                "Reduces protection — confirmation required before saving.",
                            )
                        } else if is_create {
                            crate::components::dom::span_s("field-hint", "Ready to create rule.")
                        } else {
                            crate::components::dom::span_s("field-hint", "Unsaved changes.")
                        }
                    }),
                ),
                d::el("ops-action-bar", foot_actions),
            ),
        ],
    )
}

#[inline(never)]
pub(super) fn locked_rule_field(
    label: &'static str,
    sig: RwSignal<String>,
    hint: &'static str,
) -> AnyView {
    crate::components::dom::el3(
        "field",
        d::span_t("field-label", label.into()),
        crate::components::dom::el1(
            "guard-readonly mono sensitive-text",
            d::span_dyn("", Box::new(move || sig.get())),
        ),
        d::span_t("field-hint", hint.into()),
    )
}

#[inline(never)]
fn bucket_bar(bar_h: f64, held_pct: f64, has_held: bool) -> AnyView {
    let bar_css = crate::api::fmt_suf(&fmt_fixed2(bar_h), "%");
    let held_css = crate::api::fmt_suf(&fmt_fixed2(held_pct), "%");
    view! {
        <div
            class=if has_held { "guard-bucket-bar has-held" } else { "guard-bucket-bar" }
            style:--bar=bar_css
            style:--held=held_css
        ></div>
    }
    .into_any()
}

#[inline(never)]
fn dec_num_input(max: &'static str, aria: &'static str, sig: RwSignal<String>) -> AnyView {
    view! {
        <input
            type="number"
            inputmode="decimal"
            min="0"
            max=max
            step="any"
            aria-label=aria
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        />
    }
    .into_any()
}

#[inline(never)]
fn seed_range_slider(
    scale: Memo<Scale>,
    current_draft: Memo<TrackerRuleDraft>,
    f_hours: RwSignal<String>,
) -> AnyView {
    view! {
        <input
            type="range"
            min="0"
            max="1000"
            step="1"
            aria-label="Minimum seed time"
            aria-valuetext=move || long(current_draft.get().min_seed_hours)
            prop:value=move || (scale.get().at(current_draft.get().min_seed_hours) * 1000.0).round().to_string()
            on:input=move |ev| {
                if let Ok(at) = event_target_value(&ev).parse::<f64>() {
                    let hrs = scale.get_untracked().hours(at / 1000.0);
                    f_hours.set(trim_num(hrs));
                }
            }
            on:keydown=move |ev| {
                let by = match ev.key().as_str() {
                    "ArrowRight" | "ArrowUp" => 1.0,
                    "ArrowLeft" | "ArrowDown" => -1.0,
                    _ => return,
                };
                ev.prevent_default();
                let hrs = current_draft.get_untracked().min_seed_hours;
                f_hours.set(trim_num(scale.get_untracked().nudge(hrs, by)));
            }
        />
    }
    .into_any()
}

#[inline(never)]
fn check_card(title: &'static str, hint: &'static str, sig: RwSignal<bool>) -> AnyView {
    view! {
        <label class="check-card">
            <input
                type="checkbox"
                prop:checked=move || sig.get()
                on:change=move |ev| sig.set(event_target_checked(&ev))
            />
            <span>
                <strong>{title}</strong>
                <span class="field-hint">{hint}</span>
            </span>
        </label>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit(domain: &str, times: &[(f64, f64)]) -> Value {
        let entries: Vec<Value> = times
            .iter()
            .enumerate()
            .map(|(n, (hours, ratio))| {
                json!({
                    "info_hash": format!("{n:040x}"),
                    "tracker_domain": domain,
                    "seed_time_hours": *hours,
                    "ratio": *ratio,
                    "classification": "protected_tag"
                })
            })
            .collect();
        json!({
            "generated_at": "2026-12-23T00:00:00Z",
            "hydration_degraded": false,
            "total_transfers": entries.len(),
            "entries": entries
        })
    }

    fn rule_json(domain: &str, hours: f64, ratio: f64) -> Value {
        json!({
            "id": "r1",
            "tracker_domain": domain,
            "display_name": "Example",
            "min_seed_hours": hours,
            "min_ratio": ratio,
            "enabled": true,
            "enforce_hnr": true,
            "protect_bonus_points": true,
            "delete_policy": "safe_hardlink",
            "priority": 10,
            "updated_at": "then"
        })
    }

    #[test]
    fn owes_matches_server_btn_and_standard_rules() {
        let times = [
            (10.0, 0.1),
            (60.0, 0.1),
            (60.0, 2.0),
            (100.0, 0.1),
            (900.0, 0.0),
        ];
        let stats =
            TrackerAuditStats::from_audit("tracker.example", &audit("tracker.example", &times));
        assert!(stats.complete);
        assert_eq!(stats.owing_count(72.0, 1.0), 2);
        assert_eq!(stats.owing_count(72.0, 0.0), 3);
        assert_eq!(stats.owing_count(24.0, 1.0), 1);
        assert_eq!(stats.owing_count(0.0, 1.0), 0);

        let btn_stats =
            TrackerAuditStats::from_audit("landof.tv", &audit("tracker.landof.tv", &times));
        assert_eq!(btn_stats.total, 5);
        assert_eq!(btn_stats.owing_count(120.0, 999.0), 4);
        assert_eq!(btn_stats.owing_count(0.0, 0.0), 1);
        assert!(!owes(60.0, 1.5, "landof.tv", 120.0, 0.0));
        assert!(owes(60.0, 0.5, "landof.tv", 120.0, 0.0));
        assert!(!domain_matches("landof.tv", "notlandof.tv"));
    }

    #[test]
    fn bucket_distribution_splits_owing_and_met_accurately() {
        let times = [
            (5.0, 0.1),
            (36.0, 0.1),
            (60.0, 2.0),
            (100.0, 0.1),
            (150.0, 0.1),
            (500.0, 0.0),
            (900.0, 0.0),
        ];
        let stats =
            TrackerAuditStats::from_audit("tracker.example", &audit("tracker.example", &times));
        let split = stats.bucket_split(120.0, 1.0);
        assert_eq!(split.len(), 6);
        assert_eq!((split[0].total, split[0].owing), (1, 1));
        assert_eq!((split[1].total, split[1].owing), (2, 1));
        assert_eq!((split[2].total, split[2].owing), (1, 1));
        assert_eq!((split[3].total, split[3].owing), (1, 0));
        assert_eq!((split[4].total, split[4].owing), (1, 0));
        assert_eq!((split[5].total, split[5].owing), (1, 0));
        assert!((split[1].pct_of_max - 100.0).abs() < 0.01);
        assert!((split[1].held_pct - 50.0).abs() < 0.01);
    }

    #[test]
    fn plain_english_goal_and_after_min_copy() {
        let (btn_g, btn_s) = format_min_goal("landof.tv", 120.0, 999.0, true);
        assert_eq!(btn_g, "5 days (120h) · Time required");
        assert!(btn_s.contains("999"));

        let (btn_d, _) = format_min_goal("landof.tv", 120.0, 0.0, true);
        assert_eq!(btn_d, "5 days (120h) or ratio ≥ 1.00 (BTN minimum)");

        let (std_g, _) = format_min_goal("tracker.example", 72.0, 1.0, true);
        assert_eq!(std_g, "3 days (72h) or ratio ≥ 1.00");

        let (to_g, _) = format_min_goal("tracker.example", 72.0, 0.0, true);
        assert_eq!(to_g, "3 days (72h) · Time only");

        let (off_g, _) = format_min_goal("tracker.example", 72.0, 1.0, false);
        assert_eq!(off_g, "HnR floor disabled");

        let (pm, _) = format_after_min(true, Some(30.0), Some(4.0), None);
        assert_eq!(pm, "Keep seeding (Permaseed)");

        let (caps, _) = format_after_min(false, Some(30.0), Some(4.0), Some(14.0));
        assert_eq!(caps, "30.0d max · ratio 4.00 max · 14d idle max");

        let (nocap, _) = format_after_min(false, None, None, None);
        assert_eq!(nocap, "No upper cap");
    }

    #[test]
    fn weaker_detection_covers_hours_ratio_toggles_and_btn_floor() {
        let saved = TrackerRuleDraft::from_record(&rule_json("tracker.example", 72.0, 1.0));
        let mut d = saved.clone();
        assert!(!d.is_weaker_than(&saved, true));

        d.min_seed_hours = 120.0;
        assert!(!d.is_weaker_than(&saved, true));
        d.min_seed_hours = 48.0;
        assert!(d.is_weaker_than(&saved, true));
        assert!(!d.is_weaker_than(&saved, false));

        d = saved.clone();
        d.min_ratio = 0.0;
        assert!(!d.is_weaker_than(&saved, true));
        d.min_ratio = 0.5;
        assert!(d.is_weaker_than(&saved, true));

        d = saved.clone();
        d.enforce_hnr = false;
        assert!(d.is_weaker_than(&saved, true));

        d = saved.clone();
        d.protect_bonus_points = false;
        assert!(d.is_weaker_than(&saved, true));

        d = saved.clone();
        d.enabled = false;
        assert!(d.is_weaker_than(&saved, true));

        let btn_saved = TrackerRuleDraft::from_record(&rule_json("landof.tv", 120.0, 2.0));
        let mut bd = btn_saved.clone();
        bd.min_ratio = 0.0;
        assert!(bd.is_weaker_than(&btn_saved, true));

        let btn_low = TrackerRuleDraft::from_record(&rule_json("landof.tv", 120.0, 0.5));
        let mut bl = btn_low.clone();
        bl.min_ratio = 0.0;
        assert!(!bl.is_weaker_than(&btn_low, true));
    }

    #[test]
    fn told_mentions_permaseed_deltas_and_btn_floor() {
        let times = [
            (10.0, 0.1),
            (60.0, 0.1),
            (60.0, 2.0),
            (100.0, 0.1),
            (900.0, 0.0),
        ];
        let stats =
            TrackerAuditStats::from_audit("tracker.example", &audit("tracker.example", &times));
        let saved = TrackerRuleDraft::from_record(&rule_json("tracker.example", 72.0, 1.0));
        let (m, r) = told(&stats, &saved, &saved);
        assert_eq!(m, "2 still under minimum.");
        assert_eq!(r, "The other 3 met minimum (kept by Permaseed).");

        let mut more = saved.clone();
        more.min_seed_hours = 120.0;
        assert_eq!(
            told(&stats, &saved, &more).1,
            "1 more transfer would be held."
        );

        let mut less = saved.clone();
        less.min_seed_hours = 24.0;
        assert_eq!(
            told(&stats, &saved, &less).1,
            "1 fewer transfer would be held."
        );

        let mut no_pm = saved.clone();
        no_pm.protect_bonus_points = false;
        assert_eq!(told(&stats, &no_pm, &no_pm).1, "The other 3 met minimum.");
    }

    #[test]
    fn refresh_rebases_and_put_updates_in_place() {
        let r72 = rule_json("tracker.example", 72.0, 1.0);
        let r100 = rule_json("tracker.example", 100.0, 1.0);
        let r120 = rule_json("tracker.example", 120.0, 1.0);
        let draft = TrackerRuleDraft::from_record(&r100);
        assert_eq!(refresh(&r72, Some(&r72), &draft, true), Refresh::Hold);
        assert_eq!(refresh(&r72, Some(&r100), &draft, true), Refresh::Settle);
        assert_eq!(refresh(&r72, None, &draft, true), Refresh::Settle);
        assert_eq!(refresh(&r72, Some(&r120), &draft, true), Refresh::Rebase);
        assert_eq!(refresh(&r72, Some(&r120), &draft, false), Refresh::Settle);

        let mut store = json!({ "tracker_rules": [r72] });
        put(&mut store, &r120);
        assert_eq!(
            f_field(&store["tracker_rules"][0], &["min_seed_hours"]),
            120.0
        );
    }

    #[test]
    fn scale_nudge_steps_cleanly() {
        let scale = Scale { most: 7_600.0 };
        for hours in [0.0, 1.0, 24.0, 72.0, 120.0, 720.0, 4_032.0] {
            assert!((scale.hours(scale.at(hours)) - hours).abs() < 0.01);
            assert!(scale.nudge(hours, 1.0) > hours);
            if hours > 0.0 {
                assert!(scale.nudge(hours, -1.0) < hours);
            }
        }
        assert_eq!(scale.nudge(0.0, -1.0), 0.0);
    }
}
