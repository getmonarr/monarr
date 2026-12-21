use crate::api::{
    api_post_form, arr_field, b_field, fmt_bytes, fmt_duration, i_field, item_fanart_url,
    item_poster_url, s_field, spawn_mutation, spawn_req_cb, spawn_req_res, str_list, url_encode,
};
use crate::components::dom as sk;
use crate::components::dom::{self, IconKind};
use crate::components::overlays::safe_http_url;
use crate::components::verification;
use crate::json_lite::{json, Value};
use crate::state::{
    AppState, DangerConfirmReq, DetailTarget, FetchSeq, ISearchTarget, YouTubeTarget,
};
use leptos::prelude::*;
use ui_kit as k;
use wasm_bindgen_futures::spawn_local;

mod artwork;
mod captions;
mod catalog_entry;
mod episodes;
mod title_info;

#[inline(never)]
pub fn global_modals() -> AnyView {
    let app = expect_context::<AppState>();
    vec![
        detail_drawer(app),
        interactive_search_modal(app),
        find_add_modal(app),
        help_assistant_modal(app),
        pr_merge_modal(app),
        unified_delete_modal(app),
        transfer_remove_modal(app),
    ]
    .into_any()
}

fn drawer_shell(on_close: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
    view! {
        <div class="drawer-backdrop" on:click=move |_| on_close()>
            <aside
                class="drawer-panel wide"
                aria-label="Title details"
                role="dialog"
                aria-modal="true"
                on:click=move |ev| ev.stop_propagation()
            >{kids}</aside>
        </div>
    }
    .into_any()
}

fn modal_shell(
    backdrop_cls: &'static str,
    card_cls: &'static str,
    aria_label: &'static str,
    on_backdrop: Box<dyn Fn()>,
    head: Vec<AnyView>,
    body: Vec<AnyView>,
    foot: Option<Vec<AnyView>>,
) -> AnyView {
    ui_kit::modal_shell(
        backdrop_cls,
        card_cls,
        aria_label.to_string(),
        on_backdrop,
        head,
        body,
        foot,
    )
}

fn h2_cls(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    dom::h2_cls(cls, kids)
}

fn h3_el(cls: &'static str, text: String) -> AnyView {
    dom::h3_t(cls, text)
}

fn img_el(cls: &'static str, src: String, alt: String) -> AnyView {
    dom::img(cls, src, alt, false)
}

fn div_role(cls: &'static str, role: &'static str, kids: Vec<AnyView>) -> AnyView {
    dom::el_role(cls, role, String::new(), false, kids)
}

fn ext_link_btn(href: String, label: &'static str) -> AnyView {
    dom::ext_link("btn xs", href, label)
}

fn input_ph_str(ph: String, sig: RwSignal<String>) -> AnyView {
    dom::input_ex(dom::InputCfg {
        id: "",
        cls: "",
        min: "",
        step: "",
        ty: Box::new(|| "text"),
        placeholder: Box::new(move || ph.clone()),
        value: Box::new(move || sig.get()),
        on_input: Box::new(move |v| sig.set(v)),
        on_enter: None,
    })
}

fn radio_row(
    name: &'static str,
    val: &'static str,
    sig: RwSignal<String>,
    label: Vec<AnyView>,
) -> AnyView {
    view! {
        <label class="check-row">
            <input
                type="radio"
                name=name
                value=val
                prop:checked=move || sig.get() == val
                on:change=move |_| sig.set(val.to_string())
            />
            <span>{label}</span>
        </label>
    }
    .into_any()
}

fn check_dyn(
    sig: RwSignal<bool>,
    disabled: impl Fn() -> bool + Send + Sync + 'static,
    label: Box<dyn Fn() -> String + Send + Sync>,
) -> AnyView {
    view! {
        <label class="check-row">
            <input
                type="checkbox"
                disabled=disabled
                prop:checked=move || sig.get()
                on:change=move |ev| sig.set(event_target_checked(&ev))
            />
            <span>{move || label()}</span>
        </label>
    }
    .into_any()
}

fn opt_i_field(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if val.is_null() {
                continue;
            }
            if let Some(n) = val.as_i64() {
                return Some(n);
            }
            if let Some(n) = val.as_u64() {
                return i64::try_from(n).ok();
            }
            if let Some(n) = val.as_f64() {
                return Some(n as i64);
            }
        }
    }
    None
}

fn opt_b_field(v: &Value, keys: &[&str]) -> Option<bool> {
    for k in keys {
        if let Some(b) = v.get(*k).and_then(Value::as_bool) {
            return Some(b);
        }
    }
    None
}

