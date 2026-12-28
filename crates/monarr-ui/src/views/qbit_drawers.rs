use crate::api::{
    arr_field, b_field, f_field, fetch_qbit_instances, fmt_bytes, fmt_fixed1, fmt_fixed2, i_field,
    qbit_freshness_visual, s_field, spawn_req_cb, spawn_req_res, url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq};
use leptos::prelude::*;
use std::collections::BTreeMap;

mod logs;

#[derive(Clone, Copy)]
enum PrefKind {
    Bool,
    Int,
    Float,
    Str,
    Layout,
    ShareMode,
    ShareAction,
    ResumeStorage,
}

const SHARE_LIMITS_MODE_OPTS: &[(&str, &str)] = &[
    ("", "Client Default"),
    ("Default", "Default"),
    ("MatchAny", "Match Any"),
    ("MatchAll", "Match All"),
];

/// What qBittorrent does by itself at a share limit, by preference number.
/// Monarr only ever sets Stop. The rest can come from qBittorrent's own settings.
fn share_action_label(action: i64) -> String {
    match action {
        0 => "Stop / Pause".into(),
        1 => "Remove Torrent".into(),
        2 => "Enable Super-Seeding".into(),
        3 => "Remove + Content".into(),
        n => crate::api::fmt_pre("Action ", &n),
    }
}

/// The label of an action that lets qBittorrent delete by itself, which Monarr refuses to send.
fn removal_label(action: &str) -> Option<String> {
    ["Remove", "RemoveWithContent"]
        .iter()
        .position(|a| action.trim().eq_ignore_ascii_case(a))
        .map(|i| share_action_label([1, 3][i]))
}

/// A removal already set in qBittorrent shows as the unchanged choice, which sends nothing.
fn category_action_opts(held: &str) -> Vec<(String, String)> {
    let unchanged = removal_label(held).map_or_else(
        || "Client Default".to_string(),
        |l| crate::api::fmt_wrap("Unchanged (", &l, ")"),
    );
    [
        ("", unchanged),
        ("Default", "Default".into()),
        ("Stop", share_action_label(0)),
        ("EnableSuperSeeding", share_action_label(2)),
    ]
    .map(|(v, l)| (v.to_string(), l))
    .to_vec()
}

const PIECE_SIZE_OPTS: &[(&str, &str)] = &[
    ("", "Auto"),
    ("262144", "256 KiB"),
    ("524288", "512 KiB"),
    ("1048576", "1 MiB"),
    ("2097152", "2 MiB"),
    ("4194304", "4 MiB"),
    ("8388608", "8 MiB"),
    ("16777216", "16 MiB"),
];

pub fn is_valid_qbit_api_key_fmt(raw: &str) -> bool {
    raw.len() == 32
        && raw.starts_with("qbt_")
        && raw[4..].bytes().all(|b| b.is_ascii_alphanumeric())
}

#[inline(never)]
fn or_dash(s: &str) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        s.to_string()
    }
}

#[inline(never)]
fn pct_or_dash(s: &str) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        crate::api::fmt_suf(&s, "%")
    }
}

#[inline(never)]
fn u64_or_dash(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "—".to_string())
}

#[inline(never)]
fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

#[inline(never)]
fn dry_run_json(dry_run: bool) -> Value {
    json!({ "dry_run": dry_run })
}

#[inline(never)]
fn qbit_inst_ep(id: &str, suffix: &str) -> String {
    crate::api::sbuf!("/api/v1/qbit/instances/", url_encode(id), suffix)
}

#[inline(never)]
fn inst_query(id: &str) -> String {
    if id.is_empty() {
        String::new()
    } else {
        crate::api::fmt_pre("?instance_id=", &url_encode(id))
    }
}

#[inline(never)]
fn fetch_scoped(path: String, target: RwSignal<Value>, ops: OpsSignals) {
    let id = ops.inst_id.get_untracked();
    let ticket = ops.read_epoch.get_untracked();
    target.set(Value::Null);
    spawn_req_res(
        "GET",
        path,
        None,
        Box::new(move |res| {
            if ops.read_epoch.try_get_untracked() != Some(ticket) || !ops.current(&id) {
                return;
            }
            let response = res.unwrap_or_else(|e| {
                let message = if matches!(e.status, 401 | 403) {
                    "Access restricted"
                } else {
                    "Could not load. Refresh to retry."
                };
                json!({"load_error":message})
            });
            let mut response = response;
            if response.as_object().is_some() {
                response["checked_at"] = json!((js_sys::Date::now() / 1000.0) as u64);
            }
            let _ = target.try_set(response);
        }),
    );
}

#[inline(never)]
fn busy_btn(
    cls: &'static str,
    idle: &'static str,
    busy_lbl: &'static str,
    busy: RwSignal<bool>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    d::btn_busy_lbl(cls, idle, busy_lbl, Box::new(move || busy.get()), on_click)
}

#[inline(never)]
fn modal_hdr(title: &'static str, hint: &'static str) -> Vec<AnyView> {
    vec![crate::components::dom::el2(
        "stack g-2",
        d::h3_t("", title.to_string()),
        d::div_t("field-hint", hint.to_string()),
    )]
}

#[inline(never)]
fn push_warn_banners(out: &mut Vec<AnyView>, items: &[Value]) {
    for w in items {
        if let Some(ws) = w.as_str() {
            out.push(d::div_t("banner warn fs-12 sensitive-text", ws.to_string()));
        }
    }
}

#[inline(never)]
fn id_name_opts(
    items: &[Value],
    default_lbl: &'static str,
    id_key: &'static str,
    name_key: &'static str,
    dedup_eq: bool,
) -> Vec<(String, String)> {
    let mut opts = vec![(String::new(), default_lbl.to_string())];
    for item in items {
        let id = s_field(item, &[id_key]).to_string();
        if !id.is_empty() {
            let nm = s_field(item, &[name_key]);
            let lbl = if nm.is_empty() || (dedup_eq && nm == id) {
                id.clone()
            } else {
                crate::api::sbuf!(nm, " (", id, ")")
            };
            opts.push((id, lbl));
        }
    }
    opts
}

/// The interface qBittorrent is limited to. Empty means it can use any of them.
fn bound_interface(vpn: &Value) -> &str {
    let name = s_field(vpn, &["configured_interface"]).trim();
    if name.eq_ignore_ascii_case("any") {
        ""
    } else {
        name
    }
}

/// The single address qBittorrent is limited to. The wildcards match every interface.
fn bound_address(vpn: &Value) -> &str {
    match s_field(vpn, &["configured_address"]).trim() {
        "0.0.0.0" | "::" => "",
        address => address,
    }
}

/// An interface that has gone away stays listed, so the choice shown is the real one.
fn vpn_interface_opts(ifaces: &[Value], vpn: &Value) -> Vec<(String, String)> {
    let mut opts = id_name_opts(ifaces, "None (any interface)", "id", "name", true);
    let bound = bound_interface(vpn);
    if !opts.iter().any(|(id, _)| id == bound) {
        let label = if s_field(vpn, &["health"]) == "interface_missing" {
            crate::api::fmt_suf(&(bound), " (not found)")
        } else {
            bound.to_string()
        };
        opts.push((bound.to_string(), label));
    }
    opts
}

/// Settings to change for the chosen interface. The old address goes too, because
/// qBittorrent would otherwise stay limited to it after leaving the VPN.
fn vpn_interface_patch(vpn: &Value, chosen: &str) -> Vec<(&'static str, Value)> {
    let moved = chosen != bound_interface(vpn);
    let mut patch = Vec::new();
    if moved {
        patch.push(("current_network_interface", json!(chosen)));
    }
    if (moved || chosen.is_empty()) && !bound_address(vpn).is_empty() {
        patch.push(("current_interface_address", json!("")));
    }
    patch
}

#[inline(never)]
pub fn render_whitelist_badges(caps: &Value) -> Vec<AnyView> {
    let av = s_field(caps, &["app_version"]);
    if av.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if b_field(caps, &["is_prerelease"]) {
        out.push(d::badge_icon(
            "danger",
            "Prerelease Blocked".to_string(),
            IconKind::Alert,
        ));
    }
    let btn_ok = b_field(caps, &["btn_whitelisted"]);
    out.push(d::badge_icon(
        if btn_ok { "ok" } else { "warn" },
        if btn_ok {
            "BTN version compatible"
        } else {
            "BTN Check"
        }
        .to_string(),
        IconKind::Shield,
    ));
    if caps.get("ptp_whitelisted").is_some() {
        let ptp_ok = b_field(caps, &["ptp_whitelisted"]);
        out.push(d::badge_icon(
            if ptp_ok { "ok" } else { "warn" },
            if ptp_ok {
                "PTP version compatible"
            } else {
                "PTP Check"
            }
            .to_string(),
            IconKind::Shield,
        ));
    }
    out
}

#[inline(never)]
pub fn render_ip_audit_card(audit: &Value, on_refresh: Box<dyn Fn()>) -> AnyView {
    let ips = arr_field(audit, &["distinct_ips"]);
    let max_ip = i_field(audit, &["max_allowed"]).max(3) as usize;
    let exceeded = !audit.is_null() && (b_field(audit, &["exceeded"]) || ips.len() > max_ip);
    let tone = if audit.is_null() || ips.is_empty() {
        "info"
    } else if exceeded {
        "danger"
    } else {
        "ok"
    };
    let badge_lbl = if audit.is_null() {
        "Audit Pending".to_string()
    } else if exceeded {
        crate::api::sbuf!(ips.len(), "/", max_ip, " IPs — EXCEEDED")
    } else {
        crate::api::sbuf!(ips.len(), "/", max_ip, " IPs OK")
    };
    let mut kids = vec![crate::components::dom::el2(
        "row",
        crate::components::dom::el2(
            "flex wrap g-6 ai-c",
            crate::components::dom::strong_s("3-IP Fleet Egress Audit (BTN / PTP)"),
            d::badge_icon(
                tone,
                badge_lbl,
                if exceeded {
                    IconKind::Alert
                } else {
                    IconKind::Shield
                },
            ),
        ),
        d::btn_boxed("btn xs", "Refresh Audit".to_string(), false, on_refresh),
    )];
    if exceeded {
        kids.push(d::div_t(
            "banner danger fs-12",
            crate::api::sbuf!(
                "Fleet reports ",
                ips.len(),
                " distinct external IPs (BTN/PTP allow max ",
                max_ip,
                " simultaneous seeding IPs)."
            ),
        ));
    }
    if !ips.is_empty() {
        let chips: Vec<AnyView> = ips
            .iter()
            .filter_map(Value::as_str)
            .map(|ip| d::span_t("badge mono sensitive-text", ip.to_string()))
            .collect();
        kids.push(d::el("flex wrap g-4", chips));
    }
    push_warn_banners(&mut kids, arr_field(audit, &["warnings"]));
    let per = arr_field(audit, &["per_instance"]);
    if !per.is_empty() {
        let rows: Vec<AnyView> = per
            .iter()
            .map(|e| {
                let nm = s_field(e, &["display_name", "instance_id"]);
                let v4 = s_field(e, &["external_ipv4"]);
                let v6 = s_field(e, &["external_ipv6"]);
                let cnt = i_field(e, &["strict_tracker_torrents"]).max(0);
                let trks = arr_field(e, &["strict_trackers"])
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                d::tr_cells(vec![
                    d::td_t("fw-600", nm.to_string()),
                    d::td_t("mono sensitive-text fs-12", or_dash(v4)),
                    d::td_t("mono sensitive-text fs-12", or_dash(v6)),
                    d::td_t("mono", cnt.to_string()),
                    d::td_t("fs-12 field-hint sensitive-text", or_dash(&trks)),
                ])
            })
            .collect();
        kids.push(d::table_wrap(
            &["Instance", "IPv4", "IPv6", "Strict #", "Trackers"],
            "scroll-xs",
            rows,
        ));
    } else if !audit.is_null() {
        kids.push(crate::components::dom::div_s(
            "field-hint",
            "No external seeding IPs detected yet across reachable instances.",
        ));
    }
    d::el("subbox stack g-6", kids)
}

#[inline(never)]
pub fn render_create_torrent_modal(app: AppState) -> AnyView {
    let mode = d::sig_str("local");
    let inst_id = d::sig_str("");
    let source_path = d::sig_str("");
    let trackers = d::sig_str("");
    let private_flag = d::sig_bool(true);
    let piece_size = d::sig_str("");
    let comment = d::sig_str("");
    let source_tag = d::sig_str("");
    let output_path = d::sig_str("");
    let btn_preflight = d::sig_bool(true);
    let busy = d::sig_bool(false);
    let result = d::sig_null();

    d::modal_wide(
        app.torrent_create_open,
        "Create Torrent File",
        Box::new(|| {
            modal_hdr(
                "Create .torrent",
                "Build locally with monarr-maker (BTN upload preflight) or submit to remote qBittorrent creator API.",
            )
        }),
        Box::new(move || {
            let mode_ctrl = d::segmented(
                vec![
                    ("local", "Local (monarr-maker)"),
                    ("remote", "Remote (qBit 5.x)"),
                ],
                mode,
            );
            let remote_inst = d::show_if(
                move || mode.get() == "remote",
                move || {
                    let opts = id_name_opts(
                        &app.qbit_instances.get(),
                        "Default Instance",
                        "instance_id",
                        "display_name",
                        false,
                    );
                    d::label_field(
                        "",
                        "Target qBittorrent Instance",
                        d::select_ex(
                            "",
                            "input-sm",
                            "Target qBittorrent Instance",
                            Box::new(move || inst_id.get()),
                            Box::new(move |v| inst_id.set(v)),
                            Box::new(move || opts.clone()),
                        ),
                    )
                },
            );
            let src_field = view! {
                <div class="field">
                    <label>"Source File or Directory Path"</label>
                    <input type="text" class="sensitive-text" aria-label="Source File or Directory Path" placeholder="/data/media/Show.S01.1080p" prop:value=move || source_path.get() on:input=move |ev| source_path.set(event_target_value(&ev)) />
                </div>
            }.into_any();
            let trk_field = d::label_field(
                "",
                "Tracker Announce URLs (one per line or comma-separated)",
                view! {
                    <textarea rows="3" class="sensitive-text mono" aria-label="Tracker Announce URLs" placeholder="https://landof.tv/..." prop:value=move || trackers.get() on:input=move |ev| trackers.set(event_target_value(&ev))></textarea>
                }.into_any(),
            );
            let grid_fields = crate::components::dom::el4("two-col", d::field_select("Piece Size", piece_size, PIECE_SIZE_OPTS), view! {
                        <div class="field">
                            <label>"Source Tag (optional, e.g. BTN)"</label>
                            <input type="text" class="sensitive-text" aria-label="Source Tag" placeholder="BTN" prop:value=move || source_tag.get() on:input=move |ev| source_tag.set(event_target_value(&ev)) />
                        </div>
                    }.into_any(), view! {
                        <div class="field">
                            <label>"Comment (optional)"</label>
                            <input type="text" class="sensitive-text" aria-label="Comment" prop:value=move || comment.get() on:input=move |ev| comment.set(event_target_value(&ev)) />
                        </div>
                    }.into_any(), d::show_if(
                        move || mode.get() == "local",
                        move || {
                            view! {
                                <div class="field">
                                    <label>"Output .torrent Path (optional)"</label>
                                    <input type="text" class="sensitive-text" aria-label="Output .torrent Path" placeholder="/data/torrents/out.torrent" prop:value=move || output_path.get() on:input=move |ev| output_path.set(event_target_value(&ev)) />
                                </div>
                            }.into_any()
                        },
                    ));
            let checks = crate::components::dom::el2(
                "flex wrap g-10",
                d::checkbox_row(
                    "check-row",
                    "Private torrent (BEP-27: disable DHT/PeX/LSD)",
                    private_flag,
                ),
                d::show_if(
                    move || mode.get() == "local",
                    move || {
                        d::checkbox_row(
                            "check-row",
                            "Run BTN upload preflight validation",
                            btn_preflight,
                        )
                    },
                ),
            );
            let result_box = d::dyn_v(move || {
                let rv = result.get();
                if rv.is_null() {
                    return d::empty();
                }
                let ih = s_field(&rv, &["info_hash", "infohash_v1", "task_id"]);
                let out_p = s_field(&rv, &["output_path", "path"]);
                let psz = i_field(&rv, &["piece_size"]).max(0) as u64;
                let files = i_field(&rv, &["file_count", "files"]).max(0);
                let pf_ok = rv
                    .get("btn_preflight_ok")
                    .or_else(|| rv.pointer("/preflight/ok"))
                    .and_then(Value::as_bool);
                let mut rkids = vec![crate::components::dom::el2(
                    "flex wrap g-6 ai-c",
                    d::badge_icon(
                        "ok",
                        "Torrent Created / Queued".to_string(),
                        IconKind::Check,
                    ),
                    match pf_ok {
                        Some(true) => crate::components::dom::badge_s("ok", "BTN Preflight OK"),
                        Some(false) => {
                            crate::components::dom::badge_s("warn", "BTN Preflight Warnings")
                        }
                        None => d::empty(),
                    },
                )];
                let mut kvs = Vec::new();
                if !ih.is_empty() {
                    kvs.push((
                        "InfoHash / Task",
                        ih.to_string(),
                        "kv-val mono sensitive-text",
                    ));
                }
                if !out_p.is_empty() {
                    kvs.push(("Output", out_p.to_string(), "kv-val mono sensitive-text"));
                }
                if psz > 0 {
                    kvs.push(("Piece Size", fmt_bytes(psz), "kv-val mono"));
                }
                if files > 0 {
                    kvs.push(("Files", files.to_string(), "kv-val mono"));
                }
                if !kvs.is_empty() {
                    rkids.push(d::kv_grid(kvs));
                }
                push_warn_banners(&mut rkids, arr_field(&rv, &["warnings", "errors"]));
                d::el("subbox stack g-6", rkids)
            });
            vec![
                mode_ctrl,
                remote_inst,
                src_field,
                trk_field,
                grid_fields,
                checks,
                result_box,
            ]
        }),
        Box::new(move || {
            vec![
                d::btn("btn sm ghost", "Close", move || {
                    app.torrent_create_open.set(false);
                }),
                busy_btn(
                    "btn sm primary",
                    "Create .torrent",
                    "Creating...",
                    busy,
                    Box::new(move || {
                        let sp = source_path.get_untracked().trim().to_string();
                        if sp.is_empty() {
                            app.toast("warn", "Enter a source file or directory path");
                            return;
                        }
                        if sp.contains("..") {
                            app.toast("danger", "Source path cannot contain '..'");
                            return;
                        }
                        let op = output_path.get_untracked().trim().to_string();
                        if op.contains("..") {
                            app.toast("danger", "Output path cannot contain '..'");
                            return;
                        }
                        let trk_list: Vec<String> = trackers
                            .get_untracked()
                            .split(['\n', ','])
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let cur_m = mode.get_untracked();
                        let iid = inst_id.get_untracked().trim().to_string();
                        let ps = piece_size.get_untracked().trim().parse::<u64>().ok();
                        let cmt = comment.get_untracked().trim().to_string();
                        let stag = source_tag.get_untracked().trim().to_string();
                        let body = json!({
                            "mode": cur_m,
                            "instance_id": if cur_m == "remote" { non_empty(iid) } else { None },
                            "source_path": sp,
                            "trackers": trk_list,
                            "private": private_flag.get_untracked(),
                            "piece_size": ps,
                            "comment": non_empty(cmt),
                            "source_tag": non_empty(stag),
                            "output_path": if cur_m == "local" { non_empty(op) } else { None },
                            "btn_preflight": cur_m == "local" && btn_preflight.get_untracked(),
                        });
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/transfers/create-torrent".to_string(),
                            Some(body),
                            Some(busy),
                            "Create torrent failed",
                            Box::new(move |v| {
                                let _ = result.try_set(v);
                                app.toast("ok", "Torrent creation succeeded");
                            }),
                        );
                    }),
                ),
            ]
        }),
    )
}

