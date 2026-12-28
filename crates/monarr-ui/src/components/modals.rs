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
mod channels;
mod episodes;
mod interactive_search;
mod removal;
mod search_reasons;
mod title_info;
mod transfer_removal;

pub(crate) use episodes::MONITOR_STRATEGIES;

fn meta_bool(meta: &Value, k1: &str, k2: &str, default: bool) -> bool {
    meta.get(k1)
        .or_else(|| meta.get(k2))
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn count_duplicate_groups(kind: &str, files: &[Value]) -> usize {
    if !matches!(kind, "tv" | "movie") {
        return 0;
    }
    let mut seen_inodes = std::collections::BTreeSet::<(i64, i64)>::new();
    let mut tv_counts = std::collections::BTreeMap::<&str, usize>::new();
    let mut movie_files = 0usize;
    for f in files {
        let (dev, ino) = (i_field(f, &["dev"]), i_field(f, &["ino"]));
        if dev > 0 && ino > 0 && !seen_inodes.insert((dev, ino)) {
            continue;
        }
        let nodes = arr_field(f, &["node_ids"]);
        if kind == "tv" {
            if let [only] = nodes {
                if let Some(id) = only.as_str().filter(|s| !s.is_empty()) {
                    *tv_counts.entry(id).or_default() += 1;
                }
            }
        } else if nodes.is_empty() {
            movie_files += 1;
        }
    }
    if kind == "tv" {
        tv_counts.values().filter(|&&n| n >= 2).count()
    } else {
        usize::from(movie_files >= 2)
    }
}

#[inline(never)]
pub fn global_modals() -> AnyView {
    let app = expect_context::<AppState>();
    vec![
        detail_drawer(app),
        interactive_search::modal(app),
        find_add_modal(app),
        help_assistant_modal(app),
        pr_merge_modal(app),
        removal::dialog(app),
        transfer_removal::dialog(app),
    ]
    .into_any()
}

fn drawer_shell(on_close: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
    view! {
        <div class="drawer-backdrop" on:click=move |_| on_close()>
            <aside
                class="drawer-panel wide title-drawer"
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
    let db_only_allowed = kind != SafetyVerdictKind::Unknown
        && b_field(p, &["db_only_allowed"])
        && items.iter().all(|i| {
            !b_field(i, &["mutations_locked"]) && i["db_only_allowed"].as_bool() != Some(false)
        });
    DeletePreviewUi {
        kind,
        db_only_allowed,
        disk_delete_allowed: db_only_allowed
            && kind == SafetyVerdictKind::VerifiedSafe
            && items.iter().all(|item| {
                !b_field(item, &["mutations_locked"])
                    && i_field(item, &["protected_file_count"]) == 0
                    && arr_field(item, &["files"]).iter().all(|file| {
                        file["safe_to_delete"].as_bool() == Some(true)
                            && file["hnr_locked"].as_bool() == Some(false)
                            && file["size_bytes"].as_u64().is_some()
                            && !s_field(file, &["path"]).trim().is_empty()
                    })
            }),
        review_digest: review_digest.to_string(),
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

// The general audit describes automatic retention. Only an explicit review
// of this one empty transfer can clear its bonus hold for queue removal.
fn reviewed_empty_transfer(rows: &[Value], preview: &Value) -> bool {
    let ([row], [hash], [target]) = (
        rows,
        arr_field(preview, &["hashes"]),
        arr_field(preview, &["target_results"]),
    ) else {
        return false;
    };
    let Some(hash) = hash.as_str().filter(|h| !h.trim().is_empty()) else {
        return false;
    };
    let empty_eligible_class = removal_hold(row) == Some(RemovalHold::Bonus)
        || matches!(
            s_field(row, &["classification"]),
            "active_downloading" | "unregistered" | "pending_reannounce"
        );
    empty_eligible_class
        && !b_field(row, &["hnr_protected"])
        && hash.eq_ignore_ascii_case(s_field(row, &["info_hash", "hash"]))
        && hash.eq_ignore_ascii_case(s_field(target, &["info_hash"]))
        && target
            .pointer("/permissions/detach")
            .and_then(Value::as_str)
            == Some("known_safe")
        && b_field(preview, &["ok"])
        && b_field(preview, &["dry_run"])
        && s_field(preview, &["delete_policy"]) == "torrent_only"
        && preview["unshared_files_to_delete"].as_u64() == Some(0)
        && preview["holds"].as_array().is_some_and(Vec::is_empty)
        && !s_field(preview, &["review_digest"]).trim().is_empty()
        && !s_field(preview, &["policy_digest"]).trim().is_empty()
}

#[inline(never)]
fn parse_transfer_remove_safety(
    rows: &[Value],
    audit_err: &str,
    dry_run: &Value,
    dry_run_err: &str,
    loading: bool,
) -> TransferRemoveSafetyUi {
    let marked_empty = b_field(dry_run, &["verified_empty_queue"]);
    let empty_review = marked_empty
        && !loading
        && audit_err.trim().is_empty()
        && dry_run_err.trim().is_empty()
        && reviewed_empty_transfer(rows, dry_run);
    let hold_count = if empty_review {
        0
    } else {
        rows.iter().filter_map(removal_hold).count()
    };
    // A matching Guardian hold blocks removal even when the preview is denied
    // without a receipt. Only a successful audit can establish the hold.
    let guardian_hold = !loading && audit_err.trim().is_empty() && hold_count > 0;
    if !audit_err.trim().is_empty() || (!guardian_hold && !dry_run_err.trim().is_empty()) {
        let audit_failed = !audit_err.trim().is_empty();
        let err = if audit_failed {
            audit_err.trim()
        } else {
            dry_run_err.trim()
        };
        let is_policy = !audit_failed
            && crate::api::classify_preview_error(err)
                == crate::api::PreviewErrorKind::PolicyProtected;
        return TransferRemoveSafetyUi {
            kind: if is_policy {
                SafetyVerdictKind::Protected
            } else {
                SafetyVerdictKind::Unknown
            },
            hold_count: 0,
            hardlink_files: 0,
            hl_torrents: 0,
            remove_blocked: true,
            review_digest: String::new(),
            policy_digest: String::new(),
            unknown_reason: crate::api::fmt_pre(
                if is_policy {
                    "Safety Protected: "
                } else {
                    "Safety Unknown: "
                },
                err,
            ),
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

    let missing_mount_for_delete = matches!(
        s_field(dry_run, &["delete_policy"]),
        "safe_hardlink" | "force_delete"
    ) && arr_field(dry_run, &["decisions"])
        .iter()
        .any(|d| d.pointer("/facts/mount/exists").and_then(Value::as_bool) == Some(false));
    if missing_mount_for_delete {
        return TransferRemoveSafetyUi {
            kind: SafetyVerdictKind::Protected,
            hold_count,
            hardlink_files,
            hl_torrents,
            remove_blocked: true,
            review_digest: String::new(),
            policy_digest: String::new(),
            unknown_reason: "Safety Protected: The save folder is not mounted or does not exist on disk yet. Choose “Keep all files on disk” to remove only the transfer entry, or check your storage mount.".into(),
        };
    }

    let targets = arr_field(dry_run, &["target_results"]);
    let unsafe_target = targets.iter().any(|target| {
        target
            .pointer("/permissions/detach")
            .and_then(Value::as_str)
            != Some("known_safe")
    });
    let dr_unknown = row_unknown
        || (marked_empty && !empty_review)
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

fn video_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "tv" | "series" | "show" | "shows" => Some("tv"),
        "movie" | "movies" | "film" | "films" => Some("movie"),
        _ => None,
    }
}

fn node_card_title(item_kind: &str) -> String {
    match item_kind.trim().to_ascii_lowercase().as_str() {
        "movie" | "movies" | "film" | "films" => "Overview".to_string(),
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
        .query_selector(".title-drawer .drawer-body")
        .ok()?
}

// A newly linked series can still have the original TV network. The drawer
// header and every episode search must follow the same source as provenance.
fn drawer_item(data: &Value) -> Value {
    let mut item = data["item"].clone();
    if YouTubeTarget::for_item(s_field(&item, &["kind"]), false) == YouTubeTarget::Series
        && ((data["youtube_automation"].is_object()
            && data["youtube_automation"]["supplemental"].as_bool() != Some(true))
            || arr_field(data, &["official_youtube_channels"])
                .iter()
                .filter_map(Value::as_str)
                .any(valid_channel_id))
    {
        item["is_youtube"] = json!(true);
    }
    item
}

// Catalog coverage, file inventory and transfer state describe different things.
// A partial season may already be playable while another episode is on hold.
fn title_availability(
    data: &Value,
    nodes: &[Value],
    files: usize,
) -> (String, Option<(usize, usize)>) {
    let item = &data["item"];
    if let Some(matched) = data["youtube_automation"]["matched"].as_u64() {
        let total = nodes
            .iter()
            .filter(|n| s_field(n, &["node_kind"]) == "episode")
            .count();
        if total > 0 {
            return (
                format!("{matched} of {total} episodes available"),
                Some((matched as usize, total)),
            );
        }
    }
    let covered = arr_field(&data["coverage"], &["covered"]);
    let total = covered.len() + arr_field(&data["coverage"], &["missing"]).len();
    if total > 0 {
        let have = covered.len();
        return (
            format!("{have} of {total} entries available"),
            Some((have, total)),
        );
    }
    let mut total = 0;
    let mut have = 0;
    for node in nodes {
        if episodes::is_episode(node) {
            total += 1;
            if episodes::available(node, false) {
                have += 1;
            }
        }
    }
    if total > 0 {
        return (
            format!("{have} of {total} episodes available"),
            Some((have, total)),
        );
    }
    let label = match s_field(item, &["status"]) {
        "available" => "Available".into(),
        "partial" | "partially_available" => "Partially available".into(),
        _ if files == 0 => "No linked files".into(),
        _ if files == 1 => "1 linked file".into(),
        _ => format!("{files} linked files"),
    };
    (label, None)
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
        (
            "Automatic downloads are off for this title.",
            "Change monitoring",
            "edit",
        )
    } else {
        ("Use Interactive Search to choose a download.", "", "")
    }
}

fn title_delete_action_spec(protected: bool) -> (&'static str, &'static str, &'static str) {
    if protected {
        (
            "btn warning item-delete",
            "Untrack…",
            "File deletion is blocked; review library removal options",
        )
    } else {
        (
            "btn danger item-delete",
            "Delete",
            "Remove from library or delete files",
        )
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
        title_availability(&data, arr_field(&data, &["nodes"]), 1).0,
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
    let episode_panel = episodes::PanelState::new();
    let can_play = Memo::new(move |_| app.module_active("media-server"));
    let active_tab = dom::sig_str("overview");
    let mon_edit = dom::sig_bool(true);
    let prof_edit = dom::sig_str("default");
    let bucket_edit = dom::sig_str("");
    let series_type_edit = dom::sig_str("standard");
    let season_folder_edit = dom::sig_bool(true);
    let monitor_new_edit = dom::sig_str("all");
    let monitor_specials_edit = dom::sig_bool(false);
    let scene_num_edit = dom::sig_bool(false);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        request_epoch.update(|n| *n += 1);
        let epoch = request_epoch.get_untracked();
        if let Some(target) = app.detail_target.get() {
            let changed = current_id.get_untracked() != target.item_id;
            if changed {
                active_tab.set(target.initial_tab.clone());
                title_lookup.set_value(None);
                episode_panel.clear();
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
                                let _ = prof_edit.try_set(
                                    if qp.is_empty() {
                                        catalog_entry::default_catalog_profile(s_field(
                                            item,
                                            &["kind"],
                                        ))
                                    } else {
                                        qp
                                    }
                                    .to_string(),
                                );
                                let _ =
                                    bucket_edit.try_set(s_field(item, &["bucket_id"]).to_string());
                                let meta = &item["metadata_json"];
                                let st_raw = s_field(meta, &["series_type", "seriesType"])
                                    .trim()
                                    .to_ascii_lowercase();
                                let _ = series_type_edit.try_set(match st_raw.as_str() {
                                    "daily" => "daily".into(),
                                    "anime" => "anime".into(),
                                    _ => "standard".into(),
                                });
                                let _ = season_folder_edit.try_set(meta_bool(
                                    meta,
                                    "season_folder",
                                    "seasonFolder",
                                    true,
                                ));
                                let mni = s_field(meta, &["monitor_new_items", "monitorNewItems"]);
                                let _ = monitor_new_edit.try_set(
                                    if mni.trim().eq_ignore_ascii_case("none") {
                                        "none"
                                    } else {
                                        "all"
                                    }
                                    .into(),
                                );
                                let _ = monitor_specials_edit.try_set(meta_bool(
                                    meta,
                                    "monitor_specials",
                                    "monitorSpecials",
                                    false,
                                ));
                                let _ = scene_num_edit.try_set(meta_bool(
                                    meta,
                                    "use_scene_numbering",
                                    "useSceneNumbering",
                                    false,
                                ));
                            }
                            let item_kind = s_field(&v["item"], &["kind"]);
                            let item_kind = video_kind(item_kind).unwrap_or(item_kind);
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
                let item = drawer_item(&data);
                let title = s_field(&item, &["title"]).to_string();
                let display_title = if title.is_empty() {
                    item_id.clone()
                } else {
                    title
                };
                let kind = s_field(&item, &["kind"]);
                let kind = video_kind(kind).unwrap_or(kind).to_owned();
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
                // A video root represents the title already shown in the header.
                let mut nodes = arr_field(&data, &["nodes"]).to_vec();
                if video_kind(&kind).is_some() {
                    nodes.retain(|node| s_field(node, &["node_kind"]) != "root");
                }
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
                let has_files = !raw_files.is_empty();
                let max_nlink = summary.overall.hardlink_count;
                let shared_count = raw_files
                    .iter()
                    .filter(|f| i_field(f, &["nlink"]) > 1)
                    .count();
                let item_sv = StoredValue::new(item.clone());
                let source_art = StoredValue::new((poster.clone(), fanart));
                let (_, media_type) = crate::components::media_kind::kind_badge_spec(&item);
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
                let (del_cls, del_label, del_title) = title_delete_action_spec(del_protected);

                let id_for_search = item_id.clone();
                let title_for_search = display_title.clone();
                let dup_groups = count_duplicate_groups(&kind, &raw_files);
                let title_for_dups = display_title.clone();
                let prefer_youtube = youtube_default(&item);
                let youtube_target = YouTubeTarget::for_item(&kind, false);
                let is_series = youtube_target == YouTubeTarget::Series;
                let youtube_series = is_series && prefer_youtube;
                let id_for_del = item_id.clone();
                let title_for_del = display_title.clone();
                let id_for_art = StoredValue::new(item_id.clone());
                let id_for_save = StoredValue::new(item_id.clone());
                let ext_ids_sv = StoredValue::new(ext_ids.clone());

                let mut identity = vec![
                    h2_cls("item-title", vec![dom::sensitive(display_title.clone())]),
                    dom::el(
                        "item-meta",
                        vec![
                            dom::span_t("card-sub", year_label),
                            dom::span_kids(
                                "item-watch",
                                vec![
                                    dom::icon(
                                        if monitored {
                                            IconKind::Eye
                                        } else {
                                            IconKind::EyeOff
                                        },
                                        15,
                                    ),
                                    dom::text(watching),
                                ],
                            ),
                        ],
                    ),
                ];
                let mut filled = i64::from(item.is_null() || !raw_files.is_empty()) * 100;
                if !item.is_null() {
                    let (label, progress) = title_availability(&data, &nodes, raw_files.len());
                    if let Some((have, total)) = progress {
                        // Nearly there must not look finished.
                        filled = (i64::from(have >= total) * 100)
                            .max((have as i64 * 100 / (total as i64).max(1)).min(99));
                    }
                    let mut summary = vec![dom::strong_t(label)];
                    if let Some((have, total)) = progress {
                        // The adjacent text is the accessible equivalent of the bar.
                        summary.push(
                            view! {
                                <progress aria-hidden="true" class:complete=have==total
                                    value=have.to_string() max=total.to_string()></progress>
                            }
                            .into_any(),
                        );
                    }
                    if dup_groups > 0 {
                        summary.push(dom::btn_kids(
                            "btn sm",
                            "Open duplicate cleanup".into(),
                            "Open duplicate cleanup".into(),
                            Box::new(move || {
                                app.duplicates_search.set(title_for_dups.clone());
                                app.detail_target.set(None);
                                app.navigate(crate::state::Route::Library(
                                    crate::state::LibraryTab::Duplicates,
                                ));
                            }),
                            vec![
                                dom::icon(IconKind::Layers, 16),
                                dom::span_t("", format!("Duplicates ({dup_groups})")),
                            ],
                        ));
                    }
                    identity.push(dom::el("item-availability", summary));
                }
                let head = k::div(
                    "drawer-head item-head",
                    vec![
                        if poster.is_empty() {
                            sk::empty()
                        } else {
                            crate::views::overview::poster(
                                if filled == 100 {
                                    "frame whole item-thumb"
                                } else {
                                    "frame item-thumb"
                                },
                                poster,
                                Box::new(move || filled),
                            )
                        },
                        dom::el("item-identity", identity),
                        dom::el(
                            "item-actions",
                            vec![
                                dom::btn_kids(
                                    "btn primary item-search",
                                    "Interactive Search".into(),
                                    "Interactive Search".into(),
                                    Box::new(move || {
                                        app.isearch_target.set(Some(ISearchTarget {
                                            prefer_youtube,
                                            youtube_target,
                                            special_episode: false,
                                            item_id: id_for_search.clone(),
                                            title: title_for_search.clone(),
                                            query: title_for_search.clone(),
                                            node_id: None,
                                        }));
                                    }),
                                    vec![
                                        dom::icon(IconKind::Search, 17),
                                        dom::span_t("", "Interactive Search".into()),
                                    ],
                                ),
                                dom::btn_kids(
                                    del_cls,
                                    del_title.into(),
                                    del_label.into(),
                                    Box::new(move || {
                                        app.delete_target.set(Some(crate::state::DeleteTarget {
                                            ids: vec![id_for_del.clone()],
                                            label: title_for_del.clone(),
                                        }));
                                    }),
                                    vec![
                                        dom::icon(IconKind::Trash, 17),
                                        dom::span_t("", del_label.into()),
                                    ],
                                ),
                                dom::btn_kids(
                                    "btn ghost item-close",
                                    "Close".into(),
                                    "Close".into(),
                                    Box::new(move || app.detail_target.set(None)),
                                    vec![dom::icon(IconKind::Close, 20)],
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
                    if active_tab.get_untracked() != tab {
                        if let Some(scroll) = drawer_scroll() {
                            scroll.set_scroll_top(0);
                        }
                        active_tab.set(tab.to_string());
                    }
                    if tab == "files" && has_files && rename_out.get_untracked().is_null() {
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
                    let caption = if label == "Seasons & Episodes" {
                        view! {<span><span class="tab-prefix">"Seasons & "</span>"Episodes"</span>}
                            .into_any()
                    } else {
                        dom::text_s(label.clone())
                    };
                    view! {
                        <button
                            type="button"
                            role="tab"
                            aria-label=label
                            aria-selected=move || (active_tab.get() == t).to_string()
                            class=move || {
                                if active_tab.get() == t {
                                    "subnav-tab active"
                                } else {
                                    "subnav-tab"
                                }
                            }
                            on:click=move |_| select_tab(t)
                        >{caption}</button>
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
                                on:click=move |_| select_tab("subtitles")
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
                let (stage, action, destination) = title_next_step(&summary, &item);
                let show_status = !item.is_null();
                let movie = video_kind(&kind) == Some("movie");
                let has_source = data["youtube_automation"].is_object()
                    || channels::discovered(&data).is_some()
                    || !arr_field(&data, &["official_youtube_channels"]).is_empty();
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
                        let source =
                            || prov.with_untracked(|data| channels::panel(app, &iid, data));
                        let mut file_action = None;
                        if show_status {
                            let mut status = Vec::new();
                            if !stage.is_empty() && (!youtube_series || !destination.is_empty()) {
                                status.push(dom::icon(
                                    match destination {
                                        "transfers" => IconKind::Pipeline,
                                        "files" => IconKind::Shield,
                                        _ => IconKind::Info,
                                    },
                                    17,
                                ));
                                status.push(dom::span_t("", stage.into()));
                            }
                            if !destination.is_empty() {
                                let button = dom::btn("btn sm ghost", action, move || {
                                    select_tab(destination)
                                });
                                if movie && destination == "files" && stage.is_empty() {
                                    file_action = Some(button);
                                } else {
                                    status.push(button);
                                }
                            }
                            let info = ext_ids_sv
                                .with_value(|ids| title_info::panel(item_sv, ids, title_lookup));
                            if destination == "transfers" {
                                pane_kids.push(dom::el("item-lifecycle activity", status));
                                pane_kids.push(info);
                            } else {
                                pane_kids.push(info);
                                if !status.is_empty() {
                                    pane_kids.push(dom::el("item-lifecycle", status));
                                }
                            }
                        }
                        if has_source {
                            pane_kids.push(source());
                        }
                        if movie {
                            pane_kids.push(files_sv.with_value(|files| {
                                title_info::movie_files(can_play.get(), files, file_action)
                            }));
                        }
                        if !ns.is_empty() {
                            pane_kids.push(episodes::entries(
                                episodes::List {
                                    app,
                                    item: item_sv,
                                    nodes: nodes_sv,
                                    files: files_sv,
                                    panel: episode_panel,
                                    can_play: can_play.get(),
                                    links: pending_links,
                                },
                                &cov,
                            ));
                        } else if show_status && !movie {
                            pane_kids.push(k::div_text(
                                "field-hint",
                                if kind_sv.with_value(|kind| kind == "tv") {
                                    "No episodes listed yet. Add an episode or season below."
                                } else {
                                    "No entries for this title yet."
                                }
                                .into(),
                            ));
                        }
                        if !has_source {
                            pane_kids.push(source());
                        }
                        pane_kids.push(episodes::matches_panel(app, &ext_ids_sv.get_value()));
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
                        if bs.is_empty() && gs.is_empty() {
                            return sk::empty_state(
                                "No transfers for this title",
                                "Downloads and previous selections will appear here. Use Interactive Search to choose a release.",
                            );
                        }
                        let b_body = if bs.is_empty() {
                            k::div_text(
                                "field-hint",
                                "No transfers are linked to this title.".to_string(),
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
                            k::div_text("field-hint", "No previous selections.".to_string())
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
                                        k::div_text("card-title", "Linked transfers".to_string()),
                                        b_body,
                                    ],
                                ),
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text("card-title", "Download history".to_string()),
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
                        if fs.is_empty() && !del_protected {
                            return sk::empty_state(
                                "No files linked to this title",
                                "Files appear here after import. Use Interactive Search to find a download, or Import folders in the library to scan an existing collection.",
                            );
                        }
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
                        if fs.is_empty() {
                            return k::div(
                                "card",
                                vec![
                                    k::div_text(
                                        "card-title",
                                        "No files linked to this title".into(),
                                    ),
                                    safety_info,
                                ],
                            );
                        }
                        let f_body = {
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
                                        crate::components::media_kind::play_button(app, rf),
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
                                            "Preview file names".to_string(),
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
                                dom::div_t("field-label", "Library group".to_string()),
                                dom::select_ex(
                                    "",
                                    "input-sm",
                                    "Library group",
                                    Box::new(move || bucket_edit.get()),
                                    Box::new(move |v| bucket_edit.set(v)),
                                    Box::new(move || {
                                        let mut opts =
                                            vec![(String::new(), "No group".to_string())];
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
                        let is_tv = kind == "tv";
                        let folder_path = safety.with_value(|(p, _, _)| p.clone());
                        let folder_view = if folder_path.is_empty() {
                            sk::empty()
                        } else {
                            dom::el2(
                                "field",
                                dom::div_t("field-label", "Folder Path".to_string()),
                                dom::div_t("field-hint mono sensitive-text brk-word", folder_path),
                            )
                        };
                        let tv_fields = if is_tv {
                            dom::el(
                                "tv-edit-grid",
                                vec![
                                    dom::el2(
                                        "field",
                                        dom::div_t("field-label", "Series Type".to_string()),
                                        dom::select_static(
                                            "input-sm",
                                            "Series Type",
                                            series_type_edit,
                                            &[
                                                ("standard", "Standard"),
                                                ("daily", "Daily"),
                                                ("anime", "Anime"),
                                            ],
                                        ),
                                    ),
                                    dom::el2(
                                        "field",
                                        dom::div_t(
                                            "field-label",
                                            "Monitor future episodes in new seasons".to_string(),
                                        ),
                                        dom::select_static(
                                            "input-sm",
                                            "Monitor New Seasons",
                                            monitor_new_edit,
                                            &[
                                                ("all", "Monitor new seasons"),
                                                ("none", "Leave new seasons off"),
                                            ],
                                        ),
                                    ),
                                    k::check("Use season folders", season_folder_edit),
                                    k::check("Monitor specials", monitor_specials_edit),
                                    k::check("Use scene numbering", scene_num_edit),
                                ],
                            )
                        } else {
                            sk::empty()
                        };
                        k::div(
                            "card",
                            vec![
                                k::div_text(
                                    "card-title",
                                    "Edit downloads, quality and group".to_string(),
                                ),
                                folder_view,
                                k::check("Allow automatic downloads and upgrades", mon_edit),
                                catalog_entry::format_control(&kind, prof_edit).unwrap_or_else(
                                    || {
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
                                                        let mut opts: Vec<(String, String)> =
                                                            Vec::new();
                                                        for p in quality_profiles.get() {
                                                            let name = s_field(&p, &["name"]);
                                                            let id = s_field(&p, &["id"]);
                                                            let val = if !name.is_empty() {
                                                                name
                                                            } else {
                                                                id
                                                            };
                                                            if !val.is_empty()
                                                                && !opts
                                                                    .iter()
                                                                    .any(|(v, _)| v == val)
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
                                        )
                                    },
                                ),
                                tv_fields,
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
                                            let enc = url_encode(&id_for_save.get_value());
                                            let mon = mon_edit.get_untracked();
                                            let qp = prof_edit.get_untracked();
                                            let b_raw = bucket_edit.get_untracked();
                                            let (path, body) = if is_tv {
                                                (
                                                    crate::api::fmt_pre("/api/v1/tv/", &enc),
                                                    json!({
                                                        "monitored": mon,
                                                        "quality_profile": qp,
                                                        "bucket_id": b_raw,
                                                        "series_type": series_type_edit.get_untracked(),
                                                        "season_folder": season_folder_edit.get_untracked(),
                                                        "monitor_new_items": monitor_new_edit.get_untracked(),
                                                        "monitor_specials": monitor_specials_edit.get_untracked(),
                                                        "use_scene_numbering": scene_num_edit.get_untracked()
                                                    }),
                                                )
                                            } else {
                                                let b_val = if b_raw.trim().is_empty() {
                                                    Value::Null
                                                } else {
                                                    json!(b_raw)
                                                };
                                                (
                                                    crate::api::fmt_pre("/api/v1/library/", &enc),
                                                    json!({
                                                        "monitored": mon,
                                                        "quality_profile": qp,
                                                        "bucket_id": b_val
                                                    }),
                                                )
                                            };
                                            spawn_req_cb(
                                                app,
                                                "PATCH",
                                                path,
                                                Some(body),
                                                Some(edit_busy),
                                                "Update failed",
                                                Box::new(move |_| {
                                                    app.toast(
                                                        "ok",
                                                        if is_tv {
                                                            "Series updated"
                                                        } else {
                                                            "Item updated"
                                                        },
                                                    );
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
                        if !app.is_module_running("media-subtitles") {
                            return dom::empty_state_actions(
                                "Subtitles are off",
                                "Turn on Subtitles in Setup to choose languages and find subtitles for this title.",
                                vec![dom::btn("btn primary", "Open subtitle setup", move || {
                                    app.detail_target.set(None);
                                    app.open_modules("media-subtitles");
                                })],
                            );
                        }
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
        crate::api::sort_slice(&mut issues);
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
    let has_videos = Memo::new(move |_| data.with(|d| !arr_field(d, &["files"]).is_empty()));
    let prof_card = k::div(
        "card",
        vec![
            k::show_if(
                Box::new(move || has_videos.get()),
                Box::new(move || {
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
                            "Find subtitles for the selected video in the saved languages",
                            Box::new(run_search),
                        ),
                    )
                }),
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
            view! { <div hidden=move || !has_videos.get()>{file_selector}</div> }.into_any(),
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
                "Choose which languages to search for on this title.".into(),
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
                        dom::labelled_control("Language profile", k::select_dyn(sel_prof, opts))
                    })),
                    k::btn_dis(
                        "btn sm",
                        "Save profile",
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
                            "Import a video to search for or upload subtitles. You can save a language profile now.".to_string(),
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
                                    "Subtitle file",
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
    crate::components::media_kind::item_is_youtube(item)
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
    let selected = if episodes::is_season(node) && node["index_number"].as_i64() == Some(0) {
        let mut specials = nodes
            .iter()
            .filter(|ep| episodes::is_episode(ep) && ep["index_number"].as_i64() == Some(0));
        match (specials.next(), specials.next()) {
            (Some(only), None) => only,
            _ => node,
        }
    } else {
        node
    };
    let number = format_node_label(s_field(item, &["kind"]), selected);
    let label = s_field(selected, &["title"]);
    let title = if episodes::is_season(selected) {
        format!("{series} › {number} · Season pack")
    } else if label.is_empty() {
        format!("{series} › {number}")
    } else {
        format!("{series} › {number} · {label}")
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

fn channel_input_id(input: &str) -> Option<&str> {
    let input = input.trim();
    let id = input
        .strip_prefix("https://www.youtube.com/channel/")
        .or_else(|| input.strip_prefix("https://youtube.com/channel/"))
        .map(|s| s.trim_end_matches('/'))
        .unwrap_or(input);
    valid_channel_id(id).then_some(id)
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

fn unified_source_badge(src: &str) -> (&'static str, &'static str) {
    match src {
        "tv" => ("badge info", "TV"),
        "movie" => ("badge ok", "Movie"),
        "youtube" => ("badge danger", "YouTube"),
        "podcast" => ("badge violet", "Podcast"),
        _ => ("badge", "Media"),
    }
}

fn unified_result_rows(response: &Value, youtube_all: bool) -> Vec<Value> {
    let mut rows = arr_field(response, &["results", "items"]).to_vec();
    // A cached response or older server may include uploaders without a title link.
    rows.retain(|row| {
        if s_field(row, &["source"]) != "youtube" {
            return true;
        }
        if !b_field(row, &["official"]) {
            return youtube_all;
        }
        !s_field(response, &["query"]).trim().is_empty()
            && valid_channel_id(s_field(row, &["external_id"]))
    });
    rows
}

fn search_time() -> String {
    let now = js_sys::Date::new_0();
    format!("{:02}:{:02}", now.get_hours(), now.get_minutes())
}

fn find_add_search_status(
    sources: &[Value],
    matches: usize,
    official_youtube_only: bool,
) -> (String, Vec<String>) {
    let failures: Vec<String> = sources
        .iter()
        .filter(|source| !b_field(source, &["ok"]))
        .map(|source| {
            let (_, label) = unified_source_badge(s_field(source, &["source"]));
            let reason = s_field(source, &["message"]).trim();
            if reason.is_empty() {
                format!("{label} unavailable")
            } else {
                format!("{label} · {reason}")
            }
        })
        .collect();
    let total = sources.len();
    let searched = total - failures.len();
    let message = if total == 0 && matches == 0 {
        "No sources reported a result. Check the selected sources and try again.".into()
    } else if !failures.is_empty() && searched == 0 {
        "Search unavailable. None of the selected sources could be searched.".into()
    } else if !failures.is_empty() {
        let outcome = if matches == 0 {
            "No matches in the sources that responded."
        } else {
            "Showing partial results."
        };
        format!("{searched} of {total} sources searched. {outcome}")
    } else if matches == 0 && official_youtube_only {
        "No confirmed official channels found. Try “Show all channels”.".into()
    } else if matches == 0 {
        "No matches found. Try another title or check the spelling.".into()
    } else if matches == 1 {
        "1 match".into()
    } else {
        format!("{matches} matches")
    };
    (message, failures)
}

#[inline(never)]
fn find_add_modal(app: AppState) -> AnyView {
    let mode = dom::sig_str("search");
    let open_tick = RwSignal::new(0u64);
    let query = dom::sig_str("");
    let src_filter = dom::sig_str("all");
    let channel_scope = dom::sig_str("official");
    let channel_order = dom::sig_str("best");
    let result_query = StoredValue::new(String::new());
    let results = dom::sig_vals();
    let src_status = dom::sig_vals();
    let checked = dom::sig_str("");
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
                "Enter a name, title or feed address to search.".to_string(),
            ));
            return;
        }
        let sources = src_filter.get_untracked();
        let youtube_all =
            matches!(sources.as_str(), "all" | "youtube") && channel_scope.get_untracked() == "all";
        busy.set(true);
        err_msg.set(None);
        let ep = crate::api::sbuf!(
            "/api/v1/search/unified?q=",
            url_encode(&q),
            "&sources=",
            url_encode(&sources),
            if youtube_all { "&youtube_all=true" } else { "" }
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
                let _ = checked.try_set(search_time());
                match res {
                    Ok(v) => {
                        result_query.set_value(s_field(&v, &["query"]).to_string());
                        let _ = results.try_set(unified_result_rows(&v, youtube_all));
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
    let refilter = move || {
        if !query.get_untracked().trim().is_empty() {
            run_unified(None);
        }
    };

    k::effect(Box::new(move || {
        invalidate_search();
        open_tick.update(|n| *n = n.wrapping_add(1));
        if let Some(target) = app.find_add_open.get() {
            app.refresh_buckets();
            let cur_b = app.active_bucket.get_untracked();
            sel_bucket.set(cur_b);
            // Unified search covers video and feeds. Other types start in
            // manual entry, without sending unsupported sources to search.
            let manual = matches!(
                target.source,
                "music" | "book" | "audiobook" | "comic" | "manga"
            ) && untrack(|| {
                catalog_entry::active_native_kinds(app)
                    .iter()
                    .any(|(k, _)| *k == target.source)
            });
            mode.set(if manual { "manual" } else { "search" }.into());
            src_filter.set(if manual { "all" } else { target.source }.into());
            channel_scope.set("official".into());
            channel_order.set("best".into());
            added_keys.set(Vec::new());
            new_bucket_open.set(false);
            let trimmed = target.query.trim().to_string();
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
                                dom::label_for("target-bucket", "Group (optional)".into()),
                                dom::select_ex(
                                    "target-bucket",
                                    "input-sm",
                                    "Group (optional)",
                                    Box::new(move || sel_bucket.get()),
                                    Box::new(move |v| sel_bucket.set(v)),
                                    Box::new(move || {
                                        let mut opts =
                                            vec![(String::new(), "No group".to_string())];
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
                                            "New group".to_string()
                                        }
                                    },
                                    move || new_bucket_open.update(|o| *o = !*o),
                                ),
                                dom::checkbox_row(
                                    "check-row",
                                    "Allow automatic downloads",
                                    monitored,
                                ),
                                k::dyn_v(Box::new(move || {
                                    dom::div_s(
                                        "field-hint",
                                        if monitored.get() {
                                            "Includes new releases and upgrades. Turn off to save titles only."
                                        } else {
                                            "Save to the library without starting automatic downloads."
                                        },
                                    )
                                })),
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
                                        app.toast("warn", "Enter a group name");
                                        return;
                                    }
                                    let color = new_bucket_color.get_untracked();
                                    spawn_req_cb(
                                        app,
                                        "POST",
                                        "/api/v1/buckets".to_string(),
                                        Some(json!({ "name": name, "color": color })),
                                        Some(new_bucket_busy),
                                        "Could not create the group",
                                        Box::new(move |v| {
                                            app.refresh_buckets();
                                            app.toast("ok", "Group created");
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
                                            "Group name, e.g. Cooking",
                                            new_bucket_name,
                                            Box::new(create_bucket),
                                        ),
                                        dom::select_static(
                                            "input-sm",
                                            "Group color",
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
                            dom::tab_btn(mode, "search", "Search by name"),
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
                            k::dyn_v(Box::new(move || {
                                dom::label_for(
                                    "find-media",
                                    match src_filter.get().as_str() {
                                        "tv" => "Series title",
                                        "movie" => "Movie title",
                                        "youtube" => "Channel name, @handle or URL",
                                        "podcast" => "Podcast name or feed URL",
                                        _ => "Title, channel or feed URL",
                                    }
                                    .into(),
                                )
                            })),
                            dom::input_ex(dom::InputCfg {
                                id: "find-media",
                                cls: "f-180 sensitive-text",
                                min: "",
                                step: "",
                                ty: Box::new(|| "search"),
                                placeholder: Box::new(|| "Enter a name or title".into()),
                                value: Box::new(move || query.get()),
                                on_input: Box::new(move |value| {
                                    invalidate_search();
                                    query.set(value);
                                }),
                                on_enter: Some(Box::new(move || run_unified(None))),
                            }),
                            dom::btn_dyn(
                                || "btn primary",
                                move || busy.get() || query.with(|s| s.trim().is_empty()),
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
                        ("tv", "Series"),
                        ("movie", "Movies"),
                        ("youtube", "YouTube"),
                        ("podcast", "Podcasts"),
                    ]
                    .into_iter()
                    .map(|(val, lbl)| {
                        dom::btn_pressed_dyn(
                            "chip",
                            "chip active",
                            Box::new(move || src_filter.get() == val),
                            lbl.into(),
                            Box::new(move || {
                                if src_filter.get_untracked() != val {
                                    src_filter.set(val.to_string());
                                    refilter();
                                }
                            }),
                        )
                    })
                    .collect();

                    let channels = k::show_if(
                        Box::new(move || {
                            src_filter.get() == "youtube"
                                || (src_filter.get() == "all"
                                    && ran.get()
                                    && src_status.with(|rows| {
                                        rows.iter()
                                            .any(|row| s_field(row, &["source"]) == "youtube")
                                    }))
                        }),
                        Box::new(move || {
                            k::div(
                                "channel-options flex wrap g-6",
                                vec![
                                    dom::label_for("find-youtube", "YouTube".into()),
                                    dom::select_ex(
                                        "find-youtube",
                                        "input-sm",
                                        "YouTube channels",
                                        Box::new(move || channel_scope.get()),
                                        Box::new(move |scope| {
                                            channel_scope.set(scope);
                                            refilter();
                                        }),
                                        Box::new(|| {
                                            vec![
                                                (
                                                    "official".into(),
                                                    "Official channels only".into(),
                                                ),
                                                ("all".into(), "Show all channels".into()),
                                            ]
                                        }),
                                    ),
                                    k::show_if(
                                        Box::new(move || {
                                            results.with(|rows| {
                                                rows.iter()
                                                    .filter(|row| {
                                                        s_field(row, &["source"]) == "youtube"
                                                    })
                                                    .nth(1)
                                                    .is_some()
                                            })
                                        }),
                                        Box::new(move || {
                                            dom::select_static(
                                                "input-sm",
                                                "Sort YouTube channels",
                                                channel_order,
                                                &[
                                                    ("best", "Best match"),
                                                    ("subscribers", "Most subscribers"),
                                                    ("language", "Language (A–Z)"),
                                                ],
                                            )
                                        }),
                                    ),
                                ],
                            )
                        }),
                    );

                    let status_strip = k::dyn_v(Box::new(move || {
                        if busy.get() {
                            return dom::el("skeleton h-120", vec![]);
                        }
                        let retry =
                            || dom::btn("btn xs", "Retry search", move || run_unified(None));
                        if let Some(err) = err_msg.get() {
                            let mut kids = vec![dom::span_t("sensitive-text", err)];
                            if ran.get() {
                                kids.push(retry());
                            }
                            return div_role("banner danger", "alert", kids);
                        }
                        if !ran.get() {
                            return dom::empty();
                        }

                        let (message, failures) = find_add_search_status(
                            &src_status.get(),
                            results.with(Vec::len),
                            src_filter.get() == "youtube" && channel_scope.get() == "official",
                        );
                        let sources = src_status.with(|rows| {
                            rows.iter()
                                .filter(|row| b_field(row, &["ok"]))
                                .map(|row| unified_source_badge(s_field(row, &["source"])).1)
                                .collect::<Vec<_>>()
                                .join(", ")
                        });
                        let summary = dom::text_s(if sources.is_empty() {
                            format!("{message} · Checked at {}", checked.get())
                        } else {
                            format!("{message} · {sources} · Checked at {}", checked.get())
                        });
                        if failures.is_empty() {
                            return div_role("field-hint", "status", vec![summary]);
                        }
                        let details = dom::details_box(
                            "debug-raw mt-0",
                            "",
                            dom::text("Which sources failed?"),
                            failures
                                .into_iter()
                                .map(|detail| dom::div_t("field-hint sensitive-text", detail))
                                .collect(),
                        );
                        k::div(
                            "banner warn stack g-6",
                            vec![div_role("row", "status", vec![summary, retry()]), details],
                        )
                    }));

                    let results_view = k::div(
                        "stack scroll-md ofy-auto",
                        vec![k::dyn_v(Box::new(move || {
                            let added_now = added_keys.get();
                            let request = generation.get_untracked();
                            let mut matches = results.get();
                            channels::sort_matches(&mut matches, &channel_order.get());
                            let rows: Vec<AnyView> = matches
                                .into_iter()
                                .map(|r| {
                                    let src = s_field(&r, &["source"]).to_string();
                                    let ext_id = s_field(&r, &["external_id"]).to_string();
                                    let title = s_field(&r, &["title"]).to_string();
                                    let mut subtitle = s_field(&r, &["subtitle"]).to_string();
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
                                    let is_channel = src == "youtube";
                                    let official = is_channel && b_field(&r, &["official"]);
                                    let (src_cls, src_lbl) = unified_source_badge(&src);

                                    let thumb = if poster.is_empty() && src == "youtube" {
                                        k::div(
                                            "poster-fallback thumb-sm-ph",
                                            vec![dom::icon(IconKind::Youtube, 22)],
                                        )
                                    } else if poster.is_empty() {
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
                                    let mut labels = vec![
                                        dom::strong_cls("sensitive-text", heading),
                                        dom::span_t(src_cls, src_lbl.to_string()),
                                    ];
                                    if official {
                                        labels.push(dom::span_t("badge ok", "Official".into()));
                                    }
                                    if matches!(src.as_str(), "tv" | "movie") {
                                        let language = dom::original_language(&r);
                                        if !language.is_empty() {
                                            labels.push(dom::span_t("badge", language));
                                        }
                                    }
                                    let mut info_kids = vec![k::div("flex wrap ai-c g-6", labels)];
                                    if src == "youtube" {
                                        let facts = channels::facts(&r);
                                        if !facts.is_empty() {
                                            info_kids.push(dom::div_t(
                                                "channel-facts sensitive-text",
                                                facts,
                                            ));
                                            // The compatibility subtitle can repeat both facts.
                                            // Keep the publisher identifier or explicit library link.
                                            if !subtitle.starts_with("Linked to ") {
                                                let handle = s_field(&r, &["handle"]);
                                                subtitle = if handle.is_empty() {
                                                    ext_id.clone()
                                                } else {
                                                    handle.to_owned()
                                                };
                                            }
                                        }
                                    }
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
                                                } else if is_channel {
                                                    if monitored.get() { "Add and monitor feed" } else { "Save feed" }.to_string()
                                                } else if monitored.get() {
                                                    "Add and monitor".into()
                                                } else {
                                                    "Add to library".to_string()
                                                }
                                            },
                                            move || {
                                                if generation.get_untracked() != request
                                                    || pending
                                                        .with_untracked(|v| v.contains(&k_set))
                                                {
                                                    return;
                                                }
                                                let b = sel_bucket.get_untracked();
                                                let auto = monitored.get_untracked();
                                                let mut payload = json!({
                                                    "source": src,
                                                    "title": t_add,
                                                    "monitored": auto,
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
                                                    if official {
                                                        obj.set_str(
                                                            "youtube_official_query",
                                                            &result_query.get_value(),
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
                                                            Ok(reply) => {
                                                                let _ =
                                                                    added_keys.try_update(|v| {
                                                                        v.push(k_done.clone())
                                                                    });
                                                                let note = if b_field(&reply, &["already_in_library"]) {
                                                                    "Already in your library. Existing settings kept."
                                                                } else if auto {
                                                                    "Added. Automatic downloads enabled."
                                                                } else {
                                                                    "Added. Automatic downloads off."
                                                                };
                                                                app.toast("ok", if app.incognito.get_untracked() {
                                                                    note.into()
                                                                } else {
                                                                    format!("{t_toast} · {note}")
                                                                });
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
                            k::div("row", vec![k::div("chip-bar", src_chips), channels]),
                            k::show_if(
                                Box::new(move || results.with(|rows| !rows.is_empty())),
                                Box::new(bucket_bar),
                            ),
                            k::show_if(
                                Box::new(move || {
                                    src_filter.get() == "youtube"
                                        && results.with(|rs| !rs.is_empty())
                                }),
                                Box::new(|| {
                                    dom::div_t(
                                    "field-hint",
                                    "A monitored feed downloads new uploads. For missing episodes, monitor the TV series. Check its YouTube channel and language in Seasons & Episodes.".into(),
                                )
                                }),
                            ),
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
                        vec![catalog_entry::native_manual_add_panel(
                            app,
                            sel_bucket,
                            monitored,
                            open_tick,
                            app.find_add_open.with_untracked(|target| {
                                match target.as_ref().map(|t| t.source) {
                                    Some(
                                        kind @ ("music" | "book" | "audiobook" | "comic" | "manga"),
                                    ) => kind.into(),
                                    _ => src_filter.get_untracked(),
                                }
                            }),
                            bucket_bar(),
                        )],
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
                                "Search first or add a title by hand. You choose whether it downloads automatically."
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

fn mentions_seeding_policy(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    ["hnr", "bonus", "seeding", "seeder", "protected tag"]
        .iter()
        .any(|needle| low.contains(needle))
}

fn is_pause_required_err(dry_run_err: &str) -> bool {
    dry_run_err
        .to_ascii_lowercase()
        .contains("pause this incomplete transfer")
}

fn can_pause_for_incomplete_review(
    hashes: &[String],
    is_private: bool,
    delete_policy: &str,
    audit_rows: &[Value],
    dry_run_err: &str,
) -> bool {
    if hashes.is_empty() || !matches!(delete_policy, "torrent_only" | "safe_hardlink") {
        return false;
    }
    if is_pause_required_err(dry_run_err) {
        return true;
    }
    let low = dry_run_err.to_ascii_lowercase();
    hashes.len() == 1
        && is_private
        && audit_rows
            .iter()
            .any(|r| s_field(r, &["classification"]) == "active_downloading")
        && low.contains("bonus-point")
}

fn humanize_removal_error(raw: &str) -> String {
    const PREFIXES: &[&str] = &[
        "safety protected:",
        "safety unknown:",
        "safety: protected —",
        "safety: unknown —",
        "safety: protected -",
        "safety: unknown -",
        "http 400:",
        "http 403:",
        "http 409:",
        "http 500:",
        "http 502:",
        "http 503:",
        "protocol/policy violation:",
    ];
    let mut s = raw.trim();
    loop {
        let low = s.to_ascii_lowercase();
        let mut stripped = None;
        for prefix in PREFIXES {
            if low.starts_with(prefix) {
                stripped = Some(s[prefix.len()..].trim());
                break;
            }
        }
        match stripped {
            Some(next) => s = next,
            None => break,
        }
    }
    let low = s.to_ascii_lowercase();
    if low.starts_with("removal blocked for ") {
        if let Some((_, tail)) = s.split_once(": ") {
            s = tail.trim();
        }
    }
    if s.to_ascii_lowercase()
        .contains("active reader claim blocks operation")
    {
        return "A media stream or playback session is currently active. Wait until playback ends, then check again.".into();
    }
    if s.is_empty() {
        "Monarr couldn’t verify this transfer right now.".into()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod detail_drawer_tests {
    use super::{
        format_node_label, is_node_monitor_eligible, node_card_title, node_status_badge,
        title_delete_action_spec,
    };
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

    #[test]
    fn title_delete_action_spec_distinguishes_safe_and_protected() {
        assert_eq!(
            title_delete_action_spec(false),
            (
                "btn danger item-delete",
                "Delete",
                "Remove from library or delete files",
            )
        );
        assert_eq!(
            title_delete_action_spec(true),
            (
                "btn warning item-delete",
                "Untrack…",
                "File deletion is blocked; review library removal options",
            )
        );
    }
}

#[cfg(test)]
mod interactive_search_tests {
    use super::{
        channel_input_id, episode_search_target, find_add_search_status, isearch_payload,
        title_availability, unified_result_rows, youtube_grab_request, YouTubeTarget,
    };
    use crate::json_lite::json;

    #[test]
    fn find_add_distinguishes_unavailable_partial_and_empty_searches() {
        let failed = json!({"source":"tv","ok":false,"message":"Timed out"});
        let youtube = json!({"source":"youtube","ok":true});
        let (message, issues) = find_add_search_status(std::slice::from_ref(&failed), 0, false);
        assert!(message.starts_with("Search unavailable"));
        assert!(!message.contains("No matches"));
        assert_eq!(issues, ["TV · Timed out"]);

        let mixed = [failed, youtube];
        let (message, _) = find_add_search_status(&mixed, 0, false);
        assert!(message.contains("1 of 2 sources searched"));
        assert!(!message.contains("channels"));
        assert!(find_add_search_status(&mixed, 1, false)
            .0
            .contains("partial results"));
        assert!(find_add_search_status(&mixed[1..], 0, false)
            .0
            .starts_with("No matches"));
        assert!(find_add_search_status(&mixed[1..], 0, true)
            .0
            .contains("Show all channels"));
    }

    #[test]
    fn find_add_requires_confirmed_youtube_rows_without_hiding_other_sources() {
        let response = crate::json_lite::json!({
            "query": "Show",
            "results": [
                {"source": "tv", "title": "Show"},
                {"source": "youtube", "external_id": "UC1234567890abcdefghi-_J", "official": true},
                {"source": "youtube", "external_id": "UC1234567890abcdefghi-_K"},
                {"source": "youtube", "external_id": "UC1234567890abcdefghi-_L", "official": false},
                {"source": "youtube", "external_id": "@show", "official": true}
            ]
        });
        let rows = &response["results"];
        assert_eq!(
            unified_result_rows(&response, false),
            rows.as_array().unwrap()[..2]
        );
        assert_eq!(
            unified_result_rows(&response, true),
            rows.as_array().unwrap()[..4]
        );
    }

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
    fn linking_an_official_channel_changes_tv_search_without_changing_its_network() {
        let mut provenance = json!({
            "item":{"kind":"tv","title":"Workshop","metadata_json":{"network":"Example TV"}},
            "official_youtube_channels":[]
        });
        let ep = json!({"id":"ep","node_kind":"episode","index_number":1,"secondary_index":3});
        let prefers_youtube = |data: &super::Value| {
            episode_search_target(&super::drawer_item(data), &ep, &[]).prefer_youtube
        };
        assert!(!prefers_youtube(&provenance));
        provenance["youtube_automation"] = json!({"supplemental":true,"downloads_enabled":true});
        assert!(!prefers_youtube(&provenance));
        provenance["official_youtube_channels"] = json!(["UC1234567890abcdefghi-_J"]);
        assert!(prefers_youtube(&provenance));
        assert_eq!(
            provenance["item"]["metadata_json"]["network"].as_str(),
            Some("Example TV")
        );
        provenance["item"]["kind"] = json!("movie");
        assert!(!super::youtube_default(&super::drawer_item(&provenance)));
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
            ("1 of 2 episodes available".into(), Some((1, 2)))
        );
    }
    #[test]
    fn single_special_search_keeps_parent_and_does_not_send_a_bare_group() {
        let show = crate::json_lite::json!({"id":"tv","kind":"tv","title":"1883","year":2021});
        let group = crate::json_lite::json!({"id":"g","node_kind":"special","index_number":0,"title":"Specials"});
        let ep = crate::json_lite::json!({"id":"e","node_kind":"episode","index_number":0,"secondary_index":1,"title":"The Road West"});
        let extra = crate::json_lite::json!({"id":"x","node_kind":"special","index_number":0,"secondary_index":2,"title":"Behind the scenes"});
        let direct = episode_search_target(&show, &extra, std::slice::from_ref(&ep));
        assert_eq!(direct.node_id.as_deref(), Some("x"));
        assert!(direct.title.ends_with("S00E02 · Behind the scenes"));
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
        count_duplicate_groups, parse_delete_preview, parse_provenance_summary,
        parse_transfer_remove_safety, safety_badge_spec, SafetyVerdictKind,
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

        let audit_down =
            parse_transfer_remove_safety(&rows, "audit offline", &Value::Null, "denied", false);
        assert_eq!(audit_down.kind, SafetyVerdictKind::Unknown);
        assert_eq!(audit_down.hold_count, 0);
        assert!(audit_down.remove_blocked);
        assert!(audit_down.review_digest.is_empty() && audit_down.policy_digest.is_empty());

        let policy_block =
            parse_transfer_remove_safety(&[], "", &Value::Null, "HnR obligation active", false);
        assert_eq!(policy_block.kind, SafetyVerdictKind::Protected);
        assert_eq!(policy_block.hold_count, 0);
        assert!(policy_block.remove_blocked);
        assert!(policy_block.review_digest.is_empty() && policy_block.policy_digest.is_empty());
    }

    #[test]
    fn empty_queue_review_clears_only_the_matching_bonus_hold() {
        let row = json!({"classification":"protected_bonus","info_hash":"abc"});
        let rows = std::slice::from_ref(&row);
        let review = json!({
            "verified_empty_queue":true, "ok":true, "dry_run":true,
            "delete_policy":"torrent_only", "hashes":["ABC"], "holds":[],
            "review_digest":"r", "policy_digest":"p", "unshared_files_to_delete":0,
            "target_results":[{"info_hash":"abc","permissions":{"detach":"known_safe"}}]
        });
        let clear = parse_transfer_remove_safety(rows, "", &review, "", false);
        assert_eq!(clear.kind, SafetyVerdictKind::VerifiedSafe);
        assert!(!clear.remove_blocked && clear.hold_count == 0);
        for (key, bad) in [
            ("verified_empty_queue", json!(false)),
            ("delete_policy", json!("safe_hardlink")),
            ("unshared_files_to_delete", json!(1)),
            ("review_digest", Value::Null),
            ("policy_digest", json!(" ")),
            ("hashes", json!(["other"])),
            ("hashes", json!(["abc", "other"])),
            ("holds", json!([{"reason":"reader"}])),
            (
                "target_results",
                json!([{"info_hash":"other","permissions":{"detach":"known_safe"}}]),
            ),
            (
                "target_results",
                json!([{"info_hash":"abc","permissions":{"detach":"protected"}}]),
            ),
        ] {
            let mut invalid = review.clone();
            invalid[key] = bad;
            assert!(
                parse_transfer_remove_safety(rows, "", &invalid, "", false).remove_blocked,
                "{key}"
            );
        }
        for audit in [
            vec![
                json!({"classification":"active_downloading","info_hash":"abc","hnr_protected":false}),
            ],
            vec![json!({"classification":"unregistered","info_hash":"abc","hnr_protected":false})],
            vec![
                json!({"classification":"pending_reannounce","info_hash":"abc","hnr_protected":false}),
            ],
        ] {
            let ok = parse_transfer_remove_safety(&audit, "", &review, "", false);
            assert_eq!(ok.kind, SafetyVerdictKind::VerifiedSafe);
            assert!(!ok.remove_blocked && ok.hold_count == 0);
        }
        for audit in [
            vec![],
            vec![row.clone(), row.clone()],
            vec![json!({"classification":"protected_tag","info_hash":"abc"})],
            vec![json!({"classification":"protected_hn_r","info_hash":"abc"})],
            vec![
                json!({"classification":"active_downloading","info_hash":"abc","hnr_protected":true}),
            ],
            vec![
                json!({"classification":"protected_bonus","info_hash":"abc","hnr_protected":true}),
            ],
        ] {
            assert!(parse_transfer_remove_safety(&audit, "", &review, "", false).remove_blocked);
        }
        assert!(parse_transfer_remove_safety(rows, "", &review, "denied", false).remove_blocked);
        assert!(parse_transfer_remove_safety(rows, "offline", &review, "", false).remove_blocked);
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
    fn count_duplicate_groups_deduplicates_inodes_and_scopes_by_kind() {
        let tv = [
            json!({"dev":1,"ino":10,"node_ids":["ep1"]}),
            json!({"dev":1,"ino":11,"node_ids":["ep1"]}),
            json!({"dev":1,"ino":12,"node_ids":["ep2"]}),
            json!({"dev":1,"ino":12,"node_ids":["ep2"]}),
            json!({"dev":1,"ino":13,"node_ids":["ep1","ep2"]}),
        ];
        assert_eq!(count_duplicate_groups("tv", &tv), 1);
        let movie = [
            json!({"dev":1,"ino":20,"node_ids":[]}),
            json!({"dev":1,"ino":21,"node_ids":[]}),
        ];
        assert_eq!(count_duplicate_groups("movie", &movie), 1);
        assert_eq!(count_duplicate_groups("movie", &movie[..1]), 0);
        assert_eq!(count_duplicate_groups("music", &movie), 0);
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
        // A contradictory or incomplete review must never offer file deletion.
        let mut inconsistent = safe.clone();
        inconsistent["items"].as_array_mut().unwrap()[0]["files"] =
            json!([{"safe_to_delete":false,"hnr_locked":true}]);
        assert!(parse_delete_preview(&inconsistent, "", false, &ids).execute_disabled(true));
        let mut locked = safe.clone();
        locked["db_only_allowed"] = json!(false);
        assert!(parse_delete_preview(&locked, "", false, &ids).execute_disabled(true));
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

        let missing_mount_del = parse_transfer_remove_safety(
            &[],
            "",
            &json!({
                "ok": true,
                "delete_policy": "safe_hardlink",
                "review_digest": "digest-mm-1",
                "policy_digest": "policy-mm-1",
                "target_results": [{"permissions": {"detach": "known_safe"}}],
                "decisions": [{"facts": {"mount": {"exists": false}}}]
            }),
            "",
            false,
        );
        assert_eq!(missing_mount_del.kind, SafetyVerdictKind::Protected);
        assert!(missing_mount_del.remove_blocked);
        assert!(missing_mount_del
            .unknown_reason
            .contains("Keep all files on disk"));

        let missing_mount_keep = parse_transfer_remove_safety(
            &[],
            "",
            &json!({
                "ok": true,
                "delete_policy": "torrent_only",
                "review_digest": "digest-mm-2",
                "policy_digest": "policy-mm-2",
                "target_results": [{"permissions": {"detach": "known_safe"}}],
                "decisions": [{"facts": {"mount": {"exists": false}}}]
            }),
            "",
            false,
        );
        assert_eq!(missing_mount_keep.kind, SafetyVerdictKind::VerifiedSafe);
        assert!(!missing_mount_keep.remove_blocked);
    }

    #[test]
    fn policy_recovery_helpers_match_only_seeding_holds_and_active_private_bonus_veto() {
        use super::{
            can_pause_for_incomplete_review, humanize_removal_error, mentions_seeding_policy,
        };
        assert!(mentions_seeding_policy("HnR obligation active"));
        assert!(mentions_seeding_policy("bonus-point retention rule"));
        assert!(mentions_seeding_policy("Keep seeding until met"));
        assert!(mentions_seeding_policy("Protected tag blocks removal"));
        assert!(mentions_seeding_policy(
            "Each tracker must confirm at least 5 other seeders."
        ));
        assert!(!mentions_seeding_policy("timeout"));

        assert_eq!(
            humanize_removal_error(
                "Safety Protected: HTTP 403: protocol/policy violation: Pause this incomplete transfer before removing it so Monarr can verify partial files safely."
            ),
            "Pause this incomplete transfer before removing it so Monarr can verify partial files safely."
        );
        assert_eq!(
            humanize_removal_error("Safety Unknown: HTTP 502: Bad Gateway"),
            "Bad Gateway"
        );
        assert_eq!(
            humanize_removal_error(
                "HTTP 403: protocol/policy violation: removal blocked for 'abc' on 'qb': active reader claim blocks operation (plex)"
            ),
            "A media stream or playback session is currently active. Wait until playback ends, then check again."
        );
        assert_eq!(
            humanize_removal_error(
                "protocol/policy violation: removal blocked for 'abc' on 'qb': HnR obligation active (3600s remaining)"
            ),
            "HnR obligation active (3600s remaining)"
        );

        let h = vec!["a".repeat(40)];
        let batch = vec!["a".repeat(40), "b".repeat(40)];
        let active = vec![json!({"classification": "active_downloading"})];
        let lagged = vec![json!({"classification": "pending_reannounce"})];
        let veto = "protocol/policy violation: Removal blocked by the tracker's bonus-point retention rule.";
        let pause_veto = "Pause this incomplete transfer before removing it so Monarr can verify partial files safely.";
        assert!(can_pause_for_incomplete_review(
            &h,
            true,
            "torrent_only",
            &active,
            veto
        ));
        assert!(can_pause_for_incomplete_review(
            &h,
            true,
            "safe_hardlink",
            &active,
            pause_veto
        ));
        assert!(can_pause_for_incomplete_review(
            &batch,
            true,
            "safe_hardlink",
            &lagged,
            pause_veto
        ));
        assert!(can_pause_for_incomplete_review(
            &h,
            false,
            "torrent_only",
            &[],
            pause_veto
        ));
        assert!(!can_pause_for_incomplete_review(
            &[],
            true,
            "torrent_only",
            &active,
            pause_veto
        ));
        assert!(!can_pause_for_incomplete_review(
            &h,
            false,
            "torrent_only",
            &active,
            veto
        ));
        assert!(!can_pause_for_incomplete_review(
            &batch,
            true,
            "torrent_only",
            &active,
            veto
        ));
        assert!(!can_pause_for_incomplete_review(
            &h,
            true,
            "torrent_only",
            &[json!({"classification": "protected_hn_r"})],
            veto
        ));

        let pol_ui = parse_transfer_remove_safety(&active, "", &Value::Null, pause_veto, false);
        assert_eq!(pol_ui.kind, SafetyVerdictKind::Protected);
        assert!(pol_ui.remove_blocked);
        assert!(pol_ui.unknown_reason.starts_with("Safety Protected:"));
    }
}