#[inline(never)]
fn has_kw(reasons: &[String], kws: &[&str]) -> bool {
    reasons.iter().any(|r| {
        let low = r.to_ascii_lowercase();
        kws.iter().any(|kw| low.contains(kw))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SafetyVerdictKind {
    VerifiedSafe,
    Protected,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct ParsedSafety {
    kind: SafetyVerdictKind,
    safe_to_delete_file: bool,
    safe_to_transcode_in_place: bool,
    hardlink_count: i64,
    hnr_locked: bool,
    reasons: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct ProvenanceTransferRow {
    release_label: String,
    info_hash: String,
    binding_state: String,
    hnr_protected: bool,
    blocklisted: bool,
    blocklist_reason: String,
    live_state: String,
    live_detail: String,
    has_live: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct ProvenanceFileRow {
    path: String,
    size_bytes: u64,
    nlink: i64,
    sibling_count: usize,
    quality_label: String,
    safety: ParsedSafety,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct ProvenanceSummaryUi {
    overall: ParsedSafety,
    explain_summary: String,
    transfers: Vec<ProvenanceTransferRow>,
    files: Vec<ProvenanceFileRow>,
    delete_action_disabled: bool,
}

fn unknown_safety(reason: String) -> ParsedSafety {
    ParsedSafety {
        kind: SafetyVerdictKind::Unknown,
        safe_to_delete_file: false,
        safe_to_transcode_in_place: false,
        hardlink_count: 0,
        hnr_locked: false,
        reasons: if reason.is_empty() {
            vec!["Safety verdict unavailable".to_string()]
        } else {
            vec![reason]
        },
    }
}

#[inline(never)]
fn parse_safety_verdict(
    sv: Option<&Value>,
    load_err: Option<&str>,
    fallback_reasons: &[String],
) -> ParsedSafety {
    if let Some(err) = load_err.map(str::trim).filter(|s| !s.is_empty()) {
        return unknown_safety(err.to_string());
    }
    let Some(obj) = sv.filter(|v| v.is_object()) else {
        return unknown_safety(
            fallback_reasons
                .first()
                .cloned()
                .unwrap_or_else(|| "Safety verdict unavailable".to_string()),
        );
    };
    let safe_del_opt = opt_b_field(obj, &["safe_to_delete_file", "safe_to_delete"]);
    let safe_tx_opt = opt_b_field(obj, &["safe_to_transcode_in_place"]);
    let hardlink_count = opt_i_field(obj, &["hardlink_count", "nlink"]).unwrap_or(0);
    let hnr_locked = opt_b_field(obj, &["hnr_locked", "hnr_protected"]).unwrap_or(false);
    let mut reasons = str_list(obj, "reasons");
    if reasons.is_empty() {
        for r in fallback_reasons {
            if !r.trim().is_empty() && !reasons.contains(r) {
                reasons.push(r.clone());
            }
        }
    }
    let disp = s_field(obj, &["disposition"]).trim().to_ascii_lowercase();
    let uncertain = reasons.iter().any(|r| crate::api::is_uncertain_text(r));
    let protected_kw = has_kw(
        &reasons,
        &[
            "hnr",
            "hit-and-run",
            "hardlink",
            "nlink",
            "protected",
            "blocklist",
            "seed",
            "ratio",
            "obligation",
            "shared",
        ],
    );
    let (Some(safe_del), Some(safe_tx)) = (safe_del_opt, safe_tx_opt) else {
        return ParsedSafety {
            kind: SafetyVerdictKind::Unknown,
            safe_to_delete_file: false,
            safe_to_transcode_in_place: false,
            hardlink_count,
            hnr_locked,
            reasons,
        };
    };
    let is_unknown = disp == "unknown"
        || uncertain
        || (!safe_del && !hnr_locked && hardlink_count <= 1 && !protected_kw);
    if is_unknown {
        return ParsedSafety {
            kind: SafetyVerdictKind::Unknown,
            safe_to_delete_file: false,
            safe_to_transcode_in_place: false,
            hardlink_count,
            hnr_locked,
            reasons,
        };
    }
    if hnr_locked || hardlink_count > 1 || !safe_del || !safe_tx || disp == "protected" {
        return ParsedSafety {
            kind: SafetyVerdictKind::Protected,
            safe_to_delete_file: safe_del,
            safe_to_transcode_in_place: safe_tx,
            hardlink_count,
            hnr_locked,
            reasons,
        };
    }
    ParsedSafety {
        kind: SafetyVerdictKind::VerifiedSafe,
        safe_to_delete_file: true,
        safe_to_transcode_in_place: true,
        hardlink_count,
        hnr_locked: false,
        reasons,
    }
}

#[inline(never)]
fn safety_badge_spec(s: &ParsedSafety, loading: bool) -> (&'static str, &'static str) {
    if loading {
        ("info", "Safety: Checking")
    } else {
        match s.kind {
            SafetyVerdictKind::VerifiedSafe => ("ok", "Safety: Verified Safe"),
            SafetyVerdictKind::Protected if s.hnr_locked => ("danger", "Safety: HnR Protected"),
            SafetyVerdictKind::Protected => ("warn", "Safety: Protected"),
            SafetyVerdictKind::Unknown => ("warn", "Safety: Unknown"),
        }
    }
}

#[inline(never)]
fn cap_badge(
    loading: bool,
    kind: SafetyVerdictKind,
    allowed: bool,
    prefix: &'static str,
) -> AnyView {
    let (tone, state) = if loading {
        ("info", "Checking")
    } else if kind == SafetyVerdictKind::Unknown {
        ("warn", "Unknown")
    } else if allowed {
        ("ok", "Allowed")
    } else {
        ("warn", "Blocked")
    };
    dom::status_badge(tone, [prefix, state].concat())
}

#[inline(never)]
fn fmt_ratio_pct(prog: f64, ratio: f64, tracker: &str) -> String {
    let pct = (prog * 100.0).round().clamp(0.0, 100.0) as i64;
    let r100 = (ratio * 100.0).round().max(0.0) as i64;
    let frac = r100 % 100;
    let mut out = pct.to_string();
    out.push_str("% · R");
    out.push_str(&(r100 / 100).to_string());
    out.push('.');
    if frac < 10 {
        out.push('0');
    }
    out.push_str(&frac.to_string());
    if !tracker.is_empty() {
        out.push_str(" · ");
        out.push_str(tracker);
    }
    out
}

#[inline(never)]
fn parse_transfer_row(entry: &Value) -> ProvenanceTransferRow {
    let binding = entry
        .get("binding")
        .filter(|v| v.is_object())
        .unwrap_or(entry);
    let live = entry.get("live_transfer").filter(|v| v.is_object());
    let info_hash = {
        let h = s_field(binding, &["info_hash"]);
        if !h.is_empty() {
            h.to_string()
        } else {
            live.map(|l| s_field(l, &["info_hash"]))
                .unwrap_or("")
                .to_string()
        }
    };
    let release_label = {
        let t = s_field(binding, &["release_title", "name"]);
        if !t.is_empty() {
            t.to_string()
        } else if let Some(lt_name) = live
            .map(|l| s_field(l, &["name"]))
            .filter(|s| !s.is_empty())
        {
            lt_name.to_string()
        } else {
            info_hash.clone()
        }
    };
    let (has_live, live_state, live_detail) = if let Some(lt) = live {
        let st = s_field(lt, &["state"]);
        let state_s = if st.is_empty() { "live" } else { st }.to_string();
        let prog = lt.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
        let ratio = lt.get("ratio").and_then(Value::as_f64).unwrap_or(0.0);
        let tracker = s_field(lt, &["tracker_domain"]);
        (true, state_s, fmt_ratio_pct(prog, ratio, tracker))
    } else {
        (
            false,
            "Unavailable".to_string(),
            "No live client transfer".to_string(),
        )
    };
    ProvenanceTransferRow {
        release_label,
        info_hash,
        binding_state: s_field(binding, &["state"]).to_string(),
        hnr_protected: b_field(binding, &["hnr_protected"]),
        blocklisted: b_field(binding, &["blocklisted"]),
        blocklist_reason: s_field(binding, &["blocklist_reason"]).to_string(),
        live_state,
        live_detail,
        has_live,
    }
}

#[inline(never)]
fn parse_file_row(f: &Value) -> ProvenanceFileRow {
    ProvenanceFileRow {
        path: s_field(f, &["path", "relative_path"]).to_string(),
        size_bytes: i_field(f, &["size_bytes", "size"]).max(0) as u64,
        nlink: i_field(f, &["nlink"]),
        sibling_count: arr_field(f, &["sibling_info_hashes"]).len(),
        quality_label: s_field(f, &["quality_label"]).to_string(),
        safety: parse_safety_verdict(f.get("safety"), None, &[]),
    }
}

#[inline(never)]
fn parse_provenance_summary(
    data: &Value,
    load_err: Option<&str>,
    loading: bool,
) -> ProvenanceSummaryUi {
    let raw_transfers = data
        .get("transfers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_else(|| arr_field(data, &["transfer_bindings", "bindings"]));
    let transfers: Vec<ProvenanceTransferRow> =
        raw_transfers.iter().map(parse_transfer_row).collect();

    let raw_files = data
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_else(|| arr_field(data, &["media_files"]));
    let files: Vec<ProvenanceFileRow> = raw_files.iter().map(parse_file_row).collect();

    let explain_summary = s_field(data, &["explain_summary"]).trim().to_string();
    let mut overall = if loading && load_err.is_none() && data.is_null() {
        ParsedSafety {
            kind: SafetyVerdictKind::Unknown,
            safe_to_delete_file: false,
            safe_to_transcode_in_place: false,
            hardlink_count: 0,
            hnr_locked: false,
            reasons: Vec::new(),
        }
    } else {
        let mut fallback = Vec::new();
        if !explain_summary.is_empty() {
            fallback.push(explain_summary.clone());
        }
        parse_safety_verdict(data.get("overall_safety"), load_err, &fallback)
    };

    if !loading {
        let mut max_nlink = overall.hardlink_count;
        let mut hnr = overall.hnr_locked || b_field(data, &["hnr_protected"]);
        if transfers.iter().any(|t| t.hnr_protected) {
            hnr = true;
        }
        for f in &files {
            max_nlink = max_nlink.max(f.nlink).max(f.safety.hardlink_count);
            hnr |= f.safety.hnr_locked;
            if f.safety.kind == SafetyVerdictKind::Unknown {
                overall.kind = SafetyVerdictKind::Unknown;
                overall.safe_to_delete_file = false;
                overall.safe_to_transcode_in_place = false;
                for r in &f.safety.reasons {
                    if !overall.reasons.contains(r) {
                        overall.reasons.push(r.clone());
                    }
                }
            } else if f.safety.kind == SafetyVerdictKind::Protected {
                if overall.kind == SafetyVerdictKind::VerifiedSafe {
                    overall.kind = SafetyVerdictKind::Protected;
                }
                overall.safe_to_delete_file &= f.safety.safe_to_delete_file;
                overall.safe_to_transcode_in_place &= f.safety.safe_to_transcode_in_place;
            }
        }
        overall.hardlink_count = max_nlink;
        overall.hnr_locked = hnr;
        if overall.hnr_locked || overall.hardlink_count > 1 {
            if overall.kind == SafetyVerdictKind::VerifiedSafe {
                overall.kind = SafetyVerdictKind::Protected;
            }
            if overall.hnr_locked {
                overall.safe_to_delete_file = false;
            }
            if overall.hardlink_count > 1 {
                overall.safe_to_transcode_in_place = false;
            }
        }
    }

    let delete_action_disabled =
        loading || overall.kind != SafetyVerdictKind::VerifiedSafe || !overall.safe_to_delete_file;
    ProvenanceSummaryUi {
        overall,
        explain_summary,
        transfers,
        files,
        delete_action_disabled,
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct DeletePreviewUi {
    kind: SafetyVerdictKind,
    db_only_allowed: bool,
    disk_delete_allowed: bool,
    review_digest: String,
    banner_text: String,
}

impl DeletePreviewUi {
    fn execute_disabled(&self, wants_delete_files: bool) -> bool {
        if wants_delete_files {
            !self.disk_delete_allowed
        } else {
            !self.db_only_allowed
        }
    }
}

#[inline(never)]
fn parse_delete_preview(
    p: &Value,
    preview_err: &str,
    loading: bool,
    ids: &[String],
) -> DeletePreviewUi {
    let items = arr_field(p, &["items"]);
    let review_digest = s_field(p, &["review_digest"]);
    let valid = !loading
        && preview_err.is_empty()
        && !review_digest.trim().is_empty()
        && p.get("db_only_allowed").is_some_and(Value::is_boolean)
        && !ids.is_empty()
        && items.len() == ids.len()
        && items.iter().zip(ids).all(|(item, id)| {
            item.get("catalog_item_id").and_then(Value::as_str) == Some(id.as_str())
                && item.get("files").is_some_and(Value::is_array)
                && item.get("linked_transfers").is_some_and(Value::is_array)
                && (s_field(p, &["disposition"]) != "known_safe"
                    || s_field(item, &["disposition"]) == "known_safe")
        });
    let kind = match p.get("disposition").and_then(Value::as_str) {
        Some("known_safe") if valid => SafetyVerdictKind::VerifiedSafe,
        Some("protected") if valid => SafetyVerdictKind::Protected,
        _ => SafetyVerdictKind::Unknown,
    };
    let db_only_allowed = kind != SafetyVerdictKind::Unknown && b_field(p, &["db_only_allowed"]);
    let banner_text = match kind {
        SafetyVerdictKind::VerifiedSafe => "No HnR or hardlink blocks.".to_string(),
        SafetyVerdictKind::Protected if db_only_allowed => "Catalog untrack only.".to_string(),
        SafetyVerdictKind::Protected => "Removal disabled.".to_string(),
        _ if loading => "Checking delete preview...".to_string(),
        _ if !preview_err.is_empty() => preview_err.to_string(),
        _ => "Preview incomplete. Removal disabled.".to_string(),
    };
    DeletePreviewUi {
        kind,
        db_only_allowed,
        disk_delete_allowed: kind == SafetyVerdictKind::VerifiedSafe,
        review_digest: review_digest.to_string(),
        banner_text,
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct TransferRemoveSafetyUi {
    kind: SafetyVerdictKind,
    hold_count: usize,
    hardlink_files: i64,
    hl_torrents: usize,
    remove_blocked: bool,
    review_digest: String,
    policy_digest: String,
    unknown_reason: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RemovalHold {
    Seeding,
    Tag,
    Bonus,
}

fn removal_hold(row: &Value) -> Option<RemovalHold> {
    match s_field(row, &["classification"]) {
        class if class.contains("hn_r") || matches!(class, "protected_hnr" | "protectedhnr") => {
            Some(RemovalHold::Seeding)
        }
        "protected_tag" | "protectedtag" => Some(RemovalHold::Tag),
        "protected_bonus" | "protectedbonus" => Some(RemovalHold::Bonus),
        _ if b_field(row, &["hnr_protected"]) => Some(RemovalHold::Seeding),
        _ => None,
    }
}

#[inline(never)]
fn parse_transfer_remove_safety(
    rows: &[Value],
    audit_err: &str,
    dry_run: &Value,
    dry_run_err: &str,
    loading: bool,
) -> TransferRemoveSafetyUi {
    let hold_count = rows.iter().filter_map(removal_hold).count();
    // A matching Guardian hold blocks removal even when the preview is denied
    // without a receipt. Only a successful audit can establish the hold.
    let guardian_hold = !loading && audit_err.trim().is_empty() && hold_count > 0;
    if !audit_err.trim().is_empty() || (!guardian_hold && !dry_run_err.trim().is_empty()) {
        let err = if !audit_err.trim().is_empty() {
            audit_err.trim()
        } else {
            dry_run_err.trim()
        };
        return TransferRemoveSafetyUi {
            kind: SafetyVerdictKind::Unknown,
            hold_count: 0,
            hardlink_files: 0,
            hl_torrents: 0,
            remove_blocked: true,
            review_digest: String::new(),
            policy_digest: String::new(),
            unknown_reason: crate::api::fmt_pre("Safety Unknown: ", err),
        };
    }

    let hardlink_files: i64 = rows
        .iter()
        .map(|r| i_field(r, &["shared_hardlinks"]).max(0))
        .sum();
    let hl_torrents = rows
        .iter()
        .filter(|r| {
            i_field(r, &["shared_hardlinks"]) > 0
                || s_field(r, &["classification"]).contains("hardlink")
        })
        .count();

    if guardian_hold || loading || dry_run.is_null() {
        return TransferRemoveSafetyUi {
            kind: if guardian_hold {
                SafetyVerdictKind::Protected
            } else {
                SafetyVerdictKind::Unknown
            },
            hold_count,
            hardlink_files,
            hl_torrents,
            remove_blocked: true,
            review_digest: String::new(),
            policy_digest: String::new(),
            unknown_reason: if loading || guardian_hold {
                String::new()
            } else {
                "Dry-run impact verdict unavailable.".to_string()
            },
        };
    }

    let row_unknown = rows.iter().any(|r| {
        crate::api::is_uncertain_text(s_field(r, &["classification"]))
            || crate::api::is_uncertain_text(s_field(r, &["reason"]))
    });
    let dr_disp = s_field(dry_run, &["disposition", "verdict"]).trim();
    let dr_safe_opt = opt_b_field(dry_run, &["safe_to_remove", "safe"]);
    let dr_blocked = i_field(dry_run, &["blocked_transfers", "hnr_blocked"]).max(0);
    let dr_note = s_field(dry_run, &["summary", "message"]);
    let review_digest = s_field(dry_run, &["review_digest"]).trim().to_string();
    let policy_digest = s_field(dry_run, &["policy_digest"]).trim().to_string();

    let targets = arr_field(dry_run, &["target_results"]);
    let unsafe_target = targets.iter().any(|target| {
        target
            .pointer("/permissions/detach")
            .and_then(Value::as_str)
            != Some("known_safe")
    });
    let dr_unknown = row_unknown
        || unsafe_target
        || (targets.is_empty() && dr_safe_opt.is_none())
        || dry_run.get("ok").and_then(Value::as_bool) == Some(false)
        || !arr_field(dry_run, &["holds"]).is_empty()
        || dr_disp.eq_ignore_ascii_case("unknown")
        || crate::api::is_uncertain_text(dr_note)
        || review_digest.is_empty()
        || policy_digest.is_empty();

    if dr_unknown {
        let missing_receipt = review_digest.is_empty() || policy_digest.is_empty();
        return TransferRemoveSafetyUi {
            kind: SafetyVerdictKind::Unknown,
            hold_count,
            hardlink_files,
            hl_torrents,
            remove_blocked: true,
            review_digest,
            policy_digest,
            unknown_reason: if missing_receipt {
                "Missing removal receipt. Close and reopen this preview.".to_string()
            } else {
                "The server could not clear all transfers for removal. Check seeding protection."
                    .to_string()
            },
        };
    }

    let blocked_by_policy = dr_blocked > 0 || dr_safe_opt == Some(false);
    let kind = if blocked_by_policy || hardlink_files > 0 || hl_torrents > 0 {
        SafetyVerdictKind::Protected
    } else {
        SafetyVerdictKind::VerifiedSafe
    };
    TransferRemoveSafetyUi {
        kind,
        hold_count,
        hardlink_files,
        hl_torrents,
        remove_blocked: blocked_by_policy,
        review_digest,
        policy_digest,
        unknown_reason: String::new(),
    }
}

fn format_node_label(item_kind: &str, node: &Value) -> String {
    let label = s_field(node, &["code", "label"]).trim();
    if !label.is_empty() {
        return label.to_string();
    }
    let ik = item_kind.trim().to_ascii_lowercase();
    let nk = s_field(node, &["node_kind"]).trim().to_ascii_lowercase();
    let idx = opt_i_field(node, &["index_number", "season"]);
    let sec = opt_i_field(node, &["secondary_index", "episode", "number"]);
    let is_video_item = matches!(
        ik.as_str(),
        "tv" | "series" | "show" | "shows" | "movie" | "movies"
    );
    let is_feed_item = matches!(
        ik.as_str(),
        "channel_feed" | "channel-feed" | "feed" | "youtube" | "podcast"
    );

    match nk.as_str() {
        "season" => {
            if is_video_item || ik.is_empty() {
                match idx {
                    Some(s) if s > 0 => crate::api::fmt_pre("Season ", &s),
                    Some(_) => "Specials".to_string(),
                    None => "Season".to_string(),
                }
            } else {
                idx.filter(|&n| n > 0)
                    .map(|n| crate::api::fmt_pre("#", &n))
                    .unwrap_or_else(|| "Item".to_string())
            }
        }
        "episode" => {
            if is_video_item || ik.is_empty() {
                let s = idx.unwrap_or(0);
                let e = sec.unwrap_or(0);
                if s > 0 || e > 0 {
                    crate::api::sbuf!(
                        "S",
                        crate::api::PadVal(&s, 2),
                        "E",
                        crate::api::PadVal(&e, 2)
                    )
                } else {
                    "Episode".to_string()
                }
            } else {
                idx.filter(|&n| n > 0)
                    .map(|n| crate::api::fmt_pre("#", &n))
                    .unwrap_or_else(|| "Item".to_string())
            }
        }
        "special" => {
            if is_video_item || ik.is_empty() {
                let s = idx.unwrap_or(0);
                let e = sec.unwrap_or(0);
                if e > 0 {
                    crate::api::sbuf!(
                        "S",
                        crate::api::PadVal(&(s.max(0)), 2),
                        "E",
                        crate::api::PadVal(&e, 2)
                    )
                } else if s > 0 {
                    crate::api::fmt_pre("Special #", &s)
                } else {
                    "Special".to_string()
                }
            } else {
                idx.filter(|&n| n > 0)
                    .map(|n| crate::api::fmt_pre("Special #", &n))
                    .unwrap_or_else(|| "Special".to_string())
            }
        }
        "album" => idx
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Album #", &n))
            .unwrap_or_else(|| "Album".to_string()),
        "disc" => idx
            .or(sec)
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Disc ", &n))
            .unwrap_or_else(|| "Disc".to_string()),
        "track" => match (sec.filter(|&m| m > 0), idx.filter(|&p| p > 0)) {
            (Some(disc), Some(pos)) => {
                crate::api::sbuf!("Disc ", disc, " · Track ", crate::api::PadVal(&pos, 2))
            }
            (None, Some(pos)) => crate::api::sbuf!("Track ", crate::api::PadVal(&pos, 2)),
            (Some(disc), None) => crate::api::fmt_pre("Disc ", &disc),
            (None, None) => "Track".to_string(),
        },
        "work" => idx
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Work #", &n))
            .unwrap_or_else(|| "Work".to_string()),
        "edition" => match (sec.filter(|&v| v > 0), idx.filter(|&e| e > 0)) {
            (Some(vol), Some(ed)) => crate::api::sbuf!("Vol ", vol, " · Edition #", ed),
            (None, Some(ed)) => crate::api::fmt_pre("Edition #", &ed),
            (Some(vol), None) => crate::api::fmt_pre("Vol ", &vol),
            (None, None) => "Edition".to_string(),
        },
        "chapter" => {
            let vol_prefix = if ik == "audiobook" { "Part " } else { "Vol " };
            match (sec.filter(|&v| v > 0), idx.filter(|&c| c > 0)) {
                (Some(v), Some(c)) => {
                    crate::api::sbuf!(vol_prefix, v, " · Ch ", crate::api::PadVal(&c, 2))
                }
                (None, Some(c)) => crate::api::sbuf!("Ch ", crate::api::PadVal(&c, 2)),
                (Some(v), None) => crate::api::fmt_pre(vol_prefix, &v),
                (None, None) => "Chapter".to_string(),
            }
        }
        "collection" => idx
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Collection #", &n))
            .unwrap_or_else(|| "Collection".to_string()),
        "volume" => idx
            .or(sec)
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Vol ", &n))
            .unwrap_or_else(|| "Volume".to_string()),
        "issue" => match (sec.filter(|&v| v > 0), idx.filter(|&i| i > 0)) {
            (Some(v), Some(i)) => crate::api::sbuf!("Vol ", v, " · #", i),
            (None, Some(i)) => crate::api::fmt_pre("Issue #", &i),
            (Some(v), None) => crate::api::fmt_pre("Vol ", &v),
            (None, None) => "Issue".to_string(),
        },
        "feed_entry" | "video" => idx
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("#", &n))
            .unwrap_or_else(|| {
                if nk == "video" || is_feed_item {
                    "Video".to_string()
                } else {
                    "Entry".to_string()
                }
            }),
        "root" => "Root".to_string(),
        "scene" => idx
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Scene #", &n))
            .unwrap_or_else(|| "Scene".to_string()),
        "event" => idx
            .filter(|&n| n > 0)
            .map(|n| crate::api::fmt_pre("Event #", &n))
            .unwrap_or_else(|| "Event".to_string()),
        _ => {
            if is_feed_item {
                idx.filter(|&n| n > 0)
                    .map(|n| crate::api::fmt_pre("#", &n))
                    .unwrap_or_else(|| "Video".to_string())
            } else if is_video_item && idx.unwrap_or(0) > 0 && sec.unwrap_or(0) > 0 {
                let s = idx.unwrap_or(0);
                let e = sec.unwrap_or(0);
                crate::api::sbuf!(
                    "S",
                    crate::api::PadVal(&s, 2),
                    "E",
                    crate::api::PadVal(&e, 2)
                )
            } else if let Some(n) = idx.filter(|&n| n > 0) {
                crate::api::fmt_pre("#", &n)
            } else {
                "Item".to_string()
            }
        }
    }
}

fn node_card_title(item_kind: &str) -> String {
    match item_kind.trim().to_ascii_lowercase().as_str() {
        "movie" => "Overview".to_string(),
        "tv" | "series" | "show" | "shows" => "Seasons & Episodes".to_string(),
        "music" => "Albums & Tracks".to_string(),
        "book" => "Works & Editions".to_string(),
        "audiobook" => "Editions & Chapters".to_string(),
        "comic" => "Collections & Issues".to_string(),
        "manga" => "Collections, Volumes & Chapters".to_string(),
        "channel_feed" | "channel-feed" | "feed" | "youtube" | "podcast" => {
            "Feed Entries".to_string()
        }
        _ => "Contents".to_string(),
    }
}

fn is_node_monitor_eligible(node_kind: &str, node_id: &str) -> bool {
    !node_id.trim().is_empty() && !node_kind.trim().eq_ignore_ascii_case("root")
}

fn node_status_badge(node: &Value, covered_by_coverage: bool) -> (&'static str, &'static str) {
    let status = s_field(node, &["status"]);
    let avail = covered_by_coverage
        || b_field(node, &["has_file", "available"])
        || status.eq_ignore_ascii_case("available");
    if avail {
        ("ok", "Available")
    } else if node.get("monitored").and_then(Value::as_bool) == Some(false)
        || status.eq_ignore_ascii_case("unmonitored")
    {
        ("info", "Unmonitored")
    } else {
        match status {
            "downloading" => ("accent", "Downloading"),
            "snatched" => ("accent", "Queued"),
            "importing" => ("accent", "Importing"),
            "upgradeable" => ("info", "Upgrade available"),
            "corrupt" => ("danger", "File problem"),
            "wanted" | "missing" => ("warn", "Missing"),
            _ => ("info", "Unknown"),
        }
    }
}

fn drawer_scroll() -> Option<web_sys::Element> {
    crate::api::window()
        .document()?
        .query_selector(".drawer-panel .drawer-body")
        .ok()?
}

// Catalog coverage, file inventory and transfer state describe different things.
// A partial season may already be playable while another episode is on hold.
fn title_availability(data: &Value, nodes: &[Value], files: usize) -> String {
    let item = &data["item"];
    if let Some(matched) = data["youtube_automation"]["matched"].as_u64() {
        let total = nodes
            .iter()
            .filter(|n| s_field(n, &["node_kind"]) == "episode")
            .count();
        if total > 0 {
            return format!("{matched} of {total} episodes available");
        }
    }
    if let Some(coverage) = data.get("coverage") {
        let have = arr_field(coverage, &["covered"]).len();
        let total = have + arr_field(coverage, &["missing"]).len();
        if total > 0 {
            return format!("{have} of {total} entries available");
        }
    }
    let mut total = 0;
    let mut have = 0;
    for node in nodes {
        if s_field(node, &["node_kind"]) == "episode" {
            total += 1;
            if node_status_badge(node, false).1 == "Available" {
                have += 1;
            }
        }
    }
    if total > 0 {
        return format!("{have} of {total} episodes available");
    }
    match s_field(item, &["status"]) {
        "available" => "Available".into(),
        "partial" | "partially_available" => "Partially available".into(),
        _ if files == 0 => "No linked files".into(),
        _ if files == 1 => "1 linked file".into(),
        _ => format!("{files} linked files"),
    }
}

fn title_next_step(
    summary: &ProvenanceSummaryUi,
    item: &Value,
) -> (&'static str, &'static str, &'static str) {
    let mut activity = None;
    let mut failed = false;
    for row in summary.transfers.iter().filter(|row| !row.blocklisted) {
        match row.binding_state.as_str() {
            "held" => return ("Transfer on hold", "Review hold", "transfers"),
            "stalled" => return ("Transfer stalled", "Review stall", "transfers"),
            "failed" => failed = true,
            "pending_unpack" => activity = Some("Waiting to unpack"),
            "ready_to_import" => activity = Some("Waiting for import"),
            "snatched" | "downloading" => {
                let label = match row.live_state.as_str() {
                    "error" => return ("Transfer error", "Review error", "transfers"),
                    "paused" => return ("Transfer paused", "Review pause", "transfers"),
                    "downloading" => "Downloading",
                    "queued" | "fetching_metadata" => "Queued",
                    "checking" => "Checking download",
                    "completed" | "seeding" => "Download complete",
                    _ => "Live transfer status unavailable",
                };
                activity.get_or_insert(label);
            }
            _ => {}
        }
    }
    if let Some(label) = activity {
        (label, "Check progress", "transfers")
    } else if summary.overall.hnr_locked {
        ("Seeding protection active", "Review protection", "files")
    } else if !summary.files.is_empty() {
        ("", "Inspect files", "files")
    } else if s_field(item, &["status"]) == "available" {
        ("No local file linked", "Review inventory", "files")
    } else if failed {
        ("Previous transfer failed", "Review failure", "transfers")
    } else if !b_field(item, &["monitored"]) {
        ("", "Review monitoring", "edit")
    } else {
        ("Use Interactive Search to review releases.", "", "")
    }
}

#[test]
fn drawer_separates_episode_coverage_from_active_holds() {
    let data = json!({
        "item":{"status":"partial","monitored":true},
        "nodes":[
            {"node_kind":"season"},
            {"node_kind":"episode","status":"available"},
            {"node_kind":"episode","status":"missing"}
        ],
        "transfers":[
            {"binding":{"state":"held","blocklisted":true}},
            {"binding":{"state":"downloading"}},
            {"binding":{"state":"stalled"}}
        ]
    });
    let summary = parse_provenance_summary(&data, None, false);
    assert_eq!(
        title_availability(&data, arr_field(&data, &["nodes"]), 1),
        "1 of 2 episodes available"
    );
    assert_eq!(
        title_next_step(&summary, &data["item"]).0,
        "Transfer stalled"
    );
}

fn detail_drawer(app: AppState) -> AnyView {
    let prov = dom::sig_null();
    let prov_err = dom::sig_str("");
    let title_lookup = StoredValue::new(None);
    let rename_out = dom::sig_null();
    let rename_err = dom::sig_str("");
    let rename_busy = dom::sig_bool(false);
    let rename_seq = FetchSeq::new();
    let quality_profiles = dom::sig_vals();
    let qp_err = dom::sig_str("");
    let qp_seq = FetchSeq::new();
    let edit_busy = dom::sig_bool(false);
    let art_kind = dom::sig_str("poster");
    let current_id = dom::sig_str("");
    let tag_data = dom::sig_null();
    let request_epoch = RwSignal::new(0u64);
    let loading = dom::sig_bool(false);
    let node_mon_busy = dom::sig_opt_str();
    let active_tab = dom::sig_str("overview");
    let mon_edit = dom::sig_bool(true);
    let prof_edit = dom::sig_str("default");
    let bucket_edit = dom::sig_str("");

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        request_epoch.update(|n| *n += 1);
        let epoch = request_epoch.get_untracked();
        if let Some(target) = app.detail_target.get() {
            let changed = current_id.get_untracked() != target.item_id;
            if changed {
                active_tab.set(target.initial_tab.clone());
                title_lookup.set_value(None);
                current_id.set(target.item_id.clone());
                tag_data.set(Value::Null);
                art_kind.set("poster".into());
                prov.set(Value::Null);
                rename_out.set(Value::Null);
                rename_err.set(String::new());
                rename_busy.set(false);
                rename_seq.invalidate();
                quality_profiles.set(Vec::new());
                qp_err.set(String::new());
                qp_seq.invalidate();
                edit_busy.set(false);
                loading.set(true);
            }
            if app.buckets.get_untracked().is_empty() {
                app.refresh_buckets();
            }
            if changed {
                prov_err.set(String::new());
                node_mon_busy.set(None);
            }
            let id = target.item_id.clone();
            spawn_req_res(
                "GET",
                crate::api::fmt_wrap("/api/v1/library/", &(url_encode(&id)), "/provenance"),
                None,
                Box::new(move |res| {
                    if request_epoch.try_get_untracked() != Some(epoch) {
                        return;
                    }
                    let offset = if changed {
                        0
                    } else {
                        drawer_scroll().map_or(0, |el| el.scroll_top())
                    };
                    let tab = active_tab.get_untracked();
                    let _ = loading.try_set(false);
                    match res {
                        Ok(v) => {
                            if v.pointer("/item/id").and_then(Value::as_str) != Some(id.as_str()) {
                                prov_err.set(
                                    "The response was for another item. Please refresh.".into(),
                                );
                                prov.set(Value::Null);
                                return;
                            }
                            let _ = prov_err.try_set(String::new());
                            if let Some(item) = v.get("item") {
                                let _ = mon_edit.try_set(b_field(item, &["monitored"]));
                                let qp = s_field(item, &["quality_profile"]);
                                if !qp.is_empty() {
                                    let _ = prof_edit.try_set(qp.to_string());
                                }
                                let _ =
                                    bucket_edit.try_set(s_field(item, &["bucket_id"]).to_string());
                            }
                            let item_kind = s_field(&v["item"], &["kind"]);
                            let field = if item_kind == "movie" {
                                "movie_tags"
                            } else {
                                "tv_tags"
                            };
                            if matches!(item_kind, "tv" | "movie")
                                && (changed || quality_profiles.with_untracked(Vec::is_empty))
                            {
                                let seq = qp_seq.next();
                                let kind_q = item_kind.to_string();
                                spawn_req_res(
                                    "GET",
                                    crate::api::fmt_pre("/api/v1/profiles/quality?kind=", &kind_q),
                                    None,
                                    Box::new(move |qp_res| {
                                        if !qp_seq.is_current(seq) {
                                            return;
                                        }
                                        match qp_res {
                                            Ok(pv) => {
                                                let _ = qp_err.try_set(String::new());
                                                let _ = quality_profiles.try_set(
                                                    arr_field(&pv, &["profiles", "items"]).to_vec(),
                                                );
                                            }
                                            Err(e) => {
                                                let _ = qp_err.try_set(e.to_string());
                                            }
                                        }
                                    }),
                                );
                            }
                            tag_data.set(v.get(field).cloned().unwrap_or(Value::Null));
                            let _ = prov.try_set(v);
                            if offset > 0 {
                                request_animation_frame(move || {
                                    if request_epoch.try_get_untracked() == Some(epoch)
                                        && active_tab.get_untracked() == tab
                                    {
                                        if let Some(scroll) = drawer_scroll() {
                                            scroll.set_scroll_top(offset);
                                        }
                                    }
                                });
                            }
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            let _ = prov_err.try_set(msg.clone());
                            let _ = prov.try_set(Value::Null);
                            app.toast(
                                "danger",
                                crate::api::fmt_pre("Failed to load provenance: ", &msg),
                            );
                        }
                    }
                }),
            );
        } else {
            current_id.set(String::new());
            // The detail editor keeps its own confirmed changes across tab switches.
            // Synchronize the underlying grid once, when returning to the library.
            if tag_data.with_untracked(|v| v.get("modified").is_some()) {
                tag_data.set(Value::Null);
                app.trigger_refresh();
            }
        }
    }));

    k::show_if(
        Box::new(move || app.detail_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.detail_target.get() else {
                    return sk::empty();
                };
                let item_id = target.item_id.clone();
                // The target can update before the drawer effect resets the old
                // tab. Mount the new title's actions only after that reset and
                // its initial read, including direct links into Subtitles.
                let is_loading = loading.get();
                if current_id.get() != item_id || is_loading {
                    return drawer_shell(
                        Box::new(move || app.detail_target.set(None)),
                        vec![
                            k::div(
                                "drawer-head item-head",
                                vec![
                                    div_role(
                                        "field-hint",
                                        "status",
                                        vec![k::div_text("", "Loading title…".into())],
                                    ),
                                    k::btn(
                                        "btn sm",
                                        "Close",
                                        Box::new(move || app.detail_target.set(None)),
                                    ),
                                ],
                            ),
                            k::div("drawer-body", vec![dom::el("skeleton h-120", vec![])]),
                        ],
                    );
                }
                let data = prov.get();
                let err_msg = prov_err.get();
                let summary = parse_provenance_summary(
                    &data,
                    (!err_msg.is_empty()).then_some(err_msg.as_str()),
                    is_loading,
                );
                let item = data.get("item").cloned().unwrap_or(Value::Null);
                let title = s_field(&item, &["title"]).to_string();
                let display_title = if title.is_empty() {
                    item_id.clone()
                } else {
                    title
                };
                let kind = s_field(&item, &["kind"]).to_string();
                let year = i_field(&item, &["year"]);
                let poster = item_poster_url(&item);
                let fanart = item_fanart_url(&item);
                let path = {
                    let p = s_field(&item, &["root_path", "path"]);
                    if !p.is_empty() {
                        p.to_string()
                    } else {
                        item.get("metadata_json")
                            .map(|m| s_field(m, &["root_folder_path", "path"]))
                            .unwrap_or("")
                            .to_string()
                    }
                };
                let monitored = b_field(&item, &["monitored"]);

                let ext_ids = arr_field(&data, &["external_ids"]).to_vec();
                let official_channels = StoredValue::new(data["official_youtube_channels"].clone());
                let automation = StoredValue::new(data["youtube_automation"].clone());
                let nodes = arr_field(&data, &["nodes"]).to_vec();
                let grabs = arr_field(&data, &["grab_history"]).to_vec();
                let raw_transfers = data
                    .get("transfers")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_else(|| arr_field(&data, &["transfer_bindings", "bindings"]))
                    .to_vec();
                let raw_files = data
                    .get("files")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_else(|| arr_field(&data, &["media_files"]))
                    .to_vec();
                let max_nlink = summary.overall.hardlink_count;
                let shared_count = raw_files
                    .iter()
                    .filter(|f| i_field(f, &["nlink"]) > 1)
                    .count();
                let item_sv = StoredValue::new(item.clone());
                let source_art = StoredValue::new((poster.clone(), fanart));
                let (_, media_type) = crate::views::library::kind_badge_spec(&item);
                let year_label = if year > 0 {
                    format!("{media_type} · {year}")
                } else {
                    media_type.into()
                };
                let watching = if monitored {
                    "Monitored"
                } else {
                    "Unmonitored"
                };
                let del_protected = summary.delete_action_disabled;
                let del_label = if del_protected {
                    "Untrack…"
                } else {
                    "Delete"
                };
                let del_cls = if del_protected {
                    "btn sm warning"
                } else {
                    "btn sm danger"
                };

                let id_for_search = item_id.clone();
                let title_for_search = display_title.clone();
                let prefer_youtube = youtube_default(&item);
                let youtube_target = YouTubeTarget::for_item(&kind, false);
                let youtube_series = youtube_target == YouTubeTarget::Series
                    && (prefer_youtube || data["youtube_automation"].is_object());
                let id_for_del = item_id.clone();
                let title_for_del = display_title.clone();
                let id_for_art = StoredValue::new(item_id.clone());
                let id_for_save = StoredValue::new(item_id.clone());
                let ext_ids_sv = StoredValue::new(ext_ids.clone());

                let head = k::div(
                    "drawer-head item-head",
                    vec![
                        if poster.is_empty() {
                            sk::empty()
                        } else {
                            img_el("item-thumb sensitive-text", poster, display_title.clone())
                        },
                        dom::el(
                            "mw-0",
                            vec![
                                h2_cls("fs-17", vec![dom::sensitive(display_title.clone())]),
                                k::div_text(
                                    "card-sub",
                                    crate::api::sbuf!(year_label, " · ", watching),
                                ),
                            ],
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                dom::btn_icon(
                                    "btn sm primary",
                                    IconKind::Search,
                                    14,
                                    "Interactive Search",
                                    move || {
                                        app.isearch_target.set(Some(ISearchTarget {
                                            prefer_youtube,
                                            youtube_target,
                                            special_episode: false,
                                            item_id: id_for_search.clone(),
                                            title: title_for_search.clone(),
                                            query: title_for_search.clone(),
                                            node_id: None,
                                        }));
                                    },
                                ),
                                dom::btn_icon_dis(
                                    del_cls,
                                    IconKind::Trash,
                                    14,
                                    Box::new(move || del_label.to_string()),
                                    Box::new(move || is_loading),
                                    Box::new(move || {
                                        app.delete_target.set(Some(crate::state::DeleteTarget {
                                            ids: vec![id_for_del.clone()],
                                            label: title_for_del.clone(),
                                        }));
                                    }),
                                ),
                                k::btn(
                                    "btn sm",
                                    "Close",
                                    Box::new(move || app.detail_target.set(None)),
                                ),
                            ],
                        ),
                    ],
                );

                let fetch_rename = move || {
                    if rename_busy.get_untracked() {
                        return;
                    }
                    let seq = rename_seq.next();
                    rename_busy.set(true);
                    rename_err.set(String::new());
                    spawn_req_res(
                        "GET",
                        crate::api::fmt_wrap(
                            "/api/v1/library/",
                            &(url_encode(&id_for_art.get_value())),
                            "/rename-preview",
                        ),
                        None,
                        Box::new(move |res| {
                            if !rename_seq.is_current(seq) {
                                return;
                            }
                            let _ = rename_busy.try_set(false);
                            match res {
                                Ok(v) => {
                                    let _ = rename_err.try_set(String::new());
                                    let _ = rename_out.try_set(v);
                                }
                                Err(e) => {
                                    let _ = rename_err.try_set(e.to_string());
                                }
                            }
                        }),
                    );
                };

                let select_tab = move |tab: &'static str| {
                    active_tab.set(tab.to_string());
                    if tab == "files" && rename_out.get_untracked().is_null() {
                        fetch_rename();
                    }
                };
                let overview = node_card_title(&kind);
                let mut tab_btns: Vec<AnyView> = [
                    ("overview", overview.as_str()),
                    ("transfers", "Transfers"),
                    ("files", "Files"),
                    ("artwork", "Artwork"),
                    ("edit", "Edit"),
                ]
                .into_iter()
                .map(|(t, label)| {
                    let label = label.to_string();
                    view! {
                        <button
                            type="button"
                            role="tab"
                            aria-selected=move || (active_tab.get() == t).to_string()
                            class=move || {
                                if active_tab.get() == t {
                                    "subnav-tab active"
                                } else {
                                    "subnav-tab"
                                }
                            }
                            on:click=move |_| select_tab(t)
                        >{label}</button>
                    }
                    .into_any()
                })
                .collect();

                tab_btns.push(k::show_if(
                    Box::new(move || app.is_module_compiled("media-subtitles")),
                    Box::new(move || {
                        view! {
                            <button
                                type="button"
                                role="tab"
                                aria-selected=move || (active_tab.get() == "subtitles").to_string()
                                class=move || {
                                    if active_tab.get() == "subtitles" {
                                        "subnav-tab active"
                                    } else {
                                        "subnav-tab"
                                    }
                                }
                                on:click=move |_| active_tab.set("subtitles".to_string())
                            >"Subtitles"</button>
                        }
                        .into_any()
                    }),
                ));

                let subnav = dom::el(
                    "subnav-bar p-8-20",
                    vec![dom::el_role(
                        "subnav-tabs",
                        "tablist",
                        "Title detail sections".to_string(),
                        false,
                        tab_btns,
                    )],
                );

                let protected = if !err_msg.is_empty() {
                    div_role("banner danger", "alert", vec![sk::sensitive(err_msg)])
                } else if del_protected && !is_loading {
                    let reason = if summary.overall.hnr_locked {
                        "Deletion is blocked to protect seeding."
                    } else if summary.overall.kind == SafetyVerdictKind::Unknown {
                        "Deletion is blocked until file ownership can be checked."
                    } else {
                        "Deletion is blocked to protect shared files."
                    };
                    k::show_if(
                        Box::new(move || active_tab.get() == "files"),
                        Box::new(move || dom::div_t("field-hint item-protection", reason.into())),
                    )
                } else {
                    sk::empty()
                };
                let safety = StoredValue::new((
                    path,
                    summary.overall.clone(),
                    summary.explain_summary.clone(),
                ));

                let covered_ids: Vec<String> = data
                    .get("coverage")
                    .map(|c| arr_field(c, &["covered"]))
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect();
                let availability =
                    StoredValue::new(title_availability(&data, &nodes, raw_files.len()));
                let (stage, action, destination) = title_next_step(&summary, &item);
                let show_status = !item.is_null();
                let nodes_sv = StoredValue::new(nodes);
                let covered_sv = StoredValue::new(covered_ids);
                let item_id_sv = StoredValue::new(item_id);
                let kind_sv = StoredValue::new(kind);
                let bindings_sv = StoredValue::new(raw_transfers);
                let grabs_sv = StoredValue::new(grabs);
                let files_sv = StoredValue::new(raw_files);
                let pending_links = episodes::pending_links(&data);

                let tab_overview = k::show_if(
                    Box::new(move || active_tab.get() == "overview"),
                    Box::new(move || {
                        let ns = nodes_sv.get_value();
                        let cov = covered_sv.get_value();
                        let iid = item_id_sv.get_value();
                        let item_kind = kind_sv.get_value().to_ascii_lowercase();
                        let mut pane_kids = vec![];
                        if show_status {
                            pane_kids.push(
                                ext_ids_sv.with_value(|ids| {
                                    title_info::panel(item_sv, ids, title_lookup)
                                }),
                            );
                            let mut status = vec![dom::strong_t(availability.get_value())];
                            if !stage.is_empty() && (!youtube_series || !destination.is_empty()) {
                                status.push(dom::span_t("field-hint", stage.into()));
                            }
                            if !destination.is_empty() {
                                status.push(dom::btn("btn sm", action, move || {
                                    select_tab(destination)
                                }));
                            }
                            pane_kids.push(dom::el("item-lifecycle", status));
                        }
                        if youtube_series {
                            let status = automation.get_value();
                            if official_channels.with_value(Value::is_array) {
                                pane_kids.push(official_channels_panel(
                                    app,
                                    &iid,
                                    official_channels.get_value(),
                                    Some(&status),
                                ));
                            } else if status.is_object() {
                                pane_kids.push(youtube_activity(&status));
                            }
                        }
                        if !ns.is_empty() {
                            pane_kids.push(files_sv.with_value(|files| {
                                episodes::entries(
                                    app,
                                    &item_sv.get_value(),
                                    &ns,
                                    files,
                                    &cov,
                                    node_mon_busy,
                                    pending_links,
                                )
                            }));
                        } else if show_status && item_kind != "movie" {
                            pane_kids.push(k::div_text(
                                "field-hint",
                                "No entries recorded for this title.".into(),
                            ));
                        }
                        pane_kids.push(episodes::matches_panel(app, &ext_ids_sv.get_value()));
                        if !youtube_series && official_channels.with_value(Value::is_array) {
                            pane_kids.push(official_channels_panel(
                                app,
                                &iid,
                                official_channels.get_value(),
                                None,
                            ));
                        }
                        if !catalog_entry::child_node_kinds_for_item(&item_kind).is_empty() {
                            pane_kids.push(catalog_entry::native_node_add_disclosure(
                                app, iid, item_kind, ns,
                            ));
                        }
                        k::div("stack item-contents", pane_kids)
                    }),
                );

                let tab_transfers = k::show_if(
                    Box::new(move || active_tab.get() == "transfers"),
                    Box::new(move || {
                        let bs = bindings_sv.get_value();
                        let gs = grabs_sv.get_value();
                        let b_body = if bs.is_empty() {
                            k::div_text(
                                "field-hint",
                                "No active or historical transfer bindings.".to_string(),
                            )
                        } else {
                            let rows: Vec<Vec<AnyView>> = bs
                                .iter()
                                .map(|entry| {
                                    let b = parse_transfer_row(entry);
                                    let mut rel_kids = vec![sk::sensitive(b.release_label.clone())];
                                    if !b.info_hash.is_empty() && b.info_hash != b.release_label {
                                        rel_kids.push(k::div_text(
                                            "mono field-hint sensitive-text",
                                            b.info_hash.clone(),
                                        ));
                                    }
                                    let mut bind_kids = vec![k::span(
                                        "badge info",
                                        if b.binding_state.is_empty() {
                                            "bound".to_string()
                                        } else {
                                            b.binding_state.clone()
                                        },
                                    )];
                                    if b.blocklisted {
                                        bind_kids.push(dom::status_badge(
                                            "danger",
                                            if b.blocklist_reason.is_empty() {
                                                "Blocklisted".to_string()
                                            } else {
                                                crate::api::fmt_pre(
                                                    "Blocklisted: ",
                                                    &b.blocklist_reason,
                                                )
                                            },
                                        ));
                                    }
                                    let live_cell = if b.has_live {
                                        k::div(
                                            "stack g-4",
                                            vec![
                                                dom::status_badge("ok", b.live_state.clone()),
                                                k::span(
                                                    "mono field-hint sensitive-text",
                                                    b.live_detail.clone(),
                                                ),
                                            ],
                                        )
                                    } else {
                                        k::div(
                                            "stack g-4",
                                            vec![
                                                dom::status_badge("warn", b.live_state.clone()),
                                                k::span("field-hint", b.live_detail.clone()),
                                            ],
                                        )
                                    };
                                    vec![
                                        k::div("stack g-4", rel_kids),
                                        k::div("flex wrap", bind_kids),
                                        live_cell,
                                        dom::status_badge(
                                            if b.hnr_protected { "danger" } else { "ok" },
                                            if b.hnr_protected { "Locked" } else { "Clear" }
                                                .to_string(),
                                        ),
                                    ]
                                })
                                .collect();
                            k::table(
                                &["Release / Hash", "Binding", "Live Transfer", "HnR"],
                                rows,
                                "",
                            )
                        };
                        let g_body = if gs.is_empty() {
                            k::div_text("field-hint", "No grabs logged.".to_string())
                        } else {
                            let rows: Vec<Vec<AnyView>> = gs
                                .iter()
                                .map(|g| {
                                    vec![
                                        sk::sensitive(
                                            s_field(g, &["release_title", "title"]).to_string(),
                                        ),
                                        sk::sensitive(
                                            s_field(g, &["indexer_name", "indexer_id"]).to_string(),
                                        ),
                                        k::span("mono", i_field(g, &["score"]).to_string()),
                                        k::span(
                                            "mono",
                                            s_field(g, &["grabbed_at", "created_at"]).to_string(),
                                        ),
                                    ]
                                })
                                .collect();
                            k::table(&["Release", "Indexer", "Score", "At"], rows, "")
                        };
                        k::div(
                            "stack",
                            vec![
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text("card-title", "Bound Transfers".to_string()),
                                        b_body,
                                    ],
                                ),
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text("card-title", "Grab History".to_string()),
                                        g_body,
                                    ],
                                ),
                            ],
                        )
                    }),
                );

                let tab_files = k::show_if(
                    Box::new(move || active_tab.get() == "files"),
                    Box::new(move || {
                        let fs = files_sv.get_value();
                        let (path, verdict, technical) = safety.get_value();
                        let reason = verdict.reasons.join(" · ");
                        let safety_info = view!{
                            <div class="stack">
                                <span class="field-hint sensitive-text brk-word">{path}</span>
                                <div class="flex wrap">
                                    {cap_badge(is_loading,verdict.kind,verdict.safe_to_delete_file,"Delete file · ")}
                                    {cap_badge(is_loading,verdict.kind,verdict.safe_to_transcode_in_place,"Transcode · ")}
                                    <span class="badge">{if shared_count==1 {"1 shared file".to_string()} else {format!("{shared_count} shared files")}}</span>
                                </div>
                                <span class="field-hint brk-word sensitive-text">{reason}</span>
                                <details><summary>"Technical details"</summary>
                                    <p class="sensitive-text brk-word">{technical}</p>
                                    <span>{format!("Highest file link count · {max_nlink}")}</span>
                                </details>
                            </div>
                        }.into_any();
                        let f_body = if fs.is_empty() {
                            k::div_text("field-hint", "No files linked on disk yet.".to_string())
                        } else {
                            let rows: Vec<Vec<AnyView>> = fs
                                .iter()
                                .map(|rf| {
                                    let f = parse_file_row(rf);
                                    let mut path_kids =
                                        vec![k::span("mono sensitive-text", f.path.clone())];
                                    path_kids.push(verification::file_badge(rf));
                                    if !f.quality_label.is_empty() {
                                        path_kids
                                            .push(k::span("badge info", f.quality_label.clone()));
                                    }
                                    path_kids.push(k::language_badges(rf));
                                    let mut links = crate::api::fmt_pre("File links · ", &f.nlink);
                                    if f.sibling_count > 0 {
                                        links.push_str(" · ");
                                        links.push_str(&f.sibling_count.to_string());
                                        links.push_str(" mirror(s)");
                                    }
                                    let (ft, fl) = safety_badge_spec(&f.safety, false);
                                    let mut safety_kids =
                                        vec![dom::status_badge(ft, fl.to_string())];
                                    if !f.safety.safe_to_transcode_in_place {
                                        safety_kids.push(k::span(
                                            "field-hint",
                                            "In-place transcode blocked".to_string(),
                                        ));
                                    }
                                    if !f.safety.reasons.is_empty() {
                                        safety_kids.push(k::span(
                                            "field-hint sensitive-text",
                                            f.safety.reasons.join("; "),
                                        ));
                                    }
                                    vec![
                                        k::div("stack g-4", path_kids),
                                        k::span("mono", fmt_bytes(f.size_bytes)),
                                        k::span("mono", links),
                                        k::div("stack g-4", safety_kids),
                                        crate::views::library::play_button(app, rf),
                                    ]
                                })
                                .collect();
                            k::table(
                                &["Path", "Size", "Links", "Safety", "Actions"],
                                rows,
                                "file-inventory",
                            )
                        };
                        k::div(
                            "stack",
                            vec![
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text("card-title", "Library files".to_string()),
                                        safety_info,
                                        f_body,
                                    ],
                                ),
                                k::div(
                                    "card",
                                    vec![
                                        k::card_head(
                                            "Organizer Rename Preview".to_string(),
                                            k::btn_dis(
                                                "btn xs",
                                                "Refresh Preview",
                                                Box::new(move || rename_busy.get()),
                                                "",
                                                Box::new(fetch_rename),
                                            ),
                                        ),
                                        k::dyn_v(Box::new(move || {
                                            if rename_busy.get() {
                                                return k::div_text(
                                                    "field-hint",
                                                    "Loading rename preview…".into(),
                                                );
                                            }
                                            let err = rename_err.get();
                                            if !err.is_empty() {
                                                return div_role(
                                                    "banner danger",
                                                    "alert",
                                                    vec![sk::sensitive(err)],
                                                );
                                            }
                                            sk::structured(
                                                rename_out.get(),
                                                "Rename preview loads automatically when opening Files.",
                                                true,
                                            )
                                        })),
                                    ],
                                ),
                            ],
                        )
                    }),
                );

                let tab_artwork = k::show_if(
                    Box::new(move || active_tab.get() == "artwork"),
                    Box::new(move || {
                        let (poster, fanart) = source_art.get_value();
                        artwork::render(app, id_for_art.get_value(), art_kind, poster, fanart)
                    }),
                );

                let tab_edit = k::show_if(
                    Box::new(move || active_tab.get() == "edit"),
                    Box::new(move || {
                        let kind = kind_sv.get_value();
                        let tags = if matches!(kind.as_str(), "tv" | "movie") {
                            let data = tag_data.get_untracked();
                            crate::components::show_tags::editor(
                                app,
                                id_for_save.get_value(),
                                kind == "movie",
                                data.get("tags"),
                                tag_data,
                            )
                        } else {
                            sk::empty()
                        };
                        let bucket_sel = dom::el(
                            "field",
                            vec![
                                dom::div_t("field-label", "Library Bucket".to_string()),
                                dom::select_ex(
                                    "",
                                    "input-sm",
                                    "Library Bucket",
                                    Box::new(move || bucket_edit.get()),
                                    Box::new(move |v| bucket_edit.set(v)),
                                    Box::new(move || {
                                        let mut opts =
                                            vec![(String::new(), "No Bucket".to_string())];
                                        for b in app.buckets.get() {
                                            let bid = s_field(&b, &["id"]).to_string();
                                            let bname = s_field(&b, &["name"]).to_string();
                                            if !bid.is_empty() {
                                                opts.push((bid, bname));
                                            }
                                        }
                                        opts
                                    }),
                                ),
                            ],
                        );
                        k::div(
                            "card",
                            vec![
                                k::div_text(
                                    "card-title",
                                    "Edit Monitoring, Quality & Bucket".to_string(),
                                ),
                                k::check(
                                    "Monitored for automated acquisition & upgrades",
                                    mon_edit,
                                ),
                                dom::el(
                                    "field",
                                    vec![
                                        dom::label_for(
                                            "detail-quality-profile",
                                            "Quality Profile".to_string(),
                                        ),
                                        dom::select_ex(
                                            "detail-quality-profile",
                                            "input-sm",
                                            "Quality Profile",
                                            Box::new(move || prof_edit.get()),
                                            Box::new(move |v| prof_edit.set(v)),
                                            Box::new(move || {
                                                let cur = prof_edit.get();
                                                let mut opts: Vec<(String, String)> = Vec::new();
                                                for p in quality_profiles.get() {
                                                    let name = s_field(&p, &["name"]);
                                                    let id = s_field(&p, &["id"]);
                                                    let val =
                                                        if !name.is_empty() { name } else { id };
                                                    if !val.is_empty()
                                                        && !opts.iter().any(|(v, _)| v == val)
                                                    {
                                                        opts.push((
                                                            val.to_string(),
                                                            val.to_string(),
                                                        ));
                                                    }
                                                }
                                                if !cur.is_empty()
                                                    && !opts.iter().any(|(v, _)| v == &cur)
                                                {
                                                    opts.insert(0, (cur.clone(), cur));
                                                }
                                                opts
                                            }),
                                        ),
                                        k::dyn_v(Box::new(move || {
                                            let err = qp_err.get();
                                            if err.is_empty() {
                                                sk::empty()
                                            } else {
                                                k::div_text(
                                                    "field-hint fg-warn",
                                                    crate::api::fmt_pre(
                                                        "Profile list unavailable: ",
                                                        &err,
                                                    ),
                                                )
                                            }
                                        })),
                                    ],
                                ),
                                bucket_sel,
                                k::div(
                                    "flex",
                                    vec![k::btn_dis(
                                        "btn primary",
                                        "Save Changes",
                                        Box::new(move || edit_busy.get()),
                                        "",
                                        Box::new(move || {
                                            if edit_busy.get_untracked() {
                                                return;
                                            }
                                            let id_s = id_for_save.get_value();
                                            let mon = mon_edit.get_untracked();
                                            let qp = prof_edit.get_untracked();
                                            let b_raw = bucket_edit.get_untracked();
                                            let b_val = if b_raw.trim().is_empty() {
                                                Value::Null
                                            } else {
                                                json!(b_raw)
                                            };
                                            spawn_req_cb(
                                                app,
                                                "PATCH",
                                                crate::api::fmt_pre(
                                                    "/api/v1/library/",
                                                    &(url_encode(&id_s)),
                                                ),
                                                Some(json!({
                                                    "monitored": mon,
                                                    "quality_profile": qp,
                                                    "bucket_id": b_val
                                                })),
                                                Some(edit_busy),
                                                "Update failed",
                                                Box::new(move |_| {
                                                    app.toast("ok", "Item updated");
                                                    app.refresh_buckets();
                                                    app.trigger_refresh();
                                                }),
                                            );
                                        }),
                                    )],
                                ),
                                tags,
                            ],
                        )
                    }),
                );

                let tab_subs = k::show_if(
                    Box::new(move || {
                        active_tab.get() == "subtitles" && app.is_module_compiled("media-subtitles")
                    }),
                    Box::new(move || {
                        render_subtitles_drawer_tab(
                            app,
                            id_for_art.get_value(),
                            kind_sv.with_value(|kind| {
                                matches!(kind.as_str(), "tv" | "series" | "show" | "shows")
                            }),
                        )
                    }),
                );

                let body = k::div(
                    "drawer-body",
                    vec![
                        protected,
                        tab_overview,
                        tab_transfers,
                        tab_files,
                        tab_artwork,
                        tab_edit,
                        tab_subs,
                    ],
                );

                drawer_shell(
                    Box::new(move || app.detail_target.set(None)),
                    vec![head, subnav, body],
                )
            }))
        }),
    )
}