const PREF_SPEC: &[(&str, &str, PrefKind)] = &[
    ("listen_port", "Listen Port", PrefKind::Int),
    ("random_port", "Randomize Port on Startup", PrefKind::Bool),
    ("upnp", "UPnP / NAT-PMP Port Forwarding", PrefKind::Bool),
    ("dht", "Distributed peer discovery (DHT)", PrefKind::Bool),
    ("pex", "Peer exchange (PeX)", PrefKind::Bool),
    ("lsd", "Local peer discovery (LSD)", PrefKind::Bool),
    ("anonymous_mode", "Anonymous Mode", PrefKind::Bool),
    ("encryption", "Peer encryption", PrefKind::Int),
    (
        "queueing_enabled",
        "Torrent Queueing Enabled",
        PrefKind::Bool,
    ),
    (
        "max_active_downloads",
        "Max Active Downloads",
        PrefKind::Int,
    ),
    ("max_active_uploads", "Max Active Uploads", PrefKind::Int),
    ("max_active_torrents", "Max Active Torrents", PrefKind::Int),
    (
        "max_active_checking_torrents",
        "Max Active Checking",
        PrefKind::Int,
    ),
    (
        "dont_count_slow_torrents",
        "Don't Count Slow Torrents",
        PrefKind::Bool,
    ),
    ("save_path", "Default Save Path", PrefKind::Str),
    (
        "temp_path_enabled",
        "Use Incomplete Download Path",
        PrefKind::Bool,
    ),
    ("temp_path", "Incomplete Download Path", PrefKind::Str),
    (
        "auto_tmm_enabled",
        "Organize torrents automatically by category",
        PrefKind::Bool,
    ),
    ("torrent_content_layout", "Content Layout", PrefKind::Layout),
    ("dl_limit", "Download limit (bytes/s)", PrefKind::Int),
    ("up_limit", "Upload limit (bytes/s)", PrefKind::Int),
    (
        "alt_dl_limit",
        "Alternate download limit (bytes/s)",
        PrefKind::Int,
    ),
    (
        "alt_up_limit",
        "Alternate upload limit (bytes/s)",
        PrefKind::Int,
    ),
    (
        "scheduler_enabled",
        "Alt-Speed Scheduler Enabled",
        PrefKind::Bool,
    ),
    ("max_ratio_enabled", "Max Ratio Enabled", PrefKind::Bool),
    ("max_ratio", "Max Share Ratio", PrefKind::Float),
    (
        "max_seeding_time_enabled",
        "Max Seeding Time Enabled",
        PrefKind::Bool,
    ),
    ("max_seeding_time", "Max Seeding Time (mins)", PrefKind::Int),
    (
        "max_inactive_seeding_time_enabled",
        "Max Inactive Seed Enabled",
        PrefKind::Bool,
    ),
    (
        "max_inactive_seeding_time",
        "Max Inactive Seed (mins)",
        PrefKind::Int,
    ),
    ("max_ratio_act", "Share Limit Action", PrefKind::ShareAction),
    ("async_io_threads", "Async I/O Threads", PrefKind::Int),
    ("disk_cache", "Disk Cache (MiB, -1=Auto)", PrefKind::Int),
    (
        "enable_coalesce_read_write",
        "Coalesce Reads & Writes",
        PrefKind::Bool,
    ),
    (
        "current_interface_address",
        "Bind Interface IP Address",
        PrefKind::Str,
    ),
    (
        "share_limits_mode",
        "Share Limits Mode (qBit 5.3+)",
        PrefKind::ShareMode,
    ),
    (
        "schedule_from_hour",
        "Scheduler From Hour (0–23)",
        PrefKind::Int,
    ),
    (
        "schedule_from_min",
        "Scheduler From Minute (0–59)",
        PrefKind::Int,
    ),
    (
        "schedule_to_hour",
        "Scheduler To Hour (0–23)",
        PrefKind::Int,
    ),
    (
        "schedule_to_min",
        "Scheduler To Minute (0–59)",
        PrefKind::Int,
    ),
    (
        "scheduler_days",
        "Days to use alternate limits",
        PrefKind::Int,
    ),
    (
        "ip_filter_enabled",
        "IP Blocklist Filter Enabled",
        PrefKind::Bool,
    ),
    (
        "ip_filter_path",
        "IP Blocklist Path (no '..')",
        PrefKind::Str,
    ),
    (
        "ip_filter_trackers",
        "Apply IP Filter to Trackers",
        PrefKind::Bool,
    ),
    (
        "bittorrent_protocol",
        "Peer connection protocol",
        PrefKind::Int,
    ),
    (
        "utp_tcp_mixed_mode",
        "Sharing bandwidth between TCP and µTP",
        PrefKind::Int,
    ),
    (
        "ssrf_mitigation",
        "Local network protection (SSRF)",
        PrefKind::Bool,
    ),
    (
        "validate_https_tracker_certificate",
        "Validate HTTPS Tracker Certs",
        PrefKind::Bool,
    ),
    (
        "resolve_peer_countries",
        "Resolve Peer Countries",
        PrefKind::Bool,
    ),
    (
        "announce_to_all_trackers",
        "Announce to All Trackers in Tier",
        PrefKind::Bool,
    ),
    (
        "announce_to_all_tiers",
        "Announce to All Tiers",
        PrefKind::Bool,
    ),
    ("hashing_threads", "Hashing Threads (lt 2.1)", PrefKind::Int),
    ("file_pool_size", "File Pool Size", PrefKind::Int),
    (
        "checking_memory_use",
        "Checking Memory Use (MiB)",
        PrefKind::Int,
    ),
    (
        "memory_working_set_limit",
        "Physical RAM Working Set Limit (MiB)",
        PrefKind::Int,
    ),
    (
        "disk_cache_ttl",
        "Disk Cache Expiry (s, lt 1.2)",
        PrefKind::Int,
    ),
    ("disk_queue_size", "Disk Queue Size (bytes)", PrefKind::Int),
    ("disk_io_type", "Disk access method", PrefKind::Int),
    ("disk_io_read_mode", "Read cache", PrefKind::Int),
    ("disk_io_write_mode", "Write cache", PrefKind::Int),
    (
        "resume_data_storage_type",
        "Resume Data Storage",
        PrefKind::ResumeStorage,
    ),
    (
        "enable_piece_extent_affinity",
        "Piece Extent Affinity",
        PrefKind::Bool,
    ),
    (
        "send_buffer_watermark",
        "Send Buffer Watermark (KiB)",
        PrefKind::Int,
    ),
    (
        "send_buffer_low_watermark",
        "Send Buffer Low Watermark (KiB)",
        PrefKind::Int,
    ),
    (
        "send_buffer_watermark_factor",
        "Send Buffer Watermark Factor (%)",
        PrefKind::Int,
    ),
    (
        "connection_speed",
        "Outgoing Connection Speed (/s)",
        PrefKind::Int,
    ),
    ("socket_backlog_size", "Socket Backlog Size", PrefKind::Int),
    (
        "socket_send_buffer_size",
        "Socket Send Buffer (B, 0=Auto)",
        PrefKind::Int,
    ),
    (
        "socket_receive_buffer_size",
        "Socket Receive Buffer (B, 0=Auto)",
        PrefKind::Int,
    ),
    (
        "peer_turnover",
        "Peer Turnover Disconnect (%)",
        PrefKind::Int,
    ),
    (
        "peer_turnover_cutoff",
        "Peer Turnover Cutoff (%)",
        PrefKind::Int,
    ),
    (
        "peer_turnover_interval",
        "Peer Turnover Interval (s)",
        PrefKind::Int,
    ),
    (
        "request_queue_size",
        "Max Outstanding Requests / Peer",
        PrefKind::Int,
    ),
    (
        "max_concurrent_http_announces",
        "Max Concurrent HTTP Announces",
        PrefKind::Int,
    ),
    (
        "max_outstanding_block_requests",
        "Max Outstanding Block Requests",
        PrefKind::Int,
    ),
    (
        "stop_tracker_timeout",
        "Stop Tracker Timeout (s)",
        PrefKind::Int,
    ),
    (
        "shutdown_timeout",
        "Graceful Shutdown Timeout (s)",
        PrefKind::Int,
    ),
    (
        "upload_slots_behavior",
        "Upload slot allocation",
        PrefKind::Int,
    ),
    (
        "upload_choking_algorithm",
        "Peer upload priority",
        PrefKind::Int,
    ),
    (
        "seeding_outgoing_connections",
        "Allow Seeding Outgoing Connects",
        PrefKind::Bool,
    ),
    ("max_connec", "Max Global Connections", PrefKind::Int),
    (
        "max_connec_per_torrent",
        "Max Connections / Torrent",
        PrefKind::Int,
    ),
    ("max_uploads", "Max Global Upload Slots", PrefKind::Int),
    (
        "max_uploads_per_torrent",
        "Max Upload Slots / Torrent",
        PrefKind::Int,
    ),
    (
        "banned_IPs",
        "Blocked IP addresses, one per line",
        PrefKind::Str,
    ),
];

fn active_instance_id(app: AppState) -> String {
    let cur = app.qbit_active_instance.get_untracked();
    if !cur.is_empty() {
        return cur;
    }
    app.qbit_instances.with_untracked(|list| {
        list.first()
            .map(|i| s_field(i, &["instance_id"]).to_string())
            .unwrap_or_default()
    })
}

#[inline(never)]
fn resolve_inst_id(app: AppState, inst_id: RwSignal<String>) -> String {
    let cur = inst_id.get();
    if !cur.is_empty() {
        return cur;
    }
    let d_id = active_instance_id(app);
    if !d_id.is_empty() {
        inst_id.set(d_id.clone());
    }
    d_id
}

fn instance_selector_bar(app: AppState, active: RwSignal<String>) -> AnyView {
    instance_selector_bar_guarded(app, active, None)
}

fn instance_selector_bar_guarded(
    app: AppState,
    active: RwSignal<String>,
    patch: Option<PrefPatchSigs>,
) -> AnyView {
    d::dyn_v_boxed(Box::new(move || {
        let insts = app.qbit_instances.get();
        if insts.len() <= 1 {
            return d::empty();
        }
        let cur = active.get();
        let btns: Vec<AnyView> = insts
            .into_iter()
            .filter_map(|i| {
                let id = s_field(&i, &["instance_id"]).to_string();
                if id.is_empty() {
                    return None;
                }
                let dn = s_field(&i, &["display_name"]);
                let lbl = if dn.is_empty() {
                    id.clone()
                } else {
                    dn.to_string()
                };
                let is_on = cur == id || (cur.is_empty());
                let id_c = id.clone();
                let id_clk = id;
                Some(d::btn_dyn(
                    move || {
                        let sel = active.get();
                        if sel == id_c || (sel.is_empty() && is_on) {
                            "chip active"
                        } else {
                            "chip"
                        }
                    },
                    || false,
                    move || lbl.clone(),
                    move || {
                        if active.get_untracked() == id_clk {
                            return;
                        }
                        if let Some(sigs) = patch {
                            if sigs.busy.get_untracked() {
                                return;
                            }
                            if !sigs.draft.with_untracked(BTreeMap::is_empty)
                                || !sigs.draft_text.with_untracked(BTreeMap::is_empty)
                            {
                                sigs.pending_switch.set(Some(id_clk.clone()));
                                return;
                            }
                            sigs.pending_switch.set(None);
                        }
                        active.set(id_clk.clone());
                        app.qbit_active_instance.set(id_clk.clone());
                    },
                ))
            })
            .collect();
        d::el("chip-bar", btns)
    }))
}

#[inline(never)]
pub fn render_path_verify_report(rep: &Value) -> AnyView {
    if rep.is_null() {
        return d::empty();
    }
    let all_ok = b_field(rep, &["all_ok"]);
    let tested = !arr_field(rep, &["items"]).is_empty()
        && arr_field(rep, &["items"])
            .iter()
            .all(|i| i["hardlink_ok"].as_bool() == Some(true));
    let def_sp = s_field(rep, &["default_save_path"]).to_string();
    let items = arr_field(rep, &["items"]);
    let mut kids = vec![crate::components::dom::el2(
        "row",
        d::badge_icon(
            if all_ok && tested { "ok" } else { "warn" },
            if all_ok && tested {
                "All tested paths and hardlinks passed".to_string()
            } else {
                "Some path or hardlink checks failed or were skipped".to_string()
            },
            if all_ok && tested {
                IconKind::Check
            } else {
                IconKind::Alert
            },
        ),
        if def_sp.is_empty() {
            d::empty()
        } else {
            d::span_t(
                "field-hint mono sensitive-text",
                crate::api::fmt_pre("default: ", &(def_sp)),
            )
        },
    )];
    if !items.is_empty() {
        let rows: Vec<AnyView> = items
            .iter()
            .map(|it| {
                let lbl = s_field(it, &["label"]).to_string();
                let rem = s_field(it, &["remote_path"]).to_string();
                let loc = s_field(it, &["mapped_local_path"]).to_string();
                let exists = b_field(it, &["exists"]);
                let rw = b_field(it, &["readable"]) && b_field(it, &["writable"]);
                let hl = it.get("hardlink_ok").and_then(Value::as_bool);
                let same_fs = it.get("same_device_as_media").and_then(Value::as_bool);
                let err = s_field(it, &["error"]).to_string();
                let (hl_tone, hl_lbl) = match (hl, same_fs) {
                    (Some(true), _) => ("ok", "Hardlink OK"),
                    (Some(false), Some(false)) => ("danger", "EXDEV (Cross-FS)"),
                    (Some(false), _) => ("danger", "Hardlink Fail"),
                    (None, Some(true)) => ("info", "Same FS · Link untested"),
                    (None, Some(false)) => ("warn", "Different FS"),
                    _ => ("info", "N/A"),
                };
                d::tr_cells(vec![
                    d::td_t("fw-600", lbl),
                    d::td_t(
                        "mono sensitive-text fs-12",
                        crate::api::sbuf!(rem, " → ", loc),
                    ),
                    d::td_v(
                        "",
                        d::status_badge(
                            if exists && rw { "ok" } else { "danger" },
                            if exists && rw {
                                "R/W OK"
                            } else if exists {
                                "No Write"
                            } else {
                                "Missing"
                            }
                            .to_string(),
                        ),
                    ),
                    d::td_v("", d::status_badge(hl_tone, hl_lbl.to_string())),
                    d::td_t("field-hint sensitive-text", err),
                ])
            })
            .collect();
        kids.push(d::table_wrap(
            &[
                "Path",
                "Remote → Local",
                "Access",
                "Hardlink / FS",
                "Detail",
            ],
            "scroll-md",
            rows,
        ));
    }
    d::el("subbox stack g-8", kids)
}

