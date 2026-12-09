use crate::api::{
    arr_field, b_field, f_field, fetch_qbit_instances, fmt_bytes, fmt_fixed1, fmt_fixed2, i_field,
    qbit_freshness_visual, qbit_vpn_visual, s_field, spawn_req_cb, url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
enum PrefKind {
    Bool,
    Int,
    Float,
    Str,
    Layout,
    ShareMode,
    ResumeStorage,
}

const SHARE_LIMITS_MODE_OPTS: &[(&str, &str)] = &[
    ("", "Client Default"),
    ("Default", "Default"),
    ("MatchAny", "Match Any"),
    ("MatchAll", "Match All"),
];

const SHARE_LIMIT_ACT_OPTS: &[(&str, &str)] = &[
    ("", "Client Default"),
    ("Default", "Default"),
    ("Stop", "Stop / Pause"),
    ("Remove", "Remove Torrent"),
    ("RemoveWithContent", "Remove + Content"),
    ("EnableSuperSeeding", "Enable Super-Seeding"),
];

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
        if btn_ok { "BTN OK" } else { "BTN Check" }.to_string(),
        IconKind::Shield,
    ));
    if caps.get("ptp_whitelisted").is_some() {
        let ptp_ok = b_field(caps, &["ptp_whitelisted"]);
        out.push(d::badge_icon(
            if ptp_ok { "ok" } else { "warn" },
            if ptp_ok { "PTP OK" } else { "PTP Check" }.to_string(),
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
    let mut kids = vec![d::el(
        "row",
        vec![
            d::el(
                "flex wrap g-6 ai-c",
                vec![
                    d::strong_t("3-IP Fleet Egress Audit (BTN / PTP)".to_string()),
                    d::badge_icon(
                        tone,
                        badge_lbl,
                        if exceeded {
                            IconKind::Alert
                        } else {
                            IconKind::Shield
                        },
                    ),
                ],
            ),
            d::btn_boxed("btn xs", "Refresh Audit".to_string(), false, on_refresh),
        ],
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
    for w in arr_field(audit, &["warnings"]) {
        if let Some(ws) = w.as_str() {
            kids.push(d::div_t("banner warn fs-12", ws.to_string()));
        }
    }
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
                    d::td_t(
                        "mono sensitive-text fs-12",
                        if v4.is_empty() { "—" } else { v4 }.to_string(),
                    ),
                    d::td_t(
                        "mono sensitive-text fs-12",
                        if v6.is_empty() { "—" } else { v6 }.to_string(),
                    ),
                    d::td_t("mono", cnt.to_string()),
                    d::td_t(
                        "fs-12 field-hint",
                        if trks.is_empty() { "—" } else { &trks }.to_string(),
                    ),
                ])
            })
            .collect();
        kids.push(d::table_wrap(
            &["Instance", "IPv4", "IPv6", "Strict #", "Trackers"],
            "scroll-xs",
            rows,
        ));
    } else if !audit.is_null() {
        kids.push(d::div_t(
            "field-hint",
            "No external seeding IPs detected yet across reachable instances.".to_string(),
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
            vec![d::el(
                "stack g-2",
                vec![
                    d::h3_t("", "Create .torrent".to_string()),
                    d::div_t(
                        "field-hint",
                        "Build locally with monarr-maker (BTN upload preflight) or submit to remote qBittorrent creator API.".to_string(),
                    ),
                ],
            )]
        }),
        Box::new(move || {
            let cur_mode = mode.get();
            let mut kids = vec![d::segmented(
                vec![
                    ("local", "Local (monarr-maker)"),
                    ("remote", "Remote (qBit 5.x)"),
                ],
                mode,
            )];
            if cur_mode == "remote" {
                let mut opts = vec![(String::new(), "Default Instance".to_string())];
                for i in app.qbit_instances.get() {
                    let id = s_field(&i, &["instance_id"]).to_string();
                    let dn = s_field(&i, &["display_name"]);
                    if !id.is_empty() {
                        let lbl = if dn.is_empty() {
                            id.clone()
                        } else {
                            crate::api::sbuf!(dn, " (", id, ")")
                        };
                        opts.push((id, lbl));
                    }
                }
                kids.push(d::label_field(
                    "",
                    "Target qBittorrent Instance",
                    d::select_sig("input-sm", opts, inst_id),
                ));
            }
            kids.push(d::field_input(
                "Source File or Directory Path",
                "/data/media/Show.S01.1080p",
                source_path,
            ));
            kids.push(d::label_field(
                "",
                "Tracker Announce URLs (one per line or comma-separated)",
                d::textarea_sig(
                    "3",
                    "sensitive-text mono",
                    "https://landof.tv/...",
                    trackers,
                ),
            ));
            kids.push(d::el(
                "two-col",
                vec![
                    d::field_select("Piece Size", piece_size, PIECE_SIZE_OPTS),
                    d::field_input("Source Tag (optional, e.g. BTN)", "BTN", source_tag),
                    d::field_input("Comment (optional)", "", comment),
                    if cur_mode == "local" {
                        d::field_input(
                            "Output .torrent Path (optional)",
                            "/data/torrents/out.torrent",
                            output_path,
                        )
                    } else {
                        d::empty()
                    },
                ],
            ));
            let mut checks = vec![d::checkbox_row(
                "check-row",
                "Private torrent (BEP-27: disable DHT/PeX/LSD)",
                private_flag,
            )];
            if cur_mode == "local" {
                checks.push(d::checkbox_row(
                    "check-row",
                    "Run BTN upload preflight validation",
                    btn_preflight,
                ));
            }
            kids.push(d::el("flex wrap g-10", checks));

            let rv = result.get();
            if !rv.is_null() {
                let ih = s_field(&rv, &["info_hash", "infohash_v1", "task_id"]);
                let out_p = s_field(&rv, &["output_path", "path"]);
                let psz = i_field(&rv, &["piece_size"]).max(0) as u64;
                let files = i_field(&rv, &["file_count", "files"]).max(0);
                let pf_ok = rv
                    .get("btn_preflight_ok")
                    .or_else(|| rv.pointer("/preflight/ok"))
                    .and_then(Value::as_bool);
                let mut rkids = vec![d::el(
                    "flex wrap g-6 ai-c",
                    vec![
                        d::badge_icon(
                            "ok",
                            "Torrent Created / Queued".to_string(),
                            IconKind::Check,
                        ),
                        match pf_ok {
                            Some(true) => d::status_badge("ok", "BTN Preflight OK".to_string()),
                            Some(false) => {
                                d::status_badge("warn", "BTN Preflight Warnings".to_string())
                            }
                            None => d::empty(),
                        },
                    ],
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
                for w in arr_field(&rv, &["warnings", "errors"]) {
                    if let Some(ws) = w.as_str() {
                        rkids.push(d::div_t("banner warn fs-12", ws.to_string()));
                    }
                }
                kids.push(d::el("subbox stack g-6", rkids));
            }
            kids
        }),
        Box::new(move || {
            vec![
                d::btn("btn sm ghost", "Close", move || {
                    app.torrent_create_open.set(false);
                }),
                d::btn_busy_lbl(
                    "btn sm primary",
                    "Create .torrent",
                    "Creating...",
                    Box::new(move || busy.get()),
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
                            "instance_id": if cur_m == "remote" && !iid.is_empty() { Some(iid) } else { None::<String> },
                            "source_path": sp,
                            "trackers": trk_list,
                            "private": private_flag.get_untracked(),
                            "piece_size": ps,
                            "comment": if cmt.is_empty() { None::<String> } else { Some(cmt) },
                            "source_tag": if stag.is_empty() { None::<String> } else { Some(stag) },
                            "output_path": if cur_m == "local" && !op.is_empty() { Some(op) } else { None::<String> },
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
    ("dht", "DHT (Disable for Private Trackers)", PrefKind::Bool),
    ("pex", "PeX (Disable for Private Trackers)", PrefKind::Bool),
    ("lsd", "LSD (Disable for Private Trackers)", PrefKind::Bool),
    ("anonymous_mode", "Anonymous Mode", PrefKind::Bool),
    (
        "encryption",
        "Encryption (0=Allow, 1=Force, 2=Off)",
        PrefKind::Int,
    ),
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
        "Auto Torrent Management (AutoTMM)",
        PrefKind::Bool,
    ),
    ("torrent_content_layout", "Content Layout", PrefKind::Layout),
    ("dl_limit", "Global DL Limit (B/s, 0=Unlim)", PrefKind::Int),
    ("up_limit", "Global UL Limit (B/s, 0=Unlim)", PrefKind::Int),
    ("alt_dl_limit", "Alt DL Limit (B/s)", PrefKind::Int),
    ("alt_up_limit", "Alt UL Limit (B/s)", PrefKind::Int),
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
    (
        "max_ratio_act",
        "Share Limit Action (0=Pause,1=Rm,3=RmFiles)",
        PrefKind::Int,
    ),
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
        "Scheduler Days (0=All,1=Wkday,2=Wkend,3..9=Mon..Sun)",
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
        "Protocol (0=TCP+uTP, 1=TCP, 2=uTP)",
        PrefKind::Int,
    ),
    (
        "utp_tcp_mixed_mode",
        "uTP-TCP Mixed Mode (0=Prefer TCP, 1=Proportional)",
        PrefKind::Int,
    ),
    ("ssrf_mitigation", "SSRF Mitigation", PrefKind::Bool),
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
    (
        "disk_io_type",
        "Disk I/O Type (0=Def,1=mmap,2=POSIX,3=pread)",
        PrefKind::Int,
    ),
    (
        "disk_io_read_mode",
        "Disk I/O Read Mode (0=Off,1=OS Cache)",
        PrefKind::Int,
    ),
    (
        "disk_io_write_mode",
        "Disk I/O Write Mode (0=Off,1=OS,2=WriteThrough)",
        PrefKind::Int,
    ),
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
        "Upload Slots Behavior (0=Fixed,1=Rate)",
        PrefKind::Int,
    ),
    (
        "upload_choking_algorithm",
        "Choking Algo (0=RR,1=Fastest,2=AntiLeech)",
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
        "Banned IPs (newline separated)",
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

fn instance_selector_bar(app: AppState, active: RwSignal<String>) -> AnyView {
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
    let def_sp = s_field(rep, &["default_save_path"]).to_string();
    let items = arr_field(rep, &["items"]);
    let mut kids = vec![d::el(
        "row",
        vec![
            d::badge_icon(
                if all_ok { "ok" } else { "danger" },
                if all_ok {
                    "All Paths & Hardlinks Verified".to_string()
                } else {
                    "Path / EXDEV Mismatch Detected".to_string()
                },
                if all_ok {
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
        ],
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
                    (None, Some(true)) => ("ok", "Same FS"),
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
    let mut kids = vec![d::el(
        "row",
        vec![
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
                crate::api::fmt_suf(&(issues.len()), " issue(s)"),
            ),
        ],
    )];
    if issues.is_empty() {
        kids.push(d::div_t(
            "field-hint",
            "No connectivity, VPN, disk, I/O overload, or whitelist issues detected.".to_string(),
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
            let mut row_kids = vec![d::el(
                "flex wrap g-6",
                vec![d::status_badge(itone, code), d::strong_t(sum)],
            )];
            if !act.is_empty() {
                row_kids.push(d::div_t(
                    "field-hint",
                    crate::api::fmt_pre("Recovery: ", &(act)),
                ));
            }
            kids.push(d::el("subbox stack g-4", row_kids));
        }
    }
    d::el("subbox stack g-8", kids)
}

#[inline(never)]
pub fn render_qbit_cats_drawer(app: AppState, cats_cache: RwSignal<Vec<Value>>) -> AnyView {
    let inst_id = d::sig_str("");
    let tags = d::sig_vals();
    let cat_name = d::sig_str("");
    let cat_save = d::sig_str("");
    let cat_dl = d::sig_str("");
    let cat_ratio = d::sig_str("");
    let cat_seed_m = d::sig_str("");
    let cat_inact_m = d::sig_str("");
    let cat_mode = d::sig_str("");
    let cat_act = d::sig_str("");
    let new_tags = d::sig_str("");
    let armed_del_cat = d::sig_opt_str();
    let armed_del_tag = d::sig_opt_str();
    let busy = d::sig_bool(false);

    let reload = move |id: String| {
        let q = if id.is_empty() {
            String::new()
        } else {
            crate::api::fmt_pre("?instance_id=", &(url_encode(&id)))
        };
        spawn_req_cb(
            app,
            "GET",
            crate::api::fmt_pre("/api/v1/transfers/categories", &(q)),
            None,
            None,
            "",
            Box::new(move |v| {
                let _ = cats_cache.try_set(arr_field(&v, &["categories"]).to_vec());
            }),
        );
        spawn_req_cb(
            app,
            "GET",
            crate::api::fmt_pre("/api/v1/transfers/tags", &(q)),
            None,
            None,
            "",
            Box::new(move |v| {
                let _ = tags.try_set(arr_field(&v, &["tags"]).to_vec());
            }),
        );
    };

    Effect::new(move |_| {
        if app.qbit_cats_open.get() {
            let id = if inst_id.get().is_empty() {
                let d_id = active_instance_id(app);
                if !d_id.is_empty() {
                    inst_id.set(d_id.clone());
                }
                d_id
            } else {
                inst_id.get()
            };
            armed_del_cat.set(None);
            armed_del_tag.set(None);
            reload(id);
        }
    });

    d::modal_wide(
        app.qbit_cats_open,
        "qBittorrent Categories and Tags Manager",
        Box::new(move || {
            vec![d::el(
                "stack g-2",
                vec![
                    d::h3_t("", "Categories & Tags Manager".to_string()),
                    d::div_t(
                        "field-hint",
                        "Manage qBittorrent categories (with save/download paths) & tags"
                            .to_string(),
                    ),
                ],
            )]
        }),
        Box::new(move || {
            let cur_id = inst_id.get();
            let mut sorted_cats = cats_cache.get();
            sorted_cats.sort_by(|a, b| {
                s_field(a, &["name"])
                    .to_ascii_lowercase()
                    .cmp(&s_field(b, &["name"]).to_ascii_lowercase())
            });
            let cat_rows: Vec<AnyView> = sorted_cats
                .into_iter()
                .map(|c| {
                    let nm = s_field(&c, &["name"]).to_string();
                    let sp = s_field(&c, &["save_path"]).to_string();
                    let dp = s_field(&c, &["download_path"]).to_string();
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
                    d::tr_cells(vec![
                        d::td_t_title("mono fw-600 nowrap", nm, tree_lbl),
                        d::td_t("mono sensitive-text fs-12", sp),
                        d::td_t(
                            "mono sensitive-text fs-12",
                            if dp.is_empty() { "—".to_string() } else { dp },
                        ),
                        d::td_t("mono fs-12 field-hint", lim_summary),
                        d::td_v(
                            "",
                            d::el(
                                "flex g-4",
                                vec![
                                    d::btn("btn xs", "Edit", move || {
                                        cat_name.set(nm_e.clone());
                                        cat_save.set(sp_e.clone());
                                        cat_dl.set(dp_e.clone());
                                        cat_ratio.set(r_e.clone());
                                        cat_seed_m.set(s_e.clone());
                                        cat_inact_m.set(i_e.clone());
                                        cat_mode.set(m_e.clone());
                                        cat_act.set(a_e.clone());
                                    }),
                                    d::btn_dyn(
                                        move || "btn xs danger",
                                        move || busy.get(),
                                        move || {
                                            if armed_del_cat.get().as_deref() == Some(nm_c.as_str())
                                            {
                                                "Confirm Del".to_string()
                                            } else {
                                                "Delete".to_string()
                                            }
                                        },
                                        move || {
                                            if armed_del_cat.get_untracked().as_deref()
                                                != Some(nm_d.as_str())
                                            {
                                                armed_del_cat.set(Some(nm_d.clone()));
                                                return;
                                            }
                                            armed_del_cat.set(None);
                                            let q = if cid_d.is_empty() {
                                                String::new()
                                            } else {
                                                crate::api::fmt_pre(
                                                    "?instance_id=",
                                                    &(url_encode(&cid_d)),
                                                )
                                            };
                                            let ep = crate::api::sbuf!(
                                                "/api/v1/transfers/categories/",
                                                url_encode(&nm_d),
                                                q
                                            );
                                            let id_r = cid_d.clone();
                                            spawn_req_cb(
                                                app,
                                                "DELETE",
                                                ep,
                                                None,
                                                Some(busy),
                                                "Delete category failed",
                                                Box::new(move |_| {
                                                    app.toast("ok", "Category removed");
                                                    reload(id_r);
                                                }),
                                            );
                                        },
                                    ),
                                ],
                            ),
                        ),
                    ])
                })
                .collect();

            let tag_chips: Vec<AnyView> = tags
                .get()
                .into_iter()
                .filter_map(|t| t.as_str().map(ToString::to_string))
                .map(|tg| {
                    let tg_c = tg.clone();
                    let tg_d = tg.clone();
                    let cid_d = cur_id.clone();
                    d::btn_dyn(
                        move || {
                            if armed_del_tag.get().as_deref() == Some(tg_c.as_str()) {
                                "btn xs danger"
                            } else {
                                "chip"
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
                            if armed_del_tag.get_untracked().as_deref() != Some(tg_d.as_str()) {
                                armed_del_tag.set(Some(tg_d.clone()));
                                return;
                            }
                            armed_del_tag.set(None);
                            let q = if cid_d.is_empty() {
                                String::new()
                            } else {
                                crate::api::fmt_pre("?instance_id=", &(url_encode(&cid_d)))
                            };
                            let ep =
                                crate::api::sbuf!("/api/v1/transfers/tags/", url_encode(&tg_d), q);
                            let id_r = cid_d.clone();
                            spawn_req_cb(
                                app,
                                "DELETE",
                                ep,
                                None,
                                Some(busy),
                                "Delete tag failed",
                                Box::new(move |_| {
                                    app.toast("ok", "Tag deleted");
                                    reload(id_r);
                                }),
                            );
                        },
                    )
                })
                .collect();

            let cid_save = cur_id.clone();
            let cid_tags = cur_id;
            vec![
                instance_selector_bar(app, inst_id),
                d::el(
                    "subbox stack g-8",
                    vec![
                        d::strong_t("Categories".to_string()),
                        d::el(
                            "two-col",
                            vec![
                                d::field_input(
                                    "Category Name (use '/' for subcategory)",
                                    "e.g. tv/4k",
                                    cat_name,
                                ),
                                d::field_input("Save Path (optional)", "/downloads/tv", cat_save),
                                d::field_input(
                                    "Download / Temp Path (optional)",
                                    "/downloads/incomplete",
                                    cat_dl,
                                ),
                                d::num_field("Ratio Limit", "", "0.1", "Default", cat_ratio),
                                d::num_field(
                                    "Seeding Time Limit (mins)",
                                    "",
                                    "",
                                    "Default",
                                    cat_seed_m,
                                ),
                                d::num_field(
                                    "Inactive Seed Limit (mins)",
                                    "",
                                    "",
                                    "Default",
                                    cat_inact_m,
                                ),
                                d::field_select(
                                    "Share Limits Mode (qBit 5.3+)",
                                    cat_mode,
                                    SHARE_LIMITS_MODE_OPTS,
                                ),
                                d::field_select(
                                    "Share Limit Action",
                                    cat_act,
                                    SHARE_LIMIT_ACT_OPTS,
                                ),
                            ],
                        ),
                        d::el(
                            "flex g-6",
                            vec![
                                d::btn_busy_lbl(
                                    "btn sm primary",
                                    "Save Category",
                                    "Saving...",
                                    Box::new(move || busy.get()),
                                    Box::new(move || {
                                        let nm = cat_name.get_untracked().trim().to_string();
                                        if nm.is_empty() {
                                            app.toast("warn", "Enter a category name");
                                            return;
                                        }
                                        let sp = cat_save.get_untracked().trim().to_string();
                                        let dp = cat_dl.get_untracked().trim().to_string();
                                        let mut body = json!({ "name": nm, "save_path": sp });
                                        if !dp.is_empty() {
                                            body["download_path"] = json!(dp);
                                        }
                                        if let Ok(r) =
                                            cat_ratio.get_untracked().trim().parse::<f64>()
                                        {
                                            body["ratio_limit"] = json!(r);
                                        }
                                        if let Ok(sm) =
                                            cat_seed_m.get_untracked().trim().parse::<i64>()
                                        {
                                            body["seeding_time_limit"] = json!(sm);
                                        }
                                        if let Ok(im) =
                                            cat_inact_m.get_untracked().trim().parse::<i64>()
                                        {
                                            body["inactive_seeding_time_limit"] = json!(im);
                                        }
                                        let md = cat_mode.get_untracked();
                                        if !md.is_empty() {
                                            body["share_limits_mode"] = json!(md);
                                        }
                                        let ac = cat_act.get_untracked();
                                        if !ac.is_empty() {
                                            body["share_limit_action"] = json!(ac);
                                        }
                                        if !cid_save.is_empty() {
                                            body["instance_id"] = json!(cid_save);
                                        }
                                        let id_r = cid_save.clone();
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            "/api/v1/transfers/categories".to_string(),
                                            Some(body),
                                            Some(busy),
                                            "Save category failed",
                                            Box::new(move |_| {
                                                let _ = cat_name.try_set(String::new());
                                                let _ = cat_save.try_set(String::new());
                                                let _ = cat_dl.try_set(String::new());
                                                let _ = cat_ratio.try_set(String::new());
                                                let _ = cat_seed_m.try_set(String::new());
                                                let _ = cat_inact_m.try_set(String::new());
                                                let _ = cat_mode.try_set(String::new());
                                                let _ = cat_act.try_set(String::new());
                                                app.toast("ok", "Category saved");
                                                reload(id_r);
                                            }),
                                        );
                                    }),
                                ),
                                d::btn("btn sm ghost", "Clear Form", move || {
                                    cat_name.set(String::new());
                                    cat_save.set(String::new());
                                    cat_dl.set(String::new());
                                    cat_ratio.set(String::new());
                                    cat_seed_m.set(String::new());
                                    cat_inact_m.set(String::new());
                                    cat_mode.set(String::new());
                                    cat_act.set(String::new());
                                }),
                            ],
                        ),
                        if cat_rows.is_empty() {
                            d::div_t(
                                "field-hint",
                                "No categories configured on this instance.".to_string(),
                            )
                        } else {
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
                        },
                    ],
                ),
                d::el(
                    "subbox stack g-8",
                    vec![
                        d::strong_t("Tags".to_string()),
                        d::el(
                            "flex wrap g-6",
                            vec![
                                d::input_sig(
                                    "text",
                                    "f-1",
                                    "Comma-separated tags (e.g. cross-seed, permaseed)",
                                    new_tags,
                                ),
                                d::btn_busy_lbl(
                                    "btn sm primary",
                                    "Create Tags",
                                    "Creating...",
                                    Box::new(move || busy.get()),
                                    Box::new(move || {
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
                                        let id_r = cid_tags.clone();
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
                                                reload(id_r);
                                            }),
                                        );
                                    }),
                                ),
                            ],
                        ),
                        if tag_chips.is_empty() {
                            d::div_t("field-hint", "No tags on this instance yet.".to_string())
                        } else {
                            d::el("chip-bar", tag_chips)
                        },
                    ],
                ),
            ]
        }),
        Box::new(move || {
            vec![d::btn("btn sm", "Refresh", move || {
                reload(inst_id.get_untracked());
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
    let q_ann = ss
        .get("queued_tracker_announces")
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "—".to_string());
    let sess_paused = b_field(ss, &["session_paused", "session_state"]);
    d::el(
        "subbox stack g-8",
        vec![
            d::el(
                "row",
                vec![
                    d::strong_t("Session, All-Time & Cache Statistics".to_string()),
                    if sess_paused {
                        d::status_badge("warn", "Session Paused".to_string())
                    } else {
                        d::status_badge("ok", "Session Active".to_string())
                    },
                ],
            ),
            d::kv_grid(vec![
                ("All-Time DL", fmt_bytes(all_dl), "kv-val mono"),
                ("All-Time UL", fmt_bytes(all_ul), "kv-val mono"),
                (
                    "Global Ratio",
                    if gr.is_empty() { "—" } else { gr }.to_string(),
                    "kv-val mono",
                ),
                ("Session DL", fmt_bytes(sess_dl), "kv-val mono"),
                ("Session UL", fmt_bytes(sess_ul), "kv-val mono"),
                ("Session Wasted", fmt_bytes(wasted), "kv-val mono"),
                (
                    "Read Cache Hits",
                    if r_hits.is_empty() {
                        "—".to_string()
                    } else {
                        crate::api::fmt_suf(&r_hits, "%")
                    },
                    "kv-val mono",
                ),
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
        ],
    )
}

#[derive(Clone, Copy)]
struct OpsSignals {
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

#[inline(never)]
fn load_ops_data(app: AppState, id: &str, sigs: OpsSignals) {
    let enc = url_encode(id);
    let m_sig = sigs.managed;
    spawn_req_cb(
        app,
        "GET",
        crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/managed"),
        None,
        None,
        "",
        Box::new(move |v| {
            let _ = m_sig.try_set(v);
        }),
    );
    let db_sig = sigs.db_health;
    spawn_req_cb(
        app,
        "GET",
        crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/db/health"),
        None,
        None,
        "",
        Box::new(move |v| {
            let _ = db_sig.try_set(v);
        }),
    );
    let t_sig = sigs.tuner;
    spawn_req_cb(
        app,
        "GET",
        crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/tuner"),
        None,
        None,
        "",
        Box::new(move |v| {
            let _ = t_sig.try_set(v);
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
        let warn_msg = match act_key.as_str() {
            "stop" => "Confirm graceful Stop — sends a single SIGTERM only (never a 2nd SIGTERM; allow up to 5m–30m for resume DB flush).",
            "upgrade" => "Confirm pinned binary upgrade (blocked server-side unless BTN+PTP upgrade guard approves; saves .prev rollback).",
            "rollback" => "Confirm rollback to previous .prev qBittorrent binary.",
            "compact" => "Confirm offline torrents.db VACUUM (instance must be stopped & >=2x free disk space available).",
            "rotate_key" => "Confirm WebUI API key rotation — new secret will be stored strictly write-only in AES-256-GCM Vault.",
            "tuner_apply" => "Confirm applying adaptive tuner dial proposal to live qBittorrent preferences (rollback snapshot kept).",
            _ => "Confirm operation.",
        };
        let mut pkids = vec![
            d::strong_t(crate::api::fmt_pre("Phase-2 Confirmation · ", act_key)),
            d::div_t("fs-12", warn_msg.to_string()),
        ];
        if !preview.is_null() {
            if let Ok(pretty) = crate::json_lite::to_string_pretty(&preview) {
                pkids.push(d::pre_code(pretty));
            }
        }
        out.push(d::el(
            "banner warn stack g-6",
            vec![
                d::el("stack g-4", pkids),
                d::el(
                    "flex wrap g-6",
                    vec![
                        d::btn_busy_lbl(
                            "btn sm danger",
                            "Confirm & Execute",
                            "Running...",
                            Box::new(move || sigs.busy.get()),
                            Box::new(move || {
                                let enc = url_encode(&id_exec);
                                let id_re = id_exec.clone();
                                sigs.ops_armed.set(None);
                                sigs.ops_preview.set(Value::Null);
                                match act_exec.as_str() {
                                    "stop" | "upgrade" | "rollback" => {
                                        let tv = sigs.target_ver.get_untracked().trim().to_string();
                                        let lt = sigs.lt_series.get_untracked();
                                        let body = json!({
                                            "action": act_exec,
                                            "target_version": if tv.is_empty() { None::<String> } else { Some(tv) },
                                            "lt_series": if lt.is_empty() { None::<String> } else { Some(lt) },
                                            "dry_run": false,
                                        });
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/managed"),
                                            Some(body),
                                            Some(sigs.busy),
                                            "Managed action failed",
                                            Box::new(move |_| {
                                                app.toast("ok", "Managed action executed");
                                                fetch_qbit_instances(app);
                                                load_ops_data(app, &id_re, sigs);
                                            }),
                                        );
                                    }
                                    "compact" => {
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/db/compact"),
                                            Some(json!({ "dry_run": false })),
                                            Some(sigs.busy),
                                            "Offline VACUUM failed",
                                            Box::new(move |v| {
                                                let rec = i_field(&v, &["reclaimed_bytes"]).max(0) as u64;
                                                app.toast("ok", crate::api::fmt_pre("torrents.db compacted · reclaimed ", &fmt_bytes(rec)));
                                                load_ops_data(app, &id_re, sigs);
                                            }),
                                        );
                                    }
                                    "rotate_key" => {
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/rotate-api-key"),
                                            Some(json!({ "dry_run": false })),
                                            Some(sigs.busy),
                                            "API key rotation failed",
                                            Box::new(move |v| {
                                                let _ = sigs.rotate_rep.try_set(v);
                                                app.toast("ok", "API key rotated & saved to write-only Vault");
                                                fetch_qbit_instances(app);
                                            }),
                                        );
                                    }
                                    "tuner_apply" => {
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/tuner"),
                                            Some(json!({ "action": "apply", "dry_run": false })),
                                            Some(sigs.busy),
                                            "Tuner apply failed",
                                            Box::new(move |v| {
                                                let _ = sigs.tuner.try_set(v);
                                                app.toast("ok", "Tuner proposal applied (rollback snapshot saved)");
                                            }),
                                        );
                                    }
                                    _ => {}
                                }
                            }),
                        ),
                        d::btn("btn sm ghost", "Cancel", move || {
                            sigs.ops_armed.set(None);
                            sigs.ops_preview.set(Value::Null);
                        }),
                    ],
                ),
            ],
        ));
    }

    // 1. Managed Lifecycle, Upgrade Guard & Read-Only AutoRun Webhook Health
    let mv = sigs.managed.get();
    let mode_s = s_field(&mv, &["mode"]);
    let installed = b_field(&mv, &["installed", "binary_exists"]);
    let running = b_field(&mv, &["running"]);
    let sigterm_sent = b_field(&mv, &["sigterm_sent"]);
    let pid_s = mv
        .get("pid")
        .and_then(Value::as_u64)
        .map(|p| p.to_string())
        .unwrap_or_else(|| "—".to_string());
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
            let tv = sigs.target_ver.get_untracked().trim().to_string();
            let lt = sigs.lt_series.get_untracked();
            let body = json!({
                "action": action,
                "target_version": if tv.is_empty() { None::<String> } else { Some(tv) },
                "lt_series": if lt.is_empty() { None::<String> } else { Some(lt) },
                "dry_run": false,
            });
            let id_re = id_c.clone();
            spawn_req_cb(
                app,
                "POST",
                crate::api::fmt_wrap("/api/v1/qbit/instances/", &url_encode(&id_c), "/managed"),
                Some(body),
                Some(sigs.busy),
                "Managed action failed",
                Box::new(move |v| {
                    if action == "check_upgrade" {
                        let _ = sigs.ops_preview.try_set(v);
                    }
                    app.toast("ok", ok_msg);
                    load_ops_data(app, &id_re, sigs);
                }),
            );
        })
    };
    let arm_managed_dry = |action: &'static str| {
        let id_c = id.clone();
        Box::new(move || {
            let tv = sigs.target_ver.get_untracked().trim().to_string();
            let lt = sigs.lt_series.get_untracked();
            let body = json!({
                "action": action,
                "target_version": if tv.is_empty() { None::<String> } else { Some(tv) },
                "lt_series": if lt.is_empty() { None::<String> } else { Some(lt) },
                "dry_run": true,
            });
            spawn_req_cb(
                app,
                "POST",
                crate::api::fmt_wrap("/api/v1/qbit/instances/", &url_encode(&id_c), "/managed"),
                Some(body),
                Some(sigs.busy),
                "Dry-run preview failed",
                Box::new(move |v| {
                    let _ = sigs.ops_preview.try_set(v);
                    sigs.ops_armed.set(Some(action.to_string()));
                }),
            );
        })
    };

    let mut mg_kids = vec![
        d::el(
            "row",
            vec![
                d::strong_t("Managed Lifecycle, Upgrade Guard & AutoRun Webhook".to_string()),
                d::el(
                    "flex wrap g-4",
                    vec![
                        d::status_badge(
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
                        ),
                        d::badge_icon(
                            if hook_en { "ok" } else { "info" },
                            hook_lbl,
                            IconKind::Shield,
                        ),
                    ],
                ),
            ],
        ),
        d::div_t(
            "field-hint fs-12",
            "AutoRun completion webhook is read-only & provisioned via immutable HMAC helper (raw autorun_program is permanently blocked)."
                .to_string(),
        ),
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
            (
                "Last Hook Event",
                if hook_ev.is_empty() { "—" } else { hook_ev }.to_string(),
                "kv-val mono",
            ),
            (
                "Binary",
                if bin_p.is_empty() { "—" } else { bin_p }.to_string(),
                "kv-val mono sensitive-text fs-12",
            ),
            (
                "Profile Dir",
                if prof_p.is_empty() { "—" } else { prof_p }.to_string(),
                "kv-val mono sensitive-text fs-12",
            ),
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
                "banner info fs-12"
            } else {
                "banner warn fs-12"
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
    mg_kids.push(d::el(
        "two-col",
        vec![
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
        ],
    ));
    mg_kids.push(d::el(
        "flex wrap g-6",
        vec![
            d::btn_busy_lbl(
                "btn xs",
                "Init Config",
                "...",
                Box::new(move || sigs.busy.get()),
                fire_managed_immediate("init_config", "qBittorrent config provisioned"),
            ),
            d::btn_busy_lbl(
                "btn xs",
                "Install Pinned",
                "...",
                Box::new(move || sigs.busy.get()),
                fire_managed_immediate("install", "Pinned binary installed & SHA-256 verified"),
            ),
            d::btn_busy_lbl(
                "btn xs primary",
                "Start",
                "...",
                Box::new(move || sigs.busy.get()),
                fire_managed_immediate("start", "Managed qBittorrent started"),
            ),
            d::btn_busy_lbl(
                "btn xs warning",
                "Stop (2-Phase)",
                "...",
                Box::new(move || sigs.busy.get()),
                arm_managed_dry("stop"),
            ),
            d::btn_busy_lbl(
                "btn xs",
                "Check Upgrade",
                "...",
                Box::new(move || sigs.busy.get()),
                fire_managed_immediate("check_upgrade", "Upgrade guard checked"),
            ),
            d::btn_busy_lbl(
                "btn xs warning",
                "Upgrade (2-Phase)",
                "...",
                Box::new(move || sigs.busy.get()),
                arm_managed_dry("upgrade"),
            ),
            d::btn_busy_lbl(
                "btn xs danger",
                "Rollback (2-Phase)",
                "...",
                Box::new(move || sigs.busy.get()),
                arm_managed_dry("rollback"),
            ),
        ],
    ));
    out.push(d::el("subbox stack g-8", mg_kids));

    // 2. torrents.db Health, Hot Backup (0600) & 2-Phase Offline VACUUM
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
    let t_cnt = db
        .get("torrent_count")
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "—".to_string());
    let id_bk = id.clone();
    let id_cmp = id.clone();
    let mut db_kids = vec![
        d::el(
            "row",
            vec![
                d::strong_t("torrents.db Health & Maintenance (0600)".to_string()),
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
            ],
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
            (
                "Path",
                if db_path.is_empty() { "—" } else { db_path }.to_string(),
                "kv-val mono sensitive-text fs-12",
            ),
        ]),
        d::el(
            "flex wrap g-6",
            vec![
                d::btn_busy_lbl(
                    "btn xs primary",
                    "Hot Backup (0600)",
                    "Backing up...",
                    Box::new(move || sigs.busy.get()),
                    Box::new(move || {
                        let enc = url_encode(&id_bk);
                        spawn_req_cb(
                            app,
                            "POST",
                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/db/backup"),
                            Some(json!({})),
                            Some(sigs.busy),
                            "Hot backup failed",
                            Box::new(move |v| {
                                let _ = sigs.backup_rep.try_set(v);
                                app.toast("ok", "Online VACUUM INTO backup created (0600)");
                            }),
                        );
                    }),
                ),
                d::btn_busy_lbl(
                    "btn xs warning",
                    "Offline VACUUM (2-Phase)",
                    "Checking...",
                    Box::new(move || sigs.busy.get()),
                    Box::new(move || {
                        let enc = url_encode(&id_cmp);
                        spawn_req_cb(
                            app,
                            "POST",
                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/db/compact"),
                            Some(json!({ "dry_run": true })),
                            Some(sigs.busy),
                            "VACUUM dry-run failed",
                            Box::new(move |v| {
                                let _ = sigs.ops_preview.try_set(v);
                                sigs.ops_armed.set(Some("compact".to_string()));
                            }),
                        );
                    }),
                ),
            ],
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
    out.push(d::el("subbox stack g-8", db_kids));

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
            let enc = url_encode(&id_c);
            spawn_req_cb(
                app,
                "POST",
                crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/tuner"),
                Some(json!({ "action": action, "dry_run": dry_opt })),
                Some(sigs.busy),
                "Tuner control failed",
                Box::new(move |v| {
                    let _ = sigs.tuner.try_set(v);
                    app.toast("ok", ok_msg);
                }),
            );
        })
    };
    let id_ta = id.clone();
    out.push(d::el(
        "subbox stack g-8",
        vec![
            d::el(
                "row",
                vec![
                    d::strong_t("Adaptive Speed Tuner (Discounted-UCB)".to_string()),
                    d::el(
                        "flex g-4",
                        vec![
                            d::status_badge(
                                if t_en { "ok" } else { "info" },
                                if t_en { "Enabled" } else { "Disabled" }.to_string(),
                            ),
                            d::status_badge(
                                if t_dry { "accent" } else { "warn" },
                                if t_dry {
                                    "Dry-Run Advisory"
                                } else {
                                    "Live Apply"
                                }
                                .to_string(),
                            ),
                        ],
                    ),
                ],
            ),
            d::kv_grid(vec![
                (
                    "Trials (Kept / Rollback)",
                    crate::api::sbuf!(tot_tr, " (", kept_tr, " / ", rb_tr, ")"),
                    "kv-val mono",
                ),
                ("Active Trial", active_summary, "kv-val mono"),
                ("Last Evaluation", last_summary, "kv-val mono"),
            ]),
            d::el(
                "flex wrap g-6",
                vec![
                    d::btn_busy_lbl(
                        if t_en { "btn xs" } else { "btn xs primary" },
                        if t_en { "Disable" } else { "Enable" },
                        "...",
                        Box::new(move || sigs.busy.get()),
                        fire_tuner(
                            if t_en { "disable" } else { "enable" },
                            None,
                            "Tuner state updated",
                        ),
                    ),
                    d::btn_busy_lbl(
                        "btn xs",
                        if t_dry {
                            "Switch to Live Mode"
                        } else {
                            "Switch to Dry-Run"
                        },
                        "...",
                        Box::new(move || sigs.busy.get()),
                        fire_tuner("set_dry_run", Some(!t_dry), "Tuner dry-run mode updated"),
                    ),
                    d::btn_busy_lbl(
                        "btn xs",
                        "Step Proposal",
                        "...",
                        Box::new(move || sigs.busy.get()),
                        fire_tuner("step", Some(true), "Tuner stepped"),
                    ),
                    d::btn_busy_lbl(
                        "btn xs warning",
                        "Apply (2-Phase)",
                        "...",
                        Box::new(move || sigs.busy.get()),
                        Box::new(move || {
                            let enc = url_encode(&id_ta);
                            spawn_req_cb(
                                app,
                                "POST",
                                crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/tuner"),
                                Some(json!({ "action": "apply", "dry_run": true })),
                                Some(sigs.busy),
                                "Tuner preview failed",
                                Box::new(move |v| {
                                    let _ = sigs.ops_preview.try_set(v);
                                    sigs.ops_armed.set(Some("tuner_apply".to_string()));
                                }),
                            );
                        }),
                    ),
                    d::btn_busy_lbl(
                        "btn xs danger",
                        "Rollback",
                        "...",
                        Box::new(move || sigs.busy.get()),
                        fire_tuner("rollback", None, "Tuner rolled back"),
                    ),
                ],
            ),
        ],
    ));

    // 4. Write-Only WebUI API Key Rotation (2-phase)
    let id_rk = id;
    let rr = sigs.rotate_rep.get();
    let mut rk_kids = vec![
        d::el(
            "row",
            vec![
                d::el(
                    "stack g-2",
                    vec![
                        d::strong_t("Rotate WebUI API Key (Write-Only Vault)".to_string()),
                        d::span_t(
                            "field-hint fs-12",
                            "Rotates qBittorrent v5.2+/v5.3.1 Bearer key and persists directly into AES-256-GCM Vault. Plaintext is never displayed."
                                .to_string(),
                        ),
                    ],
                ),
                d::btn_busy_lbl(
                    "btn xs warning",
                    "Rotate API Key (2-Phase)",
                    "Validating...",
                    Box::new(move || sigs.busy.get()),
                    Box::new(move || {
                        let enc = url_encode(&id_rk);
                        spawn_req_cb(
                            app,
                            "POST",
                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/rotate-api-key"),
                            Some(json!({ "dry_run": true })),
                            Some(sigs.busy),
                            "Rotate preview failed",
                            Box::new(move |v| {
                                let _ = sigs.ops_preview.try_set(v);
                                sigs.ops_armed.set(Some("rotate_key".to_string()));
                            }),
                        );
                    }),
                ),
            ],
        ),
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

#[inline(never)]
pub fn render_qbit_fleet_drawer(app: AppState) -> AnyView {
    let inst_id = d::sig_str("");
    let tab = d::sig_str("vpn");
    let prefs = d::sig_null();
    let pref_filter = d::sig_str("");
    let draft = RwSignal::new(BTreeMap::<String, Value>::new());
    let dry_preview = d::sig_null();
    let ifaces = d::sig_vals();
    let bind_iface = d::sig_str("");
    let diag = d::sig_null();
    let path_rep = d::sig_null();
    let fs_path = d::sig_str("");
    let fs_res = d::sig_null();
    let log_kind = d::sig_str("main");
    let log_entries = d::sig_vals();
    let busy = d::sig_bool(false);
    let ops = OpsSignals {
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

    let load_tab_data = move |id: String, cur_tab: String, lk: String| {
        if id.is_empty() {
            return;
        }
        let enc = url_encode(&id);
        match cur_tab.as_str() {
            "prefs" => spawn_req_cb(
                app,
                "GET",
                crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/preferences"),
                None,
                None,
                "",
                Box::new(move |v| {
                    let _ = prefs.try_set(v);
                }),
            ),
            "ops" => load_ops_data(app, &id, ops),
            "logs" => spawn_req_cb(
                app,
                "GET",
                crate::api::sbuf!(
                    "/api/v1/qbit/instances/",
                    enc,
                    "/logs?kind=",
                    lk,
                    "&last_known_id=-1&limit=200"
                ),
                None,
                None,
                "",
                Box::new(move |v| {
                    let _ = log_entries.try_set(arr_field(&v, &["entries"]).to_vec());
                }),
            ),
            _ => {
                spawn_req_cb(
                    app,
                    "GET",
                    crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/network-interfaces"),
                    None,
                    None,
                    "",
                    Box::new(move |v| {
                        let _ = ifaces.try_set(arr_field(&v, &["interfaces"]).to_vec());
                    }),
                );
                spawn_req_cb(
                    app,
                    "GET",
                    crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/diagnose"),
                    None,
                    None,
                    "",
                    Box::new(move |v| {
                        let _ = diag.try_set(v);
                    }),
                );
            }
        }
    };

    Effect::new(move |_| {
        if !app.qbit_drawer_open.get() {
            return;
        }
        let id = if inst_id.get().is_empty() {
            let d_id = active_instance_id(app);
            if !d_id.is_empty() {
                inst_id.set(d_id.clone());
            }
            d_id
        } else {
            inst_id.get()
        };
        let t = tab.get();
        let lk = log_kind.get();
        draft.set(BTreeMap::new());
        dry_preview.set(Value::Null);
        if let Some(snap) = app.qbit_instances.with(|list| {
            list.iter()
                .find(|x| s_field(x, &["instance_id"]) == id)
                .cloned()
        }) {
            if let Some(v) = snap.get("vpn") {
                bind_iface.set(s_field(v, &["configured_interface"]).to_string());
            }
        }
        load_tab_data(id, t, lk);
    });

    let apply_pref_patch = move |dry_run: bool, patch_map: BTreeMap<String, Value>| {
        let id = inst_id.get_untracked();
        if id.is_empty() || patch_map.is_empty() {
            return;
        }
        if let Some(p) = patch_map.get("ip_filter_path").and_then(Value::as_str) {
            if p.contains("..") || p.contains('\0') {
                app.toast("danger", "ip_filter_path cannot contain '..' or NUL");
                return;
            }
        }
        let pv_cur = prefs.get_untracked();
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
        let obj: crate::json_lite::Map = patch_map.into_iter().collect();
        let enc = url_encode(&id);
        let enc_re = enc.clone();
        spawn_req_cb(
            app,
            "PATCH",
            crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/preferences"),
            Some(json!({ "patch": Value::Object(obj), "dry_run": dry_run })),
            Some(busy),
            "Preferences patch failed",
            Box::new(move |v| {
                if dry_run {
                    let _ = dry_preview.try_set(v);
                    app.toast("info", "Dry-run validated — confirm to apply");
                } else {
                    let _ = dry_preview.try_set(Value::Null);
                    let _ = draft.try_set(BTreeMap::new());
                    app.toast("ok", "qBittorrent preferences updated");
                    fetch_qbit_instances(app);
                    spawn_req_cb(
                        app,
                        "GET",
                        crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc_re), "/preferences"),
                        None,
                        None,
                        "",
                        Box::new(move |p| {
                            let _ = prefs.try_set(p);
                        }),
                    );
                }
            }),
        );
    };

    d::modal_wide(
        app.qbit_drawer_open,
        "qBittorrent Fleet, VPN, Preferences and Logs",
        Box::new(move || {
            let id = inst_id.get();
            let snap = app.qbit_instances.with(|list| {
                list.iter()
                    .find(|x| s_field(x, &["instance_id"]) == id)
                    .cloned()
            });
            let mut sub_bits = Vec::new();
            if let Some(ref s) = snap {
                let reach = b_field(s, &["reachable"]);
                let (ft, fl) =
                    qbit_freshness_visual(s.get("freshness").unwrap_or(&Value::Null), reach);
                sub_bits.push(d::status_badge(ft, fl));
                if let Some(caps) = s.get("capabilities") {
                    let av = s_field(caps, &["app_version"]);
                    let wv = s_field(caps, &["webapi_version"]);
                    if !av.is_empty() {
                        sub_bits.push(d::span_t(
                            "badge mono",
                            crate::api::sbuf!("qBit ", av, " (API ", wv, ")"),
                        ));
                    }
                    sub_bits.extend(render_whitelist_badges(caps));
                }
                if b_field(s, &["read_only"]) {
                    sub_bits.push(d::status_badge("warn", "Read-Only".to_string()));
                }
            }
            vec![d::el(
                "stack g-4",
                vec![
                    d::h3_t(
                        "",
                        crate::api::fmt_pre(
                            "qBittorrent Fleet Console",
                            &(if id.is_empty() {
                                String::new()
                            } else {
                                crate::api::fmt_pre(" · ", &(id))
                            }),
                        ),
                    ),
                    d::el("flex wrap g-6", sub_bits),
                ],
            )]
        }),
        Box::new(move || {
            let id = inst_id.get();
            let cur_tab = tab.get();
            let snap = app.qbit_instances.with(|list| {
                list.iter()
                    .find(|x| s_field(x, &["instance_id"]) == id)
                    .cloned()
                    .unwrap_or(Value::Null)
            });

            let mut out = vec![
                instance_selector_bar(app, inst_id),
                d::segmented(
                    vec![
                        ("vpn", "VPN & Stats"),
                        ("prefs", "Safe Prefs"),
                        ("ops", "Caretaker / Ops"),
                        ("logs", "Logs"),
                    ],
                    tab,
                ),
            ];

            if id.is_empty() {
                out.push(d::empty_state(
                    "No qBittorrent instance configured",
                    "Add a qBittorrent instance in Settings → Setup & Modules.",
                ));
                return out;
            }

            match cur_tab.as_str() {
                "prefs" => {
                    let pv = prefs.get();
                    out.push(d::div_t(
                        "banner info fs-12",
                        "Server-enforced safe allowlist active: web_ui_password, web_ui_username, autorun_program, and SSL/auth keys are permanently blocked. All changes require 2-phase Dry-Run preview.".to_string(),
                    ));
                    // Dry-run / staged preview banner
                    let dr = dry_preview.get();
                    let pending_cnt = draft.with(BTreeMap::len);
                    if !dr.is_null() {
                        let cur_obj = dr
                            .get("current")
                            .and_then(Value::as_object)
                            .or_else(|| pv.as_object());
                        let fmt_val = |v: Option<&Value>| -> String {
                            match v {
                                None | Some(Value::Null) => "—".to_string(),
                                Some(Value::String(s)) if s.is_empty() => "(empty)".to_string(),
                                Some(Value::String(s)) => s.clone(),
                                Some(other) => other.to_string(),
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
                                        let old_v =
                                            cur_obj.and_then(|c| c.get(k).or_else(|| c.get(alt_k)));
                                        d::div_t(
                                            "mono fs-12 brk-word sensitive-text",
                                            crate::api::sbuf!(
                                                k,
                                                ": ",
                                                fmt_val(old_v),
                                                " → ",
                                                fmt_val(Some(new_v))
                                            ),
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut preview_kids = vec![d::strong_t(crate::api::fmt_wrap(
                            "Phase-2 Dry-Run Validated (",
                            &(diff_lines.len().max(pending_cnt)),
                            " change(s))",
                        ))];
                        if diff_lines.is_empty() {
                            preview_kids.push(d::div_t(
                                "field-hint brk-word",
                                "Staged patch validated by server allowlist — confirm to apply."
                                    .to_string(),
                            ));
                        } else {
                            preview_kids.extend(diff_lines);
                        }
                        out.push(d::el(
                            "banner warn",
                            vec![
                                d::el("stack g-4 f-1 mw-0", preview_kids),
                                d::el(
                                    "flex wrap g-6 shrink-0",
                                    vec![
                                        d::btn_busy_lbl(
                                            "btn sm primary",
                                            "Confirm & Apply",
                                            "Applying...",
                                            Box::new(move || busy.get()),
                                            Box::new(move || {
                                                apply_pref_patch(false, draft.get_untracked());
                                            }),
                                        ),
                                        d::btn("btn sm ghost", "Cancel", move || {
                                            dry_preview.set(Value::Null);
                                        }),
                                    ],
                                ),
                            ],
                        ));
                    } else if pending_cnt > 0 {
                        out.push(d::el(
                            "banner info",
                            vec![
                                d::span_t(
                                    "f-1 mw-0",
                                    crate::api::fmt_suf(
                                        &(pending_cnt),
                                        " staged preference change(s).",
                                    ),
                                ),
                                d::el(
                                    "flex wrap g-6 shrink-0",
                                    vec![
                                        d::btn("btn sm ghost", "Discard", move || {
                                            draft.set(BTreeMap::new());
                                        }),
                                        d::btn_busy_lbl(
                                            "btn sm primary",
                                            "Dry-Run Preview",
                                            "Validating...",
                                            Box::new(move || busy.get()),
                                            Box::new(move || {
                                                apply_pref_patch(true, draft.get_untracked());
                                            }),
                                        ),
                                    ],
                                ),
                            ],
                        ));
                    }

                    if pv.is_null() {
                        out.push(d::div_t(
                            "field-hint",
                            "Loading qBittorrent preferences...".to_string(),
                        ));
                    } else {
                        out.push(d::input_aria(
                            "search",
                            "input-sm",
                            "Filter preferences by name or key (e.g. scheduler, send_buffer, ip_filter, disk)...",
                            "Filter preferences",
                            pref_filter,
                            None,
                        ));
                        let q = pref_filter.get().trim().to_ascii_lowercase();
                        let rows: Vec<AnyView> = PREF_SPEC
                            .iter()
                            .filter(|&&(key, label, _)| {
                                q.is_empty()
                                    || key.to_ascii_lowercase().contains(&q)
                                    || label.to_ascii_lowercase().contains(&q)
                            })
                            .map(|&(key, label, kind)| {
                                let lookup_key = if key == "banned_IPs" {
                                    "banned_ips"
                                } else {
                                    key
                                };
                                let cur_val = pv
                                    .get(key)
                                    .or_else(|| pv.get(lookup_key))
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                let ctrl = match kind {
                                    PrefKind::Bool => {
                                        let base = cur_val.as_bool().unwrap_or(false);
                                        d::check_ex(
                                            "",
                                            Box::new(move || {
                                                draft
                                                    .get()
                                                    .get(key)
                                                    .and_then(Value::as_bool)
                                                    .unwrap_or(base)
                                            }),
                                            Box::new(|| false),
                                            Box::new(move |checked| {
                                                draft.update(|m| {
                                                    if checked == base {
                                                        m.remove(key);
                                                    } else {
                                                        m.insert(key.to_string(), json!(checked));
                                                    }
                                                });
                                            }),
                                        )
                                    }
                                    PrefKind::Layout
                                    | PrefKind::ShareMode
                                    | PrefKind::ResumeStorage => {
                                        let (def_val, opts_list): (&str, &'static [&'static str]) =
                                            match kind {
                                                PrefKind::Layout => (
                                                    "Original",
                                                    &["Original", "Subfolder", "NoSubfolder"],
                                                ),
                                                PrefKind::ShareMode => (
                                                    "Default",
                                                    &["Default", "MatchAny", "MatchAll"],
                                                ),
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
                                        d::input_ex(d::InputCfg {
                                            id: "",
                                            cls: if matches!(kind, PrefKind::Str) {
                                                "input-sm sensitive-text"
                                            } else {
                                                "input-sm mono"
                                            },
                                            min: "",
                                            step: if matches!(kind, PrefKind::Float) {
                                                "0.1"
                                            } else {
                                                ""
                                            },
                                            ty: Box::new(move || {
                                                if matches!(kind, PrefKind::Str) {
                                                    "text"
                                                } else {
                                                    "number"
                                                }
                                            }),
                                            placeholder: Box::new(String::new),
                                            value: Box::new(move || {
                                                draft
                                                    .get()
                                                    .get(key)
                                                    .map(|v| match v {
                                                        Value::String(s) => s.clone(),
                                                        other => other.to_string(),
                                                    })
                                                    .unwrap_or_else(|| b1.clone())
                                            }),
                                            on_input: Box::new(move |raw| {
                                                let t = raw.trim().to_string();
                                                draft.update(|m| {
                                                    if t == b2 {
                                                        m.remove(key);
                                                        return;
                                                    }
                                                    match kind {
                                                        PrefKind::Int => {
                                                            if let Ok(n) = t.parse::<i64>() {
                                                                m.insert(key.to_string(), json!(n));
                                                            }
                                                        }
                                                        PrefKind::Float => {
                                                            if let Ok(f) = t.parse::<f64>() {
                                                                m.insert(key.to_string(), json!(f));
                                                            }
                                                        }
                                                        _ => {
                                                            m.insert(key.to_string(), json!(raw));
                                                        }
                                                    }
                                                });
                                            }),
                                            on_enter: None,
                                        })
                                    }
                                };
                                d::tr_cells(vec![
                                    d::td_t("fw-600", label.to_string()),
                                    d::td_t("mono field-hint fs-12", key.to_string()),
                                    d::td_v("", ctrl),
                                ])
                            })
                            .collect();
                        out.push(d::table_wrap(
                            &["Preference", "Key", "Value"],
                            "scroll-md",
                            rows,
                        ));
                    }
                }
                "ops" => {
                    out.extend(render_qbit_ops_tab(app, id, ops));
                }
                "logs" => {
                    let entries = log_entries.get();
                    out.push(d::el(
                        "row",
                        vec![
                            d::segmented(
                                vec![("main", "Main Log"), ("peers", "Peer Log")],
                                log_kind,
                            ),
                            d::span_t(
                                "badge mono",
                                crate::api::fmt_suf(&(entries.len()), " entries"),
                            ),
                        ],
                    ));
                    if entries.is_empty() {
                        out.push(d::div_t(
                            "field-hint",
                            "No log entries returned.".to_string(),
                        ));
                    } else if log_kind.get() == "peers" {
                        let rows: Vec<AnyView> = entries
                            .into_iter()
                            .rev()
                            .take(200)
                            .map(|e| {
                                let eid = i_field(&e, &["id"]);
                                let ip = s_field(&e, &["ip"]).to_string();
                                let blk = b_field(&e, &["blocked"]);
                                let reason = s_field(&e, &["reason"]).to_string();
                                d::tr_cells(vec![
                                    d::td_t("mono", eid.to_string()),
                                    d::td_t("mono sensitive-text", ip),
                                    d::td_v(
                                        "",
                                        d::status_badge(
                                            if blk { "danger" } else { "info" },
                                            if blk { "Blocked" } else { "Peer" }.to_string(),
                                        ),
                                    ),
                                    d::td_t("sensitive-text", reason),
                                ])
                            })
                            .collect();
                        out.push(d::table_wrap(
                            &["ID", "Peer", "Status", "Reason"],
                            "scroll-md",
                            rows,
                        ));
                    } else {
                        let rows: Vec<AnyView> = entries
                            .into_iter()
                            .rev()
                            .take(200)
                            .map(|e| {
                                let eid = i_field(&e, &["id"]);
                                let kind = s_field(&e, &["kind"]).to_string();
                                let msg = s_field(&e, &["message"]).to_string();
                                let tone = match kind.to_ascii_lowercase().as_str() {
                                    "critical" => "danger",
                                    "warning" => "warn",
                                    "info" => "accent",
                                    _ => "info",
                                };
                                d::tr_cells(vec![
                                    d::td_t("mono", eid.to_string()),
                                    d::td_v("", d::status_badge(tone, kind)),
                                    d::td_t("sensitive-text fs-12", msg),
                                ])
                            })
                            .collect();
                        out.push(d::table_wrap(
                            &["ID", "Level", "Message (Redacted)"],
                            "scroll-md",
                            rows,
                        ));
                    }
                }
                _ => {
                    // VPN & Diagnostics tab
                    let vpn = snap.get("vpn").cloned().unwrap_or(Value::Null);
                    let ss = snap.get("server_state").cloned().unwrap_or(Value::Null);
                    let (v_tone, v_lbl) = qbit_vpn_visual(&vpn);
                    let ext_ip = s_field(&vpn, &["external_ipv4"]).trim().to_string();
                    let port = i_field(&vpn, &["listen_port"]);
                    let free_b = i_field(&ss, &["free_space_on_disk"]).max(0) as u64;
                    let io_q = i_field(&ss, &["queued_io_jobs"]).max(0);
                    let r_ov_raw = s_field(&ss, &["read_cache_overload"]).trim();
                    let w_ov_raw = s_field(&ss, &["write_cache_overload"]).trim();
                    let r_ov = if r_ov_raw.is_empty() {
                        "—".to_string()
                    } else {
                        crate::api::fmt_suf(&r_ov_raw, "%")
                    };
                    let w_ov = if w_ov_raw.is_empty() {
                        "—".to_string()
                    } else {
                        crate::api::fmt_suf(&w_ov_raw, "%")
                    };
                    let warnings = arr_field(&vpn, &["warnings"]);

                    let mut iface_opts =
                        vec![(String::new(), "Any Interface (Unbound)".to_string())];
                    for net in ifaces.get() {
                        let nid = s_field(&net, &["id"]).to_string();
                        let nm = s_field(&net, &["name"]).to_string();
                        if !nid.is_empty() {
                            let lbl = if nm.is_empty() || nm == nid {
                                nid.clone()
                            } else {
                                crate::api::sbuf!(nm, " (", nid, ")")
                            };
                            iface_opts.push((nid, lbl));
                        }
                    }

                    let mut vpn_kids = vec![
                        d::el(
                            "row",
                            vec![
                                d::strong_t("VPN Kill-Switch & Connectability".to_string()),
                                d::badge_icon(v_tone, v_lbl, IconKind::Shield),
                            ],
                        ),
                        d::kv_grid(vec![
                            (
                                "External IPv4",
                                if ext_ip.is_empty() {
                                    "—".to_string()
                                } else {
                                    ext_ip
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
                            ("Free Disk", fmt_bytes(free_b), "kv-val mono"),
                            (
                                "I/O Queue / Cache",
                                crate::api::sbuf!(io_q, " jobs · R:", r_ov, " W:", w_ov),
                                "kv-val mono",
                            ),
                        ]),
                    ];
                    for w in warnings {
                        if let Some(ws) = w.as_str() {
                            vpn_kids.push(d::div_t("banner warn fs-12", ws.to_string()));
                        }
                    }
                    vpn_kids.push(d::el(
                        "flex wrap g-6 ai-c",
                        vec![
                            d::span_t("field-label", "Bind Interface:".to_string()),
                            d::select_sig("input-sm", iface_opts, bind_iface),
                            d::btn_busy_lbl(
                                "btn sm primary",
                                "Preview VPN Bind",
                                "Validating...",
                                Box::new(move || busy.get()),
                                Box::new(move || {
                                    let chosen = bind_iface.get_untracked();
                                    let mut map = BTreeMap::new();
                                    map.insert(
                                        "current_network_interface".to_string(),
                                        json!(chosen),
                                    );
                                    draft.set(map.clone());
                                    apply_pref_patch(true, map);
                                    tab.set("prefs".to_string());
                                }),
                            ),
                        ],
                    ));
                    out.push(d::el("subbox stack g-8", vpn_kids));
                    out.push(render_qbit_stats_panel(&ss));
                    let id_fs = id.clone();
                    let fs_val = fs_res.get();
                    out.push(d::el(
                        "subbox flex wrap g-6 ai-c",
                        vec![
                            d::span_t("field-label", "Free Space Probe:".to_string()),
                            d::input_sig(
                                "text",
                                "input-sm sensitive-text f-1",
                                "Path (e.g. /data/downloads)",
                                fs_path,
                            ),
                            d::btn_busy_lbl(
                                "btn xs",
                                "Check Path",
                                "...",
                                Box::new(move || busy.get()),
                                Box::new(move || {
                                    let p = fs_path.get_untracked().trim().to_string();
                                    if p.is_empty() || p.contains("..") {
                                        app.toast("warn", "Enter a valid path without '..'");
                                        return;
                                    }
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
                                            let _ = fs_res.try_set(v);
                                        }),
                                    );
                                }),
                            ),
                            if fs_val.is_null() {
                                d::empty()
                            } else {
                                let fb =
                                    i_field(&fs_val, &["free_bytes", "free_space"]).max(0) as u64;
                                d::status_badge("ok", crate::api::fmt_pre("Free: ", &fmt_bytes(fb)))
                            },
                        ],
                    ));
                    out.push(render_instance_diag(&diag.get()));

                    let id_vp = id.clone();
                    out.push(d::el(
                        "flex wrap g-6",
                        vec![d::btn_busy_lbl(
                            "btn sm",
                            "Verify Paths & Hardlinks (EXDEV)",
                            "Verifying...",
                            Box::new(move || busy.get()),
                            Box::new(move || {
                                let enc = url_encode(&id_vp);
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    crate::api::fmt_wrap(
                                        "/api/v1/qbit/instances/",
                                        &(enc),
                                        "/verify-paths",
                                    ),
                                    Some(json!({})),
                                    Some(busy),
                                    "Path verification failed",
                                    Box::new(move |v| {
                                        let _ = path_rep.try_set(v);
                                    }),
                                );
                            }),
                        )],
                    ));
                    out.push(render_path_verify_report(&path_rep.get()));
                }
            }
            out
        }),
        Box::new(move || {
            vec![d::btn("btn sm", "Refresh", move || {
                fetch_qbit_instances(app);
                load_tab_data(
                    inst_id.get_untracked(),
                    tab.get_untracked(),
                    log_kind.get_untracked(),
                );
            })]
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::is_valid_qbit_api_key_fmt;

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
}