pub(crate) mod ui_kit {
    use super::*;

    pub fn language_badges(file: &Value) -> AnyView {
        let flags = arr_field(file, &["language_flags"]);
        if flags.is_empty() {
            return sk::empty();
        }
        let mut badges = Vec::with_capacity(flags.len());
        for f in flags {
            let mut label = sk::language_symbol(s_field(f, &["code"]), "");
            for (key, suffix) in [
                ("audio", " · Audio"),
                ("embedded", " · Embedded"),
                ("sidecar", " · Sidecar"),
                (
                    "forced",
                    if b_field(f, &["full"]) {
                        " · Full + forced"
                    } else {
                        " · Forced"
                    },
                ),
                ("hearing_impaired", " · SDH"),
                ("wanted", " · Wanted"),
                ("upgrade", " · Upgrade"),
            ] {
                if b_field(f, &[key]) {
                    label.push_str(suffix);
                }
            }
            let class = if b_field(f, &["wanted"]) || b_field(f, &["upgrade"]) {
                "badge warn"
            } else if b_field(f, &["full"]) {
                "badge ok"
            } else {
                "badge info"
            };
            badges.push(sk::span_t_title(
                class,
                s_field(f, &["name", "code"]).into(),
                label,
            ));
        }
        div("flex wrap g-4", badges)
    }

    #[inline(never)]
    pub fn effect(mut f: Box<dyn FnMut()>) {
        Effect::new(move |_| f());
    }

    #[inline(never)]
    pub fn modal_shell(
        backdrop_cls: &'static str,
        card_cls: &'static str,
        aria_label: String,
        on_backdrop: Box<dyn Fn()>,
        head: Vec<AnyView>,
        body: Vec<AnyView>,
        foot: Option<Vec<AnyView>>,
    ) -> AnyView {
        let aria_opt = (!aria_label.is_empty()).then_some(aria_label);
        let foot_v = foot.map(|f| div("modal-foot", f));
        view! {
            <div class=backdrop_cls on:click=move |_| on_backdrop()>
                <div
                    class=card_cls
                    role="dialog"
                    aria-modal="true"
                    aria-label=aria_opt
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-head">{head}</div>
                    <div class="modal-body">{body}</div>
                    {foot_v}
                </div>
            </div>
        }
        .into_any()
    }

    pub fn dyn_v(f: Box<dyn Fn() -> AnyView + Send + Sync>) -> AnyView {
        dom::dyn_v_boxed(f)
    }

    pub fn show_if(
        when: Box<dyn Fn() -> bool + Send + Sync>,
        body: Box<dyn Fn() -> AnyView + Send + Sync>,
    ) -> AnyView {
        dom::show_if_boxed(when, body)
    }

    pub fn div(cls: &'static str, children: Vec<AnyView>) -> AnyView {
        dom::el(cls, children)
    }

    pub fn div_text(cls: &'static str, text: String) -> AnyView {
        dom::div_t(cls, text)
    }

    pub fn span(cls: &'static str, text: String) -> AnyView {
        dom::span_t(cls, text)
    }

    pub fn strong(text: String) -> AnyView {
        dom::strong_t(text)
    }

    pub fn card_head(title: String, right: AnyView) -> AnyView {
        div("card-head", vec![div_text("card-title", title), right])
    }

    pub fn btn(cls: &'static str, label: &'static str, cb: Box<dyn Fn()>) -> AnyView {
        dom::btn_boxed(cls, label.to_string(), false, cb)
    }

    pub fn btn_dis(
        cls: &'static str,
        label: &'static str,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        title: &'static str,
        cb: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_dis_fn(cls, label, disabled, title, cb)
    }

    pub fn input(
        label: &'static str,
        ty: &'static str,
        ph: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        dom::field_input_ty(label, ty, ph, sig)
    }

    pub fn check(label: &'static str, sig: RwSignal<bool>) -> AnyView {
        dom::checkbox_row("check-row", label, sig)
    }

    pub fn select(
        label: &'static str,
        sig: RwSignal<String>,
        opts: &'static [(&'static str, &'static str)],
    ) -> AnyView {
        dom::field_select(label, sig, opts)
    }

    pub fn select_dyn(sig: RwSignal<String>, opts: Vec<(String, String)>) -> AnyView {
        dom::select_sig("f-160", opts, sig)
    }