#[inline(never)]
pub fn render_instance_diag(diag: &Value) -> AnyView {
    if diag.is_null() {
        return d::empty();
    }
    let st = s_field(diag, &["status"]);
    let tone = match st {
        "healthy" | "ok" => "ok",
        "critical" | "error" => "danger",
        _ => "warn",
    };
    let issues = arr_field(diag, &["issues"]);
    let mut kids = vec![crate::components::dom::el2(
        "row",
        d::badge_icon(
            tone,
            crate::api::fmt_pre(
                "Instance Health: ",
                &(if st.is_empty() { "checked" } else { st }),
            ),
            if tone == "ok" {
                IconKind::Check
            } else {
                IconKind::Alert
            },
        ),
        d::span_t(
            "badge mono",
            crate::api::fmt_suf(&(issues.len()), " diagnostic notice(s)"),
        ),
    )];
    if issues.is_empty() {
        kids.push(crate::components::dom::div_s(
            "field-hint",
            "No connectivity, VPN, disk, I/O overload, or whitelist issues detected.",
        ));
    } else {
        for iss in issues {
            let sev = s_field(iss, &["severity"]);
            let code = s_field(iss, &["code"]).to_string();
            let sum = s_field(iss, &["summary"]).to_string();
            let act = s_field(iss, &["suggested_action"]).to_string();
            let itone = if sev.eq_ignore_ascii_case("critical") || sev.eq_ignore_ascii_case("high")
            {
                "danger"
            } else if sev.eq_ignore_ascii_case("warning") || sev.eq_ignore_ascii_case("warn") {
                "warn"
            } else {
                "info"
            };
            let mut row_kids = vec![crate::components::dom::el2(
                "flex wrap g-6",
                d::status_badge(itone, code),
                d::strong_cls("sensitive-text", sum),
            )];
            if !act.is_empty() {
                row_kids.push(d::div_t(
                    "field-hint sensitive-text",
                    crate::api::fmt_pre("Recovery: ", &(act)),
                ));
            }
            kids.push(d::el("subbox stack g-4", row_kids));
        }
    }
    d::el("subbox stack g-8", kids)
}

#[derive(Clone, Copy)]
struct CatFormSigs {
    name: RwSignal<String>,
    save: RwSignal<String>,
    dl: RwSignal<String>,
    ratio: RwSignal<String>,
    seed_m: RwSignal<String>,
    inact_m: RwSignal<String>,
    mode: RwSignal<String>,
    act: RwSignal<String>,
    /// The action of the category being edited, when Monarr may not send it.
    held_act: RwSignal<String>,
}

impl CatFormSigs {
    #[inline(never)]
    fn clear(self) {
        for s in [
            self.name,
            self.save,
            self.dl,
            self.ratio,
            self.seed_m,
            self.inact_m,
            self.mode,
            self.act,
            self.held_act,
        ] {
            let _ = s.try_set(String::new());
        }
    }
}

#[derive(Clone, Copy)]
struct CatsLoadState {
    gen: RwSignal<u64>,
    loading: RwSignal<bool>,
    err: RwSignal<String>,
    cats: RwSignal<Vec<Value>>,
    tags: RwSignal<Vec<Value>>,
}

#[inline(never)]
fn reload_cats_tags(id: &str, st: CatsLoadState) {
    let my_gen = st.gen.get_untracked().wrapping_add(1);
    st.gen.set(my_gen);
    st.loading.set(true);
    st.err.set(String::new());
    let q = inst_query(id);
    let cats_ep = crate::api::fmt_pre("/api/v1/transfers/categories", &q);
    let tags_ep = crate::api::fmt_pre("/api/v1/transfers/tags", &q);
    leptos::task::spawn_local(async move {
        let mut errs = Vec::new();
        match crate::api::api_get(&cats_ep).await {
            Ok(v) => {
                if st.gen.try_get_untracked() != Some(my_gen) {
                    return;
                }
                let _ = st.cats.try_set(arr_field(&v, &["categories"]).to_vec());
            }
            Err(e) => errs.push(crate::api::fmt_pre("categories: ", &e)),
        }
        match crate::api::api_get(&tags_ep).await {
            Ok(v) => {
                if st.gen.try_get_untracked() != Some(my_gen) {
                    return;
                }
                let _ = st.tags.try_set(arr_field(&v, &["tags"]).to_vec());
            }
            Err(e) => errs.push(crate::api::fmt_pre("tags: ", &e)),
        }
        if st.gen.try_get_untracked() == Some(my_gen) {
            let _ = st.err.try_set(errs.join(" · "));
            let _ = st.loading.try_set(false);
        }
    });
}

#[derive(Clone, Copy)]
struct ArmedCatsCtx {
    app: AppState,
    busy: RwSignal<bool>,
    load: CatsLoadState,
}

struct ArmedDelSpec<'a> {
    prefix: &'static str,
    name: &'a str,
    err_ctx: &'static str,
    ok_msg: &'static str,
}

#[inline(never)]
fn armed_delete_item(
    ctx: ArmedCatsCtx,
    armed: RwSignal<Option<String>>,
    cid: &str,
    spec: ArmedDelSpec<'_>,
) {
    if armed.get_untracked().as_deref() != Some(spec.name) {
        armed.set(Some(spec.name.to_string()));
        return;
    }
    armed.set(None);
    let ep = crate::api::sbuf!(spec.prefix, url_encode(spec.name), inst_query(cid));
    let id_r = cid.to_string();
    let ok_msg = spec.ok_msg;
    spawn_req_cb(
        ctx.app,
        "DELETE",
        ep,
        None,
        Some(ctx.busy),
        spec.err_ctx,
        Box::new(move |_| {
            ctx.app.toast("ok", ok_msg);
            reload_cats_tags(&id_r, ctx.load);
        }),
    );
}

#[inline(never)]
pub fn render_qbit_cats_drawer(app: AppState, cats_cache: RwSignal<Vec<Value>>) -> AnyView {
    let inst_id = d::sig_str("");
    let tags = d::sig_vals();
    let cats_load = CatsLoadState {
        gen: crate::components::dom::sig_u64(0),
        loading: d::sig_bool(false),
        err: d::sig_str(""),
        cats: cats_cache,
        tags,
    };
    let form = CatFormSigs {
        name: d::sig_str(""),
        save: d::sig_str(""),
        dl: d::sig_str(""),
        ratio: d::sig_str(""),
        seed_m: d::sig_str(""),
        inact_m: d::sig_str(""),
        mode: d::sig_str(""),
        act: d::sig_str(""),
        held_act: d::sig_str(""),
    };
    let new_tags = d::sig_str("");
    let armed_del_cat = d::sig_opt_str();
    let armed_del_tag = d::sig_opt_str();
    let busy = d::sig_bool(false);

    Effect::new(move |_| {
        if app.qbit_cats_open.get() {
            let id = resolve_inst_id(app, inst_id);
            armed_del_cat.set(None);
            armed_del_tag.set(None);
            reload_cats_tags(&id, cats_load);
        } else {
            cats_load.gen.update(|g| *g = g.wrapping_add(1));
        }
    });

    d::modal_wide(
        app.qbit_cats_open,
        "qBittorrent Categories and Tags Manager",
        Box::new(move || {
            modal_hdr(
                "Categories & Tags Manager",
                "Manage qBittorrent categories (with save/download paths) & tags",
            )
        }),
        Box::new(move || {
            let status_banner = d::dyn_v(move || {
                let err = cats_load.err.get();
                if !err.is_empty() {
                    crate::components::dom::el2(
                        "banner warn",
                        d::div_t(
                            "f-1 sensitive-text",
                            crate::api::fmt_pre("Load failed: ", &err),
                        ),
                        d::btn("btn sm", "Retry", move || {
                            reload_cats_tags(&inst_id.get_untracked(), cats_load);
                        }),
                    )
                } else if cats_load.loading.get() {
                    crate::components::dom::div_s("field-hint", "Loading categories & tags…")
                } else {
                    d::empty()
                }
            });
            let cats_form = d::el(
                "two-col",
                vec![
                    d::field_input(
                        "Category Name (use '/' for subcategory)",
                        "e.g. tv/4k",
                        form.name,
                    ),
                    view! {
                        <div class="field">
                            <label>"Save Path (optional)"</label>
                            <input type="text" class="sensitive-text" aria-label="Save Path" placeholder="/downloads/tv" prop:value=move || form.save.get() on:input=move |ev| form.save.set(event_target_value(&ev)) />
                        </div>
                    }.into_any(),
                    view! {
                        <div class="field">
                            <label>"Download / Temp Path (optional)"</label>
                            <input type="text" class="sensitive-text" aria-label="Download / Temp Path" placeholder="/downloads/incomplete" prop:value=move || form.dl.get() on:input=move |ev| form.dl.set(event_target_value(&ev)) />
                        </div>
                    }.into_any(),
                    d::num_field("Ratio Limit", "", "0.1", "Default", form.ratio),
                    d::num_field(
                        "Seeding Time Limit (mins)",
                        "",
                        "",
                        "Default",
                        form.seed_m,
                    ),
                    d::num_field(
                        "Inactive Seed Limit (mins)",
                        "",
                        "",
                        "Default",
                        form.inact_m,
                    ),
                    d::field_select(
                        "Share Limits Mode (qBit 5.3+)",
                        form.mode,
                        SHARE_LIMITS_MODE_OPTS,
                    ),
                    d::label_field(
                        "",
                        "Share Limit Action",
                        d::select_ex(
                            "",
                            "",
                            "Share Limit Action",
                            Box::new(move || form.act.get()),
                            Box::new(move |v| form.act.set(v)),
                            Box::new(move || category_action_opts(&form.held_act.get())),
                        ),
                    ),
                ],
            );
            let cat_actions = crate::components::dom::el2(
                "flex g-6",
                busy_btn(
                    "btn sm primary",
                    "Save Category",
                    "Saving...",
                    busy,
                    Box::new(move || {
                        let cid_save = inst_id.get_untracked();
                        let nm = form.name.get_untracked().trim().to_string();
                        if nm.is_empty() {
                            app.toast("warn", "Enter a category name");
                            return;
                        }
                        let sp = form.save.get_untracked().trim().to_string();
                        let dp = form.dl.get_untracked().trim().to_string();
                        let mut body = json!({ "name": nm, "save_path": sp });
                        if !dp.is_empty() {
                            body["download_path"] = json!(dp);
                        }
                        if let Ok(r) = form.ratio.get_untracked().trim().parse::<f64>() {
                            body["ratio_limit"] = json!(r);
                        }
                        if let Ok(sm) = form.seed_m.get_untracked().trim().parse::<i64>() {
                            body["seeding_time_limit"] = json!(sm);
                        }
                        if let Ok(im) = form.inact_m.get_untracked().trim().parse::<i64>() {
                            body["inactive_seeding_time_limit"] = json!(im);
                        }
                        let md = form.mode.get_untracked();
                        if !md.is_empty() {
                            body["share_limits_mode"] = json!(md);
                        }
                        let ac = form.act.get_untracked();
                        if !ac.is_empty() {
                            body["share_limit_action"] = json!(ac);
                        }
                        if !cid_save.is_empty() {
                            body["instance_id"] = json!(cid_save);
                        }
                        let id_r = cid_save;
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/transfers/categories".to_string(),
                            Some(body),
                            Some(busy),
                            "Save category failed",
                            Box::new(move |_| {
                                form.clear();
                                app.toast("ok", "Category saved");
                                reload_cats_tags(&id_r, cats_load);
                            }),
                        );
                    }),
                ),
                d::btn("btn sm ghost", "Clear Form", move || {
                    form.clear();
                }),
            );
            let cat_table_dyn = d::dyn_v(move || {
                let cur_id = inst_id.get();
                let incog = app.incognito.get();
                let mut sorted_cats = cats_cache.get();
                crate::api::sort_slice_by(&mut sorted_cats, |a, b| {
                    s_field(a, &["name"])
                        .to_ascii_lowercase()
                        .cmp(&s_field(b, &["name"]).to_ascii_lowercase())
                });
                if sorted_cats.is_empty() {
                    return crate::components::dom::div_s(
                        "field-hint",
                        "No categories configured on this instance.",
                    );
                }
                let cat_rows: Vec<AnyView> = sorted_cats
                    .into_iter()
                    .map(|c| {
                        let nm = s_field(&c, &["name"]).to_string();
                        let sp = s_field(&c, &["save_path"]).to_string();
                        let dp = s_field(&c, &["download_path"]).to_string();
                        let t_cnt = i_field(&c, &["torrent_count", "count", "torrents"]);
                        let ratio_s = c
                            .get("ratio_limit")
                            .and_then(Value::as_f64)
                            .map(fmt_fixed2)
                            .unwrap_or_default();
                        let seed_s = c
                            .get("seeding_time_limit")
                            .and_then(Value::as_i64)
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        let inact_s = c
                            .get("inactive_seeding_time_limit")
                            .and_then(Value::as_i64)
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        let mode_s = s_field(&c, &["share_limits_mode"]).to_string();
                        let act_s = s_field(&c, &["share_limit_action"]).to_string();
                        let depth = nm.matches('/').count();
                        let tree_lbl = if depth == 0 {
                            nm.clone()
                        } else {
                            let leaf = nm.rsplit('/').next().unwrap_or(&nm);
                            let mut pfx = String::with_capacity(depth * 2 + leaf.len() + 3);
                            for _ in 0..depth {
                                pfx.push_str("  ");
                            }
                            pfx.push_str("↳ ");
                            pfx.push_str(leaf);
                            pfx
                        };
                        let mut lim_bits = Vec::new();
                        if !ratio_s.is_empty() {
                            lim_bits.push(crate::api::fmt_pre("R:", &ratio_s));
                        }
                        if !seed_s.is_empty() {
                            lim_bits.push(crate::api::fmt_wrap("T:", &seed_s, "m"));
                        }
                        if !inact_s.is_empty() {
                            lim_bits.push(crate::api::fmt_wrap("I:", &inact_s, "m"));
                        }
                        if !mode_s.is_empty() {
                            lim_bits.push(mode_s.clone());
                        }
                        if !act_s.is_empty() {
                            lim_bits.push(act_s.clone());
                        }
                        let lim_summary = if lim_bits.is_empty() {
                            "—".to_string()
                        } else {
                            lim_bits.join(" · ")
                        };
                        let nm_e = nm.clone();
                        let sp_e = sp.clone();
                        let dp_e = dp.clone();
                        let r_e = ratio_s;
                        let s_e = seed_s;
                        let i_e = inact_s;
                        let m_e = mode_s;
                        let a_e = act_s;
                        let nm_d = nm.clone();
                        let nm_c = nm.clone();
                        let cid_d = cur_id.clone();
                        let tip = if incog { String::new() } else { nm };
                        d::tr_cells(vec![
                            d::td_t_title("mono fw-600 nowrap sensitive-text", tip, tree_lbl),
                            d::td_t("mono sensitive-text fs-12", sp),
                            d::td_t("mono sensitive-text fs-12", or_dash(&dp)),
                            d::td_t("mono fs-12 field-hint", lim_summary),
                            d::td_v(
                                "",
                                crate::components::dom::el2(
                                    "flex g-4",
                                    d::btn("btn xs", "Edit", move || {
                                        form.name.set(nm_e.clone());
                                        form.save.set(sp_e.clone());
                                        form.dl.set(dp_e.clone());
                                        form.ratio.set(r_e.clone());
                                        form.seed_m.set(s_e.clone());
                                        form.inact_m.set(i_e.clone());
                                        form.mode.set(m_e.clone());
                                        let held = removal_label(&a_e).is_some();
                                        let (act, held_act) = if held {
                                            ("", a_e.as_str())
                                        } else {
                                            (a_e.as_str(), "")
                                        };
                                        form.held_act.set(held_act.to_string());
                                        form.act.set(act.to_string());
                                    }),
                                    d::btn_dyn(
                                        move || "btn xs danger",
                                        move || busy.get(),
                                        move || {
                                            if armed_del_cat.get().as_deref() == Some(nm_c.as_str())
                                            {
                                                if t_cnt > 0 {
                                                    crate::api::fmt_wrap("Confirm (", &t_cnt, ")")
                                                } else {
                                                    "Confirm Del".to_string()
                                                }
                                            } else {
                                                "Delete".to_string()
                                            }
                                        },
                                        move || {
                                            armed_delete_item(
                                                ArmedCatsCtx {
                                                    app,
                                                    busy,
                                                    load: cats_load,
                                                },
                                                armed_del_cat,
                                                &cid_d,
                                                ArmedDelSpec {
                                                    prefix: "/api/v1/transfers/categories/",
                                                    name: &nm_d,
                                                    err_ctx: "Delete category failed",
                                                    ok_msg: "Category removed",
                                                },
                                            );
                                        },
                                    ),
                                ),
                            ),
                        ])
                    })
                    .collect();
                d::table_wrap(
                    &[
                        "Category",
                        "Save Path",
                        "Download Path",
                        "Share Limits",
                        "Action",
                    ],
                    "scroll-md",
                    cat_rows,
                )
            });
            let tag_chips_dyn = d::dyn_v(move || {
                let cur_id = inst_id.get();
                let tag_list = tags.get();
                if tag_list.is_empty() {
                    return crate::components::dom::div_s(
                        "field-hint",
                        "No tags on this instance yet.",
                    );
                }
                let tag_chips: Vec<AnyView> = tag_list
                    .into_iter()
                    .filter_map(|t| t.as_str().map(ToString::to_string))
                    .map(|tg| {
                        let tg_c = tg.clone();
                        let tg_d = tg.clone();
                        let cid_d = cur_id.clone();
                        d::btn_dyn(
                            move || {
                                if armed_del_tag.get().as_deref() == Some(tg_c.as_str()) {
                                    "btn xs danger sensitive-text"
                                } else {
                                    "chip sensitive-text"
                                }
                            },
                            move || busy.get(),
                            move || {
                                if armed_del_tag.get().as_deref() == Some(tg.as_str()) {
                                    crate::api::fmt_wrap("Confirm delete '", &(tg), "' ×")
                                } else {
                                    crate::api::fmt_suf(&(tg), " ×")
                                }
                            },
                            move || {
                                armed_delete_item(
                                    ArmedCatsCtx {
                                        app,
                                        busy,
                                        load: cats_load,
                                    },
                                    armed_del_tag,
                                    &cid_d,
                                    ArmedDelSpec {
                                        prefix: "/api/v1/transfers/tags/",
                                        name: &tg_d,
                                        err_ctx: "Delete tag failed",
                                        ok_msg: "Tag deleted",
                                    },
                                );
                            },
                        )
                    })
                    .collect();
                d::el("chip-bar", tag_chips)
            });
            vec![
                instance_selector_bar(app, inst_id),
                status_banner,
                crate::components::dom::el4(
                    "subbox stack g-8",
                    crate::components::dom::strong_s("Categories"),
                    cats_form,
                    cat_actions,
                    cat_table_dyn,
                ),
                crate::components::dom::el3(
                    "subbox stack g-8",
                    crate::components::dom::strong_s("Tags"),
                    crate::components::dom::el2(
                        "flex wrap g-6",
                        d::input_aria(
                            "text",
                            "f-1 sensitive-text",
                            "Comma-separated tags (e.g. cross-seed, permaseed)",
                            "New tags",
                            new_tags,
                            None,
                        ),
                        busy_btn(
                            "btn sm primary",
                            "Create Tags",
                            "Creating...",
                            busy,
                            Box::new(move || {
                                let cid_tags = inst_id.get_untracked();
                                let list: Vec<String> = new_tags
                                    .get_untracked()
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                if list.is_empty() {
                                    app.toast("warn", "Enter one or more tag names");
                                    return;
                                }
                                let mut body = json!({ "tags": list });
                                if !cid_tags.is_empty() {
                                    body["instance_id"] = json!(cid_tags);
                                }
                                let id_r = cid_tags;
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    "/api/v1/transfers/tags".to_string(),
                                    Some(body),
                                    Some(busy),
                                    "Create tags failed",
                                    Box::new(move |_| {
                                        let _ = new_tags.try_set(String::new());
                                        app.toast("ok", "Tags created");
                                        reload_cats_tags(&id_r, cats_load);
                                    }),
                                );
                            }),
                        ),
                    ),
                    tag_chips_dyn,
                ),
            ]
        }),
        Box::new(move || {
            vec![d::btn("btn sm", "Refresh", move || {
                reload_cats_tags(&inst_id.get_untracked(), cats_load);
            })]
        }),
    )
}

