use crate::api::{
    api_get, api_post, arr_field, b_field, fmt_bytes, i_field, s_field, short_iso_time, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::{
    EmptyState, KpiCard, RawJsonDetails, SensitiveText, StatusBadge,
};
use crate::state::{AppState, DangerConfirmReq};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoSubTab {
    Irc,
    Worker,
    Maintenance,
    Retention,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MaintKind {
    Hygiene,
    Subtitles,
    Transcode,
    Integrity,
}

#[derive(Clone)]
struct MaintOutput {
    kind: MaintKind,
    label: String,
    is_dry_run: bool,
    data: Value,
}

#[derive(Clone, Copy)]
struct JobCounts {
    total: usize,
    running: usize,
    queued: usize,
    retry_wait: usize,
    failed: usize,
    done: usize,
}

impl JobCounts {
    fn from_jobs(list: &[Value]) -> Self {
        let mut counts = Self {
            total: list.len(),
            running: 0,
            queued: 0,
            retry_wait: 0,
            failed: 0,
            done: 0,
        };
        for job in list {
            let st = s_field(job, &["status"]);
            match job_filter_bucket(st) {
                "running" => counts.running += 1,
                "queued" => counts.queued += 1,
                "retry_wait" => counts.retry_wait += 1,
                "failed" => counts.failed += 1,
                "done" => counts.done += 1,
                _ => counts.queued += 1,
            }
        }
        counts
    }

    fn waiting_or_failed(self) -> usize {
        self.retry_wait + self.failed
    }
}

fn humanize_job_kind(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "subtitle_fetch" => "Subtitle Fetch".to_string(),
        "subtitle_sync" => "Subtitle Sync".to_string(),
        "subtitle_upgrade_sweep" => "Subtitle Upgrade Sweep".to_string(),
        "kometa_collection_sync" => "Collection Sync".to_string(),
        "kometa_overlay_render" | "overlay_render" => "Overlay Render".to_string(),
        "feed_artwork_fetch" => "Feed Artwork Fetch".to_string(),
        "feed_mediainfo_probe" => "Feed MediaInfo Probe".to_string(),
        "feed_nfo_write" => "Feed NFO Write".to_string(),
        "rss_enclosure_download" => "RSS Enclosure Download".to_string(),
        "transcode" | "media_transcode" => "Transcode".to_string(),
        "integrity_check" | "media_audit" => "Integrity Scan".to_string(),
        "" => "Background Job".to_string(),
        other => other
            .split('_')
            .filter(|part| !part.is_empty())
            .map(|part| {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn job_filter_bucket(raw_status: &str) -> &'static str {
    match raw_status.trim().to_ascii_lowercase().as_str() {
        "running" => "running",
        "queued" | "planned" => "queued",
        "retry_wait" => "retry_wait",
        "dead_letter" | "failed" | "error" | "blocked" => "failed",
        "succeeded" | "done" | "completed" | "cancelled" | "canceled" => "done",
        _ => "queued",
    }
}

fn job_status_meta(raw_status: &str) -> (&'static str, String) {
    match raw_status.trim().to_ascii_lowercase().as_str() {
        "running" => ("accent", "Running".to_string()),
        "queued" => ("info", "Queued".to_string()),
        "planned" => ("info", "Planned".to_string()),
        "retry_wait" => ("warn", "Retry Wait".to_string()),
        "dead_letter" => ("danger", "Dead Letter".to_string()),
        "failed" | "error" => ("danger", "Failed".to_string()),
        "blocked" => ("danger", "Blocked".to_string()),
        "succeeded" | "done" | "completed" => ("ok", "Succeeded".to_string()),
        "cancelled" | "canceled" => ("info", "Cancelled".to_string()),
        "" => ("info", "Unknown".to_string()),
        other => ("info", other.replace('_', " ")),
    }
}

fn extract_job_target(job: &Value) -> String {
    let detail = job.get("detail_json");
    let mut parts: Vec<String> = Vec::new();

    if let Some(d) = detail {
        let primary = s_field(
            d,
            &[
                "title",
                "name",
                "file_name",
                "source_path",
                "file_path",
                "path",
                "artwork_url",
                "thumbnail_url",
                "fanart_url",
            ],
        );
        if !primary.is_empty() {
            parts.push(primary.to_string());
        }

        let ep_code = s_field(d, &["episode_code"]);
        if !ep_code.is_empty() {
            parts.push(ep_code.to_string());
        } else {
            let season = i_field(d, &["season"]);
            let episode = i_field(d, &["episode"]);
            if season > 0 || episode > 0 {
                parts.push(format!("S{season:02}E{episode:02}"));
            }
        }

        let lang = s_field(d, &["language", "lang"]);
        if !lang.is_empty() {
            parts.push(format!("lang: {lang}"));
        } else {
            let langs: Vec<&str> = arr_field(d, &["missing_languages", "languages"])
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .collect();
            if !langs.is_empty() {
                parts.push(format!("langs: {}", langs.join(", ")));
            }
        }

        let target_codec = s_field(d, &["target_codec"]);
        if !target_codec.is_empty() {
            parts.push(format!("codec: {target_codec}"));
        }

        if parts.is_empty() {
            let fallback_detail = s_field(
                d,
                &["item_id", "catalog_item_id", "track_id", "detail", "reason"],
            );
            if !fallback_detail.is_empty() {
                parts.push(fallback_detail.to_string());
            }
        }
    }

    if parts.is_empty() {
        let cat_id = s_field(job, &["catalog_item_id"]);
        let mf_id = s_field(job, &["media_file_id"]);
        if !cat_id.is_empty() {
            parts.push(format!("Item: {cat_id}"));
        }
        if !mf_id.is_empty() {
            parts.push(format!("File: {mf_id}"));
        }
    }

    parts.join(" · ")
}

fn format_tracker_label(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "btn" | "broadcasthenet" => "BTN".to_string(),
        "ptp" | "passthepopcorn" => "PTP".to_string(),
        "hdb" | "hdbits" => "HDB".to_string(),
        "ggn" | "gazellegames" => "GGn".to_string(),
        "red" | "redacted" => "RED".to_string(),
        "ops" | "orpheus" => "OPS".to_string(),
        "tl" | "torrentleech" => "TL".to_string(),
        "ipt" | "iptorrents" => "IPT".to_string(),
        "hdt" | "hd-torrents" => "HDT".to_string(),
        "" => "IRC".to_string(),
        _ if trimmed.len() <= 4 => trimmed.to_ascii_uppercase(),
        _ => trimmed.to_string(),
    }
}

fn format_channel_chip_label(key: &str, count: usize) -> String {
    if let Some((net, chan)) = key.split_once(':') {
        let net_disp = format_tracker_label(net);
        let chan_disp = if chan.trim_start_matches('#').len() <= 4 {
            chan.to_ascii_uppercase()
        } else {
            chan.to_string()
        };
        format!("{net_disp}:{chan_disp} ({count})")
    } else {
        format!("{key} ({count})")
    }
}

fn format_transcript_lines(lines: &[Value]) -> String {
    if lines.is_empty() {
        return "No lines captured for this channel yet.".to_string();
    }
    lines
        .iter()
        .map(|line| {
            let ts = short_iso_time(s_field(line, &["at"]));
            let sender = s_field(line, &["sender"]);
            let text = s_field(line, &["text"]);
            let kind = s_field(line, &["kind"]);
            let is_self = b_field(line, &["is_self"]);
            let tag = if kind == "kill_switch" {
                " [KILL-SWITCH]"
            } else if is_self {
                " [SELF]"
            } else {
                ""
            };
            if ts.is_empty() {
                format!("<{sender}>{tag} {text}")
            } else {
                format!("[{ts}] <{sender}>{tag} {text}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn merge_announces(db_rows: &[Value], live_rows: &[Value]) -> Vec<Value> {
    let mut merged = Vec::with_capacity(db_rows.len() + live_rows.len());
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for row in db_rows {
        let tracker = s_field(row, &["tracker_key", "tracker"]).to_ascii_lowercase();
        let title = s_field(row, &["title"]).to_string();
        seen.insert((tracker, title));
        merged.push(row.clone());
    }
    for row in live_rows {
        let tracker = s_field(row, &["tracker", "tracker_key"]).to_ascii_lowercase();
        let title = s_field(row, &["title"]).to_string();
        if seen.insert((tracker, title)) {
            merged.push(row.clone());
        }
    }
    merged
}

fn announce_decision_badge(decision: &str) -> (&'static str, String) {
    match decision.trim().to_ascii_lowercase().as_str() {
        "matched" | "snatched" | "accepted" | "grabbed" => ("ok", "Matched".to_string()),
        "rejected" | "filtered" | "skipped" => ("warn", "Rejected".to_string()),
        "listen_only" | "observed" => ("info", "Observed".to_string()),
        "error" | "failed" => ("danger", "Error".to_string()),
        "" => ("info", "Observed".to_string()),
        other => ("info", other.replace('_', " ")),
    }
}

fn retention_status_badge(status: &str) -> (&'static str, String) {
    match status.trim().to_ascii_lowercase().as_str() {
        "queued" => ("warn", "Due / Queued".to_string()),
        "blocked" => ("info", "Safety Protected".to_string()),
        "pruned" => ("ok", "Pruned".to_string()),
        "cancelled" | "canceled" => ("info", "Exempt / Cancelled".to_string()),
        "" => ("info", "Unknown".to_string()),
        other => ("info", other.replace('_', " ")),
    }
}

fn bundle_target_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tv" => "TV Series".to_string(),
        "movie" => "Movies".to_string(),
        "music" => "Music".to_string(),
        "audiobook" => "Audiobooks".to_string(),
        "comic" => "Comics".to_string(),
        "manga" => "Manga".to_string(),
        "book" => "Books".to_string(),
        "adult" => "Adult".to_string(),
        "" => "General".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn open_transcode_confirm(app: AppState, mut job_payload: Value) {
    let src = s_field(&job_payload, &["source_path"]).to_string();
    let codec = s_field(&job_payload, &["target_codec"]).to_string();
    let jid = s_field(&job_payload, &["job_id", "id"]).to_string();
    if let Some(obj) = job_payload.as_object_mut() {
        obj.insert("dry_run".to_string(), json!(false));
    }
    let target_desc = if !src.is_empty() {
        format!(
            "{src} -> {}",
            if codec.is_empty() {
                "target codec"
            } else {
                &codec
            }
        )
    } else {
        format!("job {jid}")
    };
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: "Execute Transcode Job (Live)".to_string(),
        subtitle: target_desc,
        blast_summary:
            "Runs live ffmpeg transcode with hardlink/HnR safety (copy-on-write when nlink > 1 or HnR locked)."
                .to_string(),
        confirm_label: "Execute Transcode".to_string(),
        ack_label: None,
        endpoint: "/api/v1/transcode/execute".to_string(),
        method: "POST".to_string(),
        payload: job_payload,
        on_done_msg: "Live transcode executed".to_string(),
    }));
}

fn open_hygiene_confirm(app: AppState) {
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: "Execute Queue Hygiene (Live)".to_string(),
        subtitle: "Processes stalled, malware-flagged, or failed transfers".to_string(),
        blast_summary:
            "Enforces HnR obligations, protected tags, and shared hardlink safety before removing or quarantining transfers."
                .to_string(),
        confirm_label: "Execute Hygiene".to_string(),
        ack_label: None,
        endpoint: "/api/v1/hygiene/execute".to_string(),
        method: "POST".to_string(),
        payload: json!({ "dry_run": false }),
        on_done_msg: "Live queue hygiene executed".to_string(),
    }));
}

fn open_retention_confirm(app: AppState, total_q: usize, due_q: usize) {
    let subtitle = if due_q > 0 {
        format!("Applies retention removals to {due_q} due item(s) ({total_q} total queued)")
    } else {
        format!("Evaluates {total_q} queued retention item(s) for due removal")
    };
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: "Execute Retention Queue (Live)".to_string(),
        subtitle,
        blast_summary:
            "Enforces HnR locks, hardlink (nlink > 1) safety, and recent watch telemetry TOCTOU checks before unlinking expired items."
                .to_string(),
        confirm_label: "Execute Retention".to_string(),
        ack_label: None,
        endpoint: "/api/v1/retention/queue/execute".to_string(),
        method: "POST".to_string(),
        payload: json!({ "dry_run": false }),
        on_done_msg: "Retention queue executed".to_string(),
    }));
}