    pub fn table(
        headers: &'static [&'static str],
        rows: Vec<Vec<AnyView>>,
        extra_cls: &'static str,
    ) -> AnyView {
        table_cls(headers, rows, extra_cls, "")
    }

    pub fn table_cls(
        headers: &'static [&'static str],
        rows: Vec<Vec<AnyView>>,
        extra_cls: &'static str,
        wrap_cls: &'static str,
    ) -> AnyView {
        let cls = if extra_cls.is_empty() {
            wrap_cls
        } else {
            extra_cls
        };
        dom::table_cells(headers, rows, cls)
    }

    pub fn render_sub_candidates(
        app: AppState,
        heading: String,
        item_id: String,
        sr: &Value,
        tick: RwSignal<u64>,
        on_clear: Box<dyn Fn()>,
    ) -> AnyView {
        let fid = s_field(sr, &["media_file_id"]).to_string();
        let cands = arr_field(sr, &["candidates"]).to_vec();
        let mut issues: Vec<String> = arr_field(sr, &["errors"])
            .iter()
            .filter_map(|entry| {
                if let Some(pair) = entry.as_array() {
                    return Some(format!(
                        "{} — {}",
                        pair.first()?.as_str()?,
                        pair.get(1)?.as_str()?
                    ));
                }
                entry
                    .as_str()
                    .or_else(|| entry.get("error").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .collect();
        issues.sort();
        issues.dedup();
        let wait = s_field(sr, &["waiting_until"]);
        if !wait.is_empty() {
            issues.push(format!("A provider is paused until {wait}."));
        }
        let errs = issues.join(" · ");
        let body = if cands.is_empty() {
            let hint = if sr["searches"].as_i64() == Some(0) {
                "No provider was available. Check the language profile and subtitle providers."
            } else {
                "No matching subtitles for this video. Try another source below."
            };
            div_text("field-hint", hint.to_string())
        } else {
            let rows: Vec<Vec<AnyView>> = cands
                .into_iter()
                .take(30)
                .map(|entry| {
                    let cand = entry.get("candidate").unwrap_or(&entry);
                    let score = entry
                        .get("breakdown")
                        .map(|b| i_field(b, &["score_pct"]))
                        .unwrap_or_else(|| i_field(cand, &["score"]));
                    let prov = s_field(cand, &["provider"]).to_string();
                    let lang = s_field(cand, &["language"]).to_string();
                    let rel = s_field(cand, &["release_name"]).to_string();
                    let forced = b_field(cand, &["forced"]);
                    let hi = b_field(cand, &["hearing_impaired"]);
                    let bl = b_field(&entry, &["blacklisted"]);
                    let flags = crate::api::sbuf!(
                        lang,
                        if forced { " [F]" } else { "" },
                        if hi { " [HI]" } else { "" }
                    );
                    let mut payload = json!({
                        "catalog_item_id": item_id,
                        "media_file_id": fid,
                        "candidate": cand.clone(),
                    });
                    if let Some(obj) = payload.as_object_mut() {
                        if let Some(s) = sr.get("season").filter(|v| !v.is_null()) {
                            obj.insert("season".into(), s.clone());
                        }
                        if let Some(ep) = sr.get("episode").filter(|v| !v.is_null()) {
                            obj.insert("episode".into(), ep.clone());
                        }
                    }
                    let fid_req = fid.clone();
                    let dis = bl || fid_req.is_empty();
                    let dl_btn = btn_dis(
                        "btn xs primary",
                        if bl { "Blacklisted" } else { "Download" },
                        Box::new(move || dis),
                        "",
                        Box::new(move || {
                            spawn_mutation(
                                app,
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/subtitles/files/",
                                    &(url_encode(&fid_req)),
                                    "/download",
                                ),
                                Some(payload.clone()),
                                "Subtitle download queued",
                                Some(tick),
                            );
                        }),
                    );
                    vec![
                        span("mono", crate::api::fmt_suf(&(score), "%")),
                        span("badge", flags),
                        span("sensitive-text", prov),
                        span("trunc sensitive-text", rel),
                        dl_btn,
                    ]
                })
                .collect();
            table(
                &["Score", "Lang", "Provider", "Release", "Action"],
                rows,
                "scroll-sm",
            )
        };
        let mut children = vec![card_head(heading, btn("btn xs", "Clear", on_clear))];
        if !errs.is_empty() {
            children.push(div_text("field-hint", errs));
        }
        children.push(body);
        div("card", children)
    }
}

fn render_subtitles_drawer_tab(app: AppState, item_id: String, series: bool) -> AnyView {
    let id_sv = StoredValue::new(item_id);
    let data = dom::sig_null();
    let track_epoch = RwSignal::new(0u64);
    let load_failed = dom::sig_bool(false);
    let profiles = dom::sig_vals();
    let sel_prof = dom::sig_str("");
    let search_res = dom::sig_null();
    let searching = dom::sig_bool(false);
    let assign_busy = dom::sig_bool(false);
    let up_file_id = dom::sig_str("");
    let video_filter = dom::sig_str("");
    let languages = dom::sig_vals();
    let up_lang = dom::sig_str("en");
    let up_forced = dom::sig_bool(false);
    let up_hi = dom::sig_bool(false);
    let local_tick = RwSignal::new(0u64);

    k::effect(Box::new(move || {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let id = id_sv.get_value();
        let epoch = track_epoch.get_untracked().wrapping_add(1);
        track_epoch.set(epoch);
        load_failed.set(false);
        if !app.is_module_running("media-subtitles") {
            data.set(Value::Null);
            profiles.set(Vec::new());
            return;
        }
        spawn_req_res(
            "GET",
            crate::api::fmt_wrap("/api/v1/subtitles/items/", &(url_encode(&id)), "/tracks"),
            None,
            Box::new(move |result| {
                if track_epoch.try_get_untracked() != Some(epoch) {
                    return;
                }
                let Ok(v) = result else {
                    load_failed.set(true);
                    return;
                };
                let _ = sel_prof.try_set(if b_field(&v, &["disabled"]) {
                    "__disabled__".to_string()
                } else {
                    s_field(&v, &["profile_id"]).to_string()
                });
                let files = arr_field(&v, &["files"]);
                let Some(previous) = up_file_id.try_get_untracked() else {
                    return;
                };
                if !files
                    .iter()
                    .any(|f| s_field(f, &["media_file_id"]) == previous)
                {
                    let next = if files.len() == 1 {
                        s_field(&files[0], &["media_file_id"])
                    } else {
                        ""
                    };
                    let _ = up_file_id.try_set(next.to_owned());
                    let _ = search_res.try_set(Value::Null);
                }
                let _ = data.try_set(v);
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/subtitles/profiles".to_string(),
            None,
            Box::new(move |res| {
                if let Ok(v) = res {
                    let _ = languages.try_set(arr_field(&v, &["language_catalog"]).to_vec());
                    let _ = profiles.try_set(arr_field(&v, &["profiles", "items"]).to_vec());
                }
            }),
        );
    }));

    let run_search = move || {
        let fid = up_file_id.get_untracked();
        if fid.is_empty() || searching.get_untracked() {
            return;
        }
        search_res.set(Value::Null);
        spawn_req_cb(
            app,
            "POST",
            crate::api::fmt_wrap(
                "/api/v1/subtitles/items/",
                &(url_encode(&id_sv.get_value())),
                "/search",
            ),
            Some(json!({"file_id":fid})),
            Some(searching),
            "Subtitle search failed",
            Box::new(move |v| {
                if up_file_id.try_get_untracked().as_deref()
                    == Some(s_field(&v, &["media_file_id"]))
                {
                    let _ = search_res.try_set(v);
                }
            }),
        );
    };
    let file_selector = dom::select_ex(
        "subtitle-video",
        "sub-video sensitive-text",
        "Video for subtitles",
        Box::new(move || up_file_id.get()),
        Box::new(move |fid| {
            search_res.set(Value::Null);
            up_file_id.set(fid);
        }),
        Box::new(move || {
            data.with(|d| {
                if d.is_null() {
                    return vec![(
                        String::new(),
                        if load_failed.get() {
                            "Video list unavailable"
                        } else {
                            "Loading videos…"
                        }
                        .into(),
                    )];
                }
                let files = arr_field(d, &["files"]);
                let search = video_filter.get().trim().to_lowercase();
                let selected = up_file_id.get();
                let mut opts = vec![(
                    String::new(),
                    format!("Choose a video · {} files", files.len()),
                )];
                opts.extend(
                    files
                        .iter()
                        .filter(|f| {
                            search.is_empty()
                                || s_field(f, &["media_file_id"]) == selected
                                || s_field(f, &["path"]).to_lowercase().contains(&search)
                        })
                        .map(|f| {
                            let name = s_field(f, &["path"]).rsplit('/').next().unwrap_or_default();
                            (s_field(f, &["media_file_id"]).to_owned(), name.to_owned())
                        }),
                );
                if !search.is_empty() {
                    opts[0].1 = if opts.len() == 1 {
                        "No matching videos".into()
                    } else {
                        "Choose a video".into()
                    };
                }
                opts
            })
        }),
    );
    let prof_card = k::div(
        "card",
        vec![
            k::card_head(
                "Subtitles for one video".to_string(),
                k::btn_dis(
                    "btn sm primary",
                    "Search providers",
                    Box::new(move || {
                        searching.get()
                            || up_file_id.get().is_empty()
                            || !app.is_module_running("media-subtitles")
                    }),
                    "Look for the selected video in your configured subtitle languages",
                    Box::new(run_search),
                ),
            ),
            k::show_if(
                Box::new(move || data.with(|v| arr_field(v, &["files"]).len() > 12)),
                Box::new(move || {
                    k::input(
                        "Find an episode",
                        "search",
                        "Title, season or episode number",
                        video_filter,
                    )
                }),
            ),
            file_selector,
            k::show_if(
                Box::new(move || load_failed.get()),
                Box::new(move || {
                    k::btn(
                        "btn sm",
                        "Retry loading subtitles",
                        Box::new(move || local_tick.update(|tick| *tick += 1)),
                    )
                }),
            ),
            k::div_text(
                "field-hint",
                "Search uses the saved language profile for this title.".into(),
            ),
            k::div(
                "flex wrap",
                vec![
                    k::dyn_v(Box::new(move || {
                        let mut opts = vec![
                            (String::new(), "Inherit Default Profile".to_string()),
                            (
                                "__disabled__".to_string(),
                                "Disabled for this Item".to_string(),
                            ),
                        ];
                        for p in profiles.get() {
                            opts.push((
                                s_field(&p, &["id"]).to_string(),
                                s_field(&p, &["name"]).to_string(),
                            ));
                        }
                        k::select_dyn(sel_prof, opts)
                    })),
                    k::btn_dis(
                        "btn sm",
                        "Assign Profile",
                        Box::new(move || {
                            assign_busy.get() || !app.is_module_running("media-subtitles")
                        }),
                        "",
                        Box::new(move || {
                            if assign_busy.get_untracked() {
                                return;
                            }
                            let id = id_sv.get_value();
                            let chosen = sel_prof.get_untracked();
                            let body = match chosen.as_str() {
                                "__disabled__" => {
                                    json!({ "profile_id": Value::Null, "disabled": true })
                                }
                                "" => json!({ "profile_id": Value::Null, "disabled": false }),
                                pid => json!({ "profile_id": pid, "disabled": false }),
                            };
                            spawn_req_cb(
                                app,
                                "PUT",
                                crate::api::fmt_wrap(
                                    "/api/v1/subtitles/items/",
                                    &(url_encode(&id)),
                                    "/profile",
                                ),
                                Some(body),
                                Some(assign_busy),
                                "Subtitle profile update failed",
                                Box::new(move |_| {
                                    app.toast("ok", "Subtitle profile updated");
                                    let _ = local_tick.try_update(|n| *n += 1);
                                }),
                            );
                        }),
                    ),
                ],
            ),
        ],
    );

    k::div(
        "stack",
        vec![
            k::show_if(
                Box::new(move || !app.is_module_running("media-subtitles")),
                Box::new(|| {
                    k::div(
                        "banner warn",
                        vec![k::span(
                            "",
                            "Subtitles module is disabled. Enable media-subtitles in Manage → Setup & Modules.".to_string(),
                        )],
                    )
                }),
            ),
            if series {
                captions::whole_show(app, id_sv, data, languages, local_tick)
            } else {
                sk::empty()
            },
            prof_card,
            k::dyn_v(Box::new(move || {
                if searching.get() {
                    return k::div_text("field-hint", "Searching subtitle providers…".into());
                }
                let sr = search_res.get();
                if sr.is_null() {
                    return sk::empty();
                }
                let heading = crate::api::fmt_wrap(
                    "Search Candidates (",
                    &(arr_field(&sr, &["candidates"]).len()),
                    ")",
                );
                k::render_sub_candidates(
                    app,
                    heading,
                    id_sv.get_value(),
                    &sr,
                    local_tick,
                    Box::new(move || search_res.set(Value::Null)),
                )
            })),
            k::dyn_v(Box::new(move || {
                let d = data.get();
                if d.is_null() {
                    return sk::empty();
                }
                let files = arr_field(&d, &["files"]).to_vec();
                if files.is_empty() {
                    return k::div(
                        "card",
                        vec![k::div_text(
                            "field-hint",
                            "No media files recorded for subtitle management.".to_string(),
                        )],
                    );
                }
                let selected = up_file_id.get();
                if selected.is_empty() {
                    return sk::empty();
                }
                let mut cards: Vec<AnyView> = files
                    .iter()
                    .filter(|f|s_field(f,&["media_file_id"])==selected)
                    .map(|f| {
                        let fpath = s_field(f, &["path"]).to_string();
                        let tracks = arr_field(f, &["tracks", "sidecar_tracks"]).to_vec();
                        let embedded = if f.get("embedded_known").and_then(Value::as_bool) == Some(false) {
                            "Built-in tracks not checked".to_owned()
                        } else {
                            format!("{} built in", arr_field(f, &["embedded_tracks"]).len())
                        };
                        let missing: String = arr_field(f, &["missing_slots"])
                            .iter()
                            .map(|ms| {
                                let ml = captions::language_name(languages,s_field(ms,&["lang","language"]));
                                if b_field(ms, &["is_upgrade"]) {
                                    format!("Upgrade {ml}")
                                } else {
                                    format!("Missing {ml}")
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let separate = f.get("sidecars").and_then(Value::as_array).map_or(tracks.len(), Vec::len);
                        let summary = crate::api::sbuf!(embedded, " · ", separate, " separate", if missing.is_empty() {
                                String::new()
                            } else {
                                crate::api::fmt_pre(" · ", &(missing))
                            });
                        let tracks_view = if tracks.is_empty() {
                            if separate > 0 {
                                k::div_text("field-hint", "These subtitle files are managed outside Monarr.".to_string())
                            } else {
                                sk::empty()
                            }
                        } else {
                            let rows: Vec<Vec<AnyView>> = tracks
                                .into_iter()
                                .map(|t| {
                                    let tid = s_field(&t, &["id"]).to_string();
                                    let tpath = s_field(&t, &["path"]).to_string();
                                    let lang = s_field(&t, &["language"]).to_string();
                                    let prov = match s_field(&t,&["provider"]) {
                                    "manual_upload"=>"Uploaded","youtube_creator"=>"YouTube creator",
                                    "youtube_auto"=>"YouTube automatic","whisper"=>"Whisper",name=>name
                                }.to_string();
                                    let score = i_field(&t, &["score"]);
                                    let synced = b_field(&t, &["synced"]);
                                    let off_ms = i_field(&t, &["sync_offset_ms"]);
                                    let sync_lbl = if synced {
                                        if off_ms != 0 {
                                            crate::api::fmt_wrap("Synced (", &(off_ms), "ms)")
                                        } else {
                                            "Synced".to_string()
                                        }
                                    } else {
                                        "Unsynced".to_string()
                                    };
                                    let tid_sy = tid.clone();
                                    let tid_bl = tid.clone();
                                    let tid_dl = tid;
                                    let sub_del = crate::api::sbuf!(
                                        lang,
                                        " · ",
                                        if prov.is_empty() { "sidecar" } else { &prov }
                                    );
                                    let sub_bl = sub_del.clone();
                                    let vp = fpath.clone();
                                    let sp = tpath;
                                    let sync_busy = dom::sig_bool(false);
                                    let acts = k::div(
                                        "flex",
                                        vec![
                                            k::btn_dis(
                                                "btn xs",
                                                "Sync",
                                                Box::new(move || sync_busy.get()),
                                                "",
                                                Box::new(move || {
                                                    if sync_busy.get_untracked() {
                                                        return;
                                                    }
                                                    let body = json!({ "video_path": vp, "sidecar_path": sp });
                                                    spawn_req_cb(
                                                        app,
                                                        "POST",
                                                        crate::api::fmt_wrap("/api/v1/subtitles/tracks/", &(url_encode(&tid_sy)), "/sync"),
                                                        Some(body),
                                                        Some(sync_busy),
                                                        "Subtitle sync failed",
                                                        Box::new(move |v| {
                                                            if b_field(&v, &["synced"]) {
                                                                let off = i_field(&v, &["offset_ms", "sync_offset_ms"]);
                                                                let msg = if off != 0 { crate::api::fmt_wrap("Subtitle synced (", &(off), " ms)") } else { "Subtitle synced".to_string() };
                                                                app.toast("ok", msg);
                                                            } else {
                                                                let err = s_field(&v, &["error", "message"]);
                                                                app.toast("danger", if err.is_empty() { "Subtitle sync failed" } else { err });
                                                            }
                                                            let _ = local_tick.try_update(|n| *n += 1);
                                                        }),
                                                    );
                                                }),
                                            ),
                                            k::btn("btn xs warning", "Blacklist", Box::new(move || {
                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                    title: "Blacklist Subtitle Track?".to_string(),
                                                    subtitle: sub_bl.clone(),
                                                    blast_summary: "Prevents Monarr from automatically re-downloading this subtitle track in future searches.".to_string(),
                                                    confirm_label: "Blacklist Track".to_string(),
                                                    ack_label: Some("I want to blacklist this subtitle track.".to_string()),
                                                    endpoint: crate::api::fmt_wrap("/api/v1/subtitles/tracks/", &(url_encode(&tid_bl)), "/blacklist"),
                                                    method: "POST".to_string(),
                                                    payload: json!({ "reason": "blacklisted via UI" }),
                                                    on_done_msg: "Subtitle blacklisted".to_string(),
                                                }));
                                            })),
                                            k::btn("btn xs danger", "Delete", Box::new(move || {
                                                app.confirm_delete(
                                                    "Delete Subtitle Track?",
                                                    sub_del.clone(),
                                                    "Permanently deletes this subtitle track and its managed sidecar file from disk.".to_string(),
                                                    "Delete Track",
                                                    crate::api::fmt_pre("/api/v1/subtitles/tracks/", &(url_encode(&tid_dl))),
                                                    "Subtitle track deleted",
                                                );
                                            })),
                                        ],
                                    );
                                    vec![
                                        k::span("badge", lang),
                                        k::span("", if prov.is_empty() { "sidecar".to_string() } else { prov }),
                                        k::span("mono", if score > 0 { crate::api::fmt_suf(&(score), "%") } else { "—".to_string() }),
                                        k::span(if synced { "badge ok" } else { "badge info" }, sync_lbl),
                                        acts,
                                    ]
                                })
                                .collect();
                            k::table(&["Lang", "Provider", "Score", "Sync", "Actions"], rows, "")
                        };
                        let name=fpath.rsplit('/').next().unwrap_or(&fpath).to_owned();
                        k::div("card sub-file", vec![
                            k::div_text("card-title sensitive-text",name),verification::file_badge(f),
                            k::div_text("field-hint",summary), k::language_badges(f), tracks_view,
                            captions::job_status(app,&f["caption_job"],local_tick)
                        ])
                    })
                    .collect();
                cards.push(captions::actions(
                    app, id_sv, up_file_id, data, languages, local_tick,
                ));

                let picked_file: std::rc::Rc<
                    std::cell::RefCell<Option<(web_sys::HtmlInputElement, web_sys::File)>>,
                > = std::rc::Rc::new(std::cell::RefCell::new(None));
                let picked_btn = picked_file.clone();
                let upload_busy = dom::sig_bool(false);
                let upload_btn = k::btn_dis(
                    "btn sm primary",
                    "Upload Subtitle",
                    Box::new(move || {
                        upload_busy.get() || !app.is_module_running("media-subtitles")
                    }),
                    "",
                    Box::new(move || {
                        if upload_busy.get_untracked() {
                            return;
                        }
                        let fid = up_file_id.get_untracked();
                        if fid.is_empty() {
                            app.toast("warn", "Select a target media file");
                            return;
                        }
                        let Some((inp, file)) = picked_btn.borrow().clone() else {
                            app.toast("warn", "Select a subtitle file first");
                            return;
                        };
                        let Ok(form) = web_sys::FormData::new() else {
                            app.toast("danger", "Failed to build FormData");
                            return;
                        };
                        let lang = up_lang.get_untracked();
                        let lang = if lang.trim().is_empty() {
                            "en"
                        } else {
                            lang.trim()
                        };
                        let _ = form.append_with_blob_and_filename("file", &file, &file.name());
                        let _ = form.append_with_str("lang", lang);
                        let _ = form.append_with_str(
                            "forced",
                            if up_forced.get_untracked() {
                                "true"
                            } else {
                                "false"
                            },
                        );
                        let _ = form.append_with_str(
                            "hi",
                            if up_hi.get_untracked() {
                                "true"
                            } else {
                                "false"
                            },
                        );
                        upload_busy.set(true);
                        let picked_done = picked_btn.clone();
                        spawn_local(async move {
                            let res = api_post_form(
                                &crate::api::fmt_wrap(
                                    "/api/v1/subtitles/files/",
                                    &(url_encode(&fid)),
                                    "/upload",
                                ),
                                &form,
                            )
                            .await;
                            let _ = upload_busy.try_set(false);
                            match res {
                                Ok(_) => {
                                    inp.set_value("");
                                    picked_done.borrow_mut().take();
                                    app.toast("ok", "Subtitle uploaded");
                                    let _ = local_tick.try_update(|n| *n += 1);
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }),
                );

                cards.push(k::div(
                    "card",
                    vec![
                        k::div_text("card-title", "Upload subtitles for this video".to_string()),
                        k::div(
                            "flex wrap",
                            vec![
                                captions::language_picker(languages, up_lang, false),
                                k::check("Forced", up_forced),
                                k::check("Hearing impaired", up_hi),
                            ],
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                dom::file_input(
                                    ".srt,.ass,.ssa,.vtt,.sub",
                                    Box::new(move || !app.is_module_running("media-subtitles")),
                                    Box::new(move |inp, file| {
                                        picked_file.borrow_mut().replace((inp, file));
                                    }),
                                ),
                                upload_btn,
                            ],
                        ),
                    ],
                ));
                k::div("stack", cards)
            })),
        ],
    )
}

fn youtube_default(item: &Value) -> bool {
    crate::views::library::item_is_youtube(item)
        || matches!(s_field(item, &["kind"]), "channel_feed" | "channel-feed")
}

fn episode_search_target(item: &Value, node: &Value, nodes: &[Value]) -> ISearchTarget {
    let show = s_field(item, &["title"]);
    let year = i_field(item, &["year"]);
    let series = if year > 0 {
        format!("{show} ({year})")
    } else {
        show.to_owned()
    };
    let group = s_field(node, &["node_kind", "kind"]);
    let mut specials = nodes.iter().filter(|ep| {
        s_field(ep, &["node_kind", "kind"]) == "episode" && ep["index_number"].as_i64() == Some(0)
    });
    let selected =
        if group == "special" || (group == "season" && node["index_number"].as_i64() == Some(0)) {
            match (specials.next(), specials.next()) {
                (Some(only), None) => only,
                _ => node,
            }
        } else {
            node
        };
    let number = format_node_label(s_field(item, &["kind"]), selected);
    let label = s_field(selected, &["title"]);
    let title = match s_field(selected, &["node_kind", "kind"]) {
        "season" | "special" => format!("{series} › {number} · Season pack"),
        _ if label.is_empty() => format!("{series} › {number}"),
        _ => format!("{series} › {number} · {label}"),
    };
    ISearchTarget {
        title,
        prefer_youtube: youtube_default(item),
        youtube_target: YouTubeTarget::for_item(
            s_field(item, &["kind"]),
            s_field(selected, &["node_kind", "kind"]) == "episode",
        ),
        special_episode: s_field(selected, &["node_kind", "kind"]) == "episode"
            && selected["index_number"].as_i64() == Some(0),
        item_id: s_field(item, &["id", "catalog_item_id"]).to_owned(),
        node_id: Some(s_field(selected, &["id", "node_id"]).to_owned()),
        query: String::new(),
    }
}

fn isearch_payload(query: &str, node_id: Option<String>, include_youtube: bool) -> Value {
    json!({
        "query": query,
        "node_id": node_id,
        "source": (if include_youtube {"youtube"} else {"releases"}),
        "include_youtube": include_youtube
    })
}

// A series or season search is for browsing. A single video must never be
// assigned to the entire season, or silently queued as a detached feed item.
fn youtube_grab_request(
    target: YouTubeTarget,
    item_id: &str,
    node_id: Option<&str>,
    video: &Value,
) -> Option<(&'static str, Value)> {
    let vid = s_field(video, &["video_id"]);
    let url = match s_field(video, &["url"]) {
        "" if vid.is_empty() => return None,
        "" => crate::api::fmt_pre("https://www.youtube.com/watch?v=", vid),
        url => url.to_owned(),
    };
    match target {
        YouTubeTarget::Episode => {
            let episode = node_id.filter(|id| !id.trim().is_empty())?;
            Some((
                "/api/v1/youtube/grab-wanted",
                json!({"catalog_item_id":item_id, "node_id":episode, "video_url":url}),
            ))
        }
        YouTubeTarget::Series => None,
        YouTubeTarget::Video => Some((
            "/api/v1/youtube/grab",
            json!({"catalog_item_id":item_id, "video_id":vid, "url":url, "title":s_field(video, &["title"])}),
        )),
    }
}

fn valid_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn youtube_activity(status: &Value) -> AnyView {
    let (tone, label) = match s_field(status, &["state"]) {
        "matching" => ("info", "Checking local files"),
        "needs_channel" => ("warn", "Channel required"),
        "paused" => ("warn", "Paused"),
        "ready" => ("ok", "Ready"),
        "searching" => ("info", "Searching"),
        "downloading" => ("accent", "Downloading"),
        "waiting" => ("info", "Waiting"),
        "error" => ("danger", "Download issue"),
        "current" => ("ok", "Up to date"),
        _ => ("info", "Status unavailable"),
    };
    let mut rows = vec![k::div(
        "flex wrap",
        vec![
            dom::strong_t("Automatic YouTube downloads".into()),
            dom::status_badge(tone, label.into()),
        ],
    )];
    let message = s_field(status, &["message"]);
    if !message.is_empty() {
        rows.push(dom::div_t("field-hint sensitive-text", message.into()));
    }
    let unmatched = i_field(status, &["unmatched_files"]);
    if unmatched > 0 {
        rows.push(dom::div_t(
            "field-hint",
            if unmatched == 1 {
                "1 local video has no episode match.".into()
            } else {
                format!("{unmatched} local videos have no episode match.")
            },
        ));
    }
    div_role("stack g-4", "status", rows)
}

fn channel_input_id(input: &str) -> Option<&str> {
    let input = input.trim();
    let id = input
        .strip_prefix("https://www.youtube.com/channel/")
        .or_else(|| input.strip_prefix("https://youtube.com/channel/"))
        .map(|s| s.trim_end_matches('/'))
        .unwrap_or(input);
    valid_channel_id(id).then_some(id)
}

fn official_channels_panel(
    app: AppState,
    item_id: &str,
    channels: Value,
    series: Option<&Value>,
) -> AnyView {
    let input = dom::sig_str("");
    let busy = dom::sig_bool(false);
    let path = crate::api::fmt_wrap("/api/v1/library/", &url_encode(item_id), "/external-ids");
    let mut rows = vec![dom::div_t(
        "field-hint",
        if series.is_some_and(Value::is_object) {
            "Monarr checks local files first, then looks for missing and new episodes on linked channels. Only link a channel confirmed by the creator."
        } else {
            "Only link channel IDs confirmed by the creator. YouTube searches and downloads for this title are limited to these channels."
        }.into(),
    )];
    let mut linked = Vec::new();
    for id in channels
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if valid_channel_id(id) {
            linked.push(id.to_owned());
            rows.push(k::div(
                "flex wrap",
                vec![
                    k::span("mono sensitive-text brk-word", id.to_string()),
                    dom::ext_link(
                        "btn xs",
                        format!("https://www.youtube.com/channel/{id}"),
                        "View channel",
                    ),
                ],
            ));
        }
    }
    let count = linked.len();
    let linked = StoredValue::new(linked);
    let valid = move || {
        input.with(|s| {
            channel_input_id(s)
                .is_some_and(|id| linked.with_value(|ids| ids.iter().all(|v| v != id)))
        })
    };
    rows.push(k::div(
        "flex wrap g-8",
        vec![
            dom::input_aria(
                "text",
                "f-240 sensitive-text",
                "Channel ID (UC…) or /channel/ URL",
                "Official YouTube channel ID or URL",
                input,
                None,
            ),
            dom::btn_busy_dis(
                "btn sm",
                "Link channel",
                "Linking…",
                Box::new(move || busy.get()),
                Box::new(move || busy.get() || !valid()),
                Box::new(move || {
                    let value = input.get_untracked();
                    let Some(id) = channel_input_id(&value) else {
                        return;
                    };
                    spawn_req_cb(
                        app,
                        "POST",
                        path.clone(),
                        Some(json!({"scheme": "youtube_channel", "value": id})),
                        Some(busy),
                        "Could not link channel",
                        Box::new(move |_| {
                            app.toast("ok", "Official channel linked");
                            app.trigger_refresh();
                        }),
                    );
                }),
            ),
        ],
    ));
    rows.push(dom::dyn_v(move || {
        if input.with(|s| s.trim().is_empty()) || valid() {
            return sk::empty();
        }
        let message = if input.with(|s| channel_input_id(s).is_some()) {
            "This channel is already linked."
        } else {
            "Use the 24-character ID starting with UC or the full youtube.com/channel/ URL."
        };
        div_role("field-hint", "status", vec![dom::text(message)])
    }));
    let expanded = series.is_some() && count == 0;
    let summary = if expanded {
        "Link an official YouTube channel".to_owned()
    } else if series.is_some() {
        format!("Official YouTube channels ({count})")
    } else {
        "Official YouTube channels".to_owned()
    };
    let details = view! {
        <details class="item-matches" open=expanded>
            <summary>{summary}</summary>
            <div class="stack">{rows}</div>
        </details>
    }
    .into_any();
    let mut content = Vec::new();
    if let Some(status) = series.filter(|s| s.is_object()) {
        content.push(youtube_activity(status));
    }
    content.push(details);
    k::div("card stack item-youtube", content)
}

fn confirm_channel_grab(app: AppState, channel_id: &str, name: &str) {
    if !valid_channel_id(channel_id) {
        app.toast("danger", "Could not identify the channel for this video.");
        return;
    }
    let title = if name.is_empty() { channel_id } else { name }.to_string();
    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
        title: "Grab all videos from this channel?".into(),
        subtitle: title.clone(),
        blast_summary: "Queues all eligible public uploads, including older videos. Existing downloads and manual skips are preserved. Channel filters still apply. This can use substantial storage and bandwidth.".into(),
        confirm_label: "Grab All".into(),
        ack_label: Some("Queue the full channel once and leave automatic downloads unchanged.".into()),
        endpoint: crate::api::fmt_wrap("/api/v1/youtube/channels/", channel_id, "/grab-all"),
        method: "POST".into(),
        payload: json!({ "title": title, "bucket_id": app.active_bucket.get_untracked() }),
        on_done_msg: "Channel scan complete".into(),
    }));
}

pub(crate) fn grab_channel_button(
    app: AppState,
    channel_id: &str,
    name: &str,
    label: &'static str,
) -> AnyView {
    if !valid_channel_id(channel_id) {
        return dom::empty();
    }
    let id = channel_id.to_string();
    let title = name.to_string();
    dom::btn("btn xs", label, move || {
        confirm_channel_grab(app, &id, &title);
    })
}

fn search_channel_button(app: AppState, video: &Value) -> AnyView {
    const LABEL: &str = "Grab All from Channel";
    let id = s_field(video, &["channel_id"]);
    if valid_channel_id(id) {
        return grab_channel_button(app, id, s_field(video, &["channel"]), LABEL);
    }
    // Some search results have only a display name. Resolve the selected
    // video's owner on click, before asking to queue any uploads.
    let endpoint = crate::api::fmt_wrap(
        "/api/v1/youtube/videos/",
        &url_encode(s_field(video, &["video_id"])),
        "/channel",
    );
    let busy = dom::sig_bool(false);
    dom::btn_busy_lbl(
        "btn xs",
        LABEL,
        "Finding channel...",
        Box::new(move || busy.get()),
        Box::new(move || {
            spawn_req_cb(
                app,
                "GET",
                endpoint.clone(),
                None,
                Some(busy),
                "Channel lookup failed",
                Box::new(move |owner| {
                    if busy.try_get_untracked().is_some()
                        && app.danger_confirm.get_untracked().is_none()
                    {
                        confirm_channel_grab(
                            app,
                            s_field(&owner, &["channel_id"]),
                            s_field(&owner, &["title"]),
                        );
                    }
                }),
            );
        }),
    )
}

#[inline(never)]
fn interactive_search_modal(app: AppState) -> AnyView {
    let results = dom::sig_vals();
    let report = dom::sig_null();
    let loading = dom::sig_bool(false);
    let filter_mode = dom::sig_str("all");
    let query_input = dom::sig_str("");

    let source_choice = dom::sig_str("releases");
    let generation = RwSignal::new(0u64);
    let run_isearch =
        move |item_id: String, q: String, node_id: Option<String>, source: &'static str| {
            if loading.get_untracked() {
                return;
            }
            let token = generation.get_untracked().wrapping_add(1);
            generation.set(token);
            filter_mode.set("all".into());
            loading.set(true);
            results.set(Vec::new());
            report.set(Value::Null);
            let mut payload = isearch_payload(&q, node_id, source == "youtube");
            payload["source"] = json!(source);
            spawn_req_res(
                "POST",
                crate::api::fmt_wrap(
                    "/api/v1/library/",
                    &url_encode(&item_id),
                    "/interactive-search",
                ),
                Some(payload),
                Box::new(move |res| {
                    if generation.try_get_untracked() != Some(token) {
                        return;
                    }
                    let _ = loading.try_set(false);
                    match res {
                        Err(e) => {
                            let _ = report.try_set(json!({"failure":e.to_string()}));
                        }
                        Ok(v) => {
                            let list = v.as_array().cloned().unwrap_or_else(|| {
                                arr_field(&v, &["results", "candidates", "releases"]).to_vec()
                            });
                            let _ = report.try_set(v);
                            let _ = results.try_set(list);
                        }
                    }
                }),
            );
        };
    k::effect(Box::new(move || {
        let target = app.isearch_target.get();
        generation.update(|n| *n = n.wrapping_add(1));
        loading.set(false);
        results.set(Vec::new());
        report.set(Value::Null);
        source_choice.set(if target.as_ref().is_some_and(|t| t.prefer_youtube) {
            "youtube".into()
        } else {
            "releases".into()
        });
        query_input.set(
            target
                .filter(|t| t.node_id.is_none() && t.title != t.query)
                .map(|t| t.query)
                .unwrap_or_default(),
        );
        filter_mode.set("all".to_string());
    }));

    k::show_if(
        Box::new(move || app.isearch_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.isearch_target.get() else {
                    return sk::empty();
                };
                let item_id = StoredValue::new(target.item_id.clone());
                let node_id_sv = StoredValue::new(target.node_id.clone());
                let youtube_target = target.youtube_target;
                let grabbing = dom::sig_opt_str();

                let trigger_retry = move || {
                    let q = query_input.get_untracked().trim().to_string();
                    let source = match source_choice.get_untracked().as_str() {
                        "youtube" => "youtube",
                        "both" => "both",
                        _ => "releases",
                    };
                    run_isearch(item_id.get_value(), q, node_id_sv.get_value(), source);
                };

                let search_bar = k::div(
                    "flex wrap g-8",
                    vec![
                        dom::enter_input(
                            Box::new(|| "search"),
                            "f-240 sensitive-text",
                            "Optional search terms",
                            query_input,
                            Box::new(trigger_retry),
                        ),
                        dom::select_ex(
                            "search-provider",
                            "f-200",
                            "Search source",
                            Box::new(move || source_choice.get()),
                            Box::new(move |choice| {
                                generation.update(|n| *n = n.wrapping_add(1));
                                source_choice.set(choice);
                                loading.set(false);
                                report.set(Value::Null);
                                results.set(Vec::new());
                            }),
                            Box::new(move || {
                                let mut choices =
                                    vec![("releases".into(), "Torrent / Usenet".into())];
                                if app.module_active("media-feeds") || target.prefer_youtube {
                                    choices.push(("youtube".into(), "YouTube only".into()));
                                }
                                if app.module_active("media-feeds") {
                                    choices.push(("both".into(), "Both sources".into()));
                                }
                                choices
                            }),
                        ),
                        dom::btn_dyn(
                            || "btn sm primary",
                            move || loading.get(),
                            move || {
                                if loading.get() {
                                    "Searching…".into()
                                } else {
                                    match source_choice.get().as_str() {
                                        "youtube" => "Search YouTube".into(),
                                        "both" => "Search both".into(),
                                        _ => "Search releases".into(),
                                    }
                                }
                            },
                            trigger_retry,
                        ),
                    ],
                );

                let alternate = if target.special_episode {
                    k::show_if(
                        Box::new(move || source_choice.get() != "youtube"),
                        Box::new(move || {
                            k::btn_dis(
                                "btn sm",
                                "Check standalone listings",
                                Box::new(move || loading.get()),
                                "Search movie indexers once for this special. Review matches before taking any action.",
                                Box::new(move || {
                                    run_isearch(
                                        item_id.get_value(),
                                        String::new(),
                                        node_id_sv.get_value(),
                                        "special_title",
                                    )
                                }),
                            )
                        }),
                    )
                } else {
                    sk::empty()
                };
                let body = vec![
                    search_bar,
                    alternate,
                    k::dyn_v(Box::new(move || {
                        if results.with(|r| r.is_empty()) {
                            sk::empty()
                        } else {
                            k::div(
                                "chip-bar",
                                [
                                    ("all", "All releases"),
                                    ("approved", "Meets rules"),
                                    ("rejected", "Skipped by rules"),
                                ]
                                .into_iter()
                                .map(|(mode, label)| {
                                    dom::btn_dyn(
                                        move || {
                                            if filter_mode.get() == mode {
                                                "chip active"
                                            } else {
                                                "chip"
                                            }
                                        },
                                        || false,
                                        move || label.to_string(),
                                        move || filter_mode.set(mode.into()),
                                    )
                                })
                                .collect(),
                            )
                        }
                    })),
                    k::show_if(
                        Box::new(move || loading.get()),
                        Box::new(|| dom::el("skeleton h-140", vec![])),
                    ),
                    k::show_if(
                        Box::new(move || !loading.get()),
                        Box::new(move || {
                            k::dyn_v(Box::new(move || {
                                let rep = report.get();
                                if rep.is_null() {
                                    return dom::div_t("field-hint","Torrent / Usenet searches all eligible indexers and uses your search allowance. YouTube searches only official channels linked to this title.".into());
                                }
                                if let Some(message) = rep["failure"].as_str() {
                                    return dom::div_t("banner warn", message.to_string());
                                }
                                let all_res = results.get();
                                let total_count = all_res.len();
                                let fm = filter_mode.get();
                                let rows: Vec<Value> = all_res
                                    .into_iter()
                                    .filter(|r| {
                                        let has_rejs = !arr_field(r, &["rejections"]).is_empty();
                                        let rejected = has_rejs
                                            || b_field(r, &["rejected"])
                                            || (r.get("approved").and_then(Value::as_bool)
                                                == Some(false));
                                        match fm.as_str() {
                                            "approved" => !rejected,
                                            "rejected" => rejected,
                                            _ => true,
                                        }
                                    })
                                    .collect();

                                let queried_idx: Vec<String> =
                                    arr_field(&rep, &["queried_indexers"])
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(|id| crate::api::format_indexer_badge(id, "", "").0)
                                        .collect();
                                let active_idx = i_field(&rep, &["active_indexer_count"]);
                                let dur_ms = i_field(&rep, &["duration_ms"]);
                                let errs: Vec<String> = rep["errors"]
                                    .as_object()
                                    .into_iter()
                                    .flat_map(|m| m.iter())
                                    .filter_map(|(name, msg)| {
                                        msg.as_str().map(|s| format!("{name} · {s}"))
                                    })
                                    .collect();
                                let yt_cands = arr_field(&rep, &["youtube_candidates"]).to_vec();

                                let mut out_kids: Vec<AnyView> = Vec::new();
                                let youtube = rep["source"].as_str() == Some("youtube");
                                let alt = rep["source"].as_str() == Some("special_title");
                                if youtube {
                                    out_kids.push(dom::div_t(
                                        "field-hint sensitive-text",
                                        format!("YouTube only · {}", s_field(&rep, &["query"])),
                                    ));
                                } else {
                                    let diag_cls = if !errs.is_empty()
                                        || (active_idx == 0 && queried_idx.is_empty())
                                    {
                                        "banner warn sensitive-text"
                                    } else {
                                        "banner info sensitive-text"
                                    };
                                    let mut parts: Vec<String> = Vec::new();
                                    if active_idx == 0 && queried_idx.is_empty() {
                                        parts.push(
                                            "No eligible indexers responded. Check Manage → Indexers & Scorer."
                                                .to_string(),
                                        );
                                    } else if !queried_idx.is_empty() {
                                        parts.push(crate::api::fmt_pre(
                                            "Searched ",
                                            &queried_idx.join(", "),
                                        ));
                                    } else if active_idx > 0 {
                                        parts.push(crate::api::sbuf!(
                                            active_idx,
                                            " active indexer(s)"
                                        ));
                                    }
                                    if dur_ms > 0 {
                                        parts.push(crate::api::fmt_suf(&dur_ms, "ms"));
                                    }
                                    if !errs.is_empty() {
                                        parts.push(crate::api::fmt_pre(
                                            "Errors: ",
                                            &errs.join(" · "),
                                        ));
                                    }
                                    if !parts.is_empty() {
                                        out_kids.push(dom::div_t(diag_cls, parts.join(" · ")));
                                    }
                                }

                                if alt {
                                    let possible = arr_field(&rep, &["possible"]);
                                    out_kids.push(dom::div_t("field-hint sensitive-text",format!("{} possible standalone listings for “{}” {}{}. Review only. Nothing was queued.",possible.len(),s_field(&rep,&["query"]),s_field(&rep,&["year"]),rep["runtime"].as_u64().map(|n|format!(" · {n} min")).unwrap_or_default())));
                                    for candidate in possible {
                                        out_kids.push(dom::div_t(
                                            "subbox sensitive-text",
                                            format!(
                                                "{} · {} · {}",
                                                s_field(candidate, &["title"]),
                                                s_field(candidate, &["indexer"]),
                                                fmt_bytes(
                                                    i_field(candidate, &["size_bytes"]).max(0)
                                                        as u64
                                                )
                                            ),
                                        ));
                                    }
                                } else if youtube {
                                    if yt_cands.is_empty() {
                                        out_kids.push(dom::div_t(
                                            "empty-state",
                                            "No matches from the official channels. Try different search terms."
                                                .into(),
                                        ));
                                    }
                                } else if rows.is_empty() {
                                    let msg = if !errs.is_empty() && total_count == 0 {
                                        "Search incomplete. Check the provider messages above."
                                            .to_string()
                                    } else if total_count > 0 {
                                        crate::api::fmt_wrap(
                                            "No releases match this filter (",
                                            &total_count,
                                            " total returned — switch to All Releases).",
                                        )
                                    } else if !yt_cands.is_empty() {
                                        "No torrent/usenet releases matched — see YouTube Matches below."
                                            .to_string()
                                    } else {
                                        "No releases matched. Try refining the query above or verify indexers in Manage → Indexers & Scorer."
                                            .to_string()
                                    };
                                    out_kids.push(k::div_text("empty-state", msg));
                                } else {
                                    let tbl_rows: Vec<Vec<AnyView>> = rows
                                        .into_iter()
                                        .map(|r| {
                                            let cand_ref = r.get("candidate").unwrap_or(&r);
                                            let r_title = {
                                                let t =
                                                    s_field(cand_ref, &["title", "release_title"]);
                                                if t.is_empty() {
                                                    s_field(&r, &["title", "release_title"])
                                                } else {
                                                    t
                                                }
                                            }
                                            .to_string();
                                            let rejs = arr_field(&r, &["rejections"])
                                                .iter()
                                                .filter_map(|x| {
                                                    x.as_str()
                                                        .or_else(|| {
                                                            x.get("reason").and_then(Value::as_str)
                                                        })
                                                        .or_else(|| {
                                                            x.get("message").and_then(Value::as_str)
                                                        })
                                                })
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            let approved = r
                                                .get("approved")
                                                .and_then(Value::as_bool)
                                                .unwrap_or_else(|| {
                                                    rejs.is_empty() && !b_field(&r, &["rejected"])
                                                });
                                            let qual = s_field(
                                                &r,
                                                &["quality_label", "quality_name", "quality"],
                                            )
                                            .to_string();
                                            let score =
                                                i_field(&r, &["custom_format_score", "score"]);
                                            let idx = {
                                                let i =
                                                    s_field(cand_ref, &["indexer", "indexer_name"]);
                                                if i.is_empty() {
                                                    s_field(&r, &["indexer", "indexer_name"])
                                                } else {
                                                    i
                                                }
                                            }
                                            .to_string();
                                            let sz_raw = i_field(cand_ref, &["size_bytes", "size"]);
                                            let sz = fmt_bytes(sz_raw.max(0) as u64);
                                            let seeders = i_field(cand_ref, &["seeders"]);
                                            let meta_str = if seeders > 0 {
                                                crate::api::sbuf!(idx, " · ", sz, " · S:", seeders)
                                            } else {
                                                crate::api::sbuf!(idx, " · ", sz)
                                            };
                                            let id_g = item_id.get_value();
                                            let mut grab = json!({
                                                "candidate": cand_ref,
                                                "node_ids": arr_field(&r, &["target_node_ids"]),
                                                "search_node_id": node_id_sv.get_value(),
                                                "force": !approved
                                            });
                                            if let Some(revision) = r.get("policy_revision") {
                                                grab["policy_revision"] = revision.clone();
                                            }
                                            let can_override = b_field(&r, &["can_override"]);
                                            let r_title_confirm = r_title.clone();
                                            let rejs_confirm = rejs.clone();
                                            let mut rel_kids =
                                                vec![dom::div_t("sensitive-text fw-600", r_title)];
                                            let covered = arr_field(&r, &["target_node_ids"]).len();
                                            if covered > 1
                                                && rep["item"]["kind"].as_str() == Some("tv")
                                            {
                                                rel_kids.push(dom::div_t(
                                                    "field-hint",
                                                    format!("Covers {covered} episodes"),
                                                ));
                                            }
                                            if !rejs.is_empty() {
                                                rel_kids.push(dom::div_t(
                                                    "field-hint fg-danger sensitive-text",
                                                    rejs,
                                                ));
                                            }
                                            let grab_busy = dom::sig_bool(false);
                                            let action_view = if !approved && !can_override {
                                                sk::empty()
                                            } else if approved {
                                                k::btn_dis(
                                                    "btn xs primary",
                                                    "Grab",
                                                    Box::new(move || grab_busy.get()),
                                                    "",
                                                    Box::new(move || {
                                                        if grab_busy.get_untracked() {
                                                            return;
                                                        }
                                                        spawn_req_cb(
                                                            app,
                                                            "POST",
                                                            crate::api::fmt_wrap(
                                                                "/api/v1/library/",
                                                                &(url_encode(&id_g)),
                                                                "/grab",
                                                            ),
                                                            Some(grab.clone()),
                                                            Some(grab_busy),
                                                            "Grab failed",
                                                            Box::new(move |_| {
                                                                app.toast(
                                                                    "ok",
                                                                    "Release grabbed & queued",
                                                                );
                                                            }),
                                                        );
                                                    }),
                                                )
                                            } else {
                                                k::btn(
                                                    "btn xs warning",
                                                    "Override rules",
                                                    Box::new(move || {
                                                        let blast = if rejs_confirm.is_empty() {
                                                            "Forcing this grab bypasses your quality and release rules.".to_string()
                                                        } else {
                                                            crate::api::fmt_wrap(
                                                                "Rejections bypassed: ",
                                                                &rejs_confirm,
                                                                ". Forcing this grab skips quality, size, or custom-format rules.",
                                                            )
                                                        };
                                                        app.danger_confirm.set(Some(DangerConfirmReq {
                                                            title: "Override Release Rules?".to_string(),
                                                            subtitle: r_title_confirm.clone(),
                                                            blast_summary: blast,
                                                            confirm_label: "Force Grab".to_string(),
                                                            ack_label: Some("I reviewed the rejected rules and want to force-grab this release.".to_string()),
                                                            endpoint: crate::api::fmt_wrap(
                                                                "/api/v1/library/",
                                                                &(url_encode(&id_g)),
                                                                "/grab",
                                                            ),
                                                            method: "POST".to_string(),
                                                            payload: grab.clone(),
                                                            on_done_msg: "Release grabbed & queued".to_string(),
                                                        }));
                                                    }),
                                                )
                                            };
                                            vec![
                                                dom::status_badge(
                                                    if approved { "ok" } else { "danger" },
                                                    if approved { "Approved" } else { "Rejected" }
                                                        .to_string(),
                                                ),
                                                k::div("", rel_kids),
                                                k::span("badge", qual),
                                                k::span("mono", score.to_string()),
                                                k::span("mono sensitive-text", meta_str),
                                                action_view,
                                            ]
                                        })
                                        .collect();
                                    out_kids.push(k::table_cls(
                                        &[
                                            "Decision",
                                            "Release",
                                            "Quality",
                                            "Score",
                                            "Indexer / Size",
                                            "Action",
                                        ],
                                        tbl_rows,
                                        "fill-scroll-auto",
                                        "",
                                    ));
                                }

                                if !yt_cands.is_empty() {
                                    if youtube_target == YouTubeTarget::Series {
                                        out_kids.push(dom::div_t(
                                            "banner info",
                                            "To download a video for a specific episode, use Search on that episode’s row.".into(),
                                        ));
                                    }
                                    let yt_rows: Vec<AnyView> = yt_cands
                                        .into_iter()
                                        .map(|yc| {
                                            let title = s_field(&yc, &["title"]).to_string();
                                            let ch = s_field(&yc, &["channel"]).to_string();
                                            let mut actions = Vec::new();
                                            let dur = i_field(&yc, &["duration_secs"]);
                                            let thumb_url =
                                                s_field(&yc, &["thumbnail_url"]).to_string();
                                            let thumb = if thumb_url.is_empty() {
                                                dom::div_t(
                                                    "poster-fallback yt-search-thumb",
                                                    "YT".to_string(),
                                                )
                                            } else {
                                                dom::img(
                                                    "yt-search-thumb sensitive-text",
                                                    thumb_url,
                                                    String::new(),
                                                    true,
                                                )
                                            };
                                            let sub = if dur > 0 {
                                                crate::api::sbuf!(ch, " · ", fmt_duration(dur))
                                            } else {
                                                ch
                                            };
                                            if let Some((path, grab)) = youtube_grab_request(
                                                youtube_target,
                                                &item_id.get_value(),
                                                node_id_sv.get_value().as_deref(),
                                                &yc,
                                            ) {
                                                let episode = youtube_target == YouTubeTarget::Episode;
                                                let url = s_field(&grab, &["video_url", "url"]).to_string();
                                                let key = url.clone();
                                                actions.push(dom::btn_busy_dis(
                                                    "btn xs primary",
                                                    if episode { "Download episode" } else { "Grab via YouTube" },
                                                    "Downloading…",
                                                    Box::new(move || grabbing.with(|v| v.as_ref() == Some(&key))),
                                                    Box::new(move || grabbing.with(Option::is_some)),
                                                    Box::new(move || {
                                                        if grabbing.get_untracked().is_some() {
                                                            return;
                                                        }
                                                        grabbing.set(Some(url.clone()));
                                                        let token = generation.get_untracked();
                                                        spawn_req_res(
                                                            "POST",
                                                            path.into(),
                                                            Some(grab.clone()),
                                                            Box::new(move |res| {
                                                                let _ = grabbing.try_set(None);
                                                                match res {
                                                                    Ok(_) => {
                                                                        if episode && generation.try_get_untracked() == Some(token) {
                                                                            app.isearch_target.set(None);
                                                                        }
                                                                        app.toast("ok", if episode { "Episode downloaded to library" } else { "Queued for YouTube download" });
                                                                        app.trigger_refresh();
                                                                    }
                                                                    Err(e) => app.toast("danger", e.to_string()),
                                                                }
                                                            }),
                                                        );
                                                    }),
                                                ));
                                            }
                                            if youtube_target == YouTubeTarget::Video {
                                                actions.push(search_channel_button(app, &yc));
                                            }
                                            k::div(
                                                "subbox row",
                                                vec![
                                                    k::div(
                                                        "flex g-10 ai-c f-180",
                                                        vec![
                                                            thumb,
                                                            k::div(
                                                                "mw-0 f-1",
                                                                vec![
                                                                    dom::div_t(
                                                                        "sensitive-text fw-600",
                                                                        title,
                                                                    ),
                                                                    dom::div_t(
                                                                        "field-hint sensitive-text",
                                                                        sub,
                                                                    ),
                                                                ],
                                                            ),
                                                        ],
                                                    ),
                                                    k::div("stack g-4", actions),
                                                ],
                                            )
                                        })
                                        .collect();
                                    out_kids.push(k::div(
                                        "card stack",
                                        vec![
                                            k::card_head(
                                                "Official YouTube channels".to_string(),
                                                dom::span_t("badge danger", "YouTube".to_string()),
                                            ),
                                            k::div("stack", yt_rows),
                                        ],
                                    ));
                                }

                                k::div("stack", out_kids)
                            }))
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop",
                    "modal-card wide",
                    "",
                    Box::new(move || app.isearch_target.set(None)),
                    vec![
                        k::div(
                            "",
                            vec![
                                view! { <h3>"Interactive Search — "<span class="sensitive-text">{target.title.clone()}</span></h3> }.into_any(),
                                k::div_text(
                                    "card-sub",
                                    "Release filters use your quality and download rules. YouTube videos are listed separately."
                                        .to_string(),
                                ),
                            ],
                        ),
                        k::btn(
                            "btn sm",
                            "Close",
                            Box::new(move || app.isearch_target.set(None)),
                        ),
                    ],
                    body,
                    None,
                )
            }))
        }),
    )
}