#[inline(never)]
fn render_qbit_stats_panel(ss: &Value) -> AnyView {
    if ss.is_null() {
        return d::empty();
    }
    let all_dl = i_field(ss, &["alltime_dl"]).max(0) as u64;
    let all_ul = i_field(ss, &["alltime_ul"]).max(0) as u64;
    let gr = s_field(ss, &["global_ratio"]);
    let sess_dl = i_field(ss, &["dl_info_data"]).max(0) as u64;
    let sess_ul = i_field(ss, &["up_info_data"]).max(0) as u64;
    let wasted = i_field(ss, &["total_wasted_session"]).max(0) as u64;
    let r_hits = s_field(ss, &["read_cache_hits"]);
    let bufs = i_field(ss, &["total_buffers_size"]).max(0) as u64;
    let avg_q = i_field(ss, &["average_time_queue"]).max(0);
    let peers = i_field(ss, &["total_peer_connections"]).max(0);
    let q_sz = i_field(ss, &["total_queued_size"]).max(0) as u64;
    let req_lat = ss
        .get("request_latency")
        .and_then(Value::as_u64)
        .map(|ms| crate::api::fmt_suf(&ms, " ms"))
        .unwrap_or_else(|| "—".to_string());
    let q_ann = u64_or_dash(ss, "queued_tracker_announces");
    let sess_paused = crate::api::parse_session_paused(ss).unwrap_or_default();
    crate::components::dom::el2(
        "subbox stack g-8",
        crate::components::dom::el2(
            "row",
            crate::components::dom::strong_s("Session, All-Time & Cache Statistics"),
            if sess_paused {
                crate::components::dom::badge_s("warn", "Session Paused")
            } else {
                crate::components::dom::badge_s("ok", "Session Active")
            },
        ),
        d::kv_grid(vec![
            ("All-Time DL", fmt_bytes(all_dl), "kv-val mono"),
            ("All-Time UL", fmt_bytes(all_ul), "kv-val mono"),
            ("Global Ratio", or_dash(gr), "kv-val mono"),
            ("Session DL", fmt_bytes(sess_dl), "kv-val mono"),
            ("Session UL", fmt_bytes(sess_ul), "kv-val mono"),
            ("Session Wasted", fmt_bytes(wasted), "kv-val mono"),
            ("Read Cache Hits", pct_or_dash(r_hits), "kv-val mono"),
            ("Total Buffers", fmt_bytes(bufs), "kv-val mono"),
            (
                "Avg Queue Time",
                crate::api::fmt_suf(&avg_q, " ms"),
                "kv-val mono",
            ),
            ("Peer Connections", peers.to_string(), "kv-val mono"),
            ("Total Queued", fmt_bytes(q_sz), "kv-val mono"),
            ("Request Latency", req_lat, "kv-val mono"),
            ("Queued Announces", q_ann, "kv-val mono"),
        ]),
    )
}

#[derive(Clone, Copy)]
struct OpsSignals {
    inst_id: RwSignal<String>,
    read_epoch: RwSignal<u32>,
    review: RwSignal<Value>,
    managed: RwSignal<Value>,
    db_health: RwSignal<Value>,
    tuner: RwSignal<Value>,
    ops_preview: RwSignal<Value>,
    ops_armed: RwSignal<Option<String>>,
    target_ver: RwSignal<String>,
    lt_series: RwSignal<String>,
    backup_rep: RwSignal<Value>,
    rotate_rep: RwSignal<Value>,
    busy: RwSignal<bool>,
}

impl OpsSignals {
    fn current(self, id: &str) -> bool {
        self.inst_id.try_get_untracked().as_deref() == Some(id)
    }
    fn context(self, id: &str, action: &str) -> Value {
        json!({"instance_id":id, "action":action, "target":self.target_ver.get_untracked(),
            "series":self.lt_series.get_untracked()})
    }
    fn disarm(self) {
        self.ops_armed.set(None);
        self.ops_preview.set(Value::Null);
        self.review.set(Value::Null);
    }
}

#[inline(never)]
fn load_ops_data(_app: AppState, id: &str, sigs: OpsSignals) {
    if !sigs.current(id) {
        return;
    }
    sigs.read_epoch.update(|n| *n = n.wrapping_add(1));
    fetch_scoped(qbit_inst_ep(id, "/managed"), sigs.managed, sigs);
    fetch_scoped(qbit_inst_ep(id, "/db/health"), sigs.db_health, sigs);
    fetch_scoped(qbit_inst_ep(id, "/tuner"), sigs.tuner, sigs);
}

#[inline(never)]
fn managed_body(action: &str, sigs: OpsSignals, dry_run: bool) -> Value {
    let tv = sigs.target_ver.get_untracked().trim().to_string();
    let lt = sigs.lt_series.get_untracked();
    json!({
        "action": action,
        "target_version": non_empty(tv),
        "lt_series": non_empty(lt),
        "dry_run": dry_run,
    })
}

#[inline(never)]
fn managed_post(
    app: AppState,
    id: &str,
    action: &str,
    ok_msg: &'static str,
    refresh_instances: bool,
    preview_to_ops: bool,
    sigs: OpsSignals,
) {
    if !sigs.current(id) || sigs.busy.get_untracked() {
        return;
    }
    sigs.disarm();
    let id_re = id.to_string();
    spawn_req_cb(
        app,
        "POST",
        qbit_inst_ep(id, "/managed"),
        Some(managed_body(action, sigs, false)),
        Some(sigs.busy),
        "Managed action failed",
        Box::new(move |v| {
            if !sigs.current(&id_re) {
                return;
            }
            if v.get("ok").and_then(Value::as_bool) == Some(false) {
                app.toast("warn", "The client did not complete the operation.");
                return;
            }
            if preview_to_ops {
                let _ = sigs.ops_preview.try_set(v);
            }
            app.toast("ok", ok_msg);
            if refresh_instances {
                fetch_qbit_instances(app);
            }
            load_ops_data(app, &id_re, sigs);
        }),
    );
}