fn summarize_maint_detail(kind: MaintKind, v: &Value) -> (String, &'static str) {
    if b_field(v, &["deferred"]) {
        let reason = s_field(v, &["reason"]);
        return (
            if reason.is_empty() {
                "Deferred during active playback".to_string()
            } else {
                format!("Deferred: {reason}")
            },
            "warn",
        );
    }
    match kind {
        MaintKind::Hygiene => {
            let eval = i_field(v, &["evaluated"]);
            let flagged = i_field(v, &["flagged"]);
            let removed = i_field(v, &["removed_count"]);
            let tone = if flagged > 0 || removed > 0 {
                "warn"
            } else {
                "ok"
            };
            (
                format!("Evaluated {eval} · {flagged} flagged · {removed} removed"),
                tone,
            )
        }
        MaintKind::Subtitles => {
            let scanned = i_field(v, &["scanned_files"]);
            let missing = i_field(v, &["missing_count"]);
            let queued = i_field(v, &["queued_count"]);
            let tone = if missing > 0 { "warn" } else { "ok" };
            (
                format!("Scanned {scanned} files · {missing} missing · {queued} queued"),
                tone,
            )
        }
        MaintKind::Transcode => {
            let total = i_field(v, &["total_files"]);
            let jobs_len = arr_field(v, &["jobs"]).len();
            let codec = s_field(v, &["target_codec"]);
            let codec_s = if codec.is_empty() { "target" } else { codec };
            (
                format!("{jobs_len} planned of {total} files ({codec_s})"),
                if jobs_len > 0 { "accent" } else { "ok" },
            )
        }
        MaintKind::Integrity => {
            let scanned = i_field(v, &["scanned"]);
            let healthy = i_field(v, &["healthy"]);
            let corrupt = i_field(v, &["corrupt"]);
            let tone = if corrupt > 0 { "danger" } else { "ok" };
            (
                format!("Scanned {scanned} · {healthy} healthy · {corrupt} corrupt"),
                tone,
            )
        }
    }
}