fn unified_source_badge(src: &str) -> (&'static str, &'static str) {
    match src {
        "tv" => ("badge info", "TV"),
        "movie" => ("badge ok", "Movie"),
        "youtube" => ("badge danger", "YouTube"),
        "podcast" => ("badge violet", "Podcast"),
        _ => ("badge", "Media"),
    }
}

#[inline(never)]
fn find_add_modal(app: AppState) -> AnyView {
    let mode = dom::sig_str("search");
    let open_tick = RwSignal::new(0u64);
    let query = dom::sig_str("");
    let src_filter = dom::sig_str("all");
    let results = dom::sig_vals();
    let src_status = dom::sig_vals();
    let busy = dom::sig_bool(false);
    let ran = dom::sig_bool(false);
    let err_msg = dom::sig_opt_str();
    let sel_bucket = dom::sig_str("");
    let monitored = dom::sig_bool(true);
    let pending = RwSignal::new(Vec::<String>::new());
    let generation = RwSignal::new(0u64);
    let added_keys = RwSignal::new(Vec::<String>::new());
    let new_bucket_open = dom::sig_bool(false);
    let new_bucket_name = dom::sig_str("");
    let new_bucket_color = dom::sig_str("sky");
    let new_bucket_busy = dom::sig_bool(false);

    let invalidate_search = move || {
        generation.update(|n| *n = n.wrapping_add(1));
        busy.set(false);
        ran.set(false);
        err_msg.set(None);
        results.set(Vec::new());
        src_status.set(Vec::new());
    };
    let run_unified = move |q_override: Option<String>| {
        invalidate_search();
        let request = generation.get_untracked();
        let q = q_override
            .unwrap_or_else(|| query.get_untracked())
            .trim()
            .to_string();
        if q.is_empty() {
            err_msg.set(Some(
                "Enter a title, YouTube @handle/URL, or podcast/RSS URL.".to_string(),
            ));
            return;
        }
        let sources = src_filter.get_untracked();
        busy.set(true);
        err_msg.set(None);
        let ep = crate::api::sbuf!(
            "/api/v1/search/unified?q=",
            url_encode(&q),
            "&sources=",
            url_encode(&sources)
        );
        spawn_req_res(
            "GET",
            ep,
            None,
            Box::new(move |res| {
                if generation.try_get_untracked() != Some(request) {
                    return;
                }
                let _ = busy.try_set(false);
                let _ = ran.try_set(true);
                match res {
                    Ok(v) => {
                        let _ = results.try_set(arr_field(&v, &["results", "items"]).to_vec());
                        let _ = src_status.try_set(arr_field(&v, &["source_status"]).to_vec());
                    }
                    Err(e) => {
                        let _ = err_msg.try_set(Some(e.to_string()));
                        let _ = results.try_set(Vec::new());
                        let _ = src_status.try_set(Vec::new());
                    }
                }
            }),
        );
    };

    k::effect(Box::new(move || {
        invalidate_search();
        open_tick.update(|n| *n = n.wrapping_add(1));
        if let Some(init_q) = app.find_add_open.get() {
            app.refresh_buckets();
            let cur_b = app.active_bucket.get_untracked();
            sel_bucket.set(cur_b);
            mode.set("search".to_string());
            added_keys.set(Vec::new());
            new_bucket_open.set(false);
            let trimmed = init_q.trim().to_string();
            query.set(trimmed.clone());
            if !trimmed.is_empty() {
                run_unified(Some(trimmed));
            }
        }
    }));

    k::show_if(
        Box::new(move || app.find_add_open.get().is_some()),
        Box::new(move || {
            let bucket_bar = move || {
                k::div(
                    "subbox stack g-8",
                    vec![
                        k::div(
                            "flex wrap ai-c g-8",
                            vec![
                                dom::span_t("field-label", "Add to Bucket:".to_string()),
                                dom::select_ex(
                                    "",
                                    "input-sm",
                                    "Target bucket",
                                    Box::new(move || sel_bucket.get()),
                                    Box::new(move |v| sel_bucket.set(v)),
                                    Box::new(move || {
                                        let mut opts =
                                            vec![(String::new(), "No Bucket".to_string())];
                                        for b in app.buckets.get() {
                                            let bid = s_field(&b, &["id"]).to_string();
                                            let bname = s_field(&b, &["name"]).to_string();
                                            if !bid.is_empty() {
                                                opts.push((bid, bname));
                                            }
                                        }
                                        opts
                                    }),
                                ),
                                dom::btn_dyn(
                                    || "btn xs",
                                    || false,
                                    move || {
                                        if new_bucket_open.get() {
                                            "Cancel".to_string()
                                        } else {
                                            "+ New Bucket".to_string()
                                        }
                                    },
                                    move || new_bucket_open.update(|o| *o = !*o),
                                ),
                                dom::checkbox_row("check-row", "Monitored", monitored),
                            ],
                        ),
                        k::show_if(
                            Box::new(move || new_bucket_open.get()),
                            Box::new(move || {
                                let create_bucket = move || {
                                    if new_bucket_busy.get_untracked() {
                                        return;
                                    }
                                    let session = open_tick.get_untracked();
                                    let name = new_bucket_name.get_untracked().trim().to_string();
                                    if name.is_empty() {
                                        app.toast("warn", "Enter a bucket name");
                                        return;
                                    }
                                    let color = new_bucket_color.get_untracked();
                                    spawn_req_cb(
                                        app,
                                        "POST",
                                        "/api/v1/buckets".to_string(),
                                        Some(json!({ "name": name, "color": color })),
                                        Some(new_bucket_busy),
                                        "Failed to create bucket",
                                        Box::new(move |v| {
                                            app.refresh_buckets();
                                            app.toast("ok", "Bucket created");
                                            if open_tick.try_get_untracked() != Some(session) {
                                                return;
                                            }
                                            let nid = s_field(&v, &["id"]).to_string();
                                            let _ = new_bucket_name.try_set(String::new());
                                            let _ = new_bucket_open.try_set(false);
                                            if !nid.is_empty() {
                                                let _ = sel_bucket.try_set(nid);
                                            }
                                        }),
                                    );
                                };
                                k::div(
                                    "flex wrap ai-c g-8",
                                    vec![
                                        dom::enter_input(
                                            Box::new(|| "text"),
                                            "input-sm f-160",
                                            "Bucket name (e.g. Kids' Shows)",
                                            new_bucket_name,
                                            Box::new(create_bucket),
                                        ),
                                        dom::select_static(
                                            "input-sm",
                                            "Bucket color",
                                            new_bucket_color,
                                            &[
                                                ("sky", "Sky"),
                                                ("emerald", "Emerald"),
                                                ("amber", "Amber"),
                                                ("violet", "Violet"),
                                                ("rose", "Rose"),
                                                ("slate", "Slate"),
                                            ],
                                        ),
                                        dom::btn_dyn(
                                            || "btn xs primary",
                                            move || new_bucket_busy.get(),
                                            || "Create".to_string(),
                                            create_bucket,
                                        ),
                                    ],
                                )
                            }),
                        ),
                    ],
                )
            };

            let mode_tabs = k::show_if(
                Box::new(move || !catalog_entry::active_native_kinds(app).is_empty()),
                Box::new(move || {
                    dom::el_role(
                        "segmented",
                        "tablist",
                        "Find and Add mode".to_string(),
                        false,
                        vec![
                            dom::tab_btn(mode, "search", "Search & Lookup"),
                            dom::tab_btn_dyn(
                                Box::new(move || mode.get() == "manual"),
                                Box::new(|| "Add manually".to_string()),
                                Box::new(move || {
                                    invalidate_search();
                                    mode.set("manual".to_string());
                                }),
                            ),
                        ],
                    )
                }),
            );
            let search_flow = k::show_if(
                Box::new(move || {
                    mode.get() == "search" || catalog_entry::active_native_kinds(app).is_empty()
                }),
                Box::new(move || {
                    let search_bar = k::div(
                        "find-media-search",
                        vec![
                            dom::label_for("find-media", "Title, channel or feed URL".into()),
                            dom::input_ex(dom::InputCfg {
                                id: "find-media",
                                cls: "f-180 sensitive-text",
                                min: "",
                                step: "",
                                ty: Box::new(|| "search"),
                                placeholder: Box::new(|| {
                                    "Search TV, movies, YouTube @handle/URL, or podcasts/RSS..."
                                        .to_string()
                                }),
                                value: Box::new(move || query.get()),
                                on_input: Box::new(move |value| {
                                    invalidate_search();
                                    query.set(value);
                                }),
                                on_enter: Some(Box::new(move || run_unified(None))),
                            }),
                            dom::btn_dyn(
                                || "btn primary",
                                move || busy.get(),
                                move || {
                                    if busy.get() {
                                        "Searching...".to_string()
                                    } else {
                                        "Search".to_string()
                                    }
                                },
                                move || run_unified(None),
                            ),
                        ],
                    );

                    let src_chips: Vec<AnyView> = [
                        ("all", "All"),
                        ("tv", "TV"),
                        ("movie", "Movies"),
                        ("youtube", "YouTube"),
                        ("podcast", "Podcasts"),
                    ]
                    .into_iter()
                    .map(|(val, lbl)| {
                        dom::btn_dyn(
                            move || {
                                if src_filter.get() == val {
                                    "chip active"
                                } else {
                                    "chip"
                                }
                            },
                            || false,
                            move || lbl.to_string(),
                            move || {
                                src_filter.set(val.to_string());
                                if !query.get_untracked().trim().is_empty() {
                                    run_unified(None);
                                }
                            },
                        )
                    })
                    .collect();

                    let status_strip = k::dyn_v(Box::new(move || {
                        let mut kids: Vec<AnyView> = Vec::new();
                        if let Some(err) = err_msg.get() {
                            kids.push(dom::div_t("banner danger", err));
                        }
                        let ss = src_status.get();
                        if !ss.is_empty() {
                            let pills: Vec<AnyView> = ss
                                .into_iter()
                                .map(|s| {
                                    let src = s_field(&s, &["source"]);
                                    let (_, lbl) = unified_source_badge(src);
                                    let ok = b_field(&s, &["ok"]);
                                    let cnt = i_field(&s, &["count"]);
                                    let msg = s_field(&s, &["message"]);
                                    if ok {
                                        dom::span_t(
                                            if cnt > 0 { "badge ok" } else { "badge" },
                                            crate::api::sbuf!(lbl, ": ", cnt),
                                        )
                                    } else {
                                        let detail =
                                            if msg.is_empty() { "unavailable" } else { msg };
                                        dom::span_t(
                                            "badge warn",
                                            crate::api::sbuf!(lbl, ": ", detail),
                                        )
                                    }
                                })
                                .collect();
                            kids.push(k::div("flex wrap g-6", pills));
                        }
                        if busy.get() {
                            kids.push(dom::el("skeleton h-120", vec![]));
                        } else if ran.get() && results.get().is_empty() && err_msg.get().is_none() {
                            kids.push(dom::div_t(
                        "empty-state",
                        "No matches found across selected sources. Try another query or paste a YouTube @handle / RSS URL.".to_string(),
                    ));
                        }
                        k::div("stack g-8", kids)
                    }));

                    let results_view = k::div(
                        "stack scroll-md ofy-auto",
                        vec![k::dyn_v(Box::new(move || {
                            let added_now = added_keys.get();
                            let rows: Vec<AnyView> = results
                                .get()
                                .into_iter()
                                .map(|r| {
                                    let src = s_field(&r, &["source"]).to_string();
                                    let ext_id = s_field(&r, &["external_id"]).to_string();
                                    let title = s_field(&r, &["title"]).to_string();
                                    let subtitle = s_field(&r, &["subtitle"]).to_string();
                                    let yr = i_field(&r, &["year"]);
                                    let poster = s_field(&r, &["poster_url"]).to_string();
                                    let ov = s_field(&r, &["overview"]).to_string();
                                    let feed_url = s_field(&r, &["feed_url"]).to_string();
                                    let channel_url = s_field(&r, &["channel_url"]).to_string();
                                    let in_lib = b_field(&r, &["already_in_library"]);
                                    let existing_id =
                                        s_field(&r, &["existing_item_id"]).to_string();
                                    let key = if ext_id.is_empty() {
                                        crate::api::sbuf!(
                                            &src,
                                            ":",
                                            &title,
                                            ":",
                                            yr,
                                            ":",
                                            &feed_url,
                                            &channel_url
                                        )
                                    } else {
                                        crate::api::sbuf!(&src, ":", &ext_id)
                                    };
                                    let was_added = added_now.iter().any(|k| k == &key);
                                    let (src_cls, src_lbl) = unified_source_badge(&src);

                                    let thumb = if poster.is_empty() {
                                        dom::div_t(
                                            "poster-fallback thumb-sm-ph sensitive-text",
                                            title.chars().take(8).collect(),
                                        )
                                    } else {
                                        dom::img(
                                            "thumb-sm sensitive-text",
                                            poster.clone(),
                                            title.clone(),
                                            true,
                                        )
                                    };
                                    let heading = if yr > 0 {
                                        crate::api::sbuf!(&title, " (", yr, ")")
                                    } else {
                                        title.clone()
                                    };
                                    let mut info_kids = vec![k::div(
                                        "flex wrap ai-c g-6",
                                        vec![
                                            dom::strong_cls("sensitive-text", heading),
                                            dom::span_t(src_cls, src_lbl.to_string()),
                                        ],
                                    )];
                                    if !subtitle.is_empty() {
                                        info_kids.push(dom::div_t(
                                            "field-hint sensitive-text",
                                            subtitle,
                                        ));
                                    }
                                    if !ov.is_empty() {
                                        info_kids.push(dom::div_t(
                                            "field-hint clamp-2 sensitive-text",
                                            ov,
                                        ));
                                    }

                                    let action = if in_lib && !existing_id.is_empty() {
                                        let eid = existing_id.clone();
                                        dom::btn_s(
                                            "badge ok",
                                            "In Library".to_string(),
                                            move || {
                                                app.find_add_open.set(None);
                                                app.detail_target.set(Some(DetailTarget {
                                                    item_id: eid.clone(),
                                                    initial_tab: "overview".to_string(),
                                                }));
                                            },
                                        )
                                    } else if in_lib || was_added {
                                        dom::span_t(
                                            "badge ok",
                                            if was_added { "Added" } else { "In Library" }
                                                .to_string(),
                                        )
                                    } else {
                                        let k_cmp = key.clone();
                                        let k_lbl = key.clone();
                                        let k_set = key.clone();
                                        let t_add = title.clone();
                                        dom::btn_dyn(
                                            || "btn xs primary",
                                            move || pending.with(|v| v.contains(&k_cmp)),
                                            move || {
                                                if pending.with(|v| v.contains(&k_lbl)) {
                                                    "Adding...".to_string()
                                                } else {
                                                    "Add".to_string()
                                                }
                                            },
                                            move || {
                                                if pending.with_untracked(|v| v.contains(&k_set)) {
                                                    return;
                                                }
                                                let b = sel_bucket.get_untracked();
                                                let mut payload = json!({
                                                    "source": src,
                                                    "title": t_add,
                                                    "monitored": monitored.get_untracked(),
                                                });
                                                if let Some(obj) = payload.as_object_mut() {
                                                    if !ext_id.is_empty() {
                                                        obj.insert(
                                                            "external_id".into(),
                                                            json!(ext_id),
                                                        );
                                                    }
                                                    if yr > 0 {
                                                        obj.insert("year".into(), json!(yr));
                                                    }
                                                    if !poster.is_empty() {
                                                        obj.insert(
                                                            "poster_url".into(),
                                                            json!(poster),
                                                        );
                                                    }
                                                    if !feed_url.is_empty() {
                                                        obj.insert(
                                                            "feed_url".into(),
                                                            json!(feed_url),
                                                        );
                                                    }
                                                    if !channel_url.is_empty() {
                                                        obj.insert(
                                                            "channel_url".into(),
                                                            json!(channel_url),
                                                        );
                                                    }
                                                    if !b.trim().is_empty() {
                                                        obj.insert("bucket_id".into(), json!(b));
                                                    }
                                                }
                                                let k_done = k_set.clone();
                                                let t_toast = t_add.clone();
                                                pending.update(|v| v.push(k_set.clone()));
                                                spawn_req_res(
                                                    "POST",
                                                    "/api/v1/search/add".to_string(),
                                                    Some(payload),
                                                    Box::new(move |res| {
                                                        let _ = pending.try_update(|v| {
                                                            v.retain(|key| key != &k_done)
                                                        });
                                                        match res {
                                                            Ok(_) => {
                                                                let _ =
                                                                    added_keys.try_update(|v| {
                                                                        v.push(k_done.clone())
                                                                    });
                                                                app.toast(
                                                                    "ok",
                                                                    crate::api::fmt_pre(
                                                                        "Added ", &t_toast,
                                                                    ),
                                                                );
                                                                app.refresh_buckets();
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => {
                                                                app.toast("danger", e.to_string());
                                                            }
                                                        }
                                                    }),
                                                );
                                            },
                                        )
                                    };

                                    k::div(
                                        "subbox row",
                                        vec![
                                            k::div(
                                                "flex g-10 ai-start mw-0 f-1",
                                                vec![thumb, k::div("mw-0 f-1 brk-word", info_kids)],
                                            ),
                                            action,
                                        ],
                                    )
                                })
                                .collect();
                            rows.into_any()
                        }))],
                    );

                    k::div(
                        "stack g-8",
                        vec![
                            search_bar,
                            k::div("chip-bar", src_chips),
                            bucket_bar(),
                            status_strip,
                            results_view,
                        ],
                    )
                }),
            );
            let manual_flow = k::show_if(
                Box::new(move || {
                    mode.get() == "manual" && !catalog_entry::active_native_kinds(app).is_empty()
                }),
                Box::new(move || {
                    k::div(
                        "stack",
                        vec![
                            bucket_bar(),
                            catalog_entry::native_manual_add_panel(
                                app, sel_bucket, monitored, open_tick,
                            ),
                        ],
                    )
                }),
            );

            modal_shell(
                "backdrop",
                "modal-card wide",
                "Find and Add Media",
                Box::new(move || app.find_add_open.set(None)),
                vec![
                    k::div(
                        "",
                        vec![
                            h3_el("", "Find & Add".to_string()),
                            k::div_text(
                                "card-sub",
                                "Monitoring lets Monarr look for releases automatically."
                                    .to_string(),
                            ),
                        ],
                    ),
                    k::btn(
                        "btn sm",
                        "Close",
                        Box::new(move || app.find_add_open.set(None)),
                    ),
                ],
                vec![mode_tabs, search_flow, manual_flow],
                None,
            )
        }),
    )
}

fn help_assistant_modal(app: AppState) -> AnyView {
    let status = dom::sig_null();
    let note = dom::sig_str("");
    let output = dom::sig_str("");
    let busy = dom::sig_bool(false);

    k::effect(Box::new(move || {
        if app.help_ctx.get().is_some() {
            output.set(String::new());
            spawn_req_res(
                "GET",
                "/api/v1/assistant/status".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let _ = status.try_set(v);
                    }
                }),
            );
        }
    }));

    let run_assistant = move |ep: &'static str, topic: String| {
        busy.set(true);
        let n = note.get_untracked();
        spawn_req_res(
            "POST",
            ep.to_string(),
            Some(json!({ "topic": topic, "note": n })),
            Box::new(move |res| {
                let _ = busy.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = output
                            .try_set(crate::json_lite::to_string_pretty(&v).unwrap_or_default());
                    }
                    Err(e) => {
                        let _ = output.try_set(crate::api::fmt_pre("Error: ", &(e)));
                    }
                }
            }),
        );
    };

    k::show_if(
        Box::new(move || app.help_ctx.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(ctx) = app.help_ctx.get() else {
                    return sk::empty();
                };
                let topic = ctx.topic.clone();
                let summary = ctx.summary.clone();
                let topic_d = topic.clone();
                let topic_r = topic.clone();
                let topic_tv = topic.clone();

                let body = vec![
                    k::div_text("subbox", summary),
                    k::div_text(
                        "field-hint",
                        "States: compiled, enabled, healthy, operationally_qualified, restart_required. Deps gate dispatch; web stop & static route/token edits need restart."
                            .to_string(),
                    ),
                    k::dyn_v(Box::new(move || {
                        let st = status.get();
                        let ready = b_field(&st, &["ready", "active_ready"]);
                        let backend = s_field(&st, &["active_backend", "backend"]);
                        let txt = if st.is_null() {
                            "Checking assistant status...".to_string()
                        } else {
                            crate::api::sbuf!("Sidecar: ", backend, " · ready=", ready)
                        };
                        k::div_text("field-hint", txt)
                    })),
                    sk::input_sig("text", "", "Optional question or diagnostic note...", note),
                    k::div(
                        "flex wrap",
                        vec![
                            k::btn_dis(
                                "btn primary",
                                "Diagnose with AI",
                                Box::new(move || busy.get()),
                                "",
                                Box::new(move || {
                                    run_assistant("/api/v1/assistant/diagnose", topic_d.clone())
                                }),
                            ),
                            k::btn_dis(
                                "btn",
                                "Propose Fix + TV Alert",
                                Box::new(move || busy.get()),
                                "",
                                Box::new(move || {
                                    run_assistant("/api/v1/assistant/repair", topic_r.clone())
                                }),
                            ),
                            k::btn_dis(
                                "btn",
                                "Send TV Alert",
                                Box::new(move || busy.get()),
                                "",
                                Box::new(move || {
                                    if busy.get_untracked() {
                                        return;
                                    }
                                    let msg = note.get_untracked().trim().to_string();
                                    if msg.is_empty() {
                                        app.toast(
                                            "warn",
                                            "Enter a note before sending a TV Alert.",
                                        );
                                        return;
                                    }
                                    busy.set(true);
                                    spawn_req_res(
                                        "POST",
                                        "/api/v1/tv-alerts".to_string(),
                                        Some(json!({ "title": topic_tv, "message": msg })),
                                        Box::new(move |res| {
                                            let _ = busy.try_set(false);
                                            match res {
                                                Ok(_) => {
                                                    let _ = note.try_set(String::new());
                                                    app.toast("ok", "TV Alert sent");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => {
                                                    app.toast(
                                                        "danger",
                                                        crate::api::fmt_pre(
                                                            "TV Alert failed: ",
                                                            &e,
                                                        ),
                                                    );
                                                }
                                            }
                                        }),
                                    );
                                }),
                            ),
                        ],
                    ),
                    k::dyn_v(Box::new(move || {
                        let out = output.get();
                        if out.is_empty() {
                            sk::empty()
                        } else {
                            sk::pre_code(out)
                        }
                    })),
                ];

                modal_shell(
                    "backdrop",
                    "modal-card narrow",
                    "",
                    Box::new(move || app.help_ctx.set(None)),
                    vec![
                        k::div(
                            "",
                            vec![
                                h3_el("", crate::api::fmt_pre("Help & AI Assistant — ", &(topic))),
                                k::div_text(
                                    "card-sub",
                                    "Contextual diagnostics & remediation".to_string(),
                                ),
                            ],
                        ),
                        k::btn("btn sm", "Close", Box::new(move || app.help_ctx.set(None))),
                    ],
                    body,
                    None,
                )
            }))
        }),
    )
}