#[inline(never)]
fn post_ops_dry_run(
    app: AppState,
    id: &str,
    suffix: &'static str,
    body: Value,
    err_ctx: &'static str,
    arm_key: &'static str,
    sigs: OpsSignals,
) {
    if !sigs.current(id) || sigs.busy.get_untracked() {
        return;
    }
    sigs.disarm();
    let prior = sigs.context(id, arm_key);
    let client = id.to_owned();
    let epoch = sigs.read_epoch.get_untracked();
    spawn_req_cb(
        app,
        "POST",
        qbit_inst_ep(id, suffix),
        Some(body),
        Some(sigs.busy),
        err_ctx,
        Box::new(move |v| {
            if !sigs.current(&client)
                || sigs.read_epoch.try_get_untracked() != Some(epoch)
                || sigs.context(&client, arm_key) != prior
            {
                return;
            }
            if v.get("ok").and_then(Value::as_bool) == Some(false)
                || v.get("dry_run").and_then(Value::as_bool) != Some(true)
                || v.get("instance_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s != client)
                || (arm_key == "tuner_apply"
                    && (v["patch"].is_null()
                        || b_field(&v, &["already_applied"])
                        || v.pointer("/proposal/rollback_snapshot")
                            .and_then(Value::as_object)
                            .is_none()))
            {
                app.toast(
                    "warn",
                    "No valid change to apply. Check the client settings or refresh.",
                );
                return;
            }
            sigs.review.set(prior);
            sigs.ops_preview.set(v);
            sigs.ops_armed.set(Some(arm_key.to_string()));
        }),
    );
}

#[inline(never)]
fn tuner_post(
    app: AppState,
    id: &str,
    action: &'static str,
    dry_opt: Option<bool>,
    err_ctx: &'static str,
    ok_msg: &'static str,
    sigs: OpsSignals,
) {
    if !sigs.current(id) || sigs.busy.get_untracked() {
        return;
    }
    let mut payload = json!({ "action": action });
    if let Some(dry) = dry_opt {
        payload["dry_run"] = json!(dry);
    }
    if action == "apply" {
        let preview = sigs.ops_preview.get_untracked();
        let patch = preview["patch"].clone();
        if patch.is_null() {
            return;
        }
        payload["expected_patch"] = patch;
        payload["expected_current"] = preview["proposal"]["rollback_snapshot"].clone();
    } else if matches!(action, "enable" | "rollback")
        || (action == "set_dry_run" && dry_opt == Some(false))
    {
        let title = match action {
            "rollback" => "Restore previous speed settings?",
            "enable" => "Enable speed suggestions?",
            _ => "Switch Tuner to Live Mode?",
        };
        let blast = match action {
            "rollback" => "Reverts qBittorrent preferences to the tuner's saved rollback snapshot.",
            "enable" => "Monarr will suggest changes using this client's activity. You can review them before allowing live changes.",
            _ => "You can apply speed and resource changes to this client after reviewing a proposal.",
        };
        app.danger_confirm.set(Some(DangerConfirmReq {
            title: title.to_string(),
            subtitle: id.to_string(),
            blast_summary: blast.to_string(),
            confirm_label: "Confirm".to_string(),
            ack_label: None,
            endpoint: qbit_inst_ep(id, "/tuner"),
            method: "POST".to_string(),
            payload,
            on_done_msg: ok_msg.to_string(),
        }));
        return;
    }
    sigs.disarm();
    let client = id.to_string();
    spawn_req_cb(
        app,
        "POST",
        qbit_inst_ep(id, "/tuner"),
        Some(payload),
        Some(sigs.busy),
        err_ctx,
        Box::new(move |v| {
            if !sigs.current(&client) {
                return;
            }
            if s_field(&v, &["instance_id"]) != client
                || !b_field(&v, &["ok"])
                || (matches!(action, "apply" | "rollback") && !b_field(&v, &["applied"]))
            {
                app.toast(
                    "warn",
                    "No preferences changed. Check tuner mode, trial status and telemetry.",
                );
            } else {
                app.toast("ok", ok_msg);
            }
            if action == "step"
                && s_field(&v, &["instance_id"]) == client
                && b_field(&v, &["dry_run"])
            {
                sigs.ops_preview.set(v);
            } else {
                load_ops_data(app, &client, sigs);
            }
        }),
    );
}

#[inline(never)]
fn render_qbit_ops_tab(app: AppState, id: String, sigs: OpsSignals) -> Vec<AnyView> {
    let mut out = Vec::new();
    let armed = sigs.ops_armed.get();
    let preview = sigs.ops_preview.get();

    // 2-phase confirmation banner for destructive ops (stop/upgrade/rollback/compact/rotate/tuner_apply)
    if let Some(ref act_key) = armed {
        let act_exec = act_key.clone();
        let id_exec = id.clone();
        let (action, warning) = match act_key.as_str() {
            "stop" => ("Stop qBittorrent", "Transfers on this client will stop. Saving the session can take up to 30 minutes. Wait for it to finish before restarting."),
            "upgrade" => ("Install upgrade", "This replaces the client after the tracker checks pass. Monarr keeps the previous version for rollback."),
            "rollback" => ("Restore previous version", "This replaces the current qBittorrent program with the saved version."),
            "compact" => ("Compact database", "Stop the client first. Free space must be at least twice the database size."),
            "rotate_key" => ("Replace API key", "Other apps using the current key may lose access. Monarr stores the new key in the Vault."),
            "tuner_apply" => ("Apply speed changes", "This changes live qBittorrent settings. Monarr saves the previous values for rollback."),
            _ => ("Apply change", "Review the settings before continuing."),
        };
        let mut pkids = vec![
            d::strong_t(format!("{action}?")),
            d::div_t("fs-12", warning.to_string()),
        ];
        if let Some(patch) = preview.get("patch").and_then(Value::as_object) {
            for (key, value) in patch {
                let current = preview
                    .pointer("/proposal/rollback_snapshot")
                    .and_then(|values| values.get(key));
                let before = current
                    .map(|v| display_preference(key, v))
                    .unwrap_or_else(|| "Current value unknown".into());
                pkids.push(d::div_t(
                    "field-hint sensitive-text",
                    format!(
                        "{} · {before} → {}",
                        preference_title(key),
                        display_preference(key, value)
                    ),
                ));
            }
        }
        if !preview.is_null() {
            if let Ok(pretty) = crate::json_lite::to_string_pretty(&preview) {
                pkids.push(d::details_box(
                    "",
                    "field-hint",
                    d::strong_t("Technical details".into()),
                    vec![
                        view! { <pre class="code-block sensitive-text">{pretty}</pre> }.into_any(),
                    ],
                ));
            }
        }
        out.push(crate::components::dom::el2(
            "banner warn stack g-6",
            d::el("stack g-4", pkids),
            crate::components::dom::el2(
                "flex wrap g-6",
                busy_btn(
                    "btn sm danger",
                    action,
                    "Running...",
                    sigs.busy,
                    Box::new(move || {
                        if sigs.busy.get_untracked()
                            || !sigs.current(&id_exec)
                            || sigs.review.get_untracked() != sigs.context(&id_exec, &act_exec)
                            || sigs.ops_armed.get_untracked().as_deref() != Some(act_exec.as_str())
                        {
                            sigs.disarm();
                            app.toast("warn", "Maintenance settings changed. Preview again.");
                            return;
                        }
                        let id_re = id_exec.clone();
                        sigs.ops_armed.set(None);
                        if act_exec != "tuner_apply" {
                            sigs.disarm();
                        }
                        match act_exec.as_str() {
                            "stop" | "upgrade" | "rollback" => managed_post(
                                app,
                                &id_exec,
                                &act_exec,
                                "Managed action executed",
                                true,
                                false,
                                sigs,
                            ),
                            "compact" => {
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    qbit_inst_ep(&id_exec, "/db/compact"),
                                    Some(dry_run_json(false)),
                                    Some(sigs.busy),
                                    "Offline VACUUM failed",
                                    Box::new(move |v| {
                                        let rec = i_field(&v, &["reclaimed_bytes"]).max(0) as u64;
                                        app.toast(
                                            "ok",
                                            crate::api::fmt_pre(
                                                "torrents.db compacted · reclaimed ",
                                                &fmt_bytes(rec),
                                            ),
                                        );
                                        load_ops_data(app, &id_re, sigs);
                                    }),
                                );
                            }
                            "rotate_key" => {
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    qbit_inst_ep(&id_exec, "/rotate-api-key"),
                                    Some(dry_run_json(false)),
                                    Some(sigs.busy),
                                    "API key rotation failed",
                                    Box::new(move |v| {
                                        if !sigs.current(&id_re) {
                                            return;
                                        }
                                        let _ = sigs.rotate_rep.try_set(v);
                                        app.toast(
                                            "ok",
                                            "API key rotated & saved to write-only Vault",
                                        );
                                        fetch_qbit_instances(app);
                                    }),
                                );
                            }
                            "tuner_apply" => tuner_post(
                                app,
                                &id_exec,
                                "apply",
                                Some(false),
                                "Tuner apply failed",
                                "Tuner proposal applied (rollback snapshot saved)",
                                sigs,
                            ),
                            _ => {}
                        }
                    }),
                ),
                d::btn("btn sm ghost", "Cancel", move || {
                    sigs.ops_armed.set(None);
                    sigs.ops_preview.set(Value::Null);
                }),
            ),
        ));
    }

    // 1. Managed Lifecycle, Upgrade Guard & Read-Only AutoRun Webhook Health
    let mv = sigs.managed.get();
    let mode_s = s_field(&mv, &["mode"]);
    let installed = b_field(&mv, &["installed", "binary_exists"]);
    let running = b_field(&mv, &["running"]);
    let sigterm_sent = b_field(&mv, &["sigterm_sent"]);
    let pid_s = u64_or_dash(&mv, "pid");
    let rss_s = mv
        .get("rss_bytes")
        .and_then(Value::as_u64)
        .map(fmt_bytes)
        .unwrap_or_else(|| "—".to_string());
    let pinned = s_field(&mv, &["pinned_version"]);
    let cur_ver = s_field(&mv, &["version"]);
    let lts = s_field(&mv, &["lt_series"]);
    let bin_p = s_field(&mv, &["binary_path"]);
    let prof_p = s_field(&mv, &["profile_dir"]);
    let hook = mv.get("hook_status").unwrap_or(&Value::Null);
    let hook_en = b_field(hook, &["enabled"]);
    let hook_cnt = i_field(hook, &["total_hooks"]).max(0);
    let hook_ms = hook.get("last_hook_latency_ms").and_then(Value::as_u64);
    let hook_ev = s_field(hook, &["last_event"]);
    let hook_lbl = if !hook_en {
        "Webhook: Inactive".to_string()
    } else if let Some(ms) = hook_ms {
        crate::api::sbuf!("Webhook Active · ", ms, "ms (", hook_cnt, ")")
    } else {
        crate::api::sbuf!("Webhook Active (", hook_cnt, ")")
    };
    let ug = mv.get("upgrade_guard").unwrap_or(&Value::Null);

    let fire_managed_immediate = |action: &'static str, ok_msg: &'static str| {
        let id_c = id.clone();
        Box::new(move || {
            if action == "check_upgrade" {
                managed_post(app, &id_c, action, ok_msg, false, true, sigs);
                return;
            }
            let (action_name, explanation) = match action {
                "init_config" => (
                    "Prepare configuration",
                    "Write the local settings qBittorrent needs to start.",
                ),
                "install" => (
                    "Install qBittorrent",
                    "Install the selected program version on this server and verify the download.",
                ),
                _ => (
                    "Start qBittorrent",
                    "The client can immediately resume downloads and uploads.",
                ),
            };
            app.danger_confirm.set(Some(DangerConfirmReq {
                title: format!("{action_name}?"),
                subtitle: id_c.clone(),
                blast_summary: explanation.into(),
                confirm_label: action_name.into(),
                ack_label: None,
                endpoint: qbit_inst_ep(&id_c, "/managed"),
                method: "POST".to_string(),
                payload: managed_body(action, sigs, false),
                on_done_msg: ok_msg.to_string(),
            }));
        })
    };
    let arm_managed_dry = |action: &'static str| {
        let id_c = id.clone();
        Box::new(move || {
            post_ops_dry_run(
                app,
                &id_c,
                "/managed",
                managed_body(action, sigs, true),
                "Dry-run preview failed",
                action,
                sigs,
            );
        })
    };

    let mut mg_kids = vec![
        crate::components::dom::el2("row", crate::components::dom::strong_s("Managed Lifecycle, Upgrade Guard & AutoRun Webhook"), crate::components::dom::el2("flex wrap g-4", d::status_badge(
                            if running {
                                "ok"
                            } else if installed {
                                "warn"
                            } else {
                                "info"
                            },
                            if sigterm_sent {
                                "Draining (SIGTERM)"
                            } else if running {
                                "Running"
                            } else if installed {
                                "Stopped"
                            } else {
                                "Not Installed"
                            }
                            .to_string(),
                        ), d::badge_icon(
                            if hook_en { "ok" } else { "info" },
                            hook_lbl,
                            IconKind::Shield,
                        ))),
        crate::components::dom::div_s("field-hint fs-12", "AutoRun completion webhook is read-only & provisioned via immutable HMAC helper (raw autorun_program is permanently blocked)."),
        d::kv_grid(vec![
            (
                "Mode / Series",
                crate::api::sbuf!(
                    if mode_s.is_empty() { "external" } else { mode_s },
                    if lts.is_empty() { "" } else { " · " },
                    lts
                ),
                "kv-val mono",
            ),
            (
                "Version / Pinned",
                crate::api::sbuf!(
                    if cur_ver.is_empty() { "—" } else { cur_ver },
                    " / ",
                    if pinned.is_empty() { "5.3.1" } else { pinned }
                ),
                "kv-val mono",
            ),
            ("PID / RSS", crate::api::sbuf!(pid_s, " · ", rss_s), "kv-val mono"),
            ("Last Hook Event", or_dash(hook_ev), "kv-val mono"),
            ("Binary", or_dash(bin_p), "kv-val mono sensitive-text fs-12"),
            ("Profile Dir", or_dash(prof_p), "kv-val mono sensitive-text fs-12"),
        ]),
    ];
    if !ug.is_null() {
        let allowed = b_field(ug, &["allowed"]);
        let reasons: Vec<&str> = arr_field(ug, &["blocking_reasons"])
            .iter()
            .filter_map(Value::as_str)
            .collect();
        mg_kids.push(d::div_t(
            if allowed {
                "banner info fs-12 sensitive-text"
            } else {
                "banner warn fs-12 sensitive-text"
            },
            if allowed {
                "Upgrade guard: target version whitelisted for active strict trackers.".to_string()
            } else if reasons.is_empty() {
                "Upgrade guard: blocked pending tracker whitelist approval.".to_string()
            } else {
                crate::api::fmt_pre("Upgrade guard blocked: ", &reasons.join("; "))
            },
        ));
    }
    mg_kids.push(crate::components::dom::el2(
        "two-col",
        d::field_input("Target Version (optional)", "5.3.1", sigs.target_ver),
        d::field_select(
            "libtorrent Series",
            sigs.lt_series,
            &[
                ("", "Default (lt 2.1)"),
                ("lt21", "libtorrent 2.1.3"),
                ("lt20", "libtorrent 2.0.16"),
                ("lt12", "libtorrent 1.2.20"),
            ],
        ),
    ));
    mg_kids.push(d::el(
        "flex wrap g-6",
        vec![
            busy_btn(
                "btn xs",
                "Prepare settings",
                "...",
                sigs.busy,
                fire_managed_immediate("init_config", "qBittorrent config provisioned"),
            ),
            busy_btn(
                "btn xs",
                "Install version",
                "...",
                sigs.busy,
                fire_managed_immediate("install", "Pinned binary installed & SHA-256 verified"),
            ),
            busy_btn(
                "btn xs primary",
                "Start",
                "...",
                sigs.busy,
                fire_managed_immediate("start", "Managed qBittorrent started"),
            ),
            busy_btn(
                "btn xs warning",
                "Preview stop",
                "...",
                sigs.busy,
                arm_managed_dry("stop"),
            ),
            busy_btn(
                "btn xs",
                "Check Upgrade",
                "...",
                sigs.busy,
                fire_managed_immediate("check_upgrade", "Upgrade guard checked"),
            ),
            busy_btn(
                "btn xs warning",
                "Preview upgrade",
                "...",
                sigs.busy,
                arm_managed_dry("upgrade"),
            ),
            busy_btn(
                "btn xs danger",
                "Preview version rollback",
                "...",
                sigs.busy,
                arm_managed_dry("rollback"),
            ),
        ],
    ));
    let local = matches!(mode_s, "managed" | "embedded");
    if local {
        out.push(d::el("subbox stack g-8", mg_kids));
    } else {
        out.push(d::div_t("field-hint", if mv.is_null() {
            "Loading installation status…"
        } else if mv.get("load_error").is_some() {
            "Installation status unavailable. Refresh to retry."
        } else {
            "External client. Manage installation, database backups and recovery on the client host."
        }.into()));
    }

    // 2. torrents.db Health, Back up database & 2-Phase Offline VACUUM
    let db = sigs.db_health.get();
    let db_exists = b_field(&db, &["exists"]);
    let db_path = s_field(&db, &["db_path", "path"]);
    let db_sz = i_field(&db, &["db_bytes", "size_bytes"]).max(0) as u64;
    let wal_sz = i_field(&db, &["wal_bytes"]).max(0) as u64;
    let shm_sz = i_field(&db, &["shm_bytes"]).max(0) as u64;
    let bloat = f_field(&db, &["bloat_pct"]);
    let fl_cnt = i_field(&db, &["freelist_count"]).max(0);
    let pg_cnt = i_field(&db, &["page_count"]).max(0);
    let pg_sz = i_field(&db, &["page_size"]).max(0);
    let schema_v = db
        .get("schema_version")
        .or_else(|| db.get("meta_version"))
        .and_then(Value::as_i64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "—".to_string());
    let jmode = s_field(&db, &["journal_mode"]);
    let t_cnt = u64_or_dash(&db, "torrent_count");
    let id_bk = id.clone();
    let id_cmp = id.clone();
    let mut db_kids = vec![
        crate::components::dom::el2(
            "row",
            crate::components::dom::strong_s("torrents.db Health & Maintenance (0600)"),
            d::status_badge(
                if !db_exists {
                    "info"
                } else if bloat >= 25.0 {
                    "warn"
                } else {
                    "ok"
                },
                if !db_exists {
                    "Not Mounted / Remote".to_string()
                } else {
                    crate::api::fmt_wrap("Bloat ", &fmt_fixed1(bloat), "%")
                },
            ),
        ),
        d::kv_grid(vec![
            (
                "DB / WAL / SHM",
                crate::api::sbuf!(
                    fmt_bytes(db_sz),
                    " / ",
                    fmt_bytes(wal_sz),
                    " / ",
                    fmt_bytes(shm_sz)
                ),
                "kv-val mono",
            ),
            (
                "Pages / Freelist",
                crate::api::sbuf!(pg_cnt, " (", pg_sz, "B) · free ", fl_cnt),
                "kv-val mono",
            ),
            (
                "Schema / Journal",
                crate::api::sbuf!(
                    "v",
                    schema_v,
                    " · ",
                    if jmode.is_empty() { "—" } else { jmode }
                ),
                "kv-val mono",
            ),
            ("Torrents", t_cnt, "kv-val mono"),
            ("Path", or_dash(db_path), "kv-val mono sensitive-text fs-12"),
        ]),
        crate::components::dom::el2(
            "flex wrap g-6",
            busy_btn(
                "btn xs primary",
                "Hot Backup (0600)",
                "Backing up...",
                sigs.busy,
                Box::new(move || {
                    let req_inst = id_bk.clone();
                    spawn_req_cb(
                        app,
                        "POST",
                        qbit_inst_ep(&id_bk, "/db/backup"),
                        Some(json!({})),
                        Some(sigs.busy),
                        "Hot backup failed",
                        Box::new(move |v| {
                            if !sigs.current(&req_inst) {
                                return;
                            }
                            let _ = sigs.backup_rep.try_set(v);
                            app.toast("ok", "Database backup created");
                        }),
                    );
                }),
            ),
            busy_btn(
                "btn xs warning",
                "Preview compaction",
                "Checking...",
                sigs.busy,
                Box::new(move || {
                    post_ops_dry_run(
                        app,
                        &id_cmp,
                        "/db/compact",
                        dry_run_json(true),
                        "VACUUM dry-run failed",
                        "compact",
                        sigs,
                    );
                }),
            ),
        ),
    ];
    let bk = sigs.backup_rep.get();
    if !bk.is_null() {
        let bp = s_field(&bk, &["backup_path", "path"]);
        let bsz = i_field(&bk, &["backup_bytes", "size_bytes"]).max(0) as u64;
        let qok = b_field(&bk, &["quick_check_ok"]);
        let perms = s_field(&bk, &["permissions_octal"]);
        db_kids.push(d::div_t(
            "banner info fs-12 mono sensitive-text",
            crate::api::sbuf!(
                "Backup: ",
                bp,
                " (",
                fmt_bytes(bsz),
                ", mode ",
                if perms.is_empty() { "0600" } else { perms },
                ", quick_check=",
                if qok { "ok" } else { "check" },
                ")"
            ),
        ));
    }
    if local && !db.is_null() && db.get("load_error").is_none() {
        out.push(d::el("subbox stack g-8", db_kids));
    }

    // 3. Adaptive Speed Tuner (Discounted-UCB)
    let tv = sigs.tuner.get();
    let t_en = b_field(&tv, &["enabled"]);
    let t_dry = tv.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
    let tot_tr = i_field(&tv, &["total_trials"]).max(0);
    let kept_tr = i_field(&tv, &["kept_trials"]).max(0);
    let rb_tr = i_field(&tv, &["rolled_back_trials"]).max(0);
    let active_tr = tv.get("active_trial").unwrap_or(&Value::Null);
    let last_ev = tv.get("last_evaluation").unwrap_or(&Value::Null);
    let active_summary = if active_tr.is_null() {
        "None".to_string()
    } else {
        let dk = s_field(active_tr, &["dial_key"]);
        let delta = i_field(active_tr, &["delta"]);
        crate::api::sbuf!(dk, " (", crate::api::SignedVal(&delta), ")")
    };
    let last_summary = if last_ev.is_null() {
        "—".to_string()
    } else {
        let verd = s_field(last_ev, &["verdict"]);
        let imp = f_field(last_ev, &["improvement_ratio"]) * 100.0;
        let base_r = f_field(last_ev, &["baseline_reward"]);
        let obs_r = f_field(last_ev, &["observed_reward"]);
        crate::api::sbuf!(
            verd,
            " · ",
            fmt_fixed2(base_r),
            "→",
            fmt_fixed2(obs_r),
            " (",
            fmt_fixed1(imp),
            "%)"
        )
    };
    let fire_tuner = |action: &'static str, dry_opt: Option<bool>, ok_msg: &'static str| {
        let id_c = id.clone();
        Box::new(move || {
            tuner_post(
                app,
                &id_c,
                action,
                dry_opt,
                "Tuner control failed",
                ok_msg,
                sigs,
            );
        })
    };
    let id_ta = id.clone();
    if tv.is_null() || tv.get("load_error").is_some() {
        out.push(d::div_t(
            "field-hint",
            if tv.is_null() {
                "Checking tuner…"
            } else {
                "Tuner unavailable"
            }
            .into(),
        ));
    } else {
        let recovery = b_field(&tv, &["recovery_required"]);
        let rollback = b_field(&tv, &["rollback_available"]);
        let mut section=vec![
            d::strong_t("Automatic speed tuning".into()),
            d::div_t("field-hint",if recovery {
                "An interrupted trial needs attention. Restore the previous values before starting another trial."
            } else if !t_en {
                "Off. Start in preview mode to see suggested client settings without changing them."
            } else if t_dry {
                "Preview mode. See a suggested change based on recent client activity. Turn on live changes to apply it."
            } else {
                "Live changes allowed. Review each proposal before applying it."
            }.into())
        ];
        if recovery {
            section.push(d::status_badge("warn", "Recovery required".into()));
        }
        if tot_tr > 0 || !active_tr.is_null() || !last_ev.is_null() {
            section.push(d::kv_grid(vec![
                (
                    "Trials",
                    format!("{tot_tr} total · {kept_tr} kept · {rb_tr} reversed"),
                    "kv-val",
                ),
                ("Current trial", active_summary, "kv-val"),
                ("Last evaluation", last_summary, "kv-val"),
            ]));
        }
        let mut actions = vec![];
        if !recovery {
            actions.push(busy_btn(
                "btn xs",
                if t_en {
                    "Disable tuning"
                } else {
                    "Enable preview mode"
                },
                "Saving…",
                sigs.busy,
                fire_tuner(
                    if t_en { "disable" } else { "enable" },
                    (!t_en).then_some(true),
                    "Tuner state updated",
                ),
            ));
        }
        if t_en || rollback || recovery {
            actions.push(busy_btn(
                "btn xs",
                if t_dry {
                    "Allow live changes"
                } else {
                    "Use preview mode"
                },
                "Saving…",
                sigs.busy,
                fire_tuner("set_dry_run", Some(!t_dry), "Tuner mode updated"),
            ));
        }
        if t_en && !recovery {
            if t_dry {
                actions.push(busy_btn(
                    "btn xs",
                    "Show suggestion",
                    "Checking…",
                    sigs.busy,
                    fire_tuner("step", Some(true), "Preview complete"),
                ));
                if armed.is_none()
                    && b_field(&preview, &["dry_run"])
                    && s_field(&preview, &["action"]) == "step"
                {
                    if let Some(values) = preview
                        .get("patch")
                        .and_then(Value::as_object)
                        .filter(|v| !v.is_empty())
                    {
                        for (key, value) in values {
                            section.push(d::div_t(
                                "field-hint",
                                format!(
                                    "Suggested {} · {}",
                                    preference_title(key),
                                    display_preference(key, value)
                                ),
                            ));
                        }
                    } else {
                        section.push(d::div_t("field-hint","No change recommended. Wait for more transfer activity before checking again.".into()));
                    }
                }
            } else if active_tr.is_null() {
                actions.push(busy_btn(
                    "btn xs warning",
                    "Preview speed changes",
                    "Checking…",
                    sigs.busy,
                    Box::new(move || {
                        post_ops_dry_run(
                            app,
                            &id_ta,
                            "/tuner",
                            json!({"action":"apply","dry_run":true}),
                            "Tuner preview failed",
                            "tuner_apply",
                            sigs,
                        )
                    }),
                ));
            }
        }
        if rollback {
            if t_dry {
                section.push(d::div_t(
                    "field-hint",
                    "Allow live changes to restore the saved settings.".into(),
                ));
            } else {
                actions.push(busy_btn(
                    "btn xs warning",
                    "Restore previous settings",
                    "Restoring…",
                    sigs.busy,
                    fire_tuner("rollback", None, "Previous tuner settings restored"),
                ));
            }
        }
        section.push(d::el("flex wrap g-6", actions));
        out.push(d::el("subbox stack g-8", section));
    }

    // 4. Write-Only WebUI API Key Rotation (2-phase)
    let id_rk = id;
    let rr = sigs.rotate_rep.get();
    let mut rk_kids = vec![
        crate::components::dom::el2("row", crate::components::dom::el2("stack g-2", crate::components::dom::strong_s("qBittorrent API key"), crate::components::dom::span_s("field-hint fs-12", "Replace the key Monarr uses to connect. Other apps that share this key may need a new one.")), busy_btn(
                    "btn xs warning",
                    "Preview key replacement",
                    "Validating...",
                    sigs.busy,
                    Box::new(move || {
                        post_ops_dry_run(
                            app,
                            &id_rk,
                            "/rotate-api-key",
                            dry_run_json(true),
                            "Rotate preview failed",
                            "rotate_key",
                            sigs,
                        );
                    }),
                )),
    ];
    if !rr.is_null() {
        let vk = s_field(&rr, &["vault_key"]);
        rk_kids.push(d::div_t(
            "banner info fs-12 mono",
            crate::api::sbuf!(
                "Rotated & stored in write-only Vault key: ",
                if vk.is_empty() {
                    "clients.qbittorrent.*.api_key"
                } else {
                    vk
                },
                " (secret redacted)"
            ),
        ));
    }
    out.push(d::el("subbox stack g-6", rk_kids));
    out
}