#[component]
pub fn AutomationWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();

    let active_tab = RwSignal::new(AutoSubTab::Irc);

    // Core hydrated telemetry state
    let racer_st = RwSignal::new(Value::Null);
    let racer_announces = RwSignal::new(Vec::<Value>::new());
    let racer_networks = RwSignal::new(Vec::<Value>::new());
    let racer_filters = RwSignal::new(Vec::<Value>::new());
    let jobs = RwSignal::new(Vec::<Value>::new());
    let retention_q = RwSignal::new(Vec::<Value>::new());
    let retention_rules = RwSignal::new(Vec::<Value>::new());
    let bundles = RwSignal::new(Vec::<Value>::new());
    let notifs = RwSignal::new(Vec::<Value>::new());

    // Tab 1: IRC state
    let irc_search = RwSignal::new(String::new());
    let irc_decision_filter = RwSignal::new("all".to_string());
    let selected_channel = RwSignal::new(Option::<String>::None);
    let replaying_id = RwSignal::new(Option::<String>::None);
    let reconnecting_net = RwSignal::new(Option::<String>::None);

    // Tab 2: Worker queue state
    let job_status_filter = RwSignal::new("all".to_string());
    let job_search = RwSignal::new(String::new());
    let busy_job_id = RwSignal::new(Option::<String>::None);
    let retrying_bulk = RwSignal::new(false);

    // Tab 3: Maintenance state
    let maint_busy = RwSignal::new(Option::<&'static str>::None);
    let last_maint = RwSignal::new(Option::<MaintOutput>::None);
    let transcode_jobs = RwSignal::new(Vec::<Value>::new());

    // Tab 4: Retention & policy state
    let retention_busy = RwSignal::new(false);
    let retention_preview = RwSignal::new(Option::<Value>::None);
    let exempting_id = RwSignal::new(Option::<String>::None);
    let syncing_bundle_id = RwSignal::new(Option::<String>::None);
    let bundle_sync_preview = RwSignal::new(Option::<Value>::None);

    // Fetch racer, retention, and policy data
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let mods_empty = app.modules.get().is_empty();
        let racer_ok = mods_empty || app.module_active("racer");
        let retention_ok = mods_empty || app.module_active("retention");
        let policy_ok = mods_empty || app.module_active("policy-sync");

        spawn_local(async move {
            if racer_ok {
                if let Ok(v) = api_get("/api/v1/racer/status").await {
                    let _ = racer_st.try_set(v);
                }
                if let Ok(v) = api_get("/api/v1/racer/announces?limit=100").await {
                    let _ =
                        racer_announces.try_set(arr_field(&v, &["announces", "items"]).to_vec());
                }
                if let Ok(v) = api_get("/api/v1/racer/networks").await {
                    let _ = racer_networks.try_set(arr_field(&v, &["networks", "items"]).to_vec());
                }
                if let Ok(v) = api_get("/api/v1/racer/filters").await {
                    let _ = racer_filters
                        .try_set(arr_field(&v, &["filters", "active_filters", "items"]).to_vec());
                }
            } else {
                let _ = racer_st.try_set(Value::Null);
                let _ = racer_announces.try_set(Vec::new());
                let _ = racer_networks.try_set(Vec::new());
                let _ = racer_filters.try_set(Vec::new());
            }

            if retention_ok {
                if let Ok(v) = api_get("/api/v1/retention/queue").await {
                    let _ = retention_q.try_set(arr_field(&v, &["queue", "items"]).to_vec());
                }
                if let Ok(v) = api_get("/api/v1/retention/rules").await {
                    let _ = retention_rules.try_set(arr_field(&v, &["rules", "items"]).to_vec());
                }
            } else {
                let _ = retention_q.try_set(Vec::new());
                let _ = retention_rules.try_set(Vec::new());
            }

            if policy_ok {
                if let Ok(v) = api_get("/api/v1/policy/bundles").await {
                    let _ = bundles.try_set(arr_field(&v, &["bundles", "items"]).to_vec());
                }
            } else {
                let _ = bundles.try_set(Vec::new());
            }
        });
    });

    // Fetch notifications & postprocess jobs gated by live module status
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let notif_ok = app.is_module_running("notifications");
        let pp_ok = app.has_postprocess_worker();

        spawn_local(async move {
            if notif_ok {
                if let Ok(v) = api_get("/api/v1/notifications").await {
                    let _ = notifs
                        .try_set(arr_field(&v, &["channels", "notifications", "items"]).to_vec());
                }
            } else {
                let _ = notifs.try_set(Vec::new());
            }
            if pp_ok {
                if let Ok(v) = api_get("/api/v1/postprocess/jobs?limit=200").await {
                    let _ = jobs.try_set(arr_field(&v, &["jobs", "items"]).to_vec());
                }
            } else {
                let _ = jobs.try_set(Vec::new());
            }
        });
    });

    let run_maint =
        move |kind: MaintKind, ep: &'static str, body: Value, lbl: &'static str, is_dry: bool| {
            maint_busy.set(Some(lbl));
            spawn_local(async move {
                let res = api_post(ep, body).await;
                let _ = maint_busy.try_set(None);
                match res {
                    Ok(v) => {
                        if kind == MaintKind::Transcode {
                            let _ = transcode_jobs.try_set(arr_field(&v, &["jobs"]).to_vec());
                        }
                        let _ = last_maint.try_set(Some(MaintOutput {
                            kind,
                            label: lbl.to_string(),
                            is_dry_run: is_dry,
                            data: v,
                        }));
                        app.toast("ok", format!("{lbl} complete"));
                    }
                    Err(e) => app.toast("danger", e.to_string()),
                }
            });
        };

    view! {
        <div class="page-wrap">
            // Top 4-Card Health Summary KPI Strip
            <div class="kpi-grid">
                {move || {
                    let mods_empty = app.modules.get().is_empty();
                    let st = racer_st.get();
                    let filters_cnt = {
                        let fc = i_field(&st, &["filter_count"]);
                        if fc > 0 { fc as usize } else { racer_filters.get().len() }
                    };
                    let defs_cnt = i_field(&st, &["definitions_count"]);
                    let nets = arr_field(&st, &["networks"]);
                    let conn_cnt = nets.iter().filter(|n| b_field(n, &["connected"])).count();
                    let net_ks = st
                        .get("network_kill_switches")
                        .and_then(Value::as_object)
                        .map_or(0, |m| m.len());
                    let kill_switched = b_field(&st, &["kill_switched"]) || net_ks > 0;
                    let listen_only = b_field(&st, &["listen_only"]);

                    let (irc_val, irc_tone, irc_detail) = if !mods_empty && !app.is_module_compiled("racer") {
                        (
                            "Not Compiled".to_string(),
                            "",
                            "Racer module excluded from build".to_string(),
                        )
                    } else if !mods_empty && !app.module_active("racer") {
                        (
                            "Disabled".to_string(),
                            "info",
                            "Enable racer in Settings -> Setup".to_string(),
                        )
                    } else if st.is_null() {
                        (
                            "Connecting...".to_string(),
                            "info",
                            "Loading IRC announcer telemetry".to_string(),
                        )
                    } else if kill_switched {
                        (
                            "Kill-Switched".to_string(),
                            "danger",
                            format!("{defs_cnt} defs · {filters_cnt} filters · guard tripped"),
                        )
                    } else if listen_only {
                        (
                            "Listen-Only".to_string(),
                            if conn_cnt > 0 { "ok" } else { "info" },
                            format!(
                                "{conn_cnt}/{} connected · {defs_cnt} defs · {filters_cnt} filters",
                                nets.len()
                            ),
                        )
                    } else {
                        (
                            "Active".to_string(),
                            "accent",
                            format!(
                                "{conn_cnt}/{} connected · {defs_cnt} defs · {filters_cnt} filters",
                                nets.len()
                            ),
                        )
                    };

                    let job_list = jobs.get();
                    let jc = JobCounts::from_jobs(&job_list);
                    let pp_ok = app.has_postprocess_worker();
                    let (wq_val, wq_tone, wq_detail) = if !pp_ok {
                        (
                            "Inactive".to_string(),
                            "info",
                            "No post-process modules running".to_string(),
                        )
                    } else if jc.failed > 0 {
                        (
                            format!("{} failed · {} wait", jc.failed, jc.retry_wait),
                            "danger",
                            format!("{} running · {} queued · {} total", jc.running, jc.queued, jc.total),
                        )
                    } else if jc.retry_wait > 0 {
                        (
                            format!("{} retry wait", jc.retry_wait),
                            "warn",
                            format!("{} running · {} queued · {} total", jc.running, jc.queued, jc.total),
                        )
                    } else if jc.running > 0 || jc.queued > 0 {
                        (
                            format!("{} active", jc.running + jc.queued),
                            "accent",
                            format!("{} running · {} queued · {} done", jc.running, jc.queued, jc.done),
                        )
                    } else {
                        (
                            format!("{} jobs", jc.total),
                            "ok",
                            format!("{} completed · queue clear", jc.done),
                        )
                    };

                    let (maint_val, maint_tone, maint_detail) = match last_maint.get() {
                        Some(ref out) => {
                            let (det, tone) = summarize_maint_detail(out.kind, &out.data);
                            (out.label.clone(), tone, det)
                        }
                        None => (
                            "Ready".to_string(),
                            "info",
                            "Run hygiene, subtitle, transcode, or integrity scans".to_string(),
                        ),
                    };

                    let rq = retention_q.get();
                    let due_cnt = rq
                        .iter()
                        .filter(|r| s_field(r, &["status"]).eq_ignore_ascii_case("queued"))
                        .count();
                    let b_cnt = bundles.get().len();
                    let n_cnt = notifs.get().len();
                    let ret_val = format!("{due_cnt} due");
                    let ret_tone = if due_cnt > 0 { "warn" } else { "ok" };
                    let ret_detail = format!(
                        "{} queued · {b_cnt} bundles · {n_cnt} notif channel(s)",
                        rq.len()
                    );

                    view! {
                        <KpiCard label="IRC Announcer".to_string() value=irc_val detail=irc_detail tone=irc_tone />
                        <KpiCard label="Worker Queue".to_string() value=wq_val detail=wq_detail tone=wq_tone />
                        <KpiCard label="Maintenance & Hygiene".to_string() value=maint_val detail=maint_detail tone=maint_tone />
                        <KpiCard label="Retention & Policies".to_string() value=ret_val detail=ret_detail tone=ret_tone />
                    }
                }}
            </div>

            // Segmented Sub-Tab Header Bar
            <div class="ops-header-bar">
                <div class="segmented" role="tablist" aria-label="Automation & IRC workspaces">
                    <button
                        class=move || if active_tab.get() == AutoSubTab::Irc { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        role="tab"
                        aria-selected=move || active_tab.get() == AutoSubTab::Irc
                        on:click=move |_| active_tab.set(AutoSubTab::Irc)
                    >
                        "IRC Monitor & Filters"
                    </button>
                    <button
                        class=move || if active_tab.get() == AutoSubTab::Worker { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        role="tab"
                        aria-selected=move || active_tab.get() == AutoSubTab::Worker
                        style="display:inline-flex;align-items:center;gap:6px;"
                        on:click=move |_| active_tab.set(AutoSubTab::Worker)
                    >
                        <span>{move || format!("Worker Queue ({})", jobs.get().len())}</span>
                        {move || {
                            let jc = JobCounts::from_jobs(&jobs.get());
                            let wf = jc.waiting_or_failed();
                            (wf > 0).then(|| {
                                let cls = if jc.failed > 0 { "badge danger mono" } else { "badge warn mono" };
                                view! { <span class=cls>{format!("{wf} attn")}</span> }
                            })
                        }}
                    </button>
                    <button
                        class=move || if active_tab.get() == AutoSubTab::Maintenance { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        role="tab"
                        aria-selected=move || active_tab.get() == AutoSubTab::Maintenance
                        on:click=move |_| active_tab.set(AutoSubTab::Maintenance)
                    >
                        "Maintenance & Hygiene"
                    </button>
                    <button
                        class=move || if active_tab.get() == AutoSubTab::Retention { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        role="tab"
                        aria-selected=move || active_tab.get() == AutoSubTab::Retention
                        on:click=move |_| active_tab.set(AutoSubTab::Retention)
                    >
                        "Retention & Policies"
                    </button>
                </div>

                <div class="ops-action-bar">
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| app.trigger_refresh()
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                        <span>"Refresh"</span>
                    </button>
                </div>
            </div>

            // Active Tab Body
            {move || match active_tab.get() {
                AutoSubTab::Irc => render_irc_tab(
                    app,
                    racer_st,
                    racer_announces,
                    racer_networks,
                    racer_filters,
                    irc_search,
                    irc_decision_filter,
                    selected_channel,
                    replaying_id,
                    reconnecting_net,
                ),
                AutoSubTab::Worker => render_worker_tab(
                    app,
                    jobs,
                    job_status_filter,
                    job_search,
                    busy_job_id,
                    retrying_bulk,
                ),
                AutoSubTab::Maintenance => render_maintenance_tab(
                    app,
                    jobs,
                    maint_busy,
                    last_maint,
                    transcode_jobs,
                    run_maint,
                ),
                AutoSubTab::Retention => render_retention_tab(
                    app,
                    retention_q,
                    retention_rules,
                    bundles,
                    notifs,
                    retention_busy,
                    retention_preview,
                    exempting_id,
                    syncing_bundle_id,
                    bundle_sync_preview,
                ),
            }}
        </div>
    }
}

struct NetworkRow {
    id: String,
    name: String,
    server: String,
    port: u16,
    nick: String,
    enabled: bool,
    connected: bool,
    kill_switched: bool,
    joined: Vec<String>,
    announces_seen: i64,
    last_error: String,
}

#[allow(clippy::too_many_arguments)]
fn render_irc_tab(
    app: AppState,
    racer_st: RwSignal<Value>,
    racer_announces: RwSignal<Vec<Value>>,
    racer_networks: RwSignal<Vec<Value>>,
    racer_filters: RwSignal<Vec<Value>>,
    irc_search: RwSignal<String>,
    irc_decision_filter: RwSignal<String>,
    selected_channel: RwSignal<Option<String>>,
    replaying_id: RwSignal<Option<String>>,
    reconnecting_net: RwSignal<Option<String>>,
) -> AnyView {
    view! {
        <div class="stack">
            {move || {
                let mods_empty = app.modules.get().is_empty();
                if !mods_empty && !app.is_module_compiled("racer") {
                    return view! {
                        <div class="ops-callout warn" role="alert">
                            <div>
                                <strong>"IRC Racer Module Not Compiled"</strong>
                                <div class="field-hint">"Rebuild with the racer feature enabled to connect to tracker IRC announce channels."</div>
                            </div>
                        </div>
                    }.into_any();
                }
                if !mods_empty && !app.module_active("racer") {
                    return view! {
                        <div class="ops-callout info" role="status">
                            <div>
                                <strong>"IRC Announcer Disabled"</strong>
                                <div class="field-hint">"Enable the racer module in Settings -> Setup & Modules to monitor IRC announce channels and filters."</div>
                            </div>
                        </div>
                    }.into_any();
                }
                ().into_any()
            }}

            // Human-Readable IRC Status Strip
            <div class="card">
                {move || {
                    let st = racer_st.get();
                    let mod_enabled = st
                        .get("module_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| app.module_active("racer"));
                    let listen_only = b_field(&st, &["listen_only"]);
                    let global_ks = b_field(&st, &["kill_switched"]);
                    let ks_reason = s_field(&st, &["kill_switch_reason"]).to_string();
                    let net_ks: Vec<(String, String)> = st
                        .get("network_kill_switches")
                        .and_then(Value::as_object)
                        .map(|m| {
                            m.iter()
                                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("tripped").to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let outbound_sent = i_field(&st, &["outbound_messages_sent"]);
                    let staged_secrets = i_field(&st, &["staged_secrets_count"]);
                    let defs_count = i_field(&st, &["definitions_count"]);
                    let filter_count = {
                        let fc = i_field(&st, &["filter_count"]);
                        if fc > 0 { fc as usize } else { racer_filters.get().len() }
                    };

                    let (guard_tone, guard_lbl) = if global_ks {
                        let lbl = if ks_reason.is_empty() {
                            "Kill Switched".to_string()
                        } else {
                            format!("Kill Switched: {ks_reason}")
                        };
                        ("danger", lbl)
                    } else if !net_ks.is_empty() {
                        (
                            "warn",
                            format!("Speech Guard: {} network(s) tripped", net_ks.len()),
                        )
                    } else if !mod_enabled || st.is_null() {
                        ("info", "Speech Guard: Standby".to_string())
                    } else {
                        ("ok", "Speech Guard: Armed & Safe".to_string())
                    };
                    let (mode_tone, mode_lbl) = if !mod_enabled {
                        ("info", "Mode: Offline".to_string())
                    } else if st.is_null() {
                        ("info", "Mode: Connecting...".to_string())
                    } else if listen_only {
                        ("info", "Mode: Listen-Only".to_string())
                    } else {
                        ("accent", "Mode: Active Auto-Snatch".to_string())
                    };

                    view! {
                        <div class="stack">
                            <div class="row">
                                <div class="flex wrap">
                                    <StatusBadge
                                        tone=if mod_enabled { "ok" } else { "info" }
                                        label=if mod_enabled { "Module: Enabled".to_string() } else { "Module: Disabled".to_string() }
                                    />
                                    <StatusBadge tone=mode_tone label=mode_lbl />
                                    <StatusBadge tone=guard_tone label=guard_lbl />
                                </div>
                                <div class="flex wrap">
                                    <span class="badge mono">{format!("Outbound Sent: {outbound_sent}")}</span>
                                    <span class="badge mono">{format!("Staged Secrets: {staged_secrets}")}</span>
                                    <span class="badge mono">{format!("Definitions: {defs_count}")}</span>
                                    <span class="badge mono">{format!("Filters: {filter_count}")}</span>
                                </div>
                            </div>
                            {(!net_ks.is_empty()).then(|| view! {
                                <div class="ops-callout danger">
                                    <div class="stack" style="gap:4px;">
                                        <strong>"Network Kill Switches Active"</strong>
                                        <div class="flex wrap">
                                            {net_ks.into_iter().map(|(net, reason)| view! {
                                                <span class="badge danger sensitive-text">{format!("{net}: {reason}")}</span>
                                            }).collect_view()}
                                        </div>
                                    </div>
                                </div>
                            })}
                        </div>
                    }
                }}
            </div>

            // Balanced Split Grid: Recent Announces (left) vs Channel Transcripts & Networks (right)
            <div class="ops-split-grid">
                // Left Card: Recent Announces
                <div class="card">
                    {move || {
                        let st = racer_st.get();
                        let db_ann = racer_announces.get();
                        let live_ann = arr_field(&st, &["recent_announces"]);
                        let all_ann = merge_announces(&db_ann, live_ann);
                        let q = irc_search.get().trim().to_ascii_lowercase();
                        let df = irc_decision_filter.get();

                        let filtered: Vec<Value> = all_ann
                            .iter()
                            .filter(|ann| {
                                if df != "all" {
                                    let dec = s_field(ann, &["decision"]).to_ascii_lowercase();
                                    let matches_dec = match df.as_str() {
                                        "matched" => matches!(dec.as_str(), "matched" | "snatched" | "accepted" | "grabbed"),
                                        "rejected" => matches!(dec.as_str(), "rejected" | "filtered" | "skipped"),
                                        _ => true,
                                    };
                                    if !matches_dec {
                                        return false;
                                    }
                                }
                                if q.is_empty() {
                                    return true;
                                }
                                let title = s_field(ann, &["title"]).to_ascii_lowercase();
                                let tracker = s_field(ann, &["tracker_key", "tracker"]).to_ascii_lowercase();
                                let cat = s_field(ann, &["category"]).to_ascii_lowercase();
                                let reason = s_field(ann, &["rejection_reason"]).to_ascii_lowercase();
                                title.contains(&q)
                                    || tracker.contains(&q)
                                    || cat.contains(&q)
                                    || reason.contains(&q)
                            })
                            .cloned()
                            .collect();

                        view! {
                            <div class="card-head">
                                <div>
                                    <div class="card-title">{format!("Recent Announces ({})", all_ann.len())}</div>
                                    <div class="card-sub">{format!("Showing {} matching announces", filtered.len())}</div>
                                </div>
                            </div>

                            <div class="ops-filter-bar">
                                <div class="chip-bar">
                                    {[("all", "All"), ("matched", "Matched"), ("rejected", "Rejected")]
                                        .into_iter()
                                        .map(|(k, lbl)| {
                                            let ks = k.to_string();
                                            let kcmp = ks.clone();
                                            view! {
                                                <button
                                                    class=move || if irc_decision_filter.get() == kcmp { "chip active" } else { "chip" }
                                                    type="button"
                                                    on:click=move |_| irc_decision_filter.set(ks.clone())
                                                >{lbl}</button>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                                <input
                                    type="search"
                                    placeholder="Filter announces or tracker..."
                                    prop:value=move || irc_search.get()
                                    on:input=move |ev| irc_search.set(event_target_value(&ev))
                                />
                            </div>

                            {if all_ann.is_empty() {
                                view! {
                                    <EmptyState
                                        title="No IRC announces observed yet".to_string()
                                        detail="Incoming announces from joined IRC channels will stream here automatically."
                                            .to_string()
                                    />
                                }.into_any()
                            } else if filtered.is_empty() {
                                view! {
                                    <EmptyState
                                        title="No announces match your filter".to_string()
                                        detail="Clear the search box or switch decision filter to view all observed releases."
                                            .to_string()
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <div class="ops-scroll-list">
                                        {filtered.into_iter().map(|ann| {
                                            let id = s_field(&ann, &["id"]).to_string();
                                            let tracker = s_field(&ann, &["tracker_key", "tracker"]).to_string();
                                            let title = s_field(&ann, &["title"]).to_string();
                                            let channel = s_field(&ann, &["channel"]).to_string();
                                            let category = s_field(&ann, &["category"]).to_string();
                                            let decision = s_field(&ann, &["decision"]).to_string();
                                            let rej = s_field(&ann, &["rejection_reason"]).to_string();
                                            let filter_name = s_field(&ann, &["matched_filter_name"]).to_string();
                                            let ts = short_iso_time(s_field(&ann, &["created_at", "at"]));
                                            let size_bytes = i_field(&ann, &["size_bytes"]).max(0) as u64;
                                            let is_fl = b_field(&ann, &["is_freeleech"]);
                                            let (dec_tone, dec_lbl) = announce_decision_badge(&decision);

                                            let has_id = !id.is_empty();
                                            let id_btn = id.clone();
                                            let id_dis = id.clone();
                                            let id_txt = id;

                                            view! {
                                                <div class="ops-job-row">
                                                    <div class="row">
                                                        <div class="flex wrap" style="gap:6px;">
                                                            <span class="badge accent mono">{format_tracker_label(&tracker)}</span>
                                                            {(!decision.is_empty()).then(|| view! {
                                                                <StatusBadge tone=dec_tone label=dec_lbl />
                                                            })}
                                                            {is_fl.then(|| view! { <span class="badge ok">"Freeleech"</span> })}
                                                            {(!category.is_empty()).then(|| view! { <span class="badge">{category}</span> })}
                                                        </div>
                                                        <div class="flex wrap" style="gap:6px;">
                                                            {(!ts.is_empty()).then(|| view! {
                                                                <span class="mono field-hint">{ts}</span>
                                                            })}
                                                            {has_id.then(|| {
                                                                let id_c = id_btn.clone();
                                                                let id_d = id_dis.clone();
                                                                let id_t = id_txt.clone();
                                                                view! {
                                                                    <button
                                                                        class="btn xs"
                                                                        type="button"
                                                                        disabled=move || replaying_id.get().as_deref() == Some(id_d.as_str())
                                                                        on:click=move |_| {
                                                                            let rid = id_c.clone();
                                                                            let _ = replaying_id.try_set(Some(rid.clone()));
                                                                            spawn_local(async move {
                                                                                let res = api_post(
                                                                                    &format!("/api/v1/racer/announces/{}/replay", url_encode(&rid)),
                                                                                    json!({}),
                                                                                )
                                                                                .await;
                                                                                let _ = replaying_id.try_set(None);
                                                                                match res {
                                                                                    Ok(v) => {
                                                                                        let matched = b_field(&v, &["matched"]);
                                                                                        app.toast(
                                                                                            if matched { "ok" } else { "info" },
                                                                                            if matched {
                                                                                                "Announce replayed — filter matched"
                                                                                            } else {
                                                                                                "Announce replayed — no filter matched"
                                                                                            },
                                                                                        );
                                                                                        app.trigger_refresh();
                                                                                    }
                                                                                    Err(e) => app.toast("danger", format!("Replay failed: {e}")),
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        {move || if replaying_id.get().as_deref() == Some(id_t.as_str()) { "Replaying..." } else { "Replay" }}
                                                                    </button>
                                                                }
                                                            })}
                                                        </div>
                                                    </div>
                                                    <div style="font-weight:600;">
                                                        <SensitiveText text=title class="trunc".to_string() />
                                                    </div>
                                                    {(size_bytes > 0 || !channel.is_empty() || !filter_name.is_empty() || !rej.is_empty()).then(|| {
                                                        let mut meta = Vec::new();
                                                        if size_bytes > 0 {
                                                            meta.push(fmt_bytes(size_bytes));
                                                        }
                                                        if !channel.is_empty() {
                                                            meta.push(channel);
                                                        }
                                                        if !filter_name.is_empty() {
                                                            meta.push(format!("Filter: {filter_name}"));
                                                        }
                                                        view! {
                                                            <div class="field-hint sensitive-text">
                                                                {meta.join(" · ")}
                                                                {(!rej.is_empty()).then(|| view! {
                                                                    <span>{if meta.is_empty() { rej } else { format!(" · {rej}") }}</span>
                                                                })}
                                                            </div>
                                                        }
                                                    })}
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}
                        }
                    }}
                </div>

                // Right Card: Channel Transcripts, Networks, Filters & Outbound Audit
                <div class="card">
                    <div class="card-title">"Channel Transcripts & Networks"</div>

                    // Channel Transcripts Viewer
                    {move || {
                        let st = racer_st.get();
                        let transcripts: BTreeMap<String, Vec<Value>> = st
                            .get("channel_transcripts")
                            .and_then(Value::as_object)
                            .map(|m| {
                                m.iter()
                                    .map(|(k, v)| (k.clone(), v.as_array().cloned().unwrap_or_default()))
                                    .collect()
                            })
                            .unwrap_or_default();

                        if transcripts.is_empty() {
                            return view! {
                                <div class="subbox">
                                    <div class="field-label">"Channel Transcripts"</div>
                                    <div class="field-hint" style="margin-top:4px;">"No IRC channel transcripts recorded yet."</div>
                                </div>
                            }.into_any();
                        }

                        let keys: Vec<String> = transcripts.keys().cloned().collect();
                        let active_key = match selected_channel.get() {
                            Some(cur) if transcripts.contains_key(&cur) => cur,
                            _ => keys.first().cloned().unwrap_or_default(),
                        };
                        let active_lines = transcripts.get(&active_key).cloned().unwrap_or_default();
                        let active_text = format_transcript_lines(&active_lines);

                        view! {
                            <div class="stack" style="gap:8px;">
                                <div class="row">
                                    <span class="field-label">{format!("Channel Transcripts ({})", keys.len())}</span>
                                    <span class="badge mono">{format!("{} line(s)", active_lines.len())}</span>
                                </div>
                                <div class="chip-bar">
                                    {keys.into_iter().map(|k| {
                                        let count = transcripts.get(&k).map_or(0, Vec::len);
                                        let lbl = format_channel_chip_label(&k, count);
                                        let k_click = k.clone();
                                        let k_cmp = k;
                                        let is_act = k_cmp == active_key;
                                        view! {
                                            <button
                                                class=if is_act { "chip active" } else { "chip" }
                                                type="button"
                                                on:click=move |_| selected_channel.set(Some(k_click.clone()))
                                            >{lbl}</button>
                                        }
                                    }).collect_view()}
                                </div>
                                <pre class="ops-detail-pre sensitive-text">{active_text}</pre>
                            </div>
                        }.into_any()
                    }}

                    // Configured IRC Networks
                    {move || {
                        let st = racer_st.get();
                        let tel_list = arr_field(&st, &["networks"]);
                        let db_nets = racer_networks.get();
                        let net_ks_map = st.get("network_kill_switches").and_then(Value::as_object);

                        // Build unified rows combining DB records and live telemetry
                        let mut rows: Vec<NetworkRow> = Vec::new();
                        let mut seen_names: HashSet<String> = HashSet::new();

                        for dbn in &db_nets {
                            let id = s_field(dbn, &["id"]).to_string();
                            let name = s_field(dbn, &["name"]).to_string();
                            let server = s_field(dbn, &["server"]).to_string();
                            let port = i_field(dbn, &["port"]).max(0) as u16;
                            let nick = s_field(dbn, &["nick"]).to_string();
                            let enabled = b_field(dbn, &["enabled"]);
                            let tel = tel_list.iter().find(|t| {
                                s_field(t, &["server"]).eq_ignore_ascii_case(&server)
                                    && s_field(t, &["nick"]).eq_ignore_ascii_case(&nick)
                            });
                            let connected = tel.is_some_and(|t| b_field(t, &["connected"]));
                            let ks = net_ks_map.is_some_and(|m| m.keys().any(|k| k.eq_ignore_ascii_case(&name)));
                            let joined: Vec<String> = tel
                                .map(|t| {
                                    arr_field(t, &["joined_channels"])
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(ToString::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let seen_ann = tel.map_or(0, |t| i_field(t, &["announces_seen"]));
                            let err = tel.map(|t| s_field(t, &["last_error"]).to_string()).unwrap_or_default();

                            seen_names.insert(name.to_ascii_lowercase());
                            seen_names.insert(format!("{}:{}", server.to_ascii_lowercase(), nick.to_ascii_lowercase()));
                            rows.push(NetworkRow {
                                id,
                                name,
                                server,
                                port,
                                nick,
                                enabled,
                                connected,
                                kill_switched: ks,
                                joined,
                                announces_seen: seen_ann,
                                last_error: err,
                            });
                        }

                        for tel in tel_list {
                            let server = s_field(tel, &["server"]).to_string();
                            let nick = s_field(tel, &["nick"]).to_string();
                            let preset = s_field(tel, &["tracker_preset"]).to_string();
                            let sig_key = format!("{}:{}", server.to_ascii_lowercase(), nick.to_ascii_lowercase());
                            if seen_names.contains(&sig_key) || seen_names.contains(&preset.to_ascii_lowercase()) {
                                continue;
                            }
                            let port = i_field(tel, &["port"]).max(0) as u16;
                            let connected = b_field(tel, &["connected"]);
                            let ks = net_ks_map.is_some_and(|m| m.keys().any(|k| k.eq_ignore_ascii_case(&preset)));
                            let joined: Vec<String> = arr_field(tel, &["joined_channels"])
                                .iter()
                                .filter_map(Value::as_str)
                                .map(ToString::to_string)
                                .collect();
                            let seen_ann = i_field(tel, &["announces_seen"]);
                            let err = s_field(tel, &["last_error"]).to_string();
                            let disp_name = if preset.is_empty() { server.clone() } else { format_tracker_label(&preset) };
                            rows.push(NetworkRow {
                                id: disp_name.clone(),
                                name: disp_name,
                                server,
                                port,
                                nick,
                                enabled: true,
                                connected,
                                kill_switched: ks,
                                joined,
                                announces_seen: seen_ann,
                                last_error: err,
                            });
                        }

                        view! {
                            <div class="stack" style="gap:6px;">
                                <div class="field-label">{format!("IRC Networks ({})", rows.len())}</div>
                                {if rows.is_empty() {
                                    view! { <div class="field-hint">"No IRC networks configured."</div> }.into_any()
                                } else {
                                    rows.into_iter().map(|net| {
                                        let ks = net.kill_switched;
                                        let enabled = net.enabled;
                                        let connected = net.connected;
                                        let (tone, st_lbl) = if ks {
                                            ("danger", "Kill-Switched".to_string())
                                        } else if !enabled {
                                            ("info", "Disabled".to_string())
                                        } else if connected {
                                            ("ok", "Connected".to_string())
                                        } else {
                                            ("warn", "Disconnected".to_string())
                                        };
                                        let target_id = if net.id.is_empty() { net.name.clone() } else { net.id };
                                        let tid_btn = target_id.clone();
                                        let tid_dis = target_id.clone();
                                        let tid_txt = target_id;
                                        let name_for_modal = net.name.clone();
                                        let joined_summary = if net.joined.is_empty() {
                                            format!("{} seen", net.announces_seen)
                                        } else {
                                            format!("{} · {} seen", net.joined.join(", "), net.announces_seen)
                                        };
                                        let err = net.last_error;
                                        let net_endpoint = format!("{}@{}:{} · {joined_summary}", net.nick, net.server, net.port);

                                        view! {
                                            <div class="ops-job-row">
                                                <div class="row">
                                                    <div class="flex wrap" style="gap:6px;">
                                                        <strong class="sensitive-text">{net.name}</strong>
                                                        <StatusBadge tone=tone label=st_lbl />
                                                    </div>
                                                    <button
                                                        class=if ks { "btn xs warning" } else { "btn xs" }
                                                        type="button"
                                                        disabled=move || !enabled || reconnecting_net.get().as_deref() == Some(tid_dis.as_str())
                                                        on:click=move |_| {
                                                            let nid = tid_btn.clone();
                                                            if ks {
                                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                                    title: format!("Acknowledge Kill-Switch & Reconnect — {name_for_modal}"),
                                                                    subtitle: "Clears per-network kill-switch flag and reconnects IRC supervisor".to_string(),
                                                                    blast_summary: "Only reconnect after verifying email-bridge/outbound guard rules are safe."
                                                                        .to_string(),
                                                                    confirm_label: "Ack & Reconnect".to_string(),
                                                                    ack_label: None,
                                                                    endpoint: format!("/api/v1/racer/networks/{}/reconnect", url_encode(&nid)),
                                                                    method: "POST".to_string(),
                                                                    payload: json!({ "ack_kill_switch": true }),
                                                                    on_done_msg: format!("Reconnected {name_for_modal}"),
                                                                }));
                                                                return;
                                                            }
                                                            let _ = reconnecting_net.try_set(Some(nid.clone()));
                                                            spawn_local(async move {
                                                                let res = api_post(
                                                                    &format!("/api/v1/racer/networks/{}/reconnect", url_encode(&nid)),
                                                                    json!({ "ack_kill_switch": false }),
                                                                )
                                                                .await;
                                                                let _ = reconnecting_net.try_set(None);
                                                                match res {
                                                                    Ok(_) => {
                                                                        app.toast("ok", "Network reconnect queued");
                                                                        app.trigger_refresh();
                                                                    }
                                                                    Err(e) => app.toast("danger", format!("Reconnect failed: {e}")),
                                                                }
                                                            });
                                                        }
                                                    >
                                                        {move || {
                                                            if reconnecting_net.get().as_deref() == Some(tid_txt.as_str()) {
                                                                "Reconnecting..."
                                                            } else if ks {
                                                                "Ack & Reconnect"
                                                            } else {
                                                                "Reconnect"
                                                            }
                                                        }}
                                                    </button>
                                                </div>
                                                <div class="field-hint mono sensitive-text">
                                                    {net_endpoint}
                                                </div>
                                                {(!err.is_empty()).then(|| view! {
                                                    <div class="field-hint sensitive-text" style="color:var(--danger-fg);">{err}</div>
                                                })}
                                            </div>
                                        }
                                    }).collect_view().into_any()
                                }}
                            </div>
                        }
                    }}

                    // Racer Filters
                    {move || {
                        let flts = racer_filters.get();
                        view! {
                            <div class="stack" style="gap:6px;">
                                <div class="field-label">{format!("Announce Filters ({})", flts.len())}</div>
                                {if flts.is_empty() {
                                    view! { <div class="field-hint">"No autobrr/racer filters configured."</div> }.into_any()
                                } else {
                                    view! {
                                        <div class="stack" style="gap:6px;">
                                            {flts.into_iter().map(|f| {
                                                let name = s_field(&f, &["name"]).to_string();
                                                let enabled = b_field(&f, &["enabled"]);
                                                let prio = i_field(&f, &["priority"]);
                                                let fjson = f.get("filter_json").unwrap_or(&f);
                                                let tracker = s_field(fjson, &["tracker"]).to_string();
                                                let freeleech_only = b_field(fjson, &["freeleech_only"]);
                                                let regex = s_field(fjson, &["title_regex"]).to_string();
                                                let act_cnt = arr_field(&f, &["actions"]).len();
                                                let mut meta = Vec::new();
                                                if !tracker.is_empty() {
                                                    meta.push(format_tracker_label(&tracker));
                                                }
                                                if freeleech_only {
                                                    meta.push("FL only".to_string());
                                                }
                                                if !regex.is_empty() {
                                                    meta.push(regex);
                                                }
                                                if prio != 0 {
                                                    meta.push(format!("prio {prio}"));
                                                }
                                                if act_cnt > 0 {
                                                    meta.push(format!("{act_cnt} action(s)"));
                                                }
                                                view! {
                                                    <div class="subbox row" style="padding:8px 10px;">
                                                        <div style="min-width:0;flex:1;">
                                                            <div class="trunc sensitive-text" style="font-weight:600;">{name}</div>
                                                            {(!meta.is_empty()).then(|| view! {
                                                                <div class="field-hint mono trunc sensitive-text">{meta.join(" · ")}</div>
                                                            })}
                                                        </div>
                                                        <StatusBadge
                                                            tone=if enabled { "ok" } else { "info" }
                                                            label=if enabled { "Enabled".to_string() } else { "Paused".to_string() }
                                                        />
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }}
                            </div>
                        }
                    }}

                    // Outbound Audit (concise inline note if 0 — never empty accordion!)
                    {move || {
                        let st = racer_st.get();
                        let audit = arr_field(&st, &["outbound_audit"]).to_vec();
                        view! {
                            <div class="stack" style="gap:6px;">
                                <div class="field-label">{format!("Outbound Reply Audit ({})", audit.len())}</div>
                                {if audit.is_empty() {
                                    view! {
                                        <div class="field-hint">"0 email-authorized IRC replies sent."</div>
                                    }.into_any()
                                } else {
                                    view! {
                                        <div class="stack" style="gap:6px;">
                                            {audit.into_iter().take(10).map(|a| {
                                                let at = short_iso_time(s_field(&a, &["at"]));
                                                let net = s_field(&a, &["network"]).to_string();
                                                let target = s_field(&a, &["target"]).to_string();
                                                let sender = s_field(&a, &["sender_email"]).to_string();
                                                let preview = s_field(&a, &["preview"]).to_string();
                                                view! {
                                                    <div class="subbox stack" style="padding:8px 10px;gap:3px;">
                                                        <div class="row">
                                                            <span class="mono sensitive-text" style="font-size:12px;font-weight:600;">
                                                                {format!("{net} -> {target}")}
                                                            </span>
                                                            <span class="mono field-hint">{at}</span>
                                                        </div>
                                                        <div class="field-hint sensitive-text">{format!("Auth: {sender}")}</div>
                                                        {(!preview.is_empty()).then(|| view! {
                                                            <div class="mono trunc sensitive-text" style="font-size:12px;">{preview}</div>
                                                        })}
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }}
                            </div>
                        }
                    }}
                </div>
            </div>

            <RawJsonDetails value=racer_st.get() label="Inspect raw IRC announcer JSON" />
        </div>
    }.into_any()
}

fn render_worker_tab(
    app: AppState,
    jobs: RwSignal<Vec<Value>>,
    job_status_filter: RwSignal<String>,
    job_search: RwSignal<String>,
    busy_job_id: RwSignal<Option<String>>,
    retrying_bulk: RwSignal<bool>,
) -> AnyView {
    view! {
        <div class="card">
            {move || {
                if !app.has_postprocess_worker() {
                    return view! {
                        <EmptyState
                            title="Post-process worker inactive".to_string()
                            detail="Enable media-subtitles, media-feeds, collections, media-server, transcode, or integrity."
                                .to_string()
                        />
                    }.into_any();
                }

                let all_jobs = jobs.get();
                let jc = JobCounts::from_jobs(&all_jobs);
                let cur_filter = job_status_filter.get();
                let q = job_search.get().trim().to_ascii_lowercase();

                let retryable_ids: Vec<String> = all_jobs
                    .iter()
                    .filter(|j| {
                        matches!(
                            job_filter_bucket(s_field(j, &["status"])),
                            "retry_wait" | "failed"
                        )
                    })
                    .filter_map(|j| {
                        let id = s_field(j, &["id"]).to_string();
                        (!id.is_empty()).then_some(id)
                    })
                    .collect();
                let retryable_cnt = retryable_ids.len();

                let filtered: Vec<Value> = all_jobs
                    .iter()
                    .filter(|j| {
                        let st = s_field(j, &["status"]);
                        if cur_filter != "all" && job_filter_bucket(st) != cur_filter {
                            return false;
                        }
                        if q.is_empty() {
                            return true;
                        }
                        let kind = s_field(j, &["job_kind", "kind", "job_type"]).to_ascii_lowercase();
                        let hkind = humanize_job_kind(&kind).to_ascii_lowercase();
                        let mod_id = s_field(j, &["module_id"]).to_ascii_lowercase();
                        let target = extract_job_target(j).to_ascii_lowercase();
                        let err = s_field(j, &["last_error"]).to_ascii_lowercase();
                        kind.contains(&q)
                            || hkind.contains(&q)
                            || mod_id.contains(&q)
                            || target.contains(&q)
                            || err.contains(&q)
                    })
                    .cloned()
                    .collect();

                let chips = [
                    ("all", format!("All ({})", jc.total)),
                    ("running", format!("Running ({})", jc.running)),
                    ("queued", format!("Queued ({})", jc.queued)),
                    ("retry_wait", format!("Retry Wait ({})", jc.retry_wait)),
                    ("failed", format!("Failed ({})", jc.failed)),
                    ("done", format!("Done ({})", jc.done)),
                ];

                view! {
                    <div class="card-head">
                        <div>
                            <div class="card-title">{format!("Background Post-Process Worker Queue ({})", jc.total)}</div>
                            <div class="card-sub">
                                {format!("Showing {} of {} jobs · sorted by priority & schedule", filtered.len(), jc.total)}
                            </div>
                        </div>
                        {(retryable_cnt > 0).then(|| {
                            let ids = retryable_ids.clone();
                            view! {
                                <button
                                    class="btn sm primary"
                                    type="button"
                                    disabled=move || retrying_bulk.get()
                                    on:click=move |_| {
                                        let batch = ids.clone();
                                        let _ = retrying_bulk.try_set(true);
                                        spawn_local(async move {
                                            let mut ok = 0usize;
                                            let mut err_cnt = 0usize;
                                            for id in &batch {
                                                match api_post(
                                                    &format!("/api/v1/postprocess/jobs/{}/retry", url_encode(id)),
                                                    json!({}),
                                                )
                                                .await
                                                {
                                                    Ok(_) => ok += 1,
                                                    Err(_) => err_cnt += 1,
                                                }
                                            }
                                            let _ = retrying_bulk.try_set(false);
                                            if err_cnt == 0 {
                                                app.toast("ok", format!("Requeued {ok} waiting/failed job(s)"));
                                            } else {
                                                app.toast("warn", format!("Requeued {ok} job(s); {err_cnt} failed"));
                                            }
                                            app.trigger_refresh();
                                        });
                                    }
                                >
                                    {move || if retrying_bulk.get() { "Retrying...".to_string() } else { format!("Retry Waiting/Failed ({retryable_cnt})") }}
                                </button>
                            }
                        })}
                    </div>

                    <div class="ops-filter-bar">
                        <div class="chip-bar">
                            {chips.into_iter().map(|(k, lbl)| {
                                let ks = k.to_string();
                                let kcmp = ks.clone();
                                view! {
                                    <button
                                        class=move || if job_status_filter.get() == kcmp { "chip active" } else { "chip" }
                                        type="button"
                                        on:click=move |_| job_status_filter.set(ks.clone())
                                    >{lbl}</button>
                                }
                            }).collect_view()}
                        </div>
                        <input
                            type="search"
                            placeholder="Filter jobs, files, errors, or modules..."
                            prop:value=move || job_search.get()
                            on:input=move |ev| job_search.set(event_target_value(&ev))
                        />
                    </div>

                    {if all_jobs.is_empty() {
                        view! {
                            <EmptyState
                                title="No background jobs queued".to_string()
                                detail="Subtitle fetches, transcodes, collection syncs, and integrity checks appear here."
                                    .to_string()
                            />
                        }.into_any()
                    } else if filtered.is_empty() {
                        view! {
                            <EmptyState
                                title="No jobs match current filter".to_string()
                                detail="Adjust the status chip or search query above."
                                    .to_string()
                            />
                        }.into_any()
                    } else {
                        view! {
                            <div class="ops-scroll-list">
                                {filtered.into_iter().map(|j| {
                                    let id = s_field(&j, &["id"]).to_string();
                                    let kind = s_field(&j, &["job_kind", "kind", "job_type"]).to_string();
                                    let mod_id = s_field(&j, &["module_id"]).to_string();
                                    let st = s_field(&j, &["status"]).to_string();
                                    let st_bucket = job_filter_bucket(&st);
                                    let (st_tone, st_lbl) = job_status_meta(&st);
                                    let dry_run = b_field(&j, &["dry_run"]);
                                    let attempts = i_field(&j, &["attempts"]);
                                    let max_attempts = i_field(&j, &["max_attempts"]).max(1);
                                    let next_run = short_iso_time(s_field(&j, &["next_run_at"]));
                                    let updated = short_iso_time(s_field(&j, &["updated_at"]));
                                    let last_error = s_field(&j, &["last_error"]).trim().to_string();
                                    let target_ctx = extract_job_target(&j);

                                    let is_tc = (kind == "transcode" || kind == "media_transcode")
                                        && app.is_module_compiled("transcode");
                                    let can_cancel = !matches!(
                                        st.trim().to_ascii_lowercase().as_str(),
                                        "succeeded" | "done" | "completed" | "cancelled" | "canceled"
                                    );
                                    let show_next_retry = matches!(st_bucket, "retry_wait" | "queued")
                                        && !next_run.is_empty();

                                    let id_retry_dis = id.clone();
                                    let id_retry_clk = id.clone();
                                    let id_retry_txt = id.clone();
                                    let id_cancel_dis = id.clone();
                                    let id_cancel_clk = id.clone();
                                    let id_cancel_txt = id.clone();
                                    let id_tc = id;
                                    let err_cls = if st_bucket == "failed" {
                                        "ops-callout danger"
                                    } else {
                                        "ops-callout warn"
                                    };

                                    view! {
                                        <div class="ops-job-row">
                                            <div class="row">
                                                <div class="flex wrap" style="gap:6px;">
                                                    <strong>{humanize_job_kind(&kind)}</strong>
                                                    {(!mod_id.is_empty()).then(|| view! {
                                                        <span class="badge mono">{mod_id}</span>
                                                    })}
                                                    <StatusBadge tone=st_tone label=st_lbl />
                                                    {dry_run.then(|| view! { <span class="badge info">"Dry-Run"</span> })}
                                                </div>
                                                <div class="flex wrap" style="gap:6px;">
                                                    {is_tc.then(|| {
                                                        let jid_tc = id_tc.clone();
                                                        view! {
                                                            <button
                                                                class="btn xs danger"
                                                                type="button"
                                                                disabled=move || !app.is_module_running("transcode")
                                                                on:click=move |_| open_transcode_confirm(app, json!({ "job_id": jid_tc.clone(), "dry_run": false }))
                                                            >"Execute (Live)"</button>
                                                        }
                                                    })}
                                                    <button
                                                        class="btn xs"
                                                        type="button"
                                                        disabled=move || st_bucket == "running" || busy_job_id.get().as_deref() == Some(id_retry_dis.as_str())
                                                        on:click=move |_| {
                                                            let jid = id_retry_clk.clone();
                                                            let _ = busy_job_id.try_set(Some(jid.clone()));
                                                            spawn_local(async move {
                                                                let res = api_post(
                                                                    &format!("/api/v1/postprocess/jobs/{}/retry", url_encode(&jid)),
                                                                    json!({}),
                                                                )
                                                                .await;
                                                                let _ = busy_job_id.try_set(None);
                                                                match res {
                                                                    Ok(_) => {
                                                                        app.toast("ok", "Job requeued");
                                                                        app.trigger_refresh();
                                                                    }
                                                                    Err(e) => app.toast("danger", e.to_string()),
                                                                }
                                                            });
                                                        }
                                                    >
                                                        {move || if busy_job_id.get().as_deref() == Some(id_retry_txt.as_str()) { "Working..." } else { "Retry" }}
                                                    </button>
                                                    {can_cancel.then(|| view! {
                                                        <button
                                                            class="btn xs ghost"
                                                            type="button"
                                                            disabled=move || busy_job_id.get().as_deref() == Some(id_cancel_dis.as_str())
                                                            on:click=move |_| {
                                                                let jid = id_cancel_clk.clone();
                                                                let _ = busy_job_id.try_set(Some(jid.clone()));
                                                                spawn_local(async move {
                                                                    let res = api_post(
                                                                        &format!("/api/v1/postprocess/jobs/{}/cancel", url_encode(&jid)),
                                                                        json!({}),
                                                                    )
                                                                    .await;
                                                                    let _ = busy_job_id.try_set(None);
                                                                    match res {
                                                                        Ok(_) => {
                                                                            app.toast("ok", "Job cancelled");
                                                                            app.trigger_refresh();
                                                                        }
                                                                        Err(e) => app.toast("danger", e.to_string()),
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            {move || if busy_job_id.get().as_deref() == Some(id_cancel_txt.as_str()) { "Working..." } else { "Cancel" }}
                                                        </button>
                                                    })}
                                                </div>
                                            </div>

                                            {(!target_ctx.is_empty()).then(|| view! {
                                                <div>
                                                    <SensitiveText text=target_ctx class="mono trunc".to_string() />
                                                </div>
                                            })}

                                            <div class="flex wrap field-hint" style="gap:10px;">
                                                <span class="mono">{format!("Attempt {attempts}/{max_attempts}")}</span>
                                                {show_next_retry.then(|| view! {
                                                    <span class="mono">{format!("Next retry: {next_run}")}</span>
                                                })}
                                                {(!updated.is_empty()).then(|| view! {
                                                    <span class="mono">{format!("Updated: {updated}")}</span>
                                                })}
                                            </div>

                                            {(!last_error.is_empty()).then(|| view! {
                                                <div class=err_cls style="padding:6px 10px;font-size:12px;">
                                                    <div class="flex wrap" style="gap:6px;">
                                                        <strong>"Last error:"</strong>
                                                        <SensitiveText text=last_error />
                                                    </div>
                                                </div>
                                            })}
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }
                        .into_any()
                    }}
                }
                .into_any()
            }}
        </div>
    }
    .into_any()
}

fn render_maintenance_tab<F>(
    app: AppState,
    jobs: RwSignal<Vec<Value>>,
    maint_busy: RwSignal<Option<&'static str>>,
    last_maint: RwSignal<Option<MaintOutput>>,
    transcode_jobs: RwSignal<Vec<Value>>,
    run_maint: F,
) -> AnyView
where
    F: Fn(MaintKind, &'static str, Value, &'static str, bool) + Copy + Send + Sync + 'static,
{
    view! {
        <div class="stack">
            <div class="auto-grid">
                // Queue Hygiene Card
                <div class="card">
                    <div class="card-head">
                        <div class="card-title">"Queue Hygiene"</div>
                        <div class="flex" style="gap:4px;">
                            <span class="badge info">"Dry-Run"</span>
                            <span class="badge danger">"Live"</span>
                        </div>
                    </div>
                    <div class="field-hint">
                        "Evaluates stalled, failed, or malware-flagged downloads against HnR locks and shared hardlink safety."
                    </div>
                    <div class="ops-action-bar" style="margin-top:auto;">
                        <button
                            class="btn sm primary"
                            type="button"
                            disabled=move || maint_busy.get().is_some()
                            on:click=move |_| run_maint(
                                MaintKind::Hygiene,
                                "/api/v1/hygiene/evaluate",
                                json!({ "dry_run": true }),
                                "Preview Hygiene",
                                true,
                            )
                        >
                            {move || if maint_busy.get() == Some("Preview Hygiene") { "Evaluating..." } else { "Preview Hygiene (Dry-Run)" }}
                        </button>
                        <button
                            class="btn sm danger"
                            type="button"
                            disabled=move || maint_busy.get().is_some()
                            on:click=move |_| open_hygiene_confirm(app)
                        >
                            "Execute Hygiene (Live)"
                        </button>
                    </div>
                </div>

                // Subtitle Missing Scan Card
                <div class="card">
                    <div class="card-head">
                        <div class="card-title">"Subtitle Missing Scan"</div>
                        <span class="badge info">"Dry-Run"</span>
                    </div>
                    <div class="field-hint">
                        "Scans imported library media files to identify missing sidecar or embedded subtitle tracks."
                    </div>
                    <div class="ops-action-bar" style="margin-top:auto;">
                        {move || {
                            let mods_empty = app.modules.get().is_empty();
                            let sub_ok = mods_empty || app.is_module_running("media-subtitles");
                            view! {
                                <button
                                    class="btn sm primary"
                                    type="button"
                                    disabled=move || !sub_ok || maint_busy.get().is_some()
                                    title=if sub_ok { "Scan library for missing subtitles (dry-run)" } else { "Disabled: media-subtitles module is disabled" }
                                    on:click=move |_| run_maint(
                                        MaintKind::Subtitles,
                                        "/api/v1/subtitles/scan",
                                        json!({ "dry_run": true }),
                                        "Subtitle Missing Scan",
                                        true,
                                    )
                                >
                                    {move || if maint_busy.get() == Some("Subtitle Missing Scan") { "Scanning..." } else { "Scan Missing Subtitles (Dry-Run)" }}
                                </button>
                            }
                        }}
                    </div>
                </div>

                // Transcode Planner Card (when compiled)
                <Show when=move || app.is_module_compiled("transcode")>
                    <div class="card">
                        <div class="card-head">
                            <div class="card-title">"Transcode Planner"</div>
                            <div class="flex" style="gap:4px;">
                                <span class="badge info">"Dry-Run"</span>
                                <span class="badge danger">"Live"</span>
                            </div>
                        </div>
                        <div class="field-hint">
                            "Plans library codec upgrades and marks files needing Copy-on-Write (nlink > 1 or HnR) vs In-Place Safe."
                        </div>
                        <div class="ops-action-bar" style="margin-top:auto;">
                            <button
                                class="btn sm primary"
                                type="button"
                                disabled=move || !app.is_module_running("transcode") || maint_busy.get().is_some()
                                title=move || if app.is_module_running("transcode") { "Plan transcodes (dry-run)" } else { "Disabled: transcode module is disabled" }
                                on:click=move |_| run_maint(
                                    MaintKind::Transcode,
                                    "/api/v1/transcode/plan",
                                    json!({ "dry_run": true }),
                                    "Transcode Plan",
                                    true,
                                )
                            >
                                {move || if maint_busy.get() == Some("Transcode Plan") { "Planning..." } else { "Plan Transcodes (Dry-Run)" }}
                            </button>
                            <button
                                class="btn sm danger"
                                type="button"
                                disabled=move || !app.is_module_running("transcode") || maint_busy.get().is_some()
                                title=move || if app.is_module_running("transcode") { "Execute first planned transcode job (live)" } else { "Disabled: transcode module is disabled" }
                                on:click=move |_| {
                                    if let Some(first) = transcode_jobs.get_untracked().into_iter().next() {
                                        open_transcode_confirm(app, first);
                                        return;
                                    }
                                    if let Some(qjob) = jobs.get_untracked().into_iter().find(|j| {
                                        matches!(s_field(j, &["job_kind", "kind", "job_type"]), "transcode" | "media_transcode")
                                    }) {
                                        let jid = s_field(&qjob, &["id"]).to_string();
                                        if !jid.is_empty() {
                                            open_transcode_confirm(app, json!({ "job_id": jid, "dry_run": false }));
                                            return;
                                        }
                                    }
                                    let _ = maint_busy.try_set(Some("Transcode Plan"));
                                    spawn_local(async move {
                                        let res = api_post("/api/v1/transcode/plan", json!({ "dry_run": true })).await;
                                        let _ = maint_busy.try_set(None);
                                        match res {
                                            Ok(v) => {
                                                let planned = arr_field(&v, &["jobs"]).to_vec();
                                                let _ = last_maint.try_set(Some(MaintOutput {
                                                    kind: MaintKind::Transcode,
                                                    label: "Transcode Plan".to_string(),
                                                    is_dry_run: true,
                                                    data: v,
                                                }));
                                                if let Some(first) = planned.first().cloned() {
                                                    let _ = transcode_jobs.try_set(planned);
                                                    open_transcode_confirm(app, first);
                                                } else {
                                                    let _ = transcode_jobs.try_set(Vec::new());
                                                    app.toast("info", "No transcode jobs planned");
                                                }
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                }
                            >
                                "Execute First (Live)"
                            </button>
                        </div>
                    </div>
                </Show>

                // Media Integrity Scan Card (when compiled)
                <Show when=move || app.is_module_compiled("integrity")>
                    <div class="card">
                        <div class="card-head">
                            <div class="card-title">"Media Integrity Scan"</div>
                            <span class="badge ok">"Read-Only Scan"</span>
                        </div>
                        <div class="field-hint">
                            "Verifies file existence, byte sizes, and container magic headers without mutating source files."
                        </div>
                        <div class="ops-action-bar" style="margin-top:auto;">
                            <button
                                class="btn sm primary"
                                type="button"
                                disabled=move || !app.is_module_running("integrity") || maint_busy.get().is_some()
                                title=move || if app.is_module_running("integrity") { "Run integrity scan" } else { "Disabled: integrity module is disabled" }
                                on:click=move |_| run_maint(
                                    MaintKind::Integrity,
                                    "/api/v1/integrity/scan",
                                    json!({}),
                                    "Integrity Scan",
                                    true,
                                )
                            >
                                {move || if maint_busy.get() == Some("Integrity Scan") { "Scanning..." } else { "Run Integrity Scan" }}
                            </button>
                        </div>
                    </div>
                </Show>
            </div>

            // Planned Transcode Jobs Table (when populated)
            <Show when=move || app.is_module_compiled("transcode") && !transcode_jobs.get().is_empty()>
                {move || {
                    let tjobs = transcode_jobs.get();
                    view! {
                        <div class="card">
                            <div class="card-head">
                                <div class="card-title">{format!("Planned Transcode Jobs ({})", tjobs.len())}</div>
                                <button
                                    class="btn xs"
                                    type="button"
                                    on:click=move |_| transcode_jobs.set(Vec::new())
                                >"Clear"</button>
                            </div>
                            <div class="table-wrap" style="max-height:340px;">
                                <table>
                                    <thead>
                                        <tr>
                                            <th>"Source Path"</th>
                                            <th>"Codec"</th>
                                            <th>"Safety"</th>
                                            <th>"Status"</th>
                                            <th>"Action"</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        {tjobs.into_iter().map(|tj| {
                                            let src = s_field(&tj, &["source_path"]).to_string();
                                            let codec = s_field(&tj, &["target_codec"]).to_string();
                                            let cow = b_field(&tj, &["copy_on_write_required"]);
                                            let st = s_field(&tj, &["status"]).replace('_', " ");
                                            let tj_exec = tj;
                                            view! {
                                                <tr>
                                                    <td><SensitiveText text=src class="mono trunc".to_string() /></td>
                                                    <td><span class="badge mono">{codec}</span></td>
                                                    <td>
                                                        <StatusBadge
                                                            tone=if cow { "warn" } else { "ok" }
                                                            label=if cow { "CoW Required".to_string() } else { "In-Place Safe".to_string() }
                                                        />
                                                    </td>
                                                    <td><span class="badge info">{st}</span></td>
                                                    <td>
                                                        <button
                                                            class="btn xs danger"
                                                            type="button"
                                                            disabled=move || !app.is_module_running("transcode")
                                                            on:click=move |_| open_transcode_confirm(app, tj_exec.clone())
                                                        >"Execute (Live)"</button>
                                                    </td>
                                                </tr>
                                            }
                                        }).collect_view()}
                                    </tbody>
                                </table>
                            </div>
                        </div>
                    }
                }}
            </Show>

            // Dedicated Maintenance Summary Output Card (no permanent empty right-hand void)
            {move || match last_maint.get() {
                None => view! {
                    <div class="card">
                        <EmptyState
                            title="No maintenance scan run in this session".to_string()
                            detail="Choose any Dry-Run preview or read-only scan above to inspect results below."
                                .to_string()
                        />
                    </div>
                }.into_any(),
                Some(out) => render_maintenance_output(out, last_maint),
            }}
        </div>
    }.into_any()
}

fn render_maintenance_output(
    out: MaintOutput,
    last_maint: RwSignal<Option<MaintOutput>>,
) -> AnyView {
    let v = out.data;
    let raw_clone = v.clone();
    let (summary_text, tone) = summarize_maint_detail(out.kind, &v);
    let deferred = b_field(&v, &["deferred"]);

    let body_view = if deferred {
        let reason = s_field(&v, &["reason"]).to_string();
        view! {
            <div class="ops-callout warn">
                <div>
                    <strong>"Maintenance Deferred"</strong>
                    <div class="field-hint">{reason}</div>
                </div>
            </div>
        }
        .into_any()
    } else {
        match out.kind {
            MaintKind::Hygiene => {
                let eval = i_field(&v, &["evaluated"]);
                let flagged = i_field(&v, &["flagged"]);
                let removed = i_field(&v, &["removed_count"]);
                let quar = i_field(&v, &["quarantined_count"]);
                let hnr = i_field(&v, &["hnr_locked_count"]);
                let bl = i_field(&v, &["blocklisted_count"]);
                let skipped = i_field(&v, &["skipped_count"]);
                let outcomes = arr_field(&v, &["outcomes"]).to_vec();
                view! {
                    <div class="stack">
                        <div class="flex wrap" style="gap:6px;">
                            <span class="badge mono">{format!("Evaluated: {eval}")}</span>
                            <span class={if flagged > 0 { "badge warn mono" } else { "badge mono" }}>{format!("Flagged: {flagged}")}</span>
                            <span class="badge mono">{format!("Removed: {removed}")}</span>
                            <span class="badge mono">{format!("Quarantined: {quar}")}</span>
                            <span class="badge ok mono">{format!("HnR Protected: {hnr}")}</span>
                            <span class="badge mono">{format!("Blocklisted: {bl}")}</span>
                            <span class="badge mono">{format!("Skipped: {skipped}")}</span>
                        </div>
                        {if outcomes.is_empty() {
                            view! { <div class="field-hint">"No transfers required hygiene intervention."</div> }.into_any()
                        } else {
                            view! {
                                <div class="table-wrap" style="max-height:320px;">
                                    <table>
                                        <thead>
                                            <tr>
                                                <th>"Release"</th>
                                                <th>"Category"</th>
                                                <th>"Verdict"</th>
                                                <th>"Action"</th>
                                                <th>"Reason"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {outcomes.into_iter().take(100).map(|o| {
                                                let title = s_field(&o, &["release_title", "info_hash"]).to_string();
                                                let cat = s_field(&o, &["category"]).to_string();
                                                let verdict = s_field(&o, &["verdict"]).replace('_', " ");
                                                let action = s_field(&o, &["action_taken"]).replace('_', " ");
                                                let reason = s_field(&o, &["reason"]).to_string();
                                                view! {
                                                    <tr>
                                                        <td><SensitiveText text=title class="trunc".to_string() /></td>
                                                        <td><span class="badge">{if cat.is_empty() { "—".to_string() } else { cat }}</span></td>
                                                        <td><span class="badge info">{verdict}</span></td>
                                                        <td><span class="badge accent">{action}</span></td>
                                                        <td class="sensitive-text">{reason}</td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                    </div>
                }.into_any()
            }
            MaintKind::Subtitles => {
                let scanned = i_field(&v, &["scanned_files"]);
                let missing = i_field(&v, &["missing_count"]);
                let queued = i_field(&v, &["queued_count"]);
                let ms = i_field(&v, &["duration_ms"]);
                let mut items = arr_field(&v, &["items"]).to_vec();
                items.sort_by_key(|it| arr_field(it, &["missing_languages"]).is_empty());
                view! {
                    <div class="stack">
                        <div class="flex wrap" style="gap:6px;">
                            <span class="badge mono">{format!("Scanned: {scanned}")}</span>
                            <span class={if missing > 0 { "badge warn mono" } else { "badge ok mono" }}>{format!("Missing: {missing}")}</span>
                            <span class="badge mono">{format!("Queued: {queued}")}</span>
                            <span class="badge mono">{format!("{ms} ms")}</span>
                        </div>
                        {if items.is_empty() {
                            view! { <div class="field-hint">"No library media files scanned."</div> }.into_any()
                        } else {
                            view! {
                                <div class="table-wrap" style="max-height:320px;">
                                    <table>
                                        <thead>
                                            <tr>
                                                <th>"File"</th>
                                                <th>"Episode"</th>
                                                <th>"Present"</th>
                                                <th>"Missing Languages"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {items.into_iter().take(100).map(|it| {
                                                let fname = s_field(&it, &["file_name", "path"]).to_string();
                                                let ep = s_field(&it, &["episode_code"]).to_string();
                                                let present_cnt = arr_field(&it, &["present"]).len();
                                                let miss_langs: Vec<String> = arr_field(&it, &["missing_languages"])
                                                    .iter()
                                                    .filter_map(Value::as_str)
                                                    .map(ToString::to_string)
                                                    .collect();
                                                let has_missing = !miss_langs.is_empty();
                                                view! {
                                                    <tr>
                                                        <td><SensitiveText text=fname class="mono trunc".to_string() /></td>
                                                        <td class="mono">{if ep.is_empty() { "—".to_string() } else { ep }}</td>
                                                        <td class="mono">{format!("{present_cnt} track(s)")}</td>
                                                        <td>
                                                            {if has_missing {
                                                                view! { <StatusBadge tone="warn" label=miss_langs.join(", ") /> }.into_any()
                                                            } else {
                                                                view! { <StatusBadge tone="ok" label="Complete".to_string() /> }.into_any()
                                                            }}
                                                        </td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                    </div>
                }.into_any()
            }
            MaintKind::Transcode => {
                let codec = s_field(&v, &["target_codec"]).to_string();
                let total = i_field(&v, &["total_files"]);
                let tjobs = arr_field(&v, &["jobs"]);
                let cow_cnt = tjobs
                    .iter()
                    .filter(|j| b_field(j, &["copy_on_write_required"]))
                    .count();
                let safe_cnt = tjobs.len().saturating_sub(cow_cnt);
                view! {
                    <div class="flex wrap" style="gap:6px;">
                        <span class="badge accent mono">{format!("Target Codec: {codec}")}</span>
                        <span class="badge mono">{format!("Files Evaluated: {total}")}</span>
                        <span class="badge warn mono">{format!("CoW Required: {cow_cnt}")}</span>
                        <span class="badge ok mono">{format!("In-Place Safe: {safe_cnt}")}</span>
                    </div>
                }
                .into_any()
            }
            MaintKind::Integrity => {
                let scanned = i_field(&v, &["scanned"]);
                let total = i_field(&v, &["total_library_files"]);
                let healthy = i_field(&v, &["healthy"]);
                let corrupt = i_field(&v, &["corrupt"]);
                let ms = i_field(&v, &["duration_ms"]);
                let mut results = arr_field(&v, &["results"]).to_vec();
                results.sort_by_key(|r| b_field(r, &["healthy"]));
                view! {
                    <div class="stack">
                        <div class="flex wrap" style="gap:6px;">
                            <span class="badge mono">{format!("Scanned: {scanned}/{total}")}</span>
                            <span class="badge ok mono">{format!("Healthy: {healthy}")}</span>
                            <span class={if corrupt > 0 { "badge danger mono" } else { "badge ok mono" }}>{format!("Corrupt: {corrupt}")}</span>
                            <span class="badge mono">{format!("{ms} ms")}</span>
                        </div>
                        {(!results.is_empty()).then(|| view! {
                            <div class="table-wrap" style="max-height:320px;">
                                <table>
                                    <thead>
                                        <tr>
                                            <th>"Media File"</th>
                                            <th>"Status"</th>
                                            <th>"Detail"</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        {results.into_iter().take(100).map(|r| {
                                            let path = s_field(&r, &["path"]).to_string();
                                            let ok = b_field(&r, &["healthy"]);
                                            let detail = s_field(&r, &["detail"]).to_string();
                                            let reacquire = b_field(&r, &["reacquire_recommended"]);
                                            view! {
                                                <tr>
                                                    <td><SensitiveText text=path class="mono trunc".to_string() /></td>
                                                    <td>
                                                        <StatusBadge
                                                            tone=if ok { "ok" } else { "danger" }
                                                            label=if ok {
                                                                "Healthy".to_string()
                                                            } else if reacquire {
                                                                "Corrupt (Reacquire)".to_string()
                                                            } else {
                                                                "Corrupt".to_string()
                                                            }
                                                        />
                                                    </td>
                                                    <td class="sensitive-text">{detail}</td>
                                                </tr>
                                            }
                                        }).collect_view()}
                                    </tbody>
                                </table>
                            </div>
                        })}
                    </div>
                }.into_any()
            }
        }
    };

    view! {
        <div class="card">
            <div class="card-head">
                <div class="flex wrap" style="gap:8px;">
                    <div class="card-title">{format!("Output: {}", out.label)}</div>
                    <StatusBadge
                        tone=if out.is_dry_run { "info" } else { "accent" }
                        label=if out.is_dry_run { "Dry-Run".to_string() } else { "Live".to_string() }
                    />
                    <StatusBadge tone=tone label=summary_text />
                </div>
                <button
                    class="btn xs ghost"
                    type="button"
                    on:click=move |_| last_maint.set(None)
                >"Dismiss"</button>
            </div>
            {body_view}
            <RawJsonDetails value=raw_clone label="Inspect raw maintenance JSON" />
        </div>
    }.into_any()
}

#[allow(clippy::too_many_arguments)]
fn render_retention_tab(
    app: AppState,
    retention_q: RwSignal<Vec<Value>>,
    retention_rules: RwSignal<Vec<Value>>,
    bundles: RwSignal<Vec<Value>>,
    notifs: RwSignal<Vec<Value>>,
    retention_busy: RwSignal<bool>,
    retention_preview: RwSignal<Option<Value>>,
    exempting_id: RwSignal<Option<String>>,
    syncing_bundle_id: RwSignal<Option<String>>,
    bundle_sync_preview: RwSignal<Option<Value>>,
) -> AnyView {
    view! {
        <div class="stack">
            // Top Retention Action Bar
            <div class="card">
                <div class="ops-header-bar">
                    <div style="min-width:0;flex:1 1 280px;">
                        <div class="card-title">"Retention Evaluation & Execution"</div>
                        <div class="card-sub">
                            "Preview unwatched retention candidates in Dry-Run first; live execution fail-closes on active HnR locks and shared hardlinks (nlink > 1)."
                        </div>
                    </div>
                    <div class="ops-action-bar">
                        <button
                            class="btn sm primary"
                            type="button"
                            disabled=move || retention_busy.get()
                            on:click=move |_| {
                                let _ = retention_busy.try_set(true);
                                spawn_local(async move {
                                    let res = api_post(
                                        "/api/v1/retention/evaluate",
                                        json!({ "dry_run": true }),
                                    )
                                    .await;
                                    let _ = retention_busy.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let _ = retention_preview.try_set(Some(v));
                                            app.toast("ok", "Retention dry-run evaluation complete");
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }
                        >
                            {move || if retention_busy.get() { "Evaluating..." } else { "Preview Retention (Dry-Run)" }}
                        </button>
                        {move || {
                            let rq = retention_q.get();
                            let total_q = rq.len();
                            let due_q = rq
                                .iter()
                                .filter(|r| s_field(r, &["status"]).eq_ignore_ascii_case("queued"))
                                .count();
                            let is_empty = total_q == 0;
                            view! {
                                <button
                                    class="btn sm danger"
                                    type="button"
                                    disabled=is_empty
                                    title=if is_empty {
                                        "Disabled: retention queue is currently empty"
                                    } else {
                                        "Review and execute due retention removals"
                                    }
                                    on:click=move |_| open_retention_confirm(app, total_q, due_q)
                                >
                                    {if total_q > 0 {
                                        format!("Execute Retention (Live · {total_q})")
                                    } else {
                                        "Execute Retention (Live)".to_string()
                                    }}
                                </button>
                            }
                        }}
                    </div>
                </div>
            </div>

            // Retention Dry-Run Evaluation Preview Card
            {move || retention_preview.get().map(|prev| {
                let dry = b_field(&prev, &["dry_run"]);
                let thresh = i_field(&prev, &["threshold_days"]);
                let total_eval = i_field(&prev, &["total_evaluated"]);
                let eligible = i_field(&prev, &["eligible_count"]);
                let blocked = i_field(&prev, &["blocked_by_safety_count"]);
                let cands = arr_field(&prev, &["candidates"]).to_vec();
                let raw_prev = prev.clone();

                view! {
                    <div class="card">
                        <div class="ops-callout info">
                            <div class="stack" style="gap:6px;flex:1;">
                                <div class="flex wrap" style="gap:6px;">
                                    <strong>"Retention Dry-Run Preview"</strong>
                                    <StatusBadge
                                        tone=if dry { "info" } else { "warn" }
                                        label=if dry { "Dry-Run".to_string() } else { "Live Eval".to_string() }
                                    />
                                    <span class="badge mono">{format!("Threshold: {thresh}d")}</span>
                                    <span class="badge mono">{format!("Evaluated: {total_eval}")}</span>
                                    <span class={if eligible > 0 { "badge warn mono" } else { "badge ok mono" }}>{format!("Eligible: {eligible}")}</span>
                                    <span class="badge ok mono">{format!("Safety-Blocked: {blocked}")}</span>
                                </div>
                            </div>
                            <button
                                class="btn xs ghost"
                                type="button"
                                on:click=move |_| retention_preview.set(None)
                            >"Dismiss"</button>
                        </div>

                        {if cands.is_empty() {
                            view! {
                                <div class="field-hint">"No catalog items exceeded the unwatched retention threshold."</div>
                            }.into_any()
                        } else {
                            view! {
                                <div class="table-wrap" style="max-height:300px;">
                                    <table>
                                        <thead>
                                            <tr>
                                                <th>"Title"</th>
                                                <th>"Unwatched"</th>
                                                <th>"Safety"</th>
                                                <th>"Verdict"</th>
                                                <th>"Action"</th>
                                            </tr>
                                        </thead>
                                        <tbody>
                                            {cands.into_iter().take(100).map(|c| {
                                                let title = s_field(&c, &["title", "catalog_item_id"]).to_string();
                                                let days = i_field(&c, &["unwatched_days"]);
                                                let is_elig = b_field(&c, &["eligible"]);
                                                let action = s_field(&c, &["action"]).replace('_', " ");
                                                let safety = c.get("safety");
                                                let hnr = safety.is_some_and(|s| b_field(s, &["hnr_locked"]));
                                                let nlink = safety.map_or(1, |s| i_field(s, &["hardlink_count"]));
                                                let safety_txt = if hnr && nlink > 1 {
                                                    format!("HnR + nlink:{nlink}")
                                                } else if hnr {
                                                    "HnR Locked".to_string()
                                                } else if nlink > 1 {
                                                    format!("Hardlinks nlink:{nlink}")
                                                } else {
                                                    "No Locks".to_string()
                                                };
                                                view! {
                                                    <tr>
                                                        <td><SensitiveText text=title class="trunc".to_string() /></td>
                                                        <td class="mono">{format!("{days}d")}</td>
                                                        <td><span class={if hnr || nlink > 1 { "badge ok" } else { "badge info" }}>{safety_txt}</span></td>
                                                        <td>
                                                            <StatusBadge
                                                                tone=if is_elig { "warn" } else { "ok" }
                                                                label=if is_elig { "Eligible".to_string() } else { "Protected".to_string() }
                                                            />
                                                        </td>
                                                        <td><span class="badge mono">{action}</span></td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                        <RawJsonDetails value=raw_prev label="Inspect raw retention preview JSON" />
                    </div>
                }
            })}

            // Two Clean Cards: Retention Queue (left) & Policy Bundles + Notifications (right)
            <div class="two-col">
                // Left Card: Retention Queue & Rules
                <div class="card">
                    {move || {
                        let rq = retention_q.get();
                        let rules = retention_rules.get();
                        view! {
                            <div class="card-head">
                                <div>
                                    <div class="card-title">{format!("Retention Queue ({})", rq.len())}</div>
                                    <div class="card-sub">
                                        {format!("{} configured retention rule(s)", rules.len())}
                                    </div>
                                </div>
                            </div>

                            {if rq.is_empty() {
                                view! {
                                    <EmptyState
                                        title="Retention queue is currently empty".to_string()
                                        detail="Use Preview Retention (Dry-Run) above to inspect candidate items before queuing."
                                            .to_string()
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <div class="ops-scroll-list">
                                        {rq.into_iter().map(|item| {
                                            let id = s_field(&item, &["id", "catalog_item_id"]).to_string();
                                            let title = s_field(&item, &["title", "catalog_item_id"]).to_string();
                                            let status = s_field(&item, &["status"]).to_string();
                                            let (st_tone, st_lbl) = retention_status_badge(&status);
                                            let elig = short_iso_time(s_field(&item, &["eligible_at"]));
                                            let verdict = item.get("verdict_json");
                                            let reasons = verdict
                                                .map(|vj| {
                                                    arr_field(vj, &["reasons"])
                                                        .iter()
                                                        .filter_map(Value::as_str)
                                                        .collect::<Vec<_>>()
                                                        .join("; ")
                                                })
                                                .unwrap_or_default();
                                            let has_id = !id.is_empty();
                                            let id_clk = id.clone();
                                            let id_dis = id.clone();
                                            let id_txt = id;

                                            view! {
                                                <div class="ops-job-row">
                                                    <div class="row">
                                                        <div class="flex wrap" style="gap:6px;min-width:0;flex:1;">
                                                            <SensitiveText text=title class="trunc".to_string() />
                                                            <StatusBadge tone=st_tone label=st_lbl />
                                                        </div>
                                                        {has_id.then(|| view! {
                                                            <button
                                                                class="btn xs"
                                                                type="button"
                                                                disabled=move || exempting_id.get().as_deref() == Some(id_dis.as_str())
                                                                on:click=move |_| {
                                                                    let rid = id_clk.clone();
                                                                    let _ = exempting_id.try_set(Some(rid.clone()));
                                                                    spawn_local(async move {
                                                                        let res = api_post(
                                                                            &format!("/api/v1/retention/items/{}/exempt", url_encode(&rid)),
                                                                            json!({ "exempt": true }),
                                                                        )
                                                                        .await;
                                                                        let _ = exempting_id.try_set(None);
                                                                        match res {
                                                                            Ok(_) => {
                                                                                app.toast("ok", "Item marked exempt from retention");
                                                                                app.trigger_refresh();
                                                                            }
                                                                            Err(e) => app.toast("danger", e.to_string()),
                                                                        }
                                                                    });
                                                                }
                                                            >
                                                                {move || if exempting_id.get().as_deref() == Some(id_txt.as_str()) { "Exempting..." } else { "Exempt" }}
                                                            </button>
                                                        })}
                                                    </div>
                                                    <div class="field-hint mono">
                                                        {if elig.is_empty() {
                                                            "Eligible: immediate".to_string()
                                                        } else {
                                                            format!("Eligible at: {elig}")
                                                        }}
                                                    </div>
                                                    {(!reasons.is_empty()).then(|| view! {
                                                        <div class="field-hint sensitive-text">{reasons}</div>
                                                    })}
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}

                            {(!rules.is_empty()).then(|| view! {
                                <div class="stack" style="gap:6px;margin-top:4px;">
                                    <div class="field-label">"Configured Retention Rules"</div>
                                    {rules.into_iter().map(|r| {
                                        let rname = s_field(&r, &["name"]).to_string();
                                        let kind = bundle_target_label(s_field(&r, &["media_kind"]));
                                        let days = i_field(&r, &["min_unwatched_days"]);
                                        let grace = i_field(&r, &["grace_days"]);
                                        let enabled = b_field(&r, &["enabled"]);
                                        let dry = b_field(&r, &["dry_run"]);
                                        view! {
                                            <div class="subbox row" style="padding:8px 10px;">
                                                <div style="min-width:0;flex:1;">
                                                    <div style="font-weight:600;">{rname}</div>
                                                    <div class="field-hint mono">{format!("{kind} · >={days}d unwatched · {grace}d grace")}</div>
                                                </div>
                                                <div class="flex" style="gap:4px;">
                                                    {dry.then(|| view! { <span class="badge info">"Dry-Run"</span> })}
                                                    <StatusBadge
                                                        tone=if enabled { "ok" } else { "info" }
                                                        label=if enabled { "Enabled".to_string() } else { "Paused".to_string() }
                                                    />
                                                </div>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            })}
                        }
                    }}
                </div>

                // Right Card: Policy Bundles & Notification Channels
                <div class="card">
                    {move || {
                        let blist = bundles.get();
                        let nlist = notifs.get();
                        view! {
                            <div class="card-head">
                                <div>
                                    <div class="card-title">{format!("Policy Bundles ({})", blist.len())}</div>
                                    <div class="card-sub">"TRaSH Guides / Monarr scoring & quality preset bundles"</div>
                                </div>
                            </div>

                            {if blist.is_empty() {
                                view! {
                                    <EmptyState
                                        title="No policy bundles loaded".to_string()
                                        detail="Enable policy-sync in Settings -> Setup & Modules to inspect quality bundles."
                                            .to_string()
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <div class="ops-scroll-list">
                                        {blist.into_iter().map(|b| {
                                            let spec = b.get("spec");
                                            let prof = b.get("profile");
                                            let id = spec.map_or("", |s| s_field(s, &["id"]));
                                            let id = if id.is_empty() { s_field(&b, &["id"]) } else { id }.to_string();
                                            let name = spec.map_or("", |s| s_field(s, &["name"]));
                                            let name = if name.is_empty() { s_field(&b, &["name", "id"]) } else { name }.to_string();
                                            let source = spec.map_or("", |s| s_field(s, &["source"]));
                                            let target = spec.map_or("", |s| s_field(s, &["target_kind"]));
                                            let target_disp = bundle_target_label(if target.is_empty() { s_field(&b, &["target_kind", "scope"]) } else { target });
                                            let prof_name = spec.map_or("", |s| s_field(s, &["profile_name"]));
                                            let prof_name = if prof_name.is_empty() {
                                                prof.map_or("", |p| s_field(p, &["name"]))
                                            } else {
                                                prof_name
                                            }.to_string();
                                            let revision = spec.map_or("", |s| s_field(s, &["revision"])).to_string();
                                            let synced_rev = s_field(&b, &["synced_revision"]).to_string();
                                            let drift = b_field(&b, &["drift_detected"]);
                                            let rule_cnt = {
                                                let sc = spec.map_or(0, |s| i_field(s, &["custom_format_count"]));
                                                if sc > 0 {
                                                    sc as usize
                                                } else if let Some(p) = prof {
                                                    arr_field(p, &["custom_formats"]).len()
                                                } else {
                                                    i_field(&b, &["rule_count"]).max(0) as usize
                                                }
                                            };
                                            let (st_tone, st_lbl) = if !synced_rev.is_empty() && !drift {
                                                ("ok", format!("Synced · {synced_rev}"))
                                            } else if !synced_rev.is_empty() && drift {
                                                ("warn", "Drift Detected".to_string())
                                            } else {
                                                ("info", "Available Preset".to_string())
                                            };

                                            let desc = if !prof_name.is_empty() && !source.is_empty() {
                                                format!("{source} · Profile: {prof_name}")
                                            } else if !prof_name.is_empty() {
                                                format!("Profile: {prof_name}")
                                            } else {
                                                s_field(&b, &["description"]).to_string()
                                            };

                                            let bid_clk = id.clone();
                                            let bid_dis = id.clone();
                                            let bid_txt = id.clone();

                                            view! {
                                                <div class="ops-job-row">
                                                    <div class="row">
                                                        <div class="flex wrap" style="gap:6px;min-width:0;flex:1;">
                                                            <strong>{name}</strong>
                                                            <span class="badge accent">{target_disp}</span>
                                                            <span class="badge mono">{format!("{rule_cnt} rules")}</span>
                                                            {(!revision.is_empty()).then(|| view! {
                                                                <span class="badge mono">{format!("v{revision}")}</span>
                                                            })}
                                                        </div>
                                                        <div class="flex wrap" style="gap:6px;">
                                                            <StatusBadge tone=st_tone label=st_lbl />
                                                            {(!id.is_empty()).then(|| view! {
                                                                <button
                                                                    class="btn xs"
                                                                    type="button"
                                                                    disabled=move || syncing_bundle_id.get().as_deref() == Some(bid_dis.as_str())
                                                                    on:click=move |_| {
                                                                        let bid = bid_clk.clone();
                                                                        let _ = syncing_bundle_id.try_set(Some(bid.clone()));
                                                                        spawn_local(async move {
                                                                            let res = api_post(
                                                                                "/api/v1/policy/sync",
                                                                                json!({ "bundle_id": bid, "dry_run": true }),
                                                                            )
                                                                            .await;
                                                                            let _ = syncing_bundle_id.try_set(None);
                                                                            match res {
                                                                                Ok(v) => {
                                                                                    let _ = bundle_sync_preview.try_set(Some(v));
                                                                                    app.toast("ok", "Policy dry-run preview ready");
                                                                                }
                                                                                Err(e) => app.toast("danger", e.to_string()),
                                                                            }
                                                                        });
                                                                    }
                                                                >
                                                                    {move || if syncing_bundle_id.get().as_deref() == Some(bid_txt.as_str()) { "Previewing..." } else { "Dry-Run Sync" }}
                                                                </button>
                                                            })}
                                                        </div>
                                                    </div>
                                                    {(!desc.is_empty()).then(|| view! {
                                                        <div class="field-hint">{desc}</div>
                                                    })}
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}

                            {bundle_sync_preview.get().map(|sp| {
                                let bname = s_field(&sp, &["profile_name", "bundle_id"]).to_string();
                                let sum = s_field(&sp, &["drift_summary"]).to_string();
                                let cf_cnt = i_field(&sp, &["custom_format_count"]);
                                view! {
                                    <div class="ops-callout info">
                                        <div style="flex:1;min-width:0;">
                                            <strong>{format!("Bundle Dry-Run: {bname}")}</strong>
                                            <div class="field-hint">{format!("{cf_cnt} custom formats · {sum}")}</div>
                                        </div>
                                        <button
                                            class="btn xs ghost"
                                            type="button"
                                            on:click=move |_| bundle_sync_preview.set(None)
                                        >"Dismiss"</button>
                                    </div>
                                }
                            })}

                            <div class="stack" style="gap:6px;margin-top:4px;">
                                <div class="field-label">{format!("Notification Channels ({})", nlist.len())}</div>
                                {if !app.is_module_running("notifications") {
                                    view! { <div class="field-hint">"Notifications module is disabled."</div> }.into_any()
                                } else if nlist.is_empty() {
                                    view! { <div class="field-hint">"No notification channels configured."</div> }.into_any()
                                } else {
                                    view! {
                                        <div class="stack" style="gap:6px;">
                                            {nlist.into_iter().map(|ch| {
                                                let cname = s_field(&ch, &["name", "id"]).to_string();
                                                let ckind = s_field(&ch, &["kind"]).to_string();
                                                let enabled = b_field(&ch, &["enabled"]);
                                                let err = s_field(&ch, &["last_error"]).to_string();
                                                view! {
                                                    <div class="subbox row" style="padding:8px 10px;">
                                                        <div style="min-width:0;flex:1;">
                                                            <div class="flex wrap" style="gap:6px;">
                                                                <SensitiveText text=cname />
                                                                {(!ckind.is_empty()).then(|| view! {
                                                                    <span class="badge mono">{ckind}</span>
                                                                })}
                                                            </div>
                                                            {(!err.is_empty()).then(|| view! {
                                                                <div class="field-hint sensitive-text" style="color:var(--danger-fg);">{err}</div>
                                                            })}
                                                        </div>
                                                        <StatusBadge
                                                            tone=if enabled { "ok" } else { "info" }
                                                            label=if enabled { "Enabled".to_string() } else { "Disabled".to_string() }
                                                        />
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }}
                            </div>
                        }
                    }}
                </div>
            </div>
        </div>
    }.into_any()
}