pub(crate) fn incident_str<'a>(inc: &'a Value, key: &str) -> &'a str {
    let top = s_field(inc, &[key]);
    if !top.is_empty() {
        return top;
    }
    inc.get("repair").map(|r| s_field(r, &[key])).unwrap_or("")
}

pub(crate) fn incident_pr_number(inc: &Value, pr_url: &str) -> i64 {
    let top = i_field(inc, &["pr_number"]);
    if top > 0 {
        return top;
    }
    let rep = inc
        .get("repair")
        .map(|r| i_field(r, &["pr_number"]))
        .unwrap_or(0);
    if rep > 0 {
        return rep;
    }
    if let Some((_, tail)) = pr_url.rsplit_once("/pull/") {
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<i64>() {
            if n > 0 {
                return n;
            }
        }
    }
    0
}

pub(crate) fn incident_has_pr(inc: &Value) -> (String, i64, bool) {
    let pr_url = incident_str(inc, "pr_url").to_string();
    let pr_number = incident_pr_number(inc, &pr_url);
    let has_pr = !pr_url.is_empty() || pr_number > 0;
    (pr_url, pr_number, has_pr)
}

pub(crate) fn is_reviewable_pr(status: &str, has_pr: bool) -> bool {
    has_pr
        && matches!(
            status,
            "pr_open" | "verifying" | "verified_pass" | "verified_fail" | "remediated"
        )
}