#[derive(Clone, Copy)]
struct FleetLoadSigs {
    prefs: RwSignal<Value>,
    ifaces: RwSignal<Vec<Value>>,
    diag: RwSignal<Value>,
    logs: RwSignal<Value>,
    rules: RwSignal<Value>,
    ops: OpsSignals,
}

#[derive(Clone, Copy)]
struct PrefPatchSigs {
    problem: RwSignal<String>,
    revision: RwSignal<u32>,
    inst_id: RwSignal<String>,
    prefs: RwSignal<Value>,
    draft: RwSignal<BTreeMap<String, Value>>,
    draft_text: RwSignal<BTreeMap<String, String>>,
    pending_switch: RwSignal<Option<String>>,
    dry_preview: RwSignal<Value>,
    busy: RwSignal<bool>,
}

#[inline(never)]
fn load_tab_data(app: AppState, id: &str, cur_tab: &str, lk: &str, sigs: FleetLoadSigs) {
    if id.is_empty() {
        return;
    }
    let ops = sigs.ops;
    ops.read_epoch.update(|n| *n = n.wrapping_add(1));
    ops.disarm();
    match cur_tab {
        "prefs" => fetch_scoped(qbit_inst_ep(id, "/preferences"), sigs.prefs, ops),
        "ops" => load_ops_data(app, id, ops),
        "logs" => {
            fetch_scoped(
                qbit_inst_ep(
                    id,
                    &crate::api::fmt_wrap("/logs?kind=", lk, "&last_known_id=-1&limit=200"),
                ),
                sigs.logs,
                ops,
            );
            if lk == "peers" {
                fetch_scoped(qbit_inst_ep(id, "/preferences"), sigs.rules, ops);
            }
        }
        _ => {
            let ticket = ops.read_epoch.get_untracked();
            let client = id.to_owned();
            spawn_req_res(
                "GET",
                qbit_inst_ep(id, "/network-interfaces"),
                None,
                Box::new(move |reply| {
                    if ops.current(&client) && ops.read_epoch.try_get_untracked() == Some(ticket) {
                        sigs.ifaces.set(
                            reply
                                .ok()
                                .map(|v| arr_field(&v, &["interfaces"]).to_vec())
                                .unwrap_or_default(),
                        );
                    }
                }),
            );
            fetch_scoped(qbit_inst_ep(id, "/diagnose"), sigs.diag, ops);
        }
    }
}

fn reviewed_patch(review: &Value, client: &str, patch: &Value) -> bool {
    s_field(review, &["instance_id"]) == client
        && b_field(review, &["ok"])
        && b_field(review, &["dry_run"])
        && review.get("patch") == Some(patch)
        && review["expected_current"]
            .as_object()
            .is_some_and(|m| !m.is_empty())
}

#[inline(never)]
fn apply_pref_patch(
    app: AppState,
    sigs: PrefPatchSigs,
    dry_run: bool,
    patch_map: BTreeMap<String, Value>,
) {
    let id = sigs.inst_id.get_untracked();
    if sigs.busy.get_untracked() {
        return;
    }
    sigs.problem.set(String::new());
    if dry_run {
        sigs.dry_preview.set(Value::Null);
    }
    if id.is_empty() || patch_map.is_empty() {
        sigs.problem
            .set("No client or changes to apply. Review your settings.".into());
        return;
    }
    if patch_map.values().any(Value::is_null) {
        sigs.problem
            .set("Enter a valid number for each changed preference.".into());
        return;
    }
    if let Some(p) = patch_map.get("ip_filter_path").and_then(Value::as_str) {
        if p.contains("..") || p.contains('\0') {
            app.toast("danger", "ip_filter_path cannot contain '..' or NUL");
            return;
        }
    }
    let pv_cur = sigs.prefs.get_untracked();
    let low_wm = patch_map
        .get("send_buffer_low_watermark")
        .or_else(|| pv_cur.get("send_buffer_low_watermark"))
        .and_then(Value::as_i64);
    let hi_wm = patch_map
        .get("send_buffer_watermark")
        .or_else(|| pv_cur.get("send_buffer_watermark"))
        .and_then(Value::as_i64);
    if let (Some(lo), Some(hi)) = (low_wm, hi_wm) {
        if lo > hi {
            app.toast(
                "danger",
                "send_buffer_low_watermark must be <= send_buffer_watermark",
            );
            return;
        }
    }
    let patch = Value::Object(patch_map.into_iter().collect());
    let prior = sigs.dry_preview.get_untracked();
    let mut payload = json!({ "patch":patch.clone(), "dry_run":dry_run });
    if !dry_run {
        if !reviewed_patch(&prior, &id, &patch) {
            sigs.problem
                .set("Review expired. Preview these changes again.".into());
            sigs.dry_preview.set(Value::Null);
            return;
        }
        payload["expected_current"] = prior["expected_current"].clone();
    }
    sigs.dry_preview.set(Value::Null);
    let epoch = sigs.revision.get_untracked();
    sigs.busy.set(true);
    spawn_req_res(
        "PATCH",
        qbit_inst_ep(&id, "/preferences"),
        Some(payload),
        Box::new(move |reply| {
            if sigs.busy.try_set(false).is_some()
                || sigs.inst_id.try_get_untracked().as_deref() != Some(&id)
                || sigs.revision.try_get_untracked() != Some(epoch)
                || !app.qbit_drawer_open.get_untracked()
            {
                return;
            }
            let current = Value::Object(sigs.draft.get_untracked().into_iter().collect());
            match reply {
                Ok(v) if dry_run && reviewed_patch(&v, &id, &patch) && patch == current => {
                    sigs.dry_preview.set(v);
                }
                Ok(v)
                    if !dry_run
                        && b_field(&v, &["ok"])
                        && b_field(&v, &["verified"])
                        && s_field(&v, &["instance_id"]) == id
                        && v.get("applied") == Some(&patch)
                        && v["preferences"].as_object().is_some() =>
                {
                    if patch == current {
                        sigs.draft.set(BTreeMap::new());
                        sigs.draft_text.set(BTreeMap::new());
                    }
                    sigs.prefs.set(v["preferences"].clone());
                    app.toast("ok", "qBittorrent preferences verified");
                    fetch_qbit_instances(app);
                }
                Ok(_) => sigs.problem.set(
                    "Review or update could not be verified. Refresh and preview again.".into(),
                ),
                Err(e) => sigs.problem.set(format!(
                    "Settings unchanged or unconfirmed. Refresh and preview again. {}",
                    e.message
                )),
            }
        }),
    );
}

fn preference_group(key: &str) -> &'static str {
    if key.starts_with("schedule")
        || matches!(
            key,
            "dl_limit" | "up_limit" | "alt_dl_limit" | "alt_up_limit"
        )
    {
        "speed"
    } else if key.starts_with("max_active")
        || key.contains("seeding")
        || key.starts_with("max_ratio")
        || matches!(
            key,
            "queueing_enabled" | "dont_count_slow_torrents" | "share_limits_mode"
        )
    {
        "queue"
    } else if key.ends_with("_path") && !key.starts_with("ip_filter")
        || matches!(
            key,
            "temp_path_enabled" | "auto_tmm_enabled" | "torrent_content_layout"
        )
    {
        "storage"
    } else if matches!(
        key,
        "listen_port"
            | "random_port"
            | "upnp"
            | "dht"
            | "pex"
            | "lsd"
            | "anonymous_mode"
            | "encryption"
            | "current_interface_address"
            | "bittorrent_protocol"
            | "utp_tcp_mixed_mode"
            | "ssrf_mitigation"
            | "validate_https_tracker_certificate"
            | "resolve_peer_countries"
            | "announce_to_all_trackers"
            | "announce_to_all_tiers"
            | "banned_IPs"
    ) || key.starts_with("ip_filter")
    {
        "network"
    } else {
        "advanced"
    }
}

fn common_setting(key: &str) -> bool {
    matches!(
        key,
        "save_path"
            | "temp_path_enabled"
            | "temp_path"
            | "queueing_enabled"
            | "max_active_downloads"
            | "max_active_uploads"
            | "max_active_torrents"
            | "dl_limit"
            | "up_limit"
    )
}

// Values correspond to qBittorrent's numeric settings, in protocol order.
fn named_options(key: &str) -> &'static [&'static str] {
    match key {
        "encryption" => &[
            "Allow encryption",
            "Require encryption",
            "Disable encryption",
        ],
        "scheduler_days" => &[
            "Every day",
            "Weekdays",
            "Weekends",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ],
        "bittorrent_protocol" => &["TCP and µTP", "TCP only", "µTP only"],
        "utp_tcp_mixed_mode" => &["Prefer TCP", "Proportional"],
        "disk_io_type" => &["Default", "Memory mapped", "POSIX", "pread"],
        "disk_io_read_mode" => &["Off", "System cache"],
        "disk_io_write_mode" => &["Off", "System cache", "Write through"],
        "upload_slots_behavior" => &["Fixed", "Based on upload rate"],
        "upload_choking_algorithm" => &["Round robin", "Fastest upload", "Anti-leech"],
        _ => &[],
    }
}
fn preference_value<'a>(pv: &'a Value, key: &str) -> Option<&'a Value> {
    pv.get(key)
        .or_else(|| {
            if key == "banned_IPs" {
                pv.get("banned_ips")
            } else {
                None
            }
        })
        .filter(|v| !v.is_null())
}

fn display_preference(key: &str, value: &Value) -> String {
    if let Some(active) = value.as_bool() {
        return if active { "On" } else { "Off" }.into();
    }
    if let Some(n) = value.as_i64() {
        if key == "max_ratio_act" {
            return share_action_label(n);
        }
        if let Some(choice) = named_options(key).get(n as usize) {
            return choice.to_string();
        }
        if matches!(
            key,
            "dl_limit" | "up_limit" | "alt_dl_limit" | "alt_up_limit"
        ) && n == 0
        {
            return "Unlimited".into();
        }
    }
    if let Some(s) = value.as_str() {
        return if s.is_empty() { "Empty" } else { s }.into();
    }
    value.to_string()
}

fn preference_title(key: &str) -> String {
    PREF_SPEC
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, name, _)| *name)
        .unwrap_or(key)
        .to_owned()
}

fn preference_table(
    pv: &Value,
    pref_filter: RwSignal<String>,
    task: RwSignal<String>,
    draft: RwSignal<BTreeMap<String, Value>>,
    draft_text: RwSignal<BTreeMap<String, String>>,
    locked: bool,
) -> AnyView {
    let q = pref_filter.get().trim().to_ascii_lowercase();
    let group = task.get();
    let rows: Vec<AnyView> = PREF_SPEC
        .iter()
        .filter(|&&(key, label, _)| {
            if q.is_empty() && group != "all" && (if group == "common" { !common_setting(key) } else { preference_group(key) != group }) {
                return false;
            }
            if preference_value(pv,key).is_none() {return false;}
            q.is_empty()
                || key.to_ascii_lowercase().contains(&q)
                || label.to_ascii_lowercase().contains(&q)
        })
        .map(|&(key, label, kind)| {
            let cur_val = preference_value(pv,key).cloned().unwrap_or(Value::Null);
            let ctrl = if locked {
                d::span_t("sensitive-text", display_preference(key,&cur_val))
            } else if !named_options(key).is_empty() {
                let base=cur_val.as_i64().unwrap_or(-1);
                d::select_ex("","input-sm",label,
                    Box::new(move || draft.with(|m|m.get(key).and_then(Value::as_i64).unwrap_or(base).to_string())),
                    Box::new(move |value| {
                        let Ok(n)=value.parse::<i64>() else {return;};
                        draft.update(|fields| {
                            if n==base { fields.remove(key); }
                            else if named_options(key).get(n as usize).is_some() {fields.insert(key.to_string(),json!(n));}
                        });
                    }),
                    Box::new(move || {
                        let mut values=named_options(key).iter().enumerate().map(|(i,title)|(i.to_string(),title.to_string())).collect::<Vec<_>>();
                        if named_options(key).get(base as usize).is_none(){values.insert(0,(base.to_string(),format!("Keep current setting ({base})")));}
                        values
                    }))
            } else if key=="banned_IPs" {
                let base=cur_val.as_str().unwrap_or_default().to_string();
                let orig=base.clone();
                view! {<textarea class="input-sm sensitive-text" rows="4" aria-label=label
                    prop:value=move||draft.with(|m|m.get(key).and_then(Value::as_str).unwrap_or(&base).to_string())
                    on:input=move|ev|{
                        let raw=event_target_value(&ev);
                        draft.update(|fields|{ if raw==orig {fields.remove(key);} else {fields.insert(key.into(),json!(raw));} });
                    }></textarea>}.into_any()
            } else {
                match kind {
                    PrefKind::ShareAction => {
                        // Stop is the only action the server accepts here.
                        let base = cur_val.as_i64().unwrap_or(0);
                        d::select_ex(
                            "",
                            "input-sm",
                            label,
                            Box::new(move || {
                                let shown = if draft.with(|m| m.contains_key(key)) {
                                    0
                                } else {
                                    base
                                };
                                shown.to_string()
                            }),
                            Box::new(move |val| {
                                draft.update(|m| {
                                    if val == "0" && base != 0 {
                                        m.insert(key.to_string(), json!(0));
                                    } else {
                                        m.remove(key);
                                    }
                                });
                            }),
                            Box::new(move || {
                                let mut opts = vec![("0".to_string(), share_action_label(0))];
                                if base != 0 {
                                    let now = crate::api::fmt_wrap(
                                        "Unchanged (",
                                        &share_action_label(base),
                                        ")",
                                    );
                                    opts.insert(0, (base.to_string(), now));
                                }
                                opts
                            }),
                        )
                    }
                    PrefKind::Bool => {
                        let base = cur_val.as_bool().unwrap_or(false);
                        view! {
                            <input
                                type="checkbox"
                                aria-label=label
                                prop:checked=move || {
                                    draft
                                        .get()
                                        .get(key)
                                        .and_then(Value::as_bool)
                                        .unwrap_or(base)
                                }
                                on:change=move |ev| {
                                    let checked = event_target_checked(&ev);
                                    draft.update(|m| {
                                        if checked == base {
                                            m.remove(key);
                                        } else {
                                            m.insert(key.to_string(), json!(checked));
                                        }
                                    });
                                }
                            />
                        }
                        .into_any()
                    }
                    PrefKind::Layout | PrefKind::ShareMode | PrefKind::ResumeStorage => {
                        let (def_val, opts_list): (&str, &'static [&'static str]) = match kind {
                            PrefKind::Layout => {
                                ("Original", &["Original", "Subfolder", "NoSubfolder"])
                            }
                            PrefKind::ShareMode => {
                                ("Default", &["Default", "MatchAny", "MatchAll"])
                            }
                            _ => ("SQLite", &["SQLite", "Legacy"]),
                        };
                        let base = cur_val.as_str().unwrap_or(def_val).to_string();
                        let b1 = base.clone();
                        let b2 = base;
                        d::select_ex(
                            "",
                            "input-sm",
                            label,
                            Box::new(move || {
                                draft
                                    .get()
                                    .get(key)
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| b1.clone())
                            }),
                            Box::new(move |val| {
                                draft.update(|m| {
                                    if val == b2 {
                                        m.remove(key);
                                    } else {
                                        m.insert(key.to_string(), json!(val));
                                    }
                                });
                            }),
                            Box::new(move || {
                                opts_list
                                    .iter()
                                    .map(|&s| (s.to_string(), s.to_string()))
                                    .collect()
                            }),
                        )
                    }
                    PrefKind::Int | PrefKind::Float | PrefKind::Str => {
                        let base_str = match &cur_val {
                            Value::Null => String::new(),
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        let b1 = base_str.clone();
                        let b2 = base_str;
                        let cls = if matches!(kind, PrefKind::Str) {
                            "input-sm sensitive-text"
                        } else {
                            "input-sm mono"
                        };
                        let ty = if matches!(kind, PrefKind::Str) {
                            "text"
                        } else {
                            "number"
                        };
                        let step = if matches!(kind, PrefKind::Float) {
                            "any"
                        } else {
                            ""
                        };
                        let invalid_hint = d::show_if(
                            move || draft.with(|m| m.get(key).is_some_and(Value::is_null)),
                            || {
                                crate::components::dom::span_s(
                                    "field-hint fg-danger",
                                    "Invalid number",
                                )
                            },
                        );
                        let inp = view! {
                            <input
                                type=ty
                                class=cls
                                step=step
                                aria-label=label
                                prop:value=move || {
                                    draft_text
                                        .get()
                                        .get(key)
                                        .cloned()
                                        .unwrap_or_else(|| b1.clone())
                                }
                                on:input=move |ev| {
                                    let raw = event_target_value(&ev);
                                    let t = raw.trim().to_string();
                                    let matches_base = if matches!(kind, PrefKind::Str) {
                                        raw == b2
                                    } else {
                                        t == b2
                                    };
                                    if matches_base {
                                        draft_text.update(|m| {
                                            m.remove(key);
                                        });
                                        draft.update(|m| {
                                            m.remove(key);
                                        });
                                        return;
                                    }
                                    draft_text.update(|m| {
                                        m.insert(key.to_string(), raw.clone());
                                    });
                                    draft.update(|m| match kind {
                                        PrefKind::Int => {
                                            m.insert(
                                                key.to_string(),
                                                t.parse::<i64>()
                                                    .map(Value::from)
                                                    .unwrap_or(Value::Null),
                                            );
                                        }
                                        PrefKind::Float => {
                                            m.insert(
                                                key.to_string(),
                                                t.parse::<f64>()
                                                    .ok()
                                                    .filter(|x| x.is_finite())
                                                    .map(Value::from)
                                                    .unwrap_or(Value::Null),
                                            );
                                        }
                                        _ => {
                                            m.insert(key.to_string(), json!(raw));
                                        }
                                    });
                                }
                            />
                        }
                        .into_any();
                        crate::components::dom::el2("stack g-4", inp, invalid_hint)
                    }
                }
            };
            let description=match key {
                "dl_limit"|"up_limit"|"alt_dl_limit"|"alt_up_limit" => "Use 0 for unlimited.",
                "pex"|"dht"|"lsd" => "Check whether your private trackers allow this before enabling it.",
                "max_ratio_act" => "Monarr can only set this action to Stop.",
                "anonymous_mode"=>"Reduces identifying information shared with peers. It does not hide your IP address.",
                "share_limits_mode"=>"Choose whether any limit or all limits must be reached before stopping.",
                "ssrf_mitigation"=>"Restricts local network access from torrent requests.",
                _=>"",
            };
            let mut title=vec![d::strong_t(label.to_string())];
            if !description.is_empty(){title.push(d::div_t("field-hint",description.into()));}
            if !q.is_empty() && key.contains(&q) {title.push(d::div_t("mono field-hint",key.into()));}
            d::el("client-preference",vec![d::el("mw-0",title),ctrl])
        }).collect();
    if rows.is_empty() {
        return d::div_t("field-hint",if q.is_empty(){
            "This client reports no settings in this section. Choose another group or search all settings."
        }else{"No available settings match. Try a shorter name or clear the search."}.into());
    }
    d::el("client-preferences", rows)
}

fn qbit_pane(instance: RwSignal<String>, tab: RwSignal<String>, content: AnyView) -> AnyView {
    view! {
        <div class="qbit-scroll" data-client=move || instance.get() data-section=move || tab.get()>
            {content}
        </div>
    }
    .into_any()
}

struct StorageToolCtx {
    inst_id: RwSignal<String>,
    id: String,
    busy: RwSignal<bool>,
    fs_path: RwSignal<String>,
    fs_res: RwSignal<Value>,
    path_rep: RwSignal<Value>,
    verify_armed: RwSignal<bool>,
}

fn render_storage_tools(app: AppState, ctx: StorageToolCtx) -> Vec<AnyView> {
    let StorageToolCtx {
        inst_id,
        id,
        busy,
        fs_path,
        fs_res,
        path_rep,
        verify_armed,
    } = ctx;
    let mut out = Vec::new();
    let id_fs = id.clone();
    let fs_val = fs_res.get();
    out.push(crate::components::dom::el4(
        "subbox client-disk-check",
        crate::components::dom::span_s("field-label", "Folder on the client"),
        d::input_aria(
            "text",
            "input-sm sensitive-text f-1",
            "/data/downloads",
            "Folder on the client",
            fs_path,
            None,
        ),
        busy_btn(
            "btn xs",
            "Check free space",
            "...",
            busy,
            Box::new(move || {
                let p = fs_path.get_untracked().trim().to_string();
                if p.is_empty() || p.contains("..") {
                    app.toast("warn", "Enter a valid path without '..'");
                    return;
                }
                let requested = id_fs.clone();
                let ep = crate::api::sbuf!(
                    "/api/v1/qbit/instances/",
                    url_encode(&id_fs),
                    "/free-space?path=",
                    url_encode(&p)
                );
                spawn_req_cb(
                    app,
                    "GET",
                    ep,
                    None,
                    Some(busy),
                    "Free-space check failed",
                    Box::new(move |v| {
                        if inst_id.try_get_untracked().as_deref() == Some(&requested) {
                            let _ = fs_res.try_set(v);
                        }
                    }),
                );
            }),
        ),
        if fs_val.is_null() {
            d::empty()
        } else {
            let fb = i_field(&fs_val, &["free_bytes", "free_space"]).max(0) as u64;
            d::status_badge("ok", crate::api::fmt_pre("Free: ", &fmt_bytes(fb)))
        },
    ));

    let id_vp = id.clone();
    out.push(d::dyn_v(move || {
        let id_run = id_vp.clone();
        if verify_armed.get() {
            crate::components::dom::el2("banner warn", crate::components::dom::span_s("f-1 mw-0", "Creates temporary files and hardlinks on the server to test storage paths. Proceed?"), crate::components::dom::el2("flex wrap g-6 shrink-0", d::btn("btn sm ghost", "Cancel", move || verify_armed.set(false)), busy_btn(
                                "btn sm primary",
                                "Confirm Test",
                                "Verifying...",
                                busy,
                                Box::new(move || {
                                    verify_armed.set(false);
                                    let requested = id_run.clone();
                                    spawn_req_cb(
                                        app,
                                        "POST",
                                        qbit_inst_ep(&id_run, "/verify-paths"),
                                        Some(json!({})),
                                        Some(busy),
                                        "Path verification failed",
                                        Box::new(move |v| {
                                            if inst_id.try_get_untracked().as_deref()
                                                == Some(&requested)
                                            {
                                                let _ = path_rep.try_set(v);
                                            }
                                        }),
                                    );
                                }),
                            )))
        } else {
            crate::components::dom::el1("flex wrap g-6", d::btn_dis_fn(
                    "btn sm",
                    "Test paths and hardlinks",
                    Box::new(move || busy.get()),
                    "",
                    Box::new(move || verify_armed.set(true)),
                ))
        }
    }));
    out.push(render_path_verify_report(&path_rep.get()));
    out
}

/// What the console heading says about a client. Monarr can reach qBittorrent
/// while its VPN is down, so the two are reported apart and the VPN comes first.
fn console_badges(snap: &Value) -> Vec<(&'static str, String)> {
    let reachable = b_field(snap, &["reachable"]);
    let (tone, synced) = qbit_freshness_visual(&snap["freshness"], reachable);
    if !reachable {
        return vec![(tone, synced)];
    }
    let vpn = match s_field(&snap["vpn"], &["health"]) {
        "bound_connected" => Some(("ok", "VPN connected")),
        "bound_firewalled" => Some(("warn", "VPN connected · Firewalled")),
        "bound_disconnected" => Some(("danger", "VPN disconnected")),
        "interface_missing" => Some(("danger", "VPN interface missing")),
        _ => None,
    };
    let mut badges: Vec<_> = vpn.map(|(t, l)| (t, l.to_string())).into_iter().collect();
    badges.push((tone, crate::api::fmt_pre("Responding · ", &synced)));
    badges
}