fn pr_merge_modal(app: AppState) -> AnyView {
    let busy = dom::sig_bool(false);
    let ack = dom::sig_bool(false);
    let phrase = dom::sig_str("");

    k::effect(Box::new(move || {
        if app.pr_merge_target.get().is_some() {
            ack.set(false);
            phrase.set(String::new());
            busy.set(false);
        }
    }));

    k::dyn_v(Box::new(move || {
        let Some(inc) = app.pr_merge_target.get() else {
            return sk::empty();
        };
        let id = s_field(&inc, &["id"]).to_string();
        let title = s_field(&inc, &["title", "summary", "error"]).to_string();
        let status = s_field(&inc, &["status"]).to_string();
        let branch = {
            let b = incident_str(&inc, "pr_branch");
            if b.is_empty() {
                incident_str(&inc, "branch").to_string()
            } else {
                b.to_string()
            }
        };
        let (pr_url, pr_number, has_pr) = incident_has_pr(&inc);
        let safe_pr_url = safe_http_url(&pr_url);
        let head_sha = incident_str(&inc, "head_sha").to_string();
        let blast_radius = incident_str(&inc, "blast_radius").to_string();
        let ver = inc.get("verification");
        let ver_status = ver
            .map(|v| s_field(v, &["status"]))
            .unwrap_or("")
            .to_string();
        let ver_summary = ver
            .map(|v| s_field(v, &["summary"]))
            .unwrap_or("")
            .to_string();
        let root_cause = inc
            .get("verdict")
            .map(|v| s_field(v, &["root_cause"]))
            .unwrap_or("")
            .to_string();

        let reviewable = is_reviewable_pr(&status, has_pr);
        let modal_title = if reviewable {
            "Review & Merge Remediation PR"
        } else {
            "Incident Diagnosis & Details"
        };
        let status_badge_cls = match status.as_str() {
            "verified_pass" | "pr_merged" | "deployed" | "resolved" => "badge ok",
            "pr_open" | "verifying" | "queued" | "researching" | "remediating" => "badge info",
            "failed" | "verified_fail" => "badge danger",
            _ => "badge warn",
        };
        let status_lbl = if status == "pr_merged" {
            "Merged · awaiting deploy".to_string()
        } else {
            crate::api::fmt_pre("Status: ", &(status))
        };
        let blast_cls = match blast_radius.as_str() {
            "high" => "badge danger",
            "medium" => "badge warn",
            _ => "badge info",
        };

        let can_retry = matches!(
            status.as_str(),
            "diagnosed" | "failed" | "verified_fail" | "needs_repo_auth"
        );
        let can_merge = has_pr && status == "verified_pass" && !head_sha.is_empty();
        let high_blast = can_merge && blast_radius == "high" && pr_number > 0;
        let expected_phrase = crate::api::fmt_pre("merge #", &(pr_number));
        let expected_for_btn = expected_phrase.clone();
        let wait_hint = if status == "pr_merged" {
            Some("PR merged; awaiting NAS build & deploy.")
        } else if has_pr && !can_merge {
            Some("Awaiting Mac PR verifier pass attestation before merge.")
        } else {
            None
        };

        let id_retry = id.clone();
        let id_merge = id;
        let sha_merge = head_sha;

        let mut head_left = vec![h3_el("", modal_title.to_string())];
        if !branch.is_empty() {
            head_left.push(k::div_text("card-sub sensitive-text", branch));
        }

        let mut summary_badges = vec![k::span(status_badge_cls, status_lbl)];
        if !blast_radius.is_empty() {
            summary_badges.push(k::span(
                blast_cls,
                crate::api::fmt_pre("Blast: ", &(blast_radius)),
            ));
        }
        if !ver_status.is_empty() {
            summary_badges.push(k::span(
                "badge mono",
                crate::api::fmt_pre("Verifier: ", &(ver_status)),
            ));
        }
        if let Some(url) = safe_pr_url {
            summary_badges.push(ext_link_btn(url, "Open PR"));
        }

        let mut summary_kids = Vec::new();
        if !title.is_empty() {
            summary_kids.push(dom::strong_cls("sensitive-text", title));
        }
        summary_kids.push(k::div("flex wrap", summary_badges));
        if !root_cause.is_empty() {
            summary_kids.push(k::div_text(
                "field-hint sensitive-text",
                crate::api::fmt_pre("Root cause: ", &(root_cause)),
            ));
        }
        if !ver_summary.is_empty() {
            summary_kids.push(k::div_text(
                "field-hint sensitive-text",
                crate::api::fmt_pre("Verification: ", &(ver_summary)),
            ));
        }

        let mut body = vec![
            k::div("subbox stack", summary_kids),
            sk::structured(inc, "", true),
        ];
        if let Some(hint) = wait_hint {
            body.push(k::div("banner info", vec![k::span("", hint.to_string())]));
        }
        if can_merge {
            let mut merge_kids = vec![k::check(
                "Confirm verification & blast-radius review before merging",
                ack,
            )];
            if high_blast {
                merge_kids.push(k::div(
                    "field",
                    vec![
                        k::span(
                            "field-label",
                            crate::api::fmt_wrap(
                                "High blast-radius guard — type \"",
                                &(expected_phrase),
                                "\" to confirm",
                            ),
                        ),
                        input_ph_str(expected_phrase, phrase),
                    ],
                ));
            }
            body.push(k::div("stack", merge_kids));
        }

        let foot = (can_retry || can_merge).then(|| {
            let mut btns = Vec::new();
            if can_retry {
                btns.push(k::btn_dis(
                    "btn",
                    "Retry Auto-Repair",
                    Box::new(move || busy.get()),
                    "",
                    Box::new(move || {
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/assistant/incidents/retry".to_string(),
                            Some(json!({ "id": id_retry })),
                            Some(busy),
                            "Auto-repair failed",
                            Box::new(move |_| {
                                let _ = app.pr_merge_target.try_set(None);
                                app.toast("ok", "Auto-repair queued");
                                app.trigger_refresh();
                            }),
                        );
                    }),
                ));
            }
            if can_merge {
                btns.push(k::btn_dis(
                    "btn primary",
                    "Approve & Merge",
                    Box::new(move || {
                        !ack.get()
                            || busy.get()
                            || (high_blast && phrase.get().trim() != expected_for_btn)
                    }),
                    "",
                    Box::new(move || {
                        let phrase_val = phrase.get_untracked().trim().to_string();
                        let mut body = json!({ "head_sha": sha_merge });
                        if !phrase_val.is_empty() {
                            body["confirm_phrase"] = json!(phrase_val);
                        }
                        spawn_req_cb(
                            app,
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/assistant/incidents/",
                                &(url_encode(&id_merge)),
                                "/merge",
                            ),
                            Some(body),
                            Some(busy),
                            "PR merge failed",
                            Box::new(move |_| {
                                let _ = app.pr_merge_target.try_set(None);
                                app.toast("ok", "PR merged");
                                app.trigger_refresh();
                            }),
                        );
                    }),
                ));
            }
            btns
        });

        modal_shell(
            "backdrop confirm-layer",
            "modal-card narrow",
            "",
            Box::new(move || {
                if !busy.get_untracked() {
                    app.pr_merge_target.set(None);
                }
            }),
            vec![
                k::div("", head_left),
                k::btn_dis(
                    "btn sm",
                    "Close",
                    Box::new(move || busy.get()),
                    "",
                    Box::new(move || {
                        if !busy.get_untracked() {
                            app.pr_merge_target.set(None);
                        }
                    }),
                ),
            ],
            body,
            foot,
        )
    }))
}