#[inline(never)]
pub fn render_qbit_fleet_drawer(app: AppState) -> AnyView {
    let inst_id = d::sig_str("");
    let tab = d::sig_str("vpn");
    let prefs = d::sig_null();
    let pref_filter = d::sig_str("");
    let draft = RwSignal::new(BTreeMap::<String, Value>::new());
    let draft_text = RwSignal::new(BTreeMap::<String, String>::new());
    let pending_switch = d::sig_opt_str();
    let verify_armed = d::sig_bool(false);
    let dry_preview = d::sig_null();
    let ifaces = d::sig_vals();
    // Unset until the user picks one, so the picker follows the client's own setting.
    let bind_iface = d::sig_opt_str();
    let diag = d::sig_null();
    let path_rep = d::sig_null();
    let fs_path = d::sig_str("");
    let fs_res = d::sig_null();
    let log_kind = d::sig_str("main");
    let logs = d::sig_null();
    let rules = d::sig_null();
    let log_view = logs::LogView::new();
    let problem = d::sig_str("");
    let revision = RwSignal::new(0u32);
    let previous = d::sig_str("");
    let task = d::sig_str("common");
    let busy = d::sig_bool(false);
    let ops = OpsSignals {
        inst_id,
        read_epoch: RwSignal::new(0u32),
        review: d::sig_null(),
        managed: d::sig_null(),
        db_health: d::sig_null(),
        tuner: d::sig_null(),
        ops_preview: d::sig_null(),
        ops_armed: d::sig_opt_str(),
        target_ver: d::sig_str(""),
        lt_series: d::sig_str(""),
        backup_rep: d::sig_null(),
        rotate_rep: d::sig_null(),
        busy,
    };
    let load_sigs = FleetLoadSigs {
        prefs,
        ifaces,
        diag,
        logs,
        rules,
        ops,
    };
    let patch_sigs = PrefPatchSigs {
        revision,
        problem,
        inst_id,
        prefs,
        draft,
        draft_text,
        pending_switch,
        dry_preview,
        busy,
    };

    Effect::new(move |_| {
        let _ = app.refresh_tick.get();
        if app.qbit_drawer_open.get_untracked() && tab.get_untracked() == "ops" {
            ops.disarm();
            let id = inst_id.get_untracked();
            if !id.is_empty() {
                load_ops_data(app, &id, ops);
            }
        }
    });
    Effect::new(move |_| {
        if !app.qbit_drawer_open.get() {
            revision.update(|n| *n = n.wrapping_add(1));
            ops.read_epoch.update(|n| *n = n.wrapping_add(1));
            ops.disarm();
            previous.set(String::new());
            pending_switch.set(None);
            verify_armed.set(false);
            draft_text.set(BTreeMap::new());
            dry_preview.set(Value::Null);
            log_view.reset();
            return;
        }
        if inst_id.get().is_empty() {
            let _ = app.qbit_instances.get();
        }
        let id = resolve_inst_id(app, inst_id);
        let t = tab.get();
        let lk = log_kind.get();
        if previous.get_untracked() != id {
            previous.set(id.clone());
            revision.update(|n| *n = n.wrapping_add(1));
            draft.set(BTreeMap::new());
            draft_text.set(BTreeMap::new());
            pending_switch.set(None);
            verify_armed.set(false);
            dry_preview.set(Value::Null);
            problem.set(String::new());
            ops.target_ver.set(String::new());
            ops.lt_series.set(String::new());
            for sig in [
                prefs,
                diag,
                logs,
                rules,
                fs_res,
                path_rep,
                ops.managed,
                ops.db_health,
                ops.tuner,
                ops.rotate_rep,
                ops.backup_rep,
            ] {
                sig.set(Value::Null);
            }
            ifaces.set(Vec::new());
            fs_path.set(String::new());
            bind_iface.set(None);
        }
        log_view.reset_filter();
        load_tab_data(app, &id, &t, &lk, load_sigs);
    });

    Effect::new(move |_| {
        let changed = draft.get();
        if !dry_preview.get_untracked().is_null() {
            let patch = Value::Object(changed.into_iter().collect());
            if !reviewed_patch(
                &dry_preview.get_untracked(),
                &inst_id.get_untracked(),
                &patch,
            ) {
                dry_preview.set(Value::Null);
            }
        }
    });
    Effect::new(move |_| {
        let _ = (ops.target_ver.get(), ops.lt_series.get());
        ops.disarm();
    });

    d::modal_wide(
        app.qbit_drawer_open,
        "qBittorrent console",
        Box::new(move || {
            vec![d::dyn_v(move || {
                let id = inst_id.get();
                let snap = app.qbit_instances.with(|list| {
                    list.iter()
                        .find(|x| s_field(x, &["instance_id"]) == id)
                        .cloned()
                        .unwrap_or(Value::Null)
                });
                let name = s_field(&snap, &["display_name", "instance_id"]);
                let mut bits = vec![d::strong_t(crate::api::fmt_pre(
                    "qBittorrent · ",
                    &or_dash(name),
                ))];
                for (tone, label) in console_badges(&snap) {
                    bits.push(d::status_badge(tone, label));
                }
                if b_field(&snap, &["read_only"]) {
                    bits.push(crate::components::dom::badge_s("warn", "Read only"));
                }
                d::el("qbit-heading", bits)
            })]
        }),
        Box::new(move || {
            vec![
                crate::components::dom::el3(
                    "qbit-tabs",
                    instance_selector_bar_guarded(app, inst_id, Some(patch_sigs)),
                    d::dyn_v(move || {
                        let Some(next_id) = pending_switch.get() else {
                            return d::empty();
                        };
                        crate::components::dom::el2(
                            "banner warn",
                            crate::components::dom::span_s(
                                "f-1 mw-0",
                                "Discard this client's unsaved settings and switch clients?",
                            ),
                            crate::components::dom::el2(
                                "flex wrap g-6 shrink-0",
                                d::btn("btn sm ghost", "Keep Editing", move || {
                                    pending_switch.set(None);
                                }),
                                d::btn("btn sm danger", "Discard & Switch", move || {
                                    pending_switch.set(None);
                                    draft.set(BTreeMap::new());
                                    draft_text.set(BTreeMap::new());
                                    inst_id.set(next_id.clone());
                                    app.qbit_active_instance.set(next_id.clone());
                                }),
                            ),
                        )
                    }),
                    d::segmented(
                        vec![
                            ("vpn", "Overview"),
                            ("prefs", "Settings"),
                            ("ops", "Maintenance"),
                            ("logs", "Logs"),
                        ],
                        tab,
                    ),
                ),
                qbit_pane(
                    inst_id,
                    tab,
                    d::dyn_v(move || {
                        let id = inst_id.get();
                        let cur_tab = tab.get();
                        let snap = app.qbit_instances.with(|list| {
                            list.iter()
                                .find(|x| s_field(x, &["instance_id"]) == id)
                                .cloned()
                                .unwrap_or(Value::Null)
                        });
                        let mut out = Vec::new();
                        if id.is_empty() || snap.is_null() {
                            return d::empty_state(
                                "No qBittorrent instance available",
                                "Check the client in Settings → Setup & Modules.",
                            );
                        }
                        let readonly = b_field(&snap, &["read_only"])
                            || !app.auth.get().is_admin
                            || app
                                .status
                                .with(crate::views::settings_setup::runtime_locked);
                        let stale = !b_field(&snap, &["reachable"])
                            || s_field(&snap["freshness"], &["state"]) != "fresh";
                        let locked = readonly || stale;
                        if locked {
                            out.push(d::div_t(
                                "banner warn",
                                if readonly {
                                    "Read-only client. Changes are disabled."
                                } else {
                                    "Offline or stale client. Refresh before changing settings."
                                }
                                .into(),
                            ));
                        }
                        match cur_tab.as_str() {
                            "prefs" => {
                                let pv = prefs.get();
                                out.push(crate::components::dom::div_s("field-hint", "Only settings supported by this client are shown. Preview changes before saving."));
                                if !problem.get().is_empty() {
                                    out.push(d::div_t("banner danger", problem.get()));
                                }
                                // Keep inputs mounted while a preview appears or the draft changes.
                                out.push(d::dyn_v(move || {
                                    let mut out = Vec::new();
                                    let dr = dry_preview.get();
                                    let pending_cnt = draft.with(BTreeMap::len);
                                    let exact = reviewed_patch(
                                        &dr,
                                        &id,
                                        &Value::Object(draft.get_untracked().into_iter().collect()),
                                    );
                                    if !locked && exact {
                                        let cur_obj = dr.get("current").and_then(Value::as_object);
                                        let fmt_val = |key: &str,v: Option<&Value>| -> String {
                                            match v {
                                                None | Some(Value::Null) => "—".to_string(),
                                                Some(Value::String(s)) if s.is_empty() => {
                                                    "(empty)".to_string()
                                                }
                                                Some(Value::String(s)) => s.clone(),
                                                Some(other) => display_preference(key,other),
                                            }
                                        };
                                        let diff_lines: Vec<AnyView> = dr
                                            .get("patch")
                                            .and_then(Value::as_object)
                                            .map(|patch_obj| {
                                                patch_obj
                                                    .iter()
                                                    .map(|(k, new_v)| {
                                                        let alt_k = if k == "banned_IPs" {
                                                            "banned_ips"
                                                        } else {
                                                            k.as_str()
                                                        };
                                                        let old_v = cur_obj.and_then(|c| {
                                                            c.get(k).or_else(|| c.get(alt_k))
                                                        });
                                                        d::div_t(
                                                            "mono fs-12 brk-word sensitive-text",
                                                            crate::api::sbuf!(
                                                                preference_title(k),
                                                                " · ",
                                                                fmt_val(k,old_v),
                                                                " → ",
                                                                fmt_val(k,Some(new_v))
                                                            ),
                                                        )
                                                    })
                                                    .collect()
                                            })
                                            .unwrap_or_default();
                                        let mut preview_kids =
                                            vec![d::strong_t(crate::api::fmt_wrap(
                                                "Reviewed changes (",
                                                &(diff_lines.len().max(pending_cnt)),
                                                " change(s))",
                                            ))];
                                        if diff_lines.is_empty() {
                                            preview_kids.push(crate::components::dom::div_s("field-hint brk-word", "Staged patch validated by server allowlist — confirm to apply."));
                                        } else {
                                            preview_kids.extend(diff_lines);
                                        }
                                        out.push(crate::components::dom::el2("banner warn", d::el("stack g-4 f-1 mw-0", preview_kids), crate::components::dom::el2("flex wrap g-6 shrink-0", busy_btn(
                                                            "btn sm primary",
                                                            "Confirm & Apply",
                                                            "Applying...",
                                                            busy,
                                                            Box::new(move || {
                                                                apply_pref_patch(
                                                                    app,
                                                                    patch_sigs,
                                                                    false,
                                                                    draft.get_untracked(),
                                                                );
                                                            }),
                                                        ), d::btn(
                                                            "btn sm ghost",
                                                            "Cancel",
                                                            move || {
                                                                dry_preview.set(Value::Null);
                                                            },
                                                        ))));
                                    } else if !locked && pending_cnt > 0 {
                                        let has_invalid = draft.with(|m| m.values().any(Value::is_null));
                                        out.push(crate::components::dom::el2("banner info", d::span_t(
                                                    "f-1 mw-0",
                                                    if has_invalid {
                                                        "Correct the highlighted numbers before previewing.".into()
                                                    } else {
                                                        crate::api::fmt_suf(
                                                            &(pending_cnt),
                                                            " unsaved client settings.",
                                                        )
                                                    },
                                                ), crate::components::dom::el2("flex wrap g-6 shrink-0", d::btn(
                                                            "btn sm ghost",
                                                            "Discard",
                                                            move || {
                                                                draft.set(BTreeMap::new());
                                                                draft_text.set(BTreeMap::new());
                                                            },
                                                        ), d::btn_busy_dis(
                                                            "btn sm primary",
                                                            "Preview changes",
                                                            "Validating...",
                                                            Box::new(move || busy.get()),
                                                            Box::new(move || {
                                                                busy.get()
                                                                    || draft.with(|m| {
                                                                        m.values().any(Value::is_null)
                                                                    })
                                                            }),
                                                            Box::new(move || {
                                                                apply_pref_patch(
                                                                    app,
                                                                    patch_sigs,
                                                                    true,
                                                                    draft.get_untracked(),
                                                                );
                                                            }),
                                                        ))));
                                    }

                                    d::el("stack", out)
                                }));
                                if pv.is_null() {
                                    out.push(crate::components::dom::div_s(
                                        "field-hint",
                                        "Loading qBittorrent preferences...",
                                    ));
                                } else if pv.get("load_error").is_some() {
                                    out.push(d::div_t(
                                        "banner warn",
                                        s_field(&pv, &["load_error"]).into(),
                                    ));
                                } else {
                                    out.push(d::select_static(
                                        "input-sm",
                                        "Group of settings",
                                        task,
                                        &[
                                            ("common", "Common settings"),
                                            ("network", "Network & peers"),
                                            ("speed", "Speed & scheduling"),
                                            ("queue", "Queue & seeding"),
                                            ("storage", "Storage & files"),
                                            ("advanced", "Advanced performance"),
                                            ("all", "All available settings"),
                                        ],
                                    ));
                                    out.push(d::input_aria(
                                        "search",
                                        "input-sm",
                                        "Search all settings by name or key",
                                        "Search all client settings",
                                        pref_filter,
                                        None,
                                    ));
                                    out.push(d::dyn_v(move || {
                                        preference_table(
                                            &pv,
                                            pref_filter,
                                            task,
                                            draft,
                                            draft_text,
                                            locked,
                                        )
                                    }));
                                }
                            }
                            "ops" => {
                                if !locked {
                                    out.push(crate::components::dom::div_s("field-hint", "Disk space is a read-only check. Path testing can create temporary files and hardlinks."));
                                    out.extend(render_storage_tools(
                                        app,
                                        StorageToolCtx {
                                            inst_id,
                                            id: id.clone(),
                                            busy,
                                            fs_path,
                                            fs_res,
                                            path_rep,
                                            verify_armed,
                                        },
                                    ));
                                    let maintenance = render_qbit_ops_tab(app, id, ops);
                                    if readonly {
                                        out.push(d::fieldset_dis(
                                            "client-readonly stack",
                                            Box::new(|| true),
                                            maintenance,
                                        ));
                                    } else {
                                        out.extend(maintenance);
                                    }
                                }
                            }
                            "logs" => {
                                out.extend(log_view.render(
                                    id,
                                    log_kind,
                                    &logs.get(),
                                    &rules.get(),
                                ));
                            }
                            _ => {
                                // VPN & Diagnostics tab
                                let vpn = snap.get("vpn").cloned().unwrap_or(Value::Null);
                                let ss = snap.get("server_state").cloned().unwrap_or(Value::Null);
                                let configured = bound_interface(&vpn);
                                let address = bound_address(&vpn);
                                const UNVERIFIED: &str =
                                    "This snapshot cannot verify routing or a VPN kill switch.";
                                let (advice, hint) = if stale {
                                    (
                                        "Check client connectivity before relying on these figures.",
                                        UNVERIFIED.into(),
                                    )
                                } else if vpn.is_null() {
                                    (
                                        "Network interface information is unavailable.",
                                        UNVERIFIED.into(),
                                    )
                                } else if !configured.is_empty() {
                                    (
                                        "An interface is selected. Check routing and VPN protection on the client host.",
                                        UNVERIFIED.into(),
                                    )
                                } else if !address.is_empty() {
                                    (
                                        "No VPN interface is set, but qBittorrent is limited to one address.",
                                        crate::api::sbuf!(
                                            "It only uses ",
                                            address,
                                            ". Clear that address to use any connection."
                                        ),
                                    )
                                } else {
                                    (
                                        "No VPN interface is set. qBittorrent can use any connection.",
                                        "That is fine if you don't use a VPN, or if one already covers the whole host or container.".into(),
                                    )
                                };
                                out.push(d::strong_t(advice.into()));
                                out.push(d::div_t("field-hint sensitive-text", hint));
                                let port = i_field(&vpn, &["listen_port"]);
                                let free_b = i_field(&ss, &["free_space_on_disk"]).max(0) as u64;
                                let disk = if ss["free_space_on_disk"].is_null() || stale {
                                    "Unknown".to_string()
                                } else {
                                    fmt_bytes(free_b)
                                };
                                let warnings = arr_field(&vpn, &["warnings"]);

                                let iface_opts = vpn_interface_opts(&ifaces.get(), &vpn);

                                let mut vpn_kids = vec![
                                    crate::components::dom::el1(
                                        "row",
                                        crate::components::dom::strong_s("Network and storage"),
                                    ),
                                    d::kv_grid(vec![
                                        ("Free disk", disk, "kv-val mono"),
                                        (
                                            "Interface",
                                            if vpn.is_null() {
                                                "Unknown".into()
                                            } else if configured.is_empty() {
                                                "Any".into()
                                            } else {
                                                configured.into()
                                            },
                                            "kv-val mono sensitive-text",
                                        ),
                                        (
                                            "Listen Port",
                                            if port > 0 {
                                                port.to_string()
                                            } else {
                                                "—".to_string()
                                            },
                                            "kv-val mono",
                                        ),
                                        (
                                            "Transfers",
                                            u64_or_dash(&snap, "torrent_count"),
                                            "kv-val mono",
                                        ),
                                    ]),
                                ];
                                let mut notes = vec![crate::components::dom::div_s("field-hint", "Version compatibility is checked locally. Tracker connectivity and account status are unknown.")];
                                notes.extend(render_whitelist_badges(&snap["capabilities"]));
                                push_warn_banners(&mut notes, warnings);
                                let detail = diag.get();
                                if detail.get("load_error").is_some() {
                                    notes.push(d::div_t(
                                        "field-hint",
                                        s_field(&detail, &["load_error"]).into(),
                                    ));
                                } else {
                                    notes.push(render_instance_diag(&detail));
                                }
                                // With only "None" to offer there is nothing to choose.
                                if !locked
                                    && !vpn.is_null()
                                    && (iface_opts.len() > 1 || !address.is_empty())
                                {
                                    let current = configured.to_string();
                                    let chosen =
                                        move || bind_iface.get().unwrap_or_else(|| current.clone());
                                    let shown = chosen.clone();
                                    let picked = chosen.clone();
                                    let reading = vpn.clone();
                                    let before = vpn.clone();
                                    vpn_kids.push(crate::components::dom::el3(
                                        "flex wrap g-6 ai-c",
                                        crate::components::dom::span_s(
                                            "field-label",
                                            "VPN interface:",
                                        ),
                                        d::select_ex(
                                            "",
                                            "input-sm",
                                            "VPN interface",
                                            Box::new(shown),
                                            Box::new(move |v| bind_iface.set(Some(v))),
                                            Box::new(move || iface_opts.clone()),
                                        ),
                                        d::btn_busy_dis(
                                            "btn sm primary",
                                            "Preview change",
                                            "Validating...",
                                            Box::new(move || busy.get()),
                                            Box::new(move || {
                                                busy.get()
                                                    || vpn_interface_patch(&reading, &picked())
                                                        .is_empty()
                                            }),
                                            Box::new(move || {
                                                let mut map = draft.get_untracked();
                                                // Drop what an earlier choice here staged.
                                                map.remove("current_network_interface");
                                                for (key, value) in
                                                    vpn_interface_patch(&before, &chosen())
                                                {
                                                    map.insert(key.to_string(), value);
                                                }
                                                draft.set(map.clone());
                                                apply_pref_patch(app, patch_sigs, true, map);
                                                tab.set("prefs".to_string());
                                            }),
                                        ),
                                    ));
                                }
                                out.push(d::el("subbox stack g-8", vpn_kids));
                                out.push(d::details_box(
                                    "subbox stack",
                                    "",
                                    d::text("Peer discovery, client version and diagnostics"),
                                    notes,
                                ));
                                out.push(d::details_box(
                                    "subbox stack",
                                    "",
                                    d::text("Performance counters"),
                                    vec![
                                        render_qbit_stats_panel(&ss),
                                        d::kv_grid(vec![
                                            (
                                                "I/O queue",
                                                u64_or_dash(&ss, "queued_io_jobs"),
                                                "kv-val mono",
                                            ),
                                            (
                                                "Read overload",
                                                pct_or_dash(s_field(&ss, &["read_cache_overload"])),
                                                "kv-val mono",
                                            ),
                                            (
                                                "Write overload",
                                                pct_or_dash(s_field(
                                                    &ss,
                                                    &["write_cache_overload"],
                                                )),
                                                "kv-val mono",
                                            ),
                                        ]),
                                    ],
                                ));
                            }
                        }
                        d::el("stack qbit-content", out)
                    }),
                ),
            ]
        }),
        Box::new(move || {
            vec![d::btn("btn sm", "Refresh", move || {
                if busy.get_untracked() {
                    return;
                }
                dry_preview.set(Value::Null);
                problem.set(String::new());
                fetch_qbit_instances(app);
                load_tab_data(
                    app,
                    &inst_id.get_untracked(),
                    &tab.get_untracked(),
                    &log_kind.get_untracked(),
                    load_sigs,
                );
            })]
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        category_action_opts, common_setting, display_preference, dry_run_json, id_name_opts,
        inst_query, is_valid_qbit_api_key_fmt, or_dash, pct_or_dash, preference_group,
        preference_value, qbit_inst_ep, removal_label, u64_or_dash, vpn_interface_opts,
        vpn_interface_patch,
    };
    use crate::json_lite::json;

    #[test]
    fn a_vpn_interface_can_be_set_changed_and_cleared() {
        let vpn = |iface: &str, address: &str| json!({"configured_interface": iface, "configured_address": address});
        let iface = |name: &str| ("current_network_interface", json!(name));
        let no_address = ("current_interface_address", json!(""));

        assert_eq!(vpn_interface_patch(&vpn("", ""), "wg0"), [iface("wg0")]);
        assert_eq!(vpn_interface_patch(&vpn("wg0", ""), ""), [iface("")]);
        // The VPN's address must not outlive its interface.
        let bound = vpn("wg0", "10.64.0.2");
        assert_eq!(
            vpn_interface_patch(&bound, ""),
            [iface(""), no_address.clone()]
        );
        assert_eq!(
            vpn_interface_patch(&bound, "tun0"),
            [iface("tun0"), no_address.clone()]
        );
        assert_eq!(vpn_interface_patch(&vpn("", "10.64.0.2"), ""), [no_address]);
        // Every IPv4 address is not one interface's address.
        assert_eq!(vpn_interface_patch(&vpn("wg0", "0.0.0.0"), ""), [iface("")]);

        // Nothing to preview when the choice is already in effect.
        assert_eq!(vpn_interface_patch(&bound, "wg0"), []);
        assert_eq!(vpn_interface_patch(&vpn("", ""), ""), []);
        assert_eq!(vpn_interface_patch(&vpn("any", ""), ""), []);
    }

    #[test]
    fn client_settings_show_supported_choices_without_changing_their_codes() {
        let reported =
            json!({"dht":false,"banned_ips":"127.0.0.1","temp_path":null,"encryption":1});
        assert!(preference_value(&reported, "dht").is_some());
        assert!(preference_value(&reported, "temp_path").is_none());
        assert!(preference_value(&reported, "banned_IPs").is_some());
        assert_eq!(
            display_preference("encryption", &reported["encryption"]),
            "Require encryption"
        );
        assert_eq!(display_preference("scheduler_days", &json!(9)), "Sunday");
        assert_eq!(preference_group("schedule_from_min"), "speed");
        assert_eq!(preference_group("temp_path"), "storage");
        assert_eq!(preference_group("disk_queue_size"), "advanced");
        assert!(common_setting("max_active_downloads"));
    }

    #[test]
    fn a_removal_set_in_qbittorrent_is_shown_but_never_offered() {
        for (held, first) in [
            ("", "Client Default"),
            ("Stop", "Client Default"),
            ("Remove", "Unchanged (Remove Torrent)"),
            ("RemoveWithContent", "Unchanged (Remove + Content)"),
        ] {
            let opts = category_action_opts(held);
            assert_eq!(opts[0], (String::new(), first.to_string()));
            assert!(opts.iter().all(|(value, _)| removal_label(value).is_none()));
        }
    }

    #[test]
    fn a_lost_vpn_interface_stays_in_the_picker() {
        let found = [json!({"id": "eth0", "name": "eth0"})];
        let labels = |vpn| -> Vec<String> {
            vpn_interface_opts(&found, &vpn)
                .into_iter()
                .map(|(_, label)| label)
                .collect()
        };
        assert_eq!(
            labels(json!({"health": "unbound", "configured_interface": ""})),
            ["None (any interface)", "eth0"]
        );
        assert_eq!(
            labels(json!({"health": "interface_missing", "configured_interface": "wg0"})),
            ["None (any interface)", "eth0", "wg0 (not found)"]
        );
    }

    #[test]
    fn reviewed_settings_must_match_the_client_and_exact_proposal() {
        let patch = json!({"listen_port": 4999});
        let review = json!({"ok":true,"dry_run":true,"instance_id":"primary",
            "expected_current":{"listen_port":4200},"patch":patch.clone()});
        assert!(super::reviewed_patch(&review, "primary", &patch));
        assert!(!super::reviewed_patch(&review, "secondary", &patch));
        assert!(!super::reviewed_patch(
            &review,
            "primary",
            &json!({"listen_port":5200})
        ));
        let mut stale = review;
        stale["expected_current"] = json!({});
        assert!(!super::reviewed_patch(&stale, "primary", &patch));
    }

    #[test]
    fn a_reachable_client_never_reads_as_a_working_vpn() {
        let heading = |reachable: bool, health: &str| {
            super::console_badges(
                &json!({"reachable": reachable, "freshness": {"state": "fresh"},
                "vpn": {"health": health, "connection_status": "connected"}}),
            )
        };
        for (health, tone, label) in [
            ("bound_connected", "ok", "VPN connected"),
            ("bound_firewalled", "warn", "VPN connected · Firewalled"),
            ("bound_disconnected", "danger", "VPN disconnected"),
            ("interface_missing", "danger", "VPN interface missing"),
        ] {
            assert_eq!(
                heading(true, health),
                [
                    (tone, label.to_string()),
                    ("ok", "Responding · Synced".to_string())
                ]
            );
        }
        // No chosen interface, or no answer about it, says nothing about a VPN.
        for health in ["unbound", "unknown", ""] {
            assert_eq!(
                heading(true, health),
                [("ok", "Responding · Synced".to_string())]
            );
        }
        assert_eq!(
            heading(false, "bound_connected"),
            [("danger", "Offline".to_string())]
        );
    }

    #[test]
    fn validates_qbit_api_key_format() {
        assert!(is_valid_qbit_api_key_fmt(
            "qbt_AbCdEfGhIjKlMnOpQrStUvWxYz01"
        ));
        assert!(!is_valid_qbit_api_key_fmt("qbt_short"));
        assert!(!is_valid_qbit_api_key_fmt(
            "bad_AbCdEfGhIjKlMnOpQrStUvWxYz01"
        ));
        assert!(!is_valid_qbit_api_key_fmt(
            "qbt_AbCdEfGhIjKlMnOpQrStUvWxYz0-"
        ));
    }

    #[test]
    fn formats_qbit_drawer_helpers() {
        assert_eq!(or_dash(""), "—");
        assert_eq!(or_dash("1.2.3.4"), "1.2.3.4");
        assert_eq!(pct_or_dash(""), "—");
        assert_eq!(pct_or_dash("12.5"), "12.5%");
        assert_eq!(u64_or_dash(&json!({"pid": 42}), "pid"), "42");
        assert_eq!(u64_or_dash(&json!({}), "pid"), "—");
        assert_eq!(
            qbit_inst_ep("main/1", "/managed"),
            "/api/v1/qbit/instances/main%2F1/managed"
        );
        assert_eq!(inst_query(""), "");
        assert_eq!(inst_query("a b"), "?instance_id=a%20b");
        assert_eq!(dry_run_json(true), json!({"dry_run": true}));
        assert_eq!(dry_run_json(false), json!({"dry_run": false}));
    }

    #[test]
    fn builds_id_name_opts_with_and_without_dedup() {
        let items = vec![
            json!({"id": "wg0", "name": "wg0"}),
            json!({"id": "eth0", "name": "LAN"}),
            json!({"id": "", "name": "Ignored"}),
        ];
        let deduped = id_name_opts(&items, "Any", "id", "name", true);
        assert_eq!(
            deduped,
            vec![
                (String::new(), "Any".to_string()),
                ("wg0".to_string(), "wg0".to_string()),
                ("eth0".to_string(), "LAN (eth0)".to_string()),
            ]
        );
        let raw = id_name_opts(&items, "Default", "id", "name", false);
        assert_eq!(raw[1], ("wg0".to_string(), "wg0 (wg0)".to_string()));
    }
}