fn unified_delete_modal(app: AppState) -> AnyView {
    let preview = dom::sig_null();
    let preview_err = dom::sig_str("");
    let preview_loading = dom::sig_bool(false);
    let disk_ok = dom::sig_bool(false);
    let exec_blocked = dom::sig_bool(true);
    let del_digest = dom::sig_str("");
    let delete_files = dom::sig_bool(false);
    let add_exclusion = dom::sig_bool(false);
    let ack = dom::sig_bool(false);
    let busy = dom::sig_bool(false);

    k::effect(Box::new(move || {
        if let Some(target) = app.delete_target.get() {
            let dp = parse_delete_preview(
                &preview.get(),
                &preview_err.get(),
                preview_loading.get(),
                &target.ids,
            );
            disk_ok.set(dp.disk_delete_allowed);
            exec_blocked.set(dp.execute_disabled(delete_files.get()));
            del_digest.set(dp.review_digest);
        }
    }));

    let generation = RwSignal::new(0_u32);
    k::effect(Box::new(move || {
        let request = generation.get_untracked().wrapping_add(1);
        generation.set(request);
        if let Some(target) = app.delete_target.get() {
            delete_files.set(false);
            add_exclusion.set(false);
            ack.set(false);
            preview.set(Value::Null);
            preview_err.set(String::new());
            preview_loading.set(true);
            spawn_req_res(
                "POST",
                "/api/v1/library/bulk-delete/preview".to_string(),
                Some(json!({ "ids": target.ids })),
                Box::new(move |res| {
                    if generation.try_get_untracked() != Some(request) {
                        return;
                    }
                    match res {
                        Ok(v) => preview.set(v),
                        Err(e) => preview_err.set(e.to_string()),
                    }
                    preview_loading.set(false);
                }),
            );
        }
    }));

    k::show_if(
        Box::new(move || app.delete_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.delete_target.get() else {
                    return sk::empty();
                };
                let ids = target.ids.clone();
                let label = target.label.clone();
                let cnt = ids.len();

                let body = vec![
                    k::dyn_v(Box::new(move || {
                        let p = preview.get();
                        let err = preview_err.get();
                        let dp = parse_delete_preview(&p, &err, preview_loading.get(), &target.ids);
                        let (tone, lbl) = match dp.kind {
                            SafetyVerdictKind::VerifiedSafe => ("ok", "Safety: Verified Safe"),
                            SafetyVerdictKind::Protected => ("warn", "Safety: Protected"),
                            SafetyVerdictKind::Unknown => ("danger", "Safety: Unknown"),
                        };
                        let banner_cls = match dp.kind {
                            SafetyVerdictKind::VerifiedSafe => "banner ok",
                            SafetyVerdictKind::Protected => "banner warn",
                            SafetyVerdictKind::Unknown => "banner danger",
                        };
                        let mut kids = vec![div_role(
                            banner_cls,
                            if dp.kind == SafetyVerdictKind::VerifiedSafe {
                                "status"
                            } else {
                                "alert"
                            },
                            vec![
                                dom::status_badge(tone, lbl.to_string()),
                                k::span("fs-12 sensitive-text", dp.banner_text),
                            ],
                        )];
                        if !dp.review_digest.is_empty() {
                            kids.push(k::div_text(
                                "mono field-hint",
                                crate::api::fmt_pre("review_digest: ", &dp.review_digest),
                            ));
                        }
                        if !p.is_null() {
                            kids.push(sk::structured(p, "", true));
                        }
                        dom::el("stack g-8", kids)
                    })),
                    dom::check_ex(
                        "Also delete linked media files on disk (respects HnR/hardlink safety)",
                        Box::new(move || disk_ok.get() && delete_files.get()),
                        Box::new(move || !disk_ok.get()),
                        Box::new(move |checked| {
                            delete_files.set(disk_ok.get_untracked() && checked);
                        }),
                    ),
                    k::check("Add to import exclusion list", add_exclusion),
                    k::check("Confirm permanent removal from Monarr library", ack),
                ];

                let foot = vec![
                    k::btn_dis(
                        "btn",
                        "Cancel",
                        Box::new(move || busy.get()),
                        "",
                        Box::new(move || {
                            if !busy.get_untracked() {
                                app.delete_target.set(None);
                            }
                        }),
                    ),
                    k::btn_dis(
                        "btn danger",
                        "Delete Permanently",
                        Box::new(move || {
                            !ack.get() || busy.get() || preview_loading.get() || exec_blocked.get()
                        }),
                        "",
                        Box::new(move || {
                            let df = disk_ok.get_untracked() && delete_files.get_untracked();
                            let rd = del_digest.get_untracked();
                            let ex = add_exclusion.get_untracked();
                            if exec_blocked.get_untracked() || rd.is_empty() {
                                return;
                            }
                            let payload = json!({
                                "ids": ids,
                                "delete_files": df,
                                "add_import_exclusion": ex,
                                "review_digest": rd
                            });
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/library/bulk-delete".to_string(),
                                Some(payload),
                                Some(busy),
                                "Delete failed",
                                Box::new(move |report| {
                                    if opt_i_field(&report, &["failed_count"]) == Some(0)
                                        && i_field(&report, &["deleted_count"]) == cnt as i64
                                    {
                                        let _ = app.delete_target.try_set(None);
                                        let _ = app.detail_target.try_set(None);
                                        app.toast("ok", "Deleted from library");
                                    } else {
                                        let _ = ack.try_set(false);
                                        let _ = preview_err.try_set(
                                            "Removal incomplete. Review the library and reopen to refresh preview."
                                                .to_string(),
                                        );
                                        app.toast(
                                            "danger",
                                            "Removal incomplete. Review the library.",
                                        );
                                    }
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop confirm-layer",
                    "modal-card narrow",
                    "",
                    Box::new(move || {
                        if !busy.get_untracked() {
                            app.delete_target.set(None);
                        }
                    }),
                    vec![
                        k::div(
                            "",
                            vec![
                                view! { <h3>"Delete — "<span class="sensitive-text">{label.clone()}</span></h3> }.into_any(),
                                k::div_text(
                                    "card-sub",
                                    crate::api::fmt_suf(&(cnt), " catalog item(s) selected"),
                                ),
                            ],
                        ),
                        k::btn_dis(
                            "btn sm",
                            "Close",
                            Box::new(move || busy.get()),
                            "",
                            Box::new(move || {
                                if !busy.get_untracked() {
                                    app.delete_target.set(None);
                                }
                            }),
                        ),
                    ],
                    body,
                    Some(foot),
                )
            }))
        }),
    )
}

fn transfer_remove_modal(app: AppState) -> AnyView {
    let delete_policy = dom::sig_str("torrent_only");
    let ack = dom::sig_bool(false);
    let busy = dom::sig_bool(false);
    let audit_loading = dom::sig_bool(false);
    let audit_err = dom::sig_str("");
    let audit_matches = dom::sig_vals();
    let dry_run_preview = dom::sig_null();
    let dry_run_err = dom::sig_str("");
    let dry_run_busy = dom::sig_bool(false);
    let review_digest = dom::sig_str("");
    let policy_digest = dom::sig_str("");
    let remove_blocked = dom::sig_bool(true);
    let audit_epoch = RwSignal::new(0u64);
    let preview_epoch = RwSignal::new(0u64);
    let unavailable =
        move || busy.get() || audit_loading.get() || dry_run_busy.get() || remove_blocked.get();

    k::effect(Box::new(move || {
        let rows = audit_matches.get();
        let dr = dry_run_preview.get();
        let a_err = audit_err.get();
        let dr_err = dry_run_err.get();
        let loading = audit_loading.get() || dry_run_busy.get();
        remove_blocked
            .set(parse_transfer_remove_safety(&rows, &a_err, &dr, &dr_err, loading).remove_blocked);
    }));

    k::effect(Box::new(move || {
        audit_epoch.update(|n| *n = n.wrapping_add(1));
        let epoch = audit_epoch.get_untracked();
        if let Some(target) = app.transfer_remove_target.get() {
            delete_policy.set("torrent_only".to_string());
            ack.set(false);
            audit_err.set(String::new());
            dry_run_err.set(String::new());
            review_digest.set(String::new());
            audit_matches.set(Vec::new());
            audit_loading.set(true);
            let hashes = target.hashes.clone();
            spawn_req_res(
                "GET",
                "/api/v1/guardian/audit".to_string(),
                None,
                Box::new(move |res| {
                    if audit_epoch.try_get_untracked() != Some(epoch) {
                        return;
                    }
                    let _ = audit_loading.try_set(false);
                    match res {
                        Ok(v) => {
                            let _ = audit_err.try_set(String::new());
                            let entries = arr_field(&v, &["entries", "items", "transfers"]);
                            let matched: Vec<Value> = entries
                                .iter()
                                .filter(|e| {
                                    let h = s_field(e, &["info_hash", "hash"]);
                                    hashes.iter().any(|t| t.eq_ignore_ascii_case(h))
                                })
                                .cloned()
                                .collect();
                            let _ = audit_matches.try_set(matched);
                        }
                        Err(e) => {
                            let _ = audit_err.try_set(e.to_string());
                            let _ = audit_matches.try_set(Vec::new());
                        }
                    }
                }),
            );
        }
    }));

    k::effect(Box::new(move || {
        // Consent belongs to a single completed preview, even for A → B → A.
        preview_epoch.update(|n| *n = n.wrapping_add(1));
        let epoch = preview_epoch.get_untracked();
        ack.set(false);
        remove_blocked.set(true);
        dry_run_preview.set(Value::Null);
        let pol = delete_policy.get();
        let Some(target) = app.transfer_remove_target.get() else {
            dry_run_preview.set(Value::Null);
            dry_run_err.set(String::new());
            review_digest.set(String::new());
            policy_digest.set(String::new());
            return;
        };
        let hashes = target.hashes;
        if hashes.is_empty() {
            dry_run_preview.set(Value::Null);
            dry_run_err.set("No target transfer hashes specified.".to_string());
            review_digest.set(String::new());
            policy_digest.set(String::new());
            return;
        }
        dry_run_busy.set(true);
        dry_run_err.set(String::new());
        review_digest.set(String::new());
        policy_digest.set(String::new());
        spawn_req_res(
            "POST",
            "/api/v1/transfers/batch".to_string(),
            Some(json!({
                "hashes": hashes,
                "action": { "action": "remove", "delete_policy": pol },
                "dry_run": true
            })),
            Box::new(move |res| {
                if preview_epoch.try_get_untracked() != Some(epoch) {
                    return;
                }
                let _ = dry_run_busy.try_set(false);
                match res {
                    Ok(v) => {
                        let deleting = pol == "safe_hardlink";
                        let files = v.get("unshared_files_to_delete").and_then(Value::as_u64);
                        if v.get("delete_policy")
                            .is_some_and(|p| p.as_str() != Some(pol.as_str()))
                            || v.get("dry_run").is_some_and(|p| p.as_bool() != Some(true))
                            || (deleting && files.is_none())
                            || (!deleting && files.unwrap_or(0) != 0)
                            || v.get("files_to_remove").is_some_and(|names| {
                                names.as_array().map(|a| a.len() as u64) != files
                            })
                        {
                            let _ = dry_run_err.try_set(
                                "File impact could not be verified. Reopen the preview.".into(),
                            );
                            return;
                        }
                        let _ = dry_run_err.try_set(String::new());
                        let _ = review_digest
                            .try_set(s_field(&v, &["review_digest"]).trim().to_string());
                        let _ = policy_digest
                            .try_set(s_field(&v, &["policy_digest"]).trim().to_string());
                        let _ = dry_run_preview.try_set(v);
                    }
                    Err(e) => {
                        let _ = dry_run_err.try_set(e.to_string());
                        let _ = review_digest.try_set(String::new());
                        let _ = policy_digest.try_set(String::new());
                        let _ = dry_run_preview.try_set(Value::Null);
                    }
                }
            }),
        );
    }));

    k::show_if(
        Box::new(move || app.transfer_remove_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.transfer_remove_target.get() else {
                    return sk::empty();
                };
                let hashes = target.hashes.clone();
                let label = target.label.clone();
                let tracker = target.tracker.clone();
                let is_private = target.is_private;
                let count = hashes.len();

                let safety_ctx = k::dyn_v(Box::new(move || {
                    if audit_loading.get() || dry_run_busy.get() {
                        return k::div_text(
                            "subbox field-hint",
                            "Checking seeding requirements and shared files…".to_string(),
                        );
                    }
                    let mut rows = audit_matches.get();
                    let dr = dry_run_preview.get();
                    let a_err = audit_err.get();
                    let dr_err = dry_run_err.get();
                    let safety = parse_transfer_remove_safety(&rows, &a_err, &dr, &dr_err, false);
                    let hold_count = safety.hold_count;
                    let hardlink_files = safety.hardlink_files;
                    let hl_torrents = safety.hl_torrents;

                    let mut kids = Vec::new();
                    if safety.kind == SafetyVerdictKind::Unknown {
                        kids.push(div_role(
                            "banner danger",
                            "alert",
                            vec![
                                sk::status_badge("danger", "Safety: Unknown".to_string()),
                                k::span("sensitive-text", safety.unknown_reason.clone()),
                            ],
                        ));
                    }
                    if hold_count > 0 {
                        // Surface every reason even if the affected row is outside the first six.
                        for (hold, label, reason) in [
                            (RemovalHold::Seeding, "Seeding protected", "Keep seeding until the tracker’s hit-and-run (HnR) requirements are met."),
                            (RemovalHold::Tag, "Tag protection", "A protected tag or category blocks removal."),
                            (RemovalHold::Bonus, "Bonus points protected", "The tracker’s bonus-point retention rule keeps this transfer seeding."),
                        ] {
                            let matches = rows.iter().filter(|row| removal_hold(row) == Some(hold)).count();
                            if matches > 0 {
                                kids.push(div_role(
                                    "banner danger",
                                    "alert",
                                    vec![
                                        sk::status_badge("danger", format!("{label} ({matches})")),
                                        k::span("", reason.to_string()),
                                    ],
                                ));
                            }
                        }
                        rows.sort_by_key(|row| removal_hold(row).is_none());
                    }
                    if hardlink_files > 0 || hl_torrents > 0 {
                        kids.push(div_role(
                            "banner warn",
                            "status",
                            vec![
                                sk::status_badge(
                                    "warn",
                                    format!("Shared files ({hardlink_files})"),
                                ),
                                k::span(
                                    "",
                                    "Shared files remain on disk for your library and other transfers.".to_string(),
                                ),
                            ],
                        ));
                    }
                    if !rows.is_empty() {
                        let mut verdict_kids = vec![k::div_text(
                            "field-label",
                            "Guardian Safety Verdict".to_string(),
                        )];
                        for r in rows.into_iter().take(6) {
                            let nm = s_field(&r, &["name"]).to_string();
                            let cls = s_field(&r, &["classification"]).to_string();
                            let reason = s_field(&r, &["reason"]).to_string();
                            let hl = i_field(&r, &["shared_hardlinks"]).max(0);
                            let (tone, label) = match removal_hold(&r) {
                                Some(RemovalHold::Seeding) => ("danger", "Seeding required"),
                                Some(RemovalHold::Tag) => ("danger", "Protected tag or category"),
                                Some(RemovalHold::Bonus) => ("danger", "Bonus point retention"),
                                None => match cls.as_str() {
                                    "protected_hardlink" => ("warn", "Shared files"),
                                    "pending_reannounce" => ("info", "Waiting for tracker"),
                                    "unregistered" => ("warn", "Unregistered"),
                                    "eligible_for_prune" => ("info", "Eligible for review"),
                                    "active_downloading" => ("info", "Downloading"),
                                    _ => ("info", "Review required"),
                                },
                            };
                            verdict_kids.push(dom::el(
                                "row fs-12",
                                vec![
                                    dom::div_t("sensitive-text trunc f-1", nm),
                                    dom::status_badge(
                                        tone,
                                        if hl > 0 {
                                            format!("{label} · {hl} shared")
                                        } else {
                                            label.into()
                                        },
                                    ),
                                ],
                            ));
                            if !reason.is_empty() {
                                verdict_kids.push(k::div_text("field-hint sensitive-text", reason));
                            }
                        }
                        kids.push(dom::el("subbox stack g-4", verdict_kids));
                    }
                    if safety.kind == SafetyVerdictKind::VerifiedSafe
                        && hold_count == 0
                        && hardlink_files == 0
                        && hl_torrents == 0
                    {
                        kids.push(k::div_text(
                            "subbox field-hint",
                            "Checks passed. No outstanding seeding obligations or shared files reported.".to_string(),
                        ));
                    }
                    if hold_count == 0 && !dr.is_null() {
                        let preserved = i_field(
                            &dr,
                            &["hardlinks_preserved", "preserved_files", "shared_hardlinks"],
                        )
                        .max(0);
                        let unshared = i_field(
                            &dr,
                            &[
                                "unshared_files_to_delete",
                                "unshared_files",
                                "files_to_delete",
                            ],
                        )
                        .max(0);
                        let deleting = delete_policy.get() == "safe_hardlink";
                        let impact = if deleting {
                            let files = if unshared == 1 { "file" } else { "files" };
                            format!("{unshared} unshared {files} to delete · {preserved} shared hardlinks preserved")
                        } else {
                            "All files stay on disk. Seeding stops.".into()
                        };
                        kids.push(div_role(
                            if safety.remove_blocked || deleting {
                                "banner warn"
                            } else {
                                "banner info"
                            },
                            "status",
                            vec![k::strong(impact)],
                        ));
                        let note = s_field(&dr, &["summary", "message"]);
                        if !note.is_empty() {
                            kids.push(k::div_text("field-hint sensitive-text", note.into()));
                        }
                        let names = arr_field(&dr, &["files_to_remove"]);
                        if deleting && !names.is_empty() {
                            kids.push(dom::details_box(
                                "removal-files",
                                "",
                                dom::text("Review files to delete"),
                                names
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(|name| k::div_text("sensitive-text", name.into()))
                                    .collect(),
                            ));
                        }
                    }
                    if !safety.review_digest.is_empty() {
                        let mut txt = crate::api::fmt_pre("review: ", &safety.review_digest);
                        if !safety.policy_digest.is_empty() {
                            txt.push_str(" · policy: ");
                            txt.push_str(&safety.policy_digest);
                        }
                        kids.push(dom::details_box(
                            "removal-files",
                            "",
                            dom::text("Review receipt"),
                            vec![k::div_text("mono field-hint", txt)],
                        ));
                    }
                    dom::el("stack g-8", kids)
                }));

                let policy_box = dom::el(
                    "subbox stack g-8",
                    vec![
                        k::div_text(
                            "field-label",
                            "What should happen to the files?".to_string(),
                        ),
                        radio_row(
                            "transfer_remove_policy",
                            "torrent_only",
                            delete_policy,
                            vec![k::strong("Keep all files on disk".into())],
                        ),
                        radio_row(
                            "transfer_remove_policy",
                            "safe_hardlink",
                            delete_policy,
                            vec![k::strong("Delete unshared files only".into())],
                        ),
                    ],
                );

                let phase2 = check_dyn(
                    ack,
                    unavailable,
                    Box::new(move || {
                        let noun = if count == 1 { "transfer" } else { "transfers" };
                        if delete_policy.get() == "safe_hardlink" {
                            format!("I reviewed which files will be deleted when removing {count} {noun}.")
                        } else {
                            format!("Remove {count} {noun} and keep all files on disk.")
                        }
                    }),
                );

                let foot = vec![
                    k::btn_dis(
                        "btn",
                        "Cancel",
                        Box::new(move || busy.get()),
                        "",
                        Box::new(move || {
                            if !busy.get_untracked() {
                                app.transfer_remove_target.set(None);
                            }
                        }),
                    ),
                    dom::btn_dyn_boxed(
                        Box::new(|| "btn danger"),
                        Box::new(move || !ack.get() || unavailable()),
                        Box::new(move || {
                            if busy.get() {
                                "Removing…".into()
                            } else if delete_policy.get() == "torrent_only" {
                                "Remove and keep files".into()
                            } else if let Some(n) = dry_run_preview.with(|v| {
                                opt_i_field(
                                    v,
                                    &[
                                        "unshared_files_to_delete",
                                        "unshared_files",
                                        "files_to_delete",
                                    ],
                                )
                            }) {
                                if n == 1 {
                                    "Remove and delete 1 file".into()
                                } else {
                                    format!("Remove and delete {n} files")
                                }
                            } else {
                                "Remove and delete unshared files".into()
                            }
                        }),
                        Box::new(move || {
                            if !ack.get_untracked() || untrack(unavailable) {
                                return;
                            }
                            let epoch = preview_epoch.get_untracked();
                            ack.set(false);
                            let list = hashes.clone();
                            let cnt = list.len();
                            let pol = delete_policy.get_untracked();

                            let rd = review_digest.get_untracked();
                            let pd = policy_digest.get_untracked();
                            if rd.is_empty() || pd.is_empty() {
                                return;
                            }
                            let mut payload = json!({
                                "hashes": list,
                                "action": { "action": "remove", "delete_policy": pol },
                                "dry_run": false
                            });
                            if let Some(obj) = payload.as_object_mut() {
                                if !rd.is_empty() {
                                    obj.set_str("review_digest", &rd);
                                }
                                if !pd.is_empty() {
                                    obj.set_str("policy_digest", &pd);
                                }
                            }
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/transfers/batch".to_string(),
                                Some(payload),
                                Some(busy),
                                "Remove failed",
                                Box::new(move |result| {
                                    if preview_epoch.try_get_untracked() == Some(epoch) {
                                        app.transfer_remove_target.set(None);
                                        app.escape_tick.update(|n| *n += 1);
                                    }
                                    let held = !arr_field(&result, &["holds"]).is_empty()
                                        || result.get("ok").and_then(Value::as_bool) == Some(false);
                                    if held {
                                        app.toast("warn", "Removal incomplete. Review the transfer and remaining files.");
                                    } else {
                                        let n = i_field(&result, &["deleted_files"]);
                                        let noun = if cnt == 1 { "transfer" } else { "transfers" };
                                        let files = if n == 1 { "file" } else { "files" };
                                        app.toast(
                                            "ok",
                                            format!("Removed {cnt} {noun} · {n} {files} deleted"),
                                        );
                                    }
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop confirm-layer",
                    "modal-card narrow",
                    "Remove Transfer Confirmation",
                    Box::new(move || {
                        if !busy.get_untracked() {
                            app.transfer_remove_target.set(None);
                        }
                    }),
                    vec![
                        dom::el(
                            "mw-0",
                            vec![
                                h3_el(
                                    "sensitive-text trunc",
                                    crate::api::fmt_pre("Remove Transfer — ", &(label)),
                                ),
                                k::div_text(
                                    "card-sub sensitive-text",
                                    crate::api::sbuf!(
                                        count,
                                        if count == 1 {
                                            " transfer · "
                                        } else {
                                            " transfers · "
                                        },
                                        tracker,
                                        if is_private {
                                            " · Private Tracker"
                                        } else {
                                            ""
                                        }
                                    ),
                                ),
                            ],
                        ),
                        k::btn_dis(
                            "btn sm",
                            "Close",
                            Box::new(move || busy.get()),
                            "",
                            Box::new(move || {
                                if !busy.get_untracked() {
                                    app.transfer_remove_target.set(None);
                                }
                            }),
                        ),
                    ],
                    vec![policy_box, safety_ctx, phase2],
                    Some(foot),
                )
            }))
        }),
    )
}

#[cfg(test)]
mod detail_drawer_tests {
    use super::{format_node_label, is_node_monitor_eligible, node_card_title, node_status_badge};
    use crate::json_lite::json;

    #[test]
    fn video_node_labels_preserve_season_and_sxxexx() {
        assert_eq!(
            format_node_label(
                "tv",
                &json!({ "node_kind": "season", "index_number": 0, "secondary_index": null })
            ),
            "Specials"
        );
        assert_eq!(
            format_node_label(
                "tv",
                &json!({ "node_kind": "season", "index_number": 3, "secondary_index": null })
            ),
            "Season 3"
        );
        assert_eq!(
            format_node_label(
                "tv",
                &json!({ "node_kind": "episode", "index_number": 2, "secondary_index": 5 })
            ),
            "S02E05"
        );
        assert_eq!(
            format_node_label(
                "channel_feed",
                &json!({ "node_kind": "feed_entry", "index_number": 7, "secondary_index": null })
            ),
            "#7"
        );
    }

    #[test]
    fn nonvideo_nodes_render_exact_native_numbering_without_sxxexx_or_season() {
        let cases = [
            (
                "music",
                json!({ "node_kind": "album", "index_number": 1, "secondary_index": null, "title": "Kid A" }),
                "Album #1",
            ),
            (
                "music",
                json!({ "node_kind": "disc", "index_number": 2, "secondary_index": null, "title": "Disc 2" }),
                "Disc 2",
            ),
            (
                "music",
                json!({ "node_kind": "track", "index_number": 3, "secondary_index": 2, "title": "In Limbo" }),
                "Disc 2 · Track 03",
            ),
            (
                "book",
                json!({ "node_kind": "work", "index_number": 1, "secondary_index": null, "title": "Dune" }),
                "Work #1",
            ),
            (
                "book",
                json!({ "node_kind": "edition", "index_number": 2, "secondary_index": null, "title": "Deluxe Hardcover" }),
                "Edition #2",
            ),
            (
                "audiobook",
                json!({ "node_kind": "chapter", "index_number": 4, "secondary_index": 2, "title": "Part Two" }),
                "Part 2 · Ch 04",
            ),
            (
                "comic",
                json!({ "node_kind": "collection", "index_number": 1, "secondary_index": null, "title": "Omnibus" }),
                "Collection #1",
            ),
            (
                "comic",
                json!({ "node_kind": "issue", "index_number": 12, "secondary_index": 3, "title": "Issue 12" }),
                "Vol 3 · #12",
            ),
            (
                "manga",
                json!({ "node_kind": "volume", "index_number": 5, "secondary_index": null, "title": "Volume 5" }),
                "Vol 5",
            ),
            (
                "manga",
                json!({ "node_kind": "chapter", "index_number": 42, "secondary_index": 5, "title": "Chapter 42" }),
                "Vol 5 · Ch 42",
            ),
            (
                "music",
                json!({ "node_kind": "unknown_kind", "index_number": 1, "secondary_index": 2 }),
                "#1",
            ),
        ];

        for (item_kind, node, expected) in cases {
            let rendered = format_node_label(item_kind, &node);
            assert_eq!(rendered, expected);
            let lc = rendered.to_ascii_lowercase();
            assert!(
                !lc.contains("season"),
                "unexpected season label: {rendered}"
            );
            assert!(
                !(rendered.starts_with('S') && rendered.contains('E')),
                "unexpected SxxExx label: {rendered}"
            );
        }
    }

    #[test]
    fn node_monitor_eligibility_and_status_badges_respect_backend_fields() {
        assert!(!is_node_monitor_eligible("root", "node-root"));
        assert!(!is_node_monitor_eligible("track", ""));
        assert!(is_node_monitor_eligible("track", "track-1"));
        assert!(is_node_monitor_eligible("edition", "ed-1"));
        assert!(is_node_monitor_eligible("issue", "issue-1"));

        assert_eq!(
            node_status_badge(&json!({ "status": "wanted", "monitored": true }), true),
            ("ok", "Available")
        );
        assert_eq!(
            node_status_badge(&json!({ "status": "wanted", "monitored": false }), false),
            ("info", "Unmonitored")
        );
        assert_eq!(
            node_status_badge(
                &json!({ "status": "unmonitored", "monitored": true }),
                false
            ),
            ("info", "Unmonitored")
        );
        assert_eq!(
            node_status_badge(&json!({ "status": "wanted", "monitored": true }), false),
            ("warn", "Missing")
        );
        assert_eq!(node_card_title("music"), "Albums & Tracks");
        assert_eq!(node_card_title("tv"), "Seasons & Episodes");
    }
}

#[cfg(test)]
mod interactive_search_tests {
    use super::{
        channel_input_id, episode_search_target, isearch_payload, title_availability,
        youtube_grab_request, YouTubeTarget,
    };
    use crate::json_lite::json;

    #[test]
    fn youtube_downloads_keep_the_episode_and_never_bind_to_a_season() {
        let show = json!({"id":"show","kind":"tv","metadata_json":{"network":"YouTube Premium"}});
        let ep = json!({"id":"ep","node_kind":"episode","index_number":1,"secondary_index":2});
        let target = episode_search_target(&show, &ep, &[]);
        let video = json!({"video_id":"abcdefghijk","title":"Test Video"});
        let (path, body) = youtube_grab_request(
            target.youtube_target,
            &target.item_id,
            target.node_id.as_deref(),
            &video,
        )
        .unwrap();
        assert!(target.prefer_youtube);
        assert_eq!(path, "/api/v1/youtube/grab-wanted");
        assert_eq!(body["catalog_item_id"].as_str(), Some("show"));
        assert_eq!(body["node_id"].as_str(), Some("ep"));
        assert_eq!(
            body["video_url"].as_str(),
            Some("https://www.youtube.com/watch?v=abcdefghijk")
        );
        assert!(youtube_grab_request(YouTubeTarget::Episode, "show", None, &video).is_none());
        let season = episode_search_target(
            &show,
            &json!({"id":"season","node_kind":"season","index_number":1}),
            &[],
        );
        assert!(
            youtube_grab_request(season.youtube_target, "show", Some("season"), &video).is_none()
        );
        assert_eq!(
            youtube_grab_request(YouTubeTarget::Video, "feed", None, &video)
                .unwrap()
                .0,
            "/api/v1/youtube/grab"
        );
    }

    #[test]
    fn channel_form_accepts_only_stable_youtube_channel_ids() {
        let id = "UC1234567890abcdefghi-_J";
        assert_eq!(channel_input_id(id), Some(id));
        assert_eq!(
            channel_input_id(&format!(" https://www.youtube.com/channel/{id}/ ")),
            Some(id)
        );
        assert!(channel_input_id(&format!("https://example.org/channel/{id}")).is_none());
        assert!(channel_input_id("@creator").is_none());
    }

    #[test]
    fn youtube_availability_excludes_unmatched_files() {
        let data = json!({"youtube_automation":{"matched":1,"unmatched_files":6}});
        let nodes = [
            json!({"node_kind":"episode"}),
            json!({"node_kind":"episode"}),
        ];
        assert_eq!(
            title_availability(&data, &nodes, 7),
            "1 of 2 episodes available"
        );
    }
    #[test]
    fn single_special_search_keeps_parent_and_does_not_send_a_bare_group() {
        let show = crate::json_lite::json!({"id":"tv","kind":"tv","title":"1883","year":2021});
        let group = crate::json_lite::json!({"id":"g","node_kind":"special","index_number":0,"title":"Specials"});
        let ep = crate::json_lite::json!({"id":"e","node_kind":"episode","index_number":0,"secondary_index":1,"title":"The Road West"});
        let scoped = episode_search_target(&show, &group, &[ep]);
        assert_eq!(scoped.node_id.as_deref(), Some("e"));
        assert!(scoped.title.contains("1883 (2021) › S00E01"));
        assert!(scoped.query.is_empty());
        assert_eq!(
            isearch_payload("", scoped.node_id, true)["source"].as_str(),
            Some("youtube")
        );
    }
    use crate::json_lite::Value;

    #[test]
    fn interactive_search_payload_defaults_to_no_youtube_and_allows_explicit_opt_in() {
        let implicit = isearch_payload("Show S01E01", Some("node-1".to_string()), false);
        assert_eq!(
            implicit.get("include_youtube").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            implicit.get("query").and_then(Value::as_str),
            Some("Show S01E01")
        );
        assert_eq!(
            implicit.get("node_id").and_then(Value::as_str),
            Some("node-1")
        );

        let explicit = isearch_payload("Show S01E01", None, true);
        assert_eq!(
            explicit.get("include_youtube").and_then(Value::as_bool),
            Some(true)
        );
        assert!(explicit.get("node_id").is_some_and(Value::is_null));
    }
}

#[cfg(test)]
mod provenance_verdict_tests {
    use super::{
        parse_delete_preview, parse_provenance_summary, parse_transfer_remove_safety,
        safety_badge_spec, SafetyVerdictKind,
    };
    use crate::json_lite::{json, Value};

    #[test]
    fn provenance_summary_classifies_protected_ambiguous_unavailable_and_safe() {
        // 1. Protected seed (HnR lock + hardlinks)
        let protected = json!({
            "item": { "id": "m1", "title": "Protected Movie" },
            "transfers": [{
                "binding": {
                    "release_title": "Movie.2025.REMUX",
                    "info_hash": "deadbeef01",
                    "state": "seeding",
                    "hnr_protected": true,
                    "blocklisted": false
                },
                "live_transfer": {
                    "state": "seeding",
                    "progress": 1.0,
                    "ratio": 0.45,
                    "tracker_domain": "priv.example"
                }
            }],
            "files": [{
                "path": "/media/Protected.mkv",
                "size_bytes": 1024,
                "nlink": 2,
                "sibling_info_hashes": ["deadbeef02"],
                "quality_label": "Bluray-1080p",
                "safety": {
                    "safe_to_delete_file": false,
                    "safe_to_transcode_in_place": false,
                    "hardlink_count": 2,
                    "hnr_locked": true,
                    "reasons": ["Active HnR obligation; 2 hardlinks"]
                }
            }],
            "overall_safety": {
                "safe_to_delete_file": false,
                "safe_to_transcode_in_place": false,
                "hardlink_count": 2,
                "hnr_locked": true,
                "reasons": ["Active HnR lock (min seed remaining)"]
            },
            "explain_summary": "Protected by HnR rule"
        });
        let p_sum = parse_provenance_summary(&protected, None, false);
        assert_eq!(p_sum.overall.kind, SafetyVerdictKind::Protected);
        assert!(p_sum.delete_action_disabled);
        assert!(!p_sum.overall.safe_to_transcode_in_place);
        assert_eq!(
            safety_badge_spec(&p_sum.overall, false),
            ("danger", "Safety: HnR Protected")
        );
        assert_eq!(p_sum.transfers.len(), 1);
        assert!(p_sum.transfers[0].has_live);
        assert_eq!(p_sum.transfers[0].live_state, "seeding");
        assert!(p_sum.transfers[0]
            .live_detail
            .contains("100% · R0.45 · priv.example"));
        assert_eq!(p_sum.files[0].sibling_count, 1);

        // 2. Ambiguous mirror (never safe -> Unknown)
        let ambiguous = json!({
            "transfers": [{
                "binding": { "release_title": "Mirror.A", "info_hash": "aa11", "state": "bound", "hnr_protected": false },
                "live_transfer": { "state": "seeding", "progress": 1.0, "ratio": 1.5 }
            }],
            "files": [{
                "path": "/media/Ambiguous.mkv",
                "size_bytes": 2048,
                "nlink": 1,
                "sibling_info_hashes": ["aa11", "bb22"],
                "safety": {
                    "safe_to_delete_file": false,
                    "safe_to_transcode_in_place": false,
                    "hardlink_count": 1,
                    "hnr_locked": false,
                    "reasons": ["ambiguous mirror ownership: multiple info_hashes share target"]
                }
            }],
            "overall_safety": {
                "safe_to_delete_file": false,
                "safe_to_transcode_in_place": false,
                "hardlink_count": 1,
                "hnr_locked": false,
                "reasons": ["ambiguous mirror ownership"]
            }
        });
        let a_sum = parse_provenance_summary(&ambiguous, None, false);
        assert_eq!(a_sum.overall.kind, SafetyVerdictKind::Unknown);
        assert!(a_sum.delete_action_disabled);
        assert!(!a_sum.overall.safe_to_delete_file);
        assert_eq!(
            safety_badge_spec(&a_sum.overall, false),
            ("warn", "Safety: Unknown")
        );

        // 3. Unavailable inventory (HTTP error and missing overall_safety / offline live_transfer)
        let err_sum =
            parse_provenance_summary(&Value::Null, Some("503 inventory unavailable"), false);
        assert_eq!(err_sum.overall.kind, SafetyVerdictKind::Unknown);
        assert!(err_sum.delete_action_disabled);
        assert_eq!(err_sum.overall.reasons, vec!["503 inventory unavailable"]);

        let missing_live = json!({
            "transfers": [{
                "binding": { "release_title": "Offline.Release", "info_hash": "cc33", "state": "bound", "hnr_protected": false },
                "live_transfer": null
            }],
            "files": [{
                "path": "/media/Offline.mkv",
                "size_bytes": 512,
                "nlink": 1,
                "sibling_info_hashes": []
            }]
        });
        let u_sum = parse_provenance_summary(&missing_live, None, false);
        assert_eq!(u_sum.overall.kind, SafetyVerdictKind::Unknown);
        assert!(u_sum.delete_action_disabled);
        assert!(!u_sum.transfers[0].has_live);
        assert_eq!(u_sum.transfers[0].live_state, "Unavailable");

        // 4. Verified safe file
        let safe = json!({
            "transfers": [{
                "binding": { "release_title": "Safe.2025.1080p", "info_hash": "dd44", "state": "imported", "hnr_protected": false },
                "live_transfer": { "state": "completed", "progress": 1.0, "ratio": 2.25 }
            }],
            "files": [{
                "path": "/media/Safe.mkv",
                "size_bytes": 4096,
                "nlink": 1,
                "sibling_info_hashes": [],
                "safety": {
                    "safe_to_delete_file": true,
                    "safe_to_transcode_in_place": true,
                    "hardlink_count": 1,
                    "hnr_locked": false,
                    "reasons": []
                }
            }],
            "overall_safety": {
                "safe_to_delete_file": true,
                "safe_to_transcode_in_place": true,
                "hardlink_count": 1,
                "hnr_locked": false,
                "reasons": []
            }
        });
        let s_sum = parse_provenance_summary(&safe, None, false);
        assert_eq!(s_sum.overall.kind, SafetyVerdictKind::VerifiedSafe);
        assert!(!s_sum.delete_action_disabled);
        assert!(s_sum.overall.safe_to_delete_file);
        assert!(s_sum.overall.safe_to_transcode_in_place);
        assert_eq!(
            safety_badge_spec(&s_sum.overall, false),
            ("ok", "Safety: Verified Safe")
        );
    }

    #[test]
    fn matching_guardian_hnr_hold_blocks_removal_even_without_a_preview_receipt() {
        let rows = [json!({
            "classification": "protected_hn_r",
            "reason": "Seed time remaining"
        })];
        for (preview, error) in [
            (Value::Null, "denied"),
            (json!({"ok": false}), ""),
            (
                json!({"safe_to_remove": true, "review_digest": "r", "policy_digest": "p"}),
                "",
            ),
        ] {
            let result = parse_transfer_remove_safety(&rows, "", &preview, error, false);
            assert_eq!(result.kind, SafetyVerdictKind::Protected);
            assert_eq!(result.hold_count, 1);
            assert!(result.remove_blocked && result.unknown_reason.is_empty());
            assert!(result.review_digest.is_empty() && result.policy_digest.is_empty());
        }

        for result in [
            parse_transfer_remove_safety(&rows, "audit offline", &Value::Null, "denied", false),
            parse_transfer_remove_safety(&[], "", &Value::Null, "HnR obligation active", false),
        ] {
            assert_eq!(result.kind, SafetyVerdictKind::Unknown);
            assert_eq!(result.hold_count, 0);
            assert!(result.remove_blocked);
            assert!(result.review_digest.is_empty() && result.policy_digest.is_empty());
        }
    }

    #[test]
    fn tag_and_bonus_holds_are_explicit_and_never_grant_consent() {
        let rows = [
            json!({"classification":"protected_tag"}),
            json!({"classification":"protected_bonus"}),
            json!({"classification":"protected_hardlink","shared_hardlinks":1}),
        ];
        let denied = parse_transfer_remove_safety(&rows, "", &Value::Null, "denied", false);
        assert_eq!(denied.kind, SafetyVerdictKind::Protected);
        assert_eq!(denied.hold_count, 2);
        assert!(denied.remove_blocked && denied.unknown_reason.is_empty());
        let stale = json!({"safe_to_remove":true,"review_digest":"r","policy_digest":"p"});
        let review = parse_transfer_remove_safety(&rows, "", &stale, "", false);
        assert!(
            review.remove_blocked
                && review.review_digest.is_empty()
                && review.policy_digest.is_empty()
        );
        let unavailable =
            parse_transfer_remove_safety(&rows, "offline", &Value::Null, "denied", false);
        assert_eq!(unavailable.kind, SafetyVerdictKind::Unknown);
        assert!(unavailable.remove_blocked);
    }

    #[test]
    fn removal_requires_clearance_for_each_target_even_with_receipts() {
        for (permission, blocked) in [
            ("known_safe", false),
            ("protected", true),
            ("unknown", true),
        ] {
            let result = json!({
                "ok": true,
                "policy_digest": "policy",
                "review_digest": "preview",
                "target_results": [{"permissions":{"detach":"known_safe"}},{"permissions":{"detach":permission}}]
            });
            assert_eq!(
                parse_transfer_remove_safety(&[], "", &result, "", false).remove_blocked,
                blocked
            );
        }
    }

    #[test]
    fn delete_preview_and_transfer_remove_fail_closed_and_capture_digest() {
        let ids = vec!["one".to_string(), "two".to_string()];
        let items = json!([
            {"catalog_item_id":"one", "files":[], "linked_transfers":[], "disposition":"known_safe"},
            {"catalog_item_id":"two", "files":[], "linked_transfers":[], "disposition":"known_safe"}
        ]);
        let protected = json!({
            "items": items.clone(),
            "disposition": "protected",
            "db_only_allowed": true,
            "review_digest": "digest-del-1"
        });
        let dp = parse_delete_preview(&protected, "", false, &ids);
        assert_eq!(dp.kind, SafetyVerdictKind::Protected);
        assert!(dp.execute_disabled(true));
        assert!(!dp.execute_disabled(false));
        assert_eq!(dp.review_digest, "digest-del-1");

        let safe = json!({
            "items": items,
            "disposition": "known_safe",
            "db_only_allowed": true,
            "review_digest": "digest-del-2"
        });
        assert!(!parse_delete_preview(&safe, "", false, &ids).execute_disabled(true));
        for unavailable in [
            parse_delete_preview(&Value::Null, "timeout", false, &ids),
            parse_delete_preview(&json!({}), "", false, &ids),
            parse_delete_preview(&safe, "", true, &ids),
            parse_delete_preview(&safe, "", false, &ids[..1]),
            parse_delete_preview(&safe, "", false, &["two".into(), "one".into()]),
        ] {
            assert_eq!(unavailable.kind, SafetyVerdictKind::Unknown);
            assert!(unavailable.execute_disabled(true));
            assert!(unavailable.execute_disabled(false));
        }

        let audit_err =
            parse_transfer_remove_safety(&[], "guardian offline", &Value::Null, "", false);
        assert_eq!(audit_err.kind, SafetyVerdictKind::Unknown);
        assert!(audit_err.remove_blocked);

        let missing_pd = parse_transfer_remove_safety(
            &[],
            "",
            &json!({ "safe_to_remove": true, "review_digest": "digest-tr-9" }),
            "",
            false,
        );
        assert_eq!(missing_pd.kind, SafetyVerdictKind::Unknown);
        assert!(missing_pd.remove_blocked);

        let safe_dr = parse_transfer_remove_safety(
            &[],
            "",
            &json!({
                "safe_to_remove": true,
                "review_digest": "digest-tr-9",
                "policy_digest": "policy-tr-1"
            }),
            "",
            false,
        );
        assert_eq!(safe_dr.kind, SafetyVerdictKind::VerifiedSafe);
        assert!(!safe_dr.remove_blocked);
        assert_eq!(safe_dr.review_digest, "digest-tr-9");
        assert_eq!(safe_dr.policy_digest, "policy-tr-1");
    }
}
