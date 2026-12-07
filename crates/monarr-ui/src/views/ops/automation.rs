use super::ops_kit as ok;
use crate::api::{
    api_get, api_post, arr_field, b_field, fmt_bytes, i_field, s_field, short_iso_time, url_encode,
};
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::state::{AppState, DangerConfirmReq};
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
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
struct IrcState {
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
}

#[derive(Clone, Copy)]
struct WorkerState {
    app: AppState,
    jobs: RwSignal<Vec<Value>>,
    job_status_filter: RwSignal<String>,
    job_search: RwSignal<String>,
    busy_job_id: RwSignal<Option<String>>,
    retrying_bulk: RwSignal<bool>,
}

#[derive(Clone, Copy)]
struct MaintState {
    app: AppState,
    jobs: RwSignal<Vec<Value>>,
    maint_busy: RwSignal<Option<&'static str>>,
    last_maint: RwSignal<Option<MaintOutput>>,
    transcode_jobs: RwSignal<Vec<Value>>,
}

impl MaintState {
    fn run(self, kind: MaintKind, ep: &'static str, body: Value, lbl: &'static str, is_dry: bool) {
        self.maint_busy.set(Some(lbl));
        spawn_local(async move {
            let res = api_post(ep, body).await;
            let _ = self.maint_busy.try_set(None);
            match res {
                Ok(v) => {
                    if kind == MaintKind::Transcode {
                        let _ = self
                            .transcode_jobs
                            .try_set(arr_field(&v, &["jobs"]).to_vec());
                    }
                    let _ = self.last_maint.try_set(Some(MaintOutput {
                        kind,
                        label: lbl.to_string(),
                        is_dry_run: is_dry,
                        data: v,
                    }));
                    self.app.toast("ok", format!("{lbl} complete"));
                }
                Err(e) => self.app.toast("danger", e.to_string()),
            }
        });
    }
}

#[derive(Clone, Copy)]
struct RetentionState {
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
}

fn tab_btn_kids(
    selected: Box<dyn Fn() -> bool + Send + Sync>,
    style: &'static str,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let sel = Arc::new(selected);
    let s1 = sel.clone();
    view! {
        <button
            type="button"
            role="tab"
            style=style
            aria-selected=move || if s1() { "true" } else { "false" }
            class=move || if sel() { "seg-btn active" } else { "seg-btn" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

fn btn_dyn_title(
    cls: &'static str,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    title: Box<dyn Fn() -> &'static str + Send + Sync>,
    label: Box<dyn Fn() -> String + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    view! {
        <button
            class=cls
            type="button"
            disabled=disabled
            title=title
            on:click=move |_| on_click()
        >{move || label()}</button>
    }
    .into_any()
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

fn filter_announces(all_ann: &[Value], df: &str, q: &str) -> Vec<Value> {
    all_ann
        .iter()
        .filter(|ann| {
            if df != "all" {
                let dec = s_field(ann, &["decision"]).to_ascii_lowercase();
                let matches_dec = match df {
                    "matched" => {
                        matches!(
                            dec.as_str(),
                            "matched" | "snatched" | "accepted" | "grabbed"
                        )
                    }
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
            title.contains(q) || tracker.contains(q) || cat.contains(q) || reason.contains(q)
        })
        .cloned()
        .collect()
}

fn filter_jobs(all_jobs: &[Value], cur_filter: &str, q: &str) -> Vec<Value> {
    all_jobs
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
            kind.contains(q)
                || hkind.contains(q)
                || mod_id.contains(q)
                || target.contains(q)
                || err.contains(q)
        })
        .cloned()
        .collect()
}

#[component]
pub fn AutomationWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();

    let active_tab = RwSignal::new(AutoSubTab::Irc);

    // Core hydrated telemetry state
    let racer_st = hk::sig_null();
    let racer_announces = hk::sig_vals();
    let racer_networks = hk::sig_vals();
    let racer_filters = hk::sig_vals();
    let jobs = hk::sig_vals();
    let retention_q = hk::sig_vals();
    let retention_rules = hk::sig_vals();
    let bundles = hk::sig_vals();
    let notifs = hk::sig_vals();

    // Tab 1: IRC state
    let irc_search = hk::sig_str("");
    let irc_decision_filter = hk::sig_str("all");
    let selected_channel = RwSignal::new(Option::<String>::None);
    let replaying_id = RwSignal::new(Option::<String>::None);
    let reconnecting_net = RwSignal::new(Option::<String>::None);

    // Tab 2: Worker queue state
    let job_status_filter = hk::sig_str("all");
    let job_search = hk::sig_str("");
    let busy_job_id = RwSignal::new(Option::<String>::None);
    let retrying_bulk = hk::sig_bool(false);

    // Tab 3: Maintenance state
    let maint_busy = RwSignal::new(Option::<&'static str>::None);
    let last_maint = RwSignal::new(Option::<MaintOutput>::None);
    let transcode_jobs = hk::sig_vals();

    // Tab 4: Retention & policy state
    let retention_busy = hk::sig_bool(false);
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

    let irc_state = IrcState {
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
    };
    let worker_state = WorkerState {
        app,
        jobs,
        job_status_filter,
        job_search,
        busy_job_id,
        retrying_bulk,
    };
    let maint_state = MaintState {
        app,
        jobs,
        maint_busy,
        last_maint,
        transcode_jobs,
    };
    let retention_state = RetentionState {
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
    };

    // Top 4-Card Health Summary KPI Strip
    let kpi_strip = k::dyn_v(Box::new(move || {
        let mods_empty = app.modules.get().is_empty();
        let st = racer_st.get();
        let filters_cnt = {
            let fc = i_field(&st, &["filter_count"]);
            if fc > 0 {
                fc as usize
            } else {
                racer_filters.get().len()
            }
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
                format!(
                    "{} running · {} queued · {} total",
                    jc.running, jc.queued, jc.total
                ),
            )
        } else if jc.retry_wait > 0 {
            (
                format!("{} retry wait", jc.retry_wait),
                "warn",
                format!(
                    "{} running · {} queued · {} total",
                    jc.running, jc.queued, jc.total
                ),
            )
        } else if jc.running > 0 || jc.queued > 0 {
            (
                format!("{} active", jc.running + jc.queued),
                "accent",
                format!(
                    "{} running · {} queued · {} done",
                    jc.running, jc.queued, jc.done
                ),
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

        k::div(
            "kpi-grid",
            vec![
                hk::kpi_tone("IRC Announcer", irc_val, irc_detail, irc_tone),
                hk::kpi_tone("Worker Queue", wq_val, wq_detail, wq_tone),
                hk::kpi_tone("Maintenance & Hygiene", maint_val, maint_detail, maint_tone),
                hk::kpi_tone("Retention & Policies", ret_val, ret_detail, ret_tone),
            ],
        )
    }));

    // Segmented Sub-Tab Header Bar
    let header_bar = k::div(
        "ops-header-bar",
        vec![
            hk::div_role(
                "segmented",
                "",
                "tablist",
                "Automation & IRC workspaces",
                vec![
                    ok::tab_btn_dyn(
                        Box::new(move || active_tab.get() == AutoSubTab::Irc),
                        Box::new(|| "IRC Monitor & Filters".to_string()),
                        Box::new(move || active_tab.set(AutoSubTab::Irc)),
                    ),
                    tab_btn_kids(
                        Box::new(move || active_tab.get() == AutoSubTab::Worker),
                        "display:inline-flex;align-items:center;gap:6px;",
                        Box::new(move || active_tab.set(AutoSubTab::Worker)),
                        vec![
                            ok::span_dyn(
                                "",
                                Box::new(move || format!("Worker Queue ({})", jobs.get().len())),
                            ),
                            k::dyn_v(Box::new(move || {
                                let jc = JobCounts::from_jobs(&jobs.get());
                                let wf = jc.waiting_or_failed();
                                if wf > 0 {
                                    let cls = if jc.failed > 0 {
                                        "badge danger mono"
                                    } else {
                                        "badge warn mono"
                                    };
                                    k::span(cls, format!("{wf} attn"))
                                } else {
                                    sk::empty()
                                }
                            })),
                        ],
                    ),
                    ok::tab_btn_dyn(
                        Box::new(move || active_tab.get() == AutoSubTab::Maintenance),
                        Box::new(|| "Maintenance & Hygiene".to_string()),
                        Box::new(move || active_tab.set(AutoSubTab::Maintenance)),
                    ),
                    ok::tab_btn_dyn(
                        Box::new(move || active_tab.get() == AutoSubTab::Retention),
                        Box::new(|| "Retention & Policies".to_string()),
                        Box::new(move || active_tab.set(AutoSubTab::Retention)),
                    ),
                ],
            ),
            k::div(
                "ops-action-bar",
                vec![sk::btn_icon(
                    "btn sm",
                    IconKind::Refresh,
                    14,
                    "Refresh",
                    move || app.trigger_refresh(),
                )],
            ),
        ],
    );

    // Active Tab Body
    let tab_body = k::dyn_v(Box::new(move || match active_tab.get() {
        AutoSubTab::Irc => render_irc_tab(irc_state),
        AutoSubTab::Worker => render_worker_tab(worker_state),
        AutoSubTab::Maintenance => render_maintenance_tab(maint_state),
        AutoSubTab::Retention => render_retention_tab(retention_state),
    }));

    k::div("page-wrap", vec![kpi_strip, header_bar, tab_body])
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

fn render_irc_tab(s: IrcState) -> AnyView {
    let IrcState {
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
    } = s;

    let module_banner = k::dyn_v(Box::new(move || {
        let mods_empty = app.modules.get().is_empty();
        if !mods_empty && !app.is_module_compiled("racer") {
            return hk::div_role(
                "ops-callout warn",
                "",
                "alert",
                "",
                vec![k::div(
                    "",
                    vec![
                        k::strong("IRC Racer Module Not Compiled".to_string()),
                        k::div_text(
                            "field-hint",
                            "Rebuild with the racer feature enabled to connect to tracker IRC announce channels.".to_string(),
                        ),
                    ],
                )],
            );
        }
        if !mods_empty && !app.module_active("racer") {
            return hk::div_role(
                "ops-callout info",
                "",
                "status",
                "",
                vec![k::div(
                    "",
                    vec![
                        k::strong("IRC Announcer Disabled".to_string()),
                        k::div_text(
                            "field-hint",
                            "Enable the racer module in Settings -> Setup & Modules to monitor IRC announce channels and filters.".to_string(),
                        ),
                    ],
                )],
            );
        }
        sk::empty()
    }));

    // Human-Readable IRC Status Strip
    let status_strip = k::div(
        "card",
        vec![k::dyn_v(Box::new(move || {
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
                if fc > 0 {
                    fc as usize
                } else {
                    racer_filters.get().len()
                }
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

            let mut stack_kids = vec![k::div(
                "row",
                vec![
                    k::div(
                        "flex wrap",
                        vec![
                            sk::status_badge(
                                if mod_enabled { "ok" } else { "info" },
                                if mod_enabled {
                                    "Module: Enabled".to_string()
                                } else {
                                    "Module: Disabled".to_string()
                                },
                            ),
                            sk::status_badge(mode_tone, mode_lbl),
                            sk::status_badge(guard_tone, guard_lbl),
                        ],
                    ),
                    k::div(
                        "flex wrap",
                        vec![
                            k::span("badge mono", format!("Outbound Sent: {outbound_sent}")),
                            k::span("badge mono", format!("Staged Secrets: {staged_secrets}")),
                            k::span("badge mono", format!("Definitions: {defs_count}")),
                            k::span("badge mono", format!("Filters: {filter_count}")),
                        ],
                    ),
                ],
            )];
            if !net_ks.is_empty() {
                let ks_badges: Vec<AnyView> = net_ks
                    .into_iter()
                    .map(|(net, reason)| {
                        k::span("badge danger sensitive-text", format!("{net}: {reason}"))
                    })
                    .collect();
                stack_kids.push(k::div(
                    "ops-callout danger",
                    vec![sk::el_s(
                        "stack",
                        "gap:4px;",
                        vec![
                            k::strong("Network Kill Switches Active".to_string()),
                            k::div("flex wrap", ks_badges),
                        ],
                    )],
                ));
            }
            k::div("stack", stack_kids)
        }))],
    );

    // Left Card: Recent Announces
    let announces_head = k::dyn_v(Box::new(move || {
        let st = racer_st.get();
        let db_ann = racer_announces.get();
        let live_ann = arr_field(&st, &["recent_announces"]);
        let all_ann = merge_announces(&db_ann, live_ann);
        let q = irc_search.get().trim().to_ascii_lowercase();
        let df = irc_decision_filter.get();
        let filtered_len = filter_announces(&all_ann, &df, &q).len();

        k::div(
            "card-head",
            vec![k::div(
                "",
                vec![
                    k::div_text(
                        "card-title",
                        format!("Recent Announces ({})", all_ann.len()),
                    ),
                    k::div_text(
                        "card-sub",
                        format!("Showing {filtered_len} matching announces"),
                    ),
                ],
            )],
        )
    }));

    let decision_chips: Vec<AnyView> = [
        ("all", "All"),
        ("matched", "Matched"),
        ("rejected", "Rejected"),
    ]
    .into_iter()
    .map(|(key, lbl)| {
        hk::chip_btn_dyn(
            Box::new(move || irc_decision_filter.get() == key),
            Box::new(move || lbl.to_string()),
            Box::new(move || irc_decision_filter.set(key.to_string())),
        )
    })
    .collect();

    let announces_filter_bar = k::div(
        "ops-filter-bar",
        vec![
            k::div("chip-bar", decision_chips),
            sk::input_sig(
                "search",
                "",
                "",
                "Filter announces or tracker...",
                irc_search,
            ),
        ],
    );

    let announces_list = k::dyn_v(Box::new(move || {
        let st = racer_st.get();
        let db_ann = racer_announces.get();
        let live_ann = arr_field(&st, &["recent_announces"]);
        let all_ann = merge_announces(&db_ann, live_ann);
        let q = irc_search.get().trim().to_ascii_lowercase();
        let df = irc_decision_filter.get();
        let filtered = filter_announces(&all_ann, &df, &q);

        if all_ann.is_empty() {
            return sk::empty_state(
                "No IRC announces observed yet",
                "Incoming announces from joined IRC channels will stream here automatically.",
            );
        }
        if filtered.is_empty() {
            return sk::empty_state(
                "No announces match your filter",
                "Clear the search box or switch decision filter to view all observed releases.",
            );
        }

        let rows: Vec<AnyView> = filtered
            .into_iter()
            .map(|ann| {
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

                let mut left_badges =
                    vec![k::span("badge accent mono", format_tracker_label(&tracker))];
                if !decision.is_empty() {
                    left_badges.push(sk::status_badge(dec_tone, dec_lbl));
                }
                if is_fl {
                    left_badges.push(k::span("badge ok", "Freeleech".to_string()));
                }
                if !category.is_empty() {
                    left_badges.push(k::span("badge", category));
                }

                let mut right_items = Vec::new();
                if !ts.is_empty() {
                    right_items.push(k::span("mono field-hint", ts));
                }
                if !id.is_empty() {
                    let id_d = id.clone();
                    let id_c = id;
                    right_items.push(hk::btn_busy_lbl(
                        "btn xs",
                        "Replay",
                        "Replaying...",
                        Box::new(move || replaying_id.get().as_deref() == Some(id_d.as_str())),
                        Box::new(move || {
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
                        }),
                    ));
                }

                let mut row_kids = vec![
                    k::div(
                        "row",
                        vec![
                            sk::el_s("flex wrap", "gap:6px;", left_badges),
                            sk::el_s("flex wrap", "gap:6px;", right_items),
                        ],
                    ),
                    sk::el_s(
                        "",
                        "font-weight:600;",
                        vec![k::span("sensitive-text trunc", title)],
                    ),
                ];

                if size_bytes > 0
                    || !channel.is_empty()
                    || !filter_name.is_empty()
                    || !rej.is_empty()
                {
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
                    let mut meta_kids: Vec<AnyView> = vec![meta.join(" · ").into_any()];
                    if !rej.is_empty() {
                        let rej_txt = if meta.is_empty() {
                            rej
                        } else {
                            format!(" · {rej}")
                        };
                        meta_kids.push(k::span("", rej_txt));
                    }
                    row_kids.push(k::div("field-hint sensitive-text", meta_kids));
                }

                k::div("ops-job-row", row_kids)
            })
            .collect();

        k::div("ops-scroll-list", rows)
    }));

    let left_card = k::div(
        "card",
        vec![announces_head, announces_filter_bar, announces_list],
    );

    // Right Card: Channel Transcripts, Networks, Filters & Outbound Audit
    let transcripts_view = k::dyn_v(Box::new(move || {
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
            return k::div(
                "subbox",
                vec![
                    k::div_text("field-label", "Channel Transcripts".to_string()),
                    sk::div_ts(
                        "field-hint",
                        "margin-top:4px;",
                        "No IRC channel transcripts recorded yet.".to_string(),
                    ),
                ],
            );
        }

        let keys: Vec<String> = transcripts.keys().cloned().collect();
        let active_key = match selected_channel.get() {
            Some(cur) if transcripts.contains_key(&cur) => cur,
            _ => keys.first().cloned().unwrap_or_default(),
        };
        let active_lines = transcripts.get(&active_key).cloned().unwrap_or_default();
        let active_text = format_transcript_lines(&active_lines);

        let chips: Vec<AnyView> = keys
            .iter()
            .map(|key| {
                let count = transcripts.get(key).map_or(0, Vec::len);
                let lbl = format_channel_chip_label(key, count);
                let is_act = *key == active_key;
                let k_click = key.clone();
                sk::btn_s(
                    if is_act { "chip active" } else { "chip" },
                    lbl,
                    move || selected_channel.set(Some(k_click.clone())),
                )
            })
            .collect();

        sk::el_s(
            "stack",
            "gap:8px;",
            vec![
                k::div(
                    "row",
                    vec![
                        k::span(
                            "field-label",
                            format!("Channel Transcripts ({})", keys.len()),
                        ),
                        k::span("badge mono", format!("{} line(s)", active_lines.len())),
                    ],
                ),
                k::div("chip-bar", chips),
                hk::pre_dyn(
                    "ops-detail-pre sensitive-text",
                    "",
                    Box::new(move || active_text.clone()),
                ),
            ],
        )
    }));

    let networks_view = k::dyn_v(Box::new(move || {
        let st = racer_st.get();
        let tel_list = arr_field(&st, &["networks"]);
        let db_nets = racer_networks.get();
        let net_ks_map = st.get("network_kill_switches").and_then(Value::as_object);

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
            let err = tel
                .map(|t| s_field(t, &["last_error"]).to_string())
                .unwrap_or_default();

            seen_names.insert(name.to_ascii_lowercase());
            seen_names.insert(format!(
                "{}:{}",
                server.to_ascii_lowercase(),
                nick.to_ascii_lowercase()
            ));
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
            let sig_key = format!(
                "{}:{}",
                server.to_ascii_lowercase(),
                nick.to_ascii_lowercase()
            );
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
            let disp_name = if preset.is_empty() {
                server.clone()
            } else {
                format_tracker_label(&preset)
            };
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

        let mut stack_kids = vec![k::div_text(
            "field-label",
            format!("IRC Networks ({})", rows.len()),
        )];
        if rows.is_empty() {
            stack_kids.push(k::div_text(
                "field-hint",
                "No IRC networks configured.".to_string(),
            ));
        } else {
            stack_kids.extend(rows.into_iter().map(|net| {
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
                let target_id = if net.id.is_empty() {
                    net.name.clone()
                } else {
                    net.id
                };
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
                let net_endpoint = format!(
                    "{}@{}:{} · {joined_summary}",
                    net.nick, net.server, net.port
                );

                let reconnect_btn = hk::btn_busy_dis(
                    if ks { "btn xs warning" } else { "btn xs" },
                    if ks { "Ack & Reconnect" } else { "Reconnect" },
                    "Reconnecting...",
                    Box::new(move || reconnecting_net.get().as_deref() == Some(tid_txt.as_str())),
                    Box::new(move || {
                        !enabled || reconnecting_net.get().as_deref() == Some(tid_dis.as_str())
                    }),
                    Box::new(move || {
                        let nid = tid_btn.clone();
                        if ks {
                            app.danger_confirm.set(Some(DangerConfirmReq {
                                title: format!(
                                    "Acknowledge Kill-Switch & Reconnect — {name_for_modal}"
                                ),
                                subtitle: "Clears per-network kill-switch flag and reconnects IRC supervisor".to_string(),
                                blast_summary: "Only reconnect after verifying email-bridge/outbound guard rules are safe."
                                    .to_string(),
                                confirm_label: "Ack & Reconnect".to_string(),
                                ack_label: None,
                                endpoint: format!(
                                    "/api/v1/racer/networks/{}/reconnect",
                                    url_encode(&nid)
                                ),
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
                    }),
                );

                let mut row_kids = vec![
                    k::div(
                        "row",
                        vec![
                            sk::el_s(
                                "flex wrap",
                                "gap:6px;",
                                vec![
                                    sk::strong_cls("sensitive-text", net.name),
                                    sk::status_badge(tone, st_lbl),
                                ],
                            ),
                            reconnect_btn,
                        ],
                    ),
                    k::div_text("field-hint mono sensitive-text", net_endpoint),
                ];
                if !err.is_empty() {
                    row_kids.push(sk::div_ts(
                        "field-hint sensitive-text",
                        "color:var(--danger-fg);",
                        err,
                    ));
                }
                k::div("ops-job-row", row_kids)
            }));
        }

        sk::el_s("stack", "gap:6px;", stack_kids)
    }));

    let filters_view = k::dyn_v(Box::new(move || {
        let flts = racer_filters.get();
        let flts_len = flts.len();
        let body = if flts.is_empty() {
            k::div_text(
                "field-hint",
                "No autobrr/racer filters configured.".to_string(),
            )
        } else {
            let rows: Vec<AnyView> = flts
                .into_iter()
                .map(|f| {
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
                    let mut left =
                        vec![sk::div_ts("trunc sensitive-text", "font-weight:600;", name)];
                    if !meta.is_empty() {
                        left.push(k::div_text(
                            "field-hint mono trunc sensitive-text",
                            meta.join(" · "),
                        ));
                    }
                    sk::el_s(
                        "subbox row",
                        "padding:8px 10px;",
                        vec![
                            sk::el_s("", "min-width:0;flex:1;", left),
                            sk::status_badge(
                                if enabled { "ok" } else { "info" },
                                if enabled {
                                    "Enabled".to_string()
                                } else {
                                    "Paused".to_string()
                                },
                            ),
                        ],
                    )
                })
                .collect();
            sk::el_s("stack", "gap:6px;", rows)
        };

        sk::el_s(
            "stack",
            "gap:6px;",
            vec![
                k::div_text("field-label", format!("Announce Filters ({flts_len})")),
                body,
            ],
        )
    }));

    let audit_view = k::dyn_v(Box::new(move || {
        let st = racer_st.get();
        let audit = arr_field(&st, &["outbound_audit"]).to_vec();
        let count = audit.len();
        let body = if audit.is_empty() {
            k::div_text(
                "field-hint",
                "0 email-authorized IRC replies sent.".to_string(),
            )
        } else {
            let rows: Vec<AnyView> = audit
                .into_iter()
                .take(10)
                .map(|a| {
                    let at = short_iso_time(s_field(&a, &["at"]));
                    let net = s_field(&a, &["network"]).to_string();
                    let target = s_field(&a, &["target"]).to_string();
                    let sender = s_field(&a, &["sender_email"]).to_string();
                    let preview = s_field(&a, &["preview"]).to_string();
                    let mut kids = vec![
                        k::div(
                            "row",
                            vec![
                                hk::span_ex(
                                    "mono sensitive-text",
                                    "font-size:12px;font-weight:600;",
                                    String::new(),
                                    format!("{net} -> {target}"),
                                ),
                                k::span("mono field-hint", at),
                            ],
                        ),
                        k::div_text("field-hint sensitive-text", format!("Auth: {sender}")),
                    ];
                    if !preview.is_empty() {
                        kids.push(sk::div_ts(
                            "mono trunc sensitive-text",
                            "font-size:12px;",
                            preview,
                        ));
                    }
                    sk::el_s("subbox stack", "padding:8px 10px;gap:3px;", kids)
                })
                .collect();
            sk::el_s("stack", "gap:6px;", rows)
        };

        sk::el_s(
            "stack",
            "gap:6px;",
            vec![
                k::div_text("field-label", format!("Outbound Reply Audit ({count})")),
                body,
            ],
        )
    }));

    let right_card = k::div(
        "card",
        vec![
            k::div_text("card-title", "Channel Transcripts & Networks".to_string()),
            transcripts_view,
            networks_view,
            filters_view,
            audit_view,
        ],
    );

    let raw_json = k::dyn_v(Box::new(move || {
        hk::raw_json(racer_st.get(), "Inspect raw IRC announcer JSON")
    }));

    k::div(
        "stack",
        vec![
            module_banner,
            status_strip,
            k::div("ops-split-grid", vec![left_card, right_card]),
            raw_json,
        ],
    )
}

fn render_worker_tab(s: WorkerState) -> AnyView {
    let WorkerState {
        app,
        jobs,
        job_status_filter,
        job_search,
        busy_job_id,
        retrying_bulk,
    } = s;

    k::dyn_v(Box::new(move || {
        if !app.has_postprocess_worker() {
            return k::div(
                "card",
                vec![sk::empty_state(
                    "Post-process worker inactive",
                    "Enable media-subtitles, media-feeds, collections, media-server, transcode, or integrity.",
                )],
            );
        }

        let head = k::dyn_v(Box::new(move || {
            let all_jobs = jobs.get();
            let jc = JobCounts::from_jobs(&all_jobs);
            let cur_filter = job_status_filter.get();
            let q = job_search.get().trim().to_ascii_lowercase();
            let filtered_len = filter_jobs(&all_jobs, &cur_filter, &q).len();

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

            let mut head_kids = vec![k::div(
                "",
                vec![
                    k::div_text(
                        "card-title",
                        format!("Background Post-Process Worker Queue ({})", jc.total),
                    ),
                    k::div_text(
                        "card-sub",
                        format!(
                            "Showing {filtered_len} of {} jobs · sorted by priority & schedule",
                            jc.total
                        ),
                    ),
                ],
            )];
            if retryable_cnt > 0 {
                let ids = retryable_ids;
                head_kids.push(sk::btn_dyn(
                    move || "btn sm primary",
                    move || retrying_bulk.get(),
                    move || {
                        if retrying_bulk.get() {
                            "Retrying...".to_string()
                        } else {
                            format!("Retry Waiting/Failed ({retryable_cnt})")
                        }
                    },
                    move || {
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
                                app.toast(
                                    "warn",
                                    format!("Requeued {ok} job(s); {err_cnt} failed"),
                                );
                            }
                            app.trigger_refresh();
                        });
                    },
                ));
            }
            k::div("card-head", head_kids)
        }));

        let chips_view = k::dyn_v(Box::new(move || {
            let jc = JobCounts::from_jobs(&jobs.get());
            let chips = [
                ("all", format!("All ({})", jc.total)),
                ("running", format!("Running ({})", jc.running)),
                ("queued", format!("Queued ({})", jc.queued)),
                ("retry_wait", format!("Retry Wait ({})", jc.retry_wait)),
                ("failed", format!("Failed ({})", jc.failed)),
                ("done", format!("Done ({})", jc.done)),
            ];
            let btns: Vec<AnyView> = chips
                .into_iter()
                .map(|(key, lbl)| {
                    hk::chip_btn_dyn(
                        Box::new(move || job_status_filter.get() == key),
                        Box::new(move || lbl.clone()),
                        Box::new(move || job_status_filter.set(key.to_string())),
                    )
                })
                .collect();
            k::div("chip-bar", btns)
        }));

        let filter_bar = k::div(
            "ops-filter-bar",
            vec![
                chips_view,
                sk::input_sig(
                    "search",
                    "",
                    "",
                    "Filter jobs, files, errors, or modules...",
                    job_search,
                ),
            ],
        );

        let list = k::dyn_v(Box::new(move || {
            let all_jobs = jobs.get();
            let cur_filter = job_status_filter.get();
            let q = job_search.get().trim().to_ascii_lowercase();
            let filtered = filter_jobs(&all_jobs, &cur_filter, &q);

            if all_jobs.is_empty() {
                return sk::empty_state(
                    "No background jobs queued",
                    "Subtitle fetches, transcodes, collection syncs, and integrity checks appear here.",
                );
            }
            if filtered.is_empty() {
                return sk::empty_state(
                    "No jobs match current filter",
                    "Adjust the status chip or search query above.",
                );
            }

            let rows: Vec<AnyView> = filtered
                .into_iter()
                .map(|j| {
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
                    let show_next_retry =
                        matches!(st_bucket, "retry_wait" | "queued") && !next_run.is_empty();

                    let err_cls = if st_bucket == "failed" {
                        "ops-callout danger"
                    } else {
                        "ops-callout warn"
                    };

                    let mut left_badges = vec![k::strong(humanize_job_kind(&kind))];
                    if !mod_id.is_empty() {
                        left_badges.push(k::span("badge mono", mod_id));
                    }
                    left_badges.push(sk::status_badge(st_tone, st_lbl));
                    if dry_run {
                        left_badges.push(k::span("badge info", "Dry-Run".to_string()));
                    }

                    let mut action_btns = Vec::new();
                    if is_tc {
                        let jid_tc = id.clone();
                        action_btns.push(sk::btn_dyn(
                            move || "btn xs danger",
                            move || !app.is_module_running("transcode"),
                            move || "Execute (Live)".to_string(),
                            move || {
                                open_transcode_confirm(
                                    app,
                                    json!({ "job_id": jid_tc.clone(), "dry_run": false }),
                                );
                            },
                        ));
                    }

                    let id_retry_txt = id.clone();
                    let id_retry_dis = id.clone();
                    let id_retry_clk = id.clone();
                    action_btns.push(hk::btn_busy_dis(
                        "btn xs",
                        "Retry",
                        "Working...",
                        Box::new(move || {
                            busy_job_id.get().as_deref() == Some(id_retry_txt.as_str())
                        }),
                        Box::new(move || {
                            st_bucket == "running"
                                || busy_job_id.get().as_deref() == Some(id_retry_dis.as_str())
                        }),
                        Box::new(move || {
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
                        }),
                    ));

                    if can_cancel {
                        let id_cancel_dis = id.clone();
                        let id_cancel_clk = id;
                        action_btns.push(hk::btn_busy_lbl(
                            "btn xs ghost",
                            "Cancel",
                            "Working...",
                            Box::new(move || {
                                busy_job_id.get().as_deref() == Some(id_cancel_dis.as_str())
                            }),
                            Box::new(move || {
                                let jid = id_cancel_clk.clone();
                                let _ = busy_job_id.try_set(Some(jid.clone()));
                                spawn_local(async move {
                                    let res = api_post(
                                        &format!(
                                            "/api/v1/postprocess/jobs/{}/cancel",
                                            url_encode(&jid)
                                        ),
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
                            }),
                        ));
                    }

                    let mut row_kids = vec![k::div(
                        "row",
                        vec![
                            sk::el_s("flex wrap", "gap:6px;", left_badges),
                            sk::el_s("flex wrap", "gap:6px;", action_btns),
                        ],
                    )];

                    if !target_ctx.is_empty() {
                        row_kids.push(k::div(
                            "",
                            vec![k::span("sensitive-text mono trunc", target_ctx)],
                        ));
                    }

                    let mut meta_spans = vec![k::span(
                        "mono",
                        format!("Attempt {attempts}/{max_attempts}"),
                    )];
                    if show_next_retry {
                        meta_spans.push(k::span("mono", format!("Next retry: {next_run}")));
                    }
                    if !updated.is_empty() {
                        meta_spans.push(k::span("mono", format!("Updated: {updated}")));
                    }
                    row_kids.push(sk::el_s("flex wrap field-hint", "gap:10px;", meta_spans));

                    if !last_error.is_empty() {
                        row_kids.push(sk::el_s(
                            err_cls,
                            "padding:6px 10px;font-size:12px;",
                            vec![sk::el_s(
                                "flex wrap",
                                "gap:6px;",
                                vec![
                                    k::strong("Last error:".to_string()),
                                    k::span("sensitive-text", last_error),
                                ],
                            )],
                        ));
                    }

                    k::div("ops-job-row", row_kids)
                })
                .collect();

            k::div("ops-scroll-list", rows)
        }));

        k::div("card", vec![head, filter_bar, list])
    }))
}

fn render_maintenance_tab(m: MaintState) -> AnyView {
    let MaintState {
        app,
        jobs,
        maint_busy,
        last_maint,
        transcode_jobs,
    } = m;

    // Queue Hygiene Card
    let hygiene_card = k::div(
        "card",
        vec![
            k::card_head(
                "Queue Hygiene".to_string(),
                sk::el_s(
                    "flex",
                    "gap:4px;",
                    vec![
                        k::span("badge info", "Dry-Run".to_string()),
                        k::span("badge danger", "Live".to_string()),
                    ],
                ),
            ),
            k::div_text(
                "field-hint",
                "Evaluates stalled, failed, or malware-flagged downloads against HnR locks and shared hardlink safety.".to_string(),
            ),
            sk::el_s(
                "ops-action-bar",
                "margin-top:auto;",
                vec![
                    hk::btn_busy_dis(
                        "btn sm primary",
                        "Preview Hygiene (Dry-Run)",
                        "Evaluating...",
                        Box::new(move || maint_busy.get() == Some("Preview Hygiene")),
                        Box::new(move || maint_busy.get().is_some()),
                        Box::new(move || {
                            m.run(
                                MaintKind::Hygiene,
                                "/api/v1/hygiene/evaluate",
                                json!({ "dry_run": true }),
                                "Preview Hygiene",
                                true,
                            );
                        }),
                    ),
                    sk::btn_dyn(
                        move || "btn sm danger",
                        move || maint_busy.get().is_some(),
                        move || "Execute Hygiene (Live)".to_string(),
                        move || open_hygiene_confirm(app),
                    ),
                ],
            ),
        ],
    );

    // Subtitle Missing Scan Card
    let subtitle_card = k::div(
        "card",
        vec![
            k::card_head(
                "Subtitle Missing Scan".to_string(),
                k::span("badge info", "Dry-Run".to_string()),
            ),
            k::div_text(
                "field-hint",
                "Scans imported library media files to identify missing sidecar or embedded subtitle tracks.".to_string(),
            ),
            sk::el_s(
                "ops-action-bar",
                "margin-top:auto;",
                vec![btn_dyn_title(
                    "btn sm primary",
                    Box::new(move || {
                        let sub_ok = app.modules.get().is_empty()
                            || app.is_module_running("media-subtitles");
                        !sub_ok || maint_busy.get().is_some()
                    }),
                    Box::new(move || {
                        let sub_ok = app.modules.get().is_empty()
                            || app.is_module_running("media-subtitles");
                        if sub_ok {
                            "Scan library for missing subtitles (dry-run)"
                        } else {
                            "Disabled: media-subtitles module is disabled"
                        }
                    }),
                    Box::new(move || {
                        if maint_busy.get() == Some("Subtitle Missing Scan") {
                            "Scanning...".to_string()
                        } else {
                            "Scan Missing Subtitles (Dry-Run)".to_string()
                        }
                    }),
                    Box::new(move || {
                        m.run(
                            MaintKind::Subtitles,
                            "/api/v1/subtitles/scan",
                            json!({ "dry_run": true }),
                            "Subtitle Missing Scan",
                            true,
                        );
                    }),
                )],
            ),
        ],
    );

    // Transcode Planner Card (when compiled)
    let transcode_card = k::show_if(
        Box::new(move || app.is_module_compiled("transcode")),
        Box::new(move || {
            k::div(
                "card",
                vec![
                    k::card_head(
                        "Transcode Planner".to_string(),
                        sk::el_s(
                            "flex",
                            "gap:4px;",
                            vec![
                                k::span("badge info", "Dry-Run".to_string()),
                                k::span("badge danger", "Live".to_string()),
                            ],
                        ),
                    ),
                    k::div_text(
                        "field-hint",
                        "Plans library codec upgrades and marks files needing Copy-on-Write (nlink > 1 or HnR) vs In-Place Safe.".to_string(),
                    ),
                    sk::el_s(
                        "ops-action-bar",
                        "margin-top:auto;",
                        vec![
                            btn_dyn_title(
                                "btn sm primary",
                                Box::new(move || {
                                    !app.is_module_running("transcode")
                                        || maint_busy.get().is_some()
                                }),
                                Box::new(move || {
                                    if app.is_module_running("transcode") {
                                        "Plan transcodes (dry-run)"
                                    } else {
                                        "Disabled: transcode module is disabled"
                                    }
                                }),
                                Box::new(move || {
                                    if maint_busy.get() == Some("Transcode Plan") {
                                        "Planning...".to_string()
                                    } else {
                                        "Plan Transcodes (Dry-Run)".to_string()
                                    }
                                }),
                                Box::new(move || {
                                    m.run(
                                        MaintKind::Transcode,
                                        "/api/v1/transcode/plan",
                                        json!({ "dry_run": true }),
                                        "Transcode Plan",
                                        true,
                                    );
                                }),
                            ),
                            btn_dyn_title(
                                "btn sm danger",
                                Box::new(move || {
                                    !app.is_module_running("transcode")
                                        || maint_busy.get().is_some()
                                }),
                                Box::new(move || {
                                    if app.is_module_running("transcode") {
                                        "Execute first planned transcode job (live)"
                                    } else {
                                        "Disabled: transcode module is disabled"
                                    }
                                }),
                                Box::new(|| "Execute First (Live)".to_string()),
                                Box::new(move || {
                                    if let Some(first) =
                                        transcode_jobs.get_untracked().into_iter().next()
                                    {
                                        open_transcode_confirm(app, first);
                                        return;
                                    }
                                    if let Some(qjob) = jobs.get_untracked().into_iter().find(|j| {
                                        matches!(
                                            s_field(j, &["job_kind", "kind", "job_type"]),
                                            "transcode" | "media_transcode"
                                        )
                                    }) {
                                        let jid = s_field(&qjob, &["id"]).to_string();
                                        if !jid.is_empty() {
                                            open_transcode_confirm(
                                                app,
                                                json!({ "job_id": jid, "dry_run": false }),
                                            );
                                            return;
                                        }
                                    }
                                    let _ = maint_busy.try_set(Some("Transcode Plan"));
                                    spawn_local(async move {
                                        let res = api_post(
                                            "/api/v1/transcode/plan",
                                            json!({ "dry_run": true }),
                                        )
                                        .await;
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
                                }),
                            ),
                        ],
                    ),
                ],
            )
        }),
    );

    // Media Integrity Scan Card (when compiled)
    let integrity_card = k::show_if(
        Box::new(move || app.is_module_compiled("integrity")),
        Box::new(move || {
            k::div(
                "card",
                vec![
                    k::card_head(
                        "Media Integrity Scan".to_string(),
                        k::span("badge ok", "Read-Only Scan".to_string()),
                    ),
                    k::div_text(
                        "field-hint",
                        "Verifies file existence, byte sizes, and container magic headers without mutating source files.".to_string(),
                    ),
                    sk::el_s(
                        "ops-action-bar",
                        "margin-top:auto;",
                        vec![btn_dyn_title(
                            "btn sm primary",
                            Box::new(move || {
                                !app.is_module_running("integrity") || maint_busy.get().is_some()
                            }),
                            Box::new(move || {
                                if app.is_module_running("integrity") {
                                    "Run integrity scan"
                                } else {
                                    "Disabled: integrity module is disabled"
                                }
                            }),
                            Box::new(move || {
                                if maint_busy.get() == Some("Integrity Scan") {
                                    "Scanning...".to_string()
                                } else {
                                    "Run Integrity Scan".to_string()
                                }
                            }),
                            Box::new(move || {
                                m.run(
                                    MaintKind::Integrity,
                                    "/api/v1/integrity/scan",
                                    json!({}),
                                    "Integrity Scan",
                                    true,
                                );
                            }),
                        )],
                    ),
                ],
            )
        }),
    );

    // Planned Transcode Jobs Table (when populated)
    let planned_table = k::show_if(
        Box::new(move || app.is_module_compiled("transcode") && !transcode_jobs.get().is_empty()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let tjobs = transcode_jobs.get();
                let count = tjobs.len();
                let rows: Vec<AnyView> = tjobs
                    .into_iter()
                    .map(|tj| {
                        let src = s_field(&tj, &["source_path"]).to_string();
                        let codec = s_field(&tj, &["target_codec"]).to_string();
                        let cow = b_field(&tj, &["copy_on_write_required"]);
                        let st = s_field(&tj, &["status"]).replace('_', " ");
                        let tj_exec = tj;
                        sk::tr_cells(vec![
                            sk::td_v("", k::span("sensitive-text mono trunc", src)),
                            sk::td_v("", k::span("badge mono", codec)),
                            sk::td_v(
                                "",
                                sk::status_badge(
                                    if cow { "warn" } else { "ok" },
                                    if cow {
                                        "CoW Required".to_string()
                                    } else {
                                        "In-Place Safe".to_string()
                                    },
                                ),
                            ),
                            sk::td_v("", k::span("badge info", st)),
                            sk::td_v(
                                "",
                                sk::btn_dyn(
                                    move || "btn xs danger",
                                    move || !app.is_module_running("transcode"),
                                    move || "Execute (Live)".to_string(),
                                    move || open_transcode_confirm(app, tj_exec.clone()),
                                ),
                            ),
                        ])
                    })
                    .collect();

                k::div(
                    "card",
                    vec![
                        k::card_head(
                            format!("Planned Transcode Jobs ({count})"),
                            k::btn(
                                "btn xs",
                                "Clear",
                                Box::new(move || transcode_jobs.set(Vec::new())),
                            ),
                        ),
                        hk::table_raw(
                            &["Source Path", "Codec", "Safety", "Status", "Action"],
                            "max-height:var(--scroll-md);",
                            rows,
                        ),
                    ],
                )
            }))
        }),
    );

    // Dedicated Maintenance Summary Output Card
    let output_card = k::dyn_v(Box::new(move || match last_maint.get() {
        None => k::div(
            "card",
            vec![sk::empty_state(
                "No maintenance scan run in this session",
                "Choose any Dry-Run preview or read-only scan above to inspect results below.",
            )],
        ),
        Some(out) => render_maintenance_output(out, last_maint),
    }));

    k::div(
        "stack",
        vec![
            k::div(
                "auto-grid",
                vec![hygiene_card, subtitle_card, transcode_card, integrity_card],
            ),
            planned_table,
            output_card,
        ],
    )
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
        k::div(
            "ops-callout warn",
            vec![k::div(
                "",
                vec![
                    k::strong("Maintenance Deferred".to_string()),
                    k::div_text("field-hint", reason),
                ],
            )],
        )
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
                let detail = if outcomes.is_empty() {
                    k::div_text(
                        "field-hint",
                        "No transfers required hygiene intervention.".to_string(),
                    )
                } else {
                    let rows: Vec<AnyView> = outcomes
                        .into_iter()
                        .take(100)
                        .map(|o| {
                            let title = s_field(&o, &["release_title", "info_hash"]).to_string();
                            let cat = s_field(&o, &["category"]).to_string();
                            let verdict = s_field(&o, &["verdict"]).replace('_', " ");
                            let action = s_field(&o, &["action_taken"]).replace('_', " ");
                            let reason = s_field(&o, &["reason"]).to_string();
                            sk::tr_cells(vec![
                                sk::td_v("", k::span("sensitive-text trunc", title)),
                                sk::td_v(
                                    "",
                                    k::span(
                                        "badge",
                                        if cat.is_empty() {
                                            "—".to_string()
                                        } else {
                                            cat
                                        },
                                    ),
                                ),
                                sk::td_v("", k::span("badge info", verdict)),
                                sk::td_v("", k::span("badge accent", action)),
                                sk::td_t("sensitive-text", reason),
                            ])
                        })
                        .collect();
                    hk::table_raw(
                        &["Release", "Category", "Verdict", "Action", "Reason"],
                        "max-height:var(--scroll-md);",
                        rows,
                    )
                };
                k::div(
                    "stack",
                    vec![
                        sk::el_s(
                            "flex wrap",
                            "gap:6px;",
                            vec![
                                k::span("badge mono", format!("Evaluated: {eval}")),
                                k::span(
                                    if flagged > 0 {
                                        "badge warn mono"
                                    } else {
                                        "badge mono"
                                    },
                                    format!("Flagged: {flagged}"),
                                ),
                                k::span("badge mono", format!("Removed: {removed}")),
                                k::span("badge mono", format!("Quarantined: {quar}")),
                                k::span("badge ok mono", format!("HnR Protected: {hnr}")),
                                k::span("badge mono", format!("Blocklisted: {bl}")),
                                k::span("badge mono", format!("Skipped: {skipped}")),
                            ],
                        ),
                        detail,
                    ],
                )
            }
            MaintKind::Subtitles => {
                let scanned = i_field(&v, &["scanned_files"]);
                let missing = i_field(&v, &["missing_count"]);
                let queued = i_field(&v, &["queued_count"]);
                let ms = i_field(&v, &["duration_ms"]);
                let mut items = arr_field(&v, &["items"]).to_vec();
                items.sort_by_key(|it| arr_field(it, &["missing_languages"]).is_empty());
                let detail = if items.is_empty() {
                    k::div_text("field-hint", "No library media files scanned.".to_string())
                } else {
                    let rows: Vec<AnyView> = items
                        .into_iter()
                        .take(100)
                        .map(|it| {
                            let fname = s_field(&it, &["file_name", "path"]).to_string();
                            let ep = s_field(&it, &["episode_code"]).to_string();
                            let present_cnt = arr_field(&it, &["present"]).len();
                            let miss_langs: Vec<String> = arr_field(&it, &["missing_languages"])
                                .iter()
                                .filter_map(Value::as_str)
                                .map(ToString::to_string)
                                .collect();
                            let has_missing = !miss_langs.is_empty();
                            sk::tr_cells(vec![
                                sk::td_v("", k::span("sensitive-text mono trunc", fname)),
                                sk::td_t("mono", if ep.is_empty() { "—".to_string() } else { ep }),
                                sk::td_t("mono", format!("{present_cnt} track(s)")),
                                sk::td_v(
                                    "",
                                    if has_missing {
                                        sk::status_badge("warn", miss_langs.join(", "))
                                    } else {
                                        sk::status_badge("ok", "Complete".to_string())
                                    },
                                ),
                            ])
                        })
                        .collect();
                    hk::table_raw(
                        &["File", "Episode", "Present", "Missing Languages"],
                        "max-height:var(--scroll-md);",
                        rows,
                    )
                };
                k::div(
                    "stack",
                    vec![
                        sk::el_s(
                            "flex wrap",
                            "gap:6px;",
                            vec![
                                k::span("badge mono", format!("Scanned: {scanned}")),
                                k::span(
                                    if missing > 0 {
                                        "badge warn mono"
                                    } else {
                                        "badge ok mono"
                                    },
                                    format!("Missing: {missing}"),
                                ),
                                k::span("badge mono", format!("Queued: {queued}")),
                                k::span("badge mono", format!("{ms} ms")),
                            ],
                        ),
                        detail,
                    ],
                )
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
                sk::el_s(
                    "flex wrap",
                    "gap:6px;",
                    vec![
                        k::span("badge accent mono", format!("Target Codec: {codec}")),
                        k::span("badge mono", format!("Files Evaluated: {total}")),
                        k::span("badge warn mono", format!("CoW Required: {cow_cnt}")),
                        k::span("badge ok mono", format!("In-Place Safe: {safe_cnt}")),
                    ],
                )
            }
            MaintKind::Integrity => {
                let scanned = i_field(&v, &["scanned"]);
                let total = i_field(&v, &["total_library_files"]);
                let healthy = i_field(&v, &["healthy"]);
                let corrupt = i_field(&v, &["corrupt"]);
                let ms = i_field(&v, &["duration_ms"]);
                let mut results = arr_field(&v, &["results"]).to_vec();
                results.sort_by_key(|r| b_field(r, &["healthy"]));
                let mut kids = vec![sk::el_s(
                    "flex wrap",
                    "gap:6px;",
                    vec![
                        k::span("badge mono", format!("Scanned: {scanned}/{total}")),
                        k::span("badge ok mono", format!("Healthy: {healthy}")),
                        k::span(
                            if corrupt > 0 {
                                "badge danger mono"
                            } else {
                                "badge ok mono"
                            },
                            format!("Corrupt: {corrupt}"),
                        ),
                        k::span("badge mono", format!("{ms} ms")),
                    ],
                )];
                if !results.is_empty() {
                    let rows: Vec<AnyView> = results
                        .into_iter()
                        .take(100)
                        .map(|r| {
                            let path = s_field(&r, &["path"]).to_string();
                            let ok = b_field(&r, &["healthy"]);
                            let detail = s_field(&r, &["detail"]).to_string();
                            let reacquire = b_field(&r, &["reacquire_recommended"]);
                            sk::tr_cells(vec![
                                sk::td_v("", k::span("sensitive-text mono trunc", path)),
                                sk::td_v(
                                    "",
                                    sk::status_badge(
                                        if ok { "ok" } else { "danger" },
                                        if ok {
                                            "Healthy".to_string()
                                        } else if reacquire {
                                            "Corrupt (Reacquire)".to_string()
                                        } else {
                                            "Corrupt".to_string()
                                        },
                                    ),
                                ),
                                sk::td_t("sensitive-text", detail),
                            ])
                        })
                        .collect();
                    kids.push(hk::table_raw(
                        &["Media File", "Status", "Detail"],
                        "max-height:var(--scroll-md);",
                        rows,
                    ));
                }
                k::div("stack", kids)
            }
        }
    };

    k::div(
        "card",
        vec![
            k::div(
                "card-head",
                vec![
                    sk::el_s(
                        "flex wrap",
                        "gap:8px;",
                        vec![
                            k::div_text("card-title", format!("Output: {}", out.label)),
                            sk::status_badge(
                                if out.is_dry_run { "info" } else { "accent" },
                                if out.is_dry_run {
                                    "Dry-Run".to_string()
                                } else {
                                    "Live".to_string()
                                },
                            ),
                            sk::status_badge(tone, summary_text),
                        ],
                    ),
                    k::btn(
                        "btn xs ghost",
                        "Dismiss",
                        Box::new(move || last_maint.set(None)),
                    ),
                ],
            ),
            body_view,
            hk::raw_json(raw_clone, "Inspect raw maintenance JSON"),
        ],
    )
}

fn render_retention_tab(r: RetentionState) -> AnyView {
    let RetentionState {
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
    } = r;

    // Top Retention Action Bar
    let top_bar = k::div(
        "card",
        vec![k::div(
            "ops-header-bar",
            vec![
                sk::el_s(
                    "",
                    "min-width:0;flex:1 1 280px;",
                    vec![
                        k::div_text("card-title", "Retention Evaluation & Execution".to_string()),
                        k::div_text(
                            "card-sub",
                            "Preview unwatched retention candidates in Dry-Run first; live execution fail-closes on active HnR locks and shared hardlinks (nlink > 1).".to_string(),
                        ),
                    ],
                ),
                k::div(
                    "ops-action-bar",
                    vec![
                        hk::btn_busy_lbl(
                            "btn sm primary",
                            "Preview Retention (Dry-Run)",
                            "Evaluating...",
                            Box::new(move || retention_busy.get()),
                            Box::new(move || {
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
                            }),
                        ),
                        k::dyn_v(Box::new(move || {
                            let rq = retention_q.get();
                            let total_q = rq.len();
                            let due_q = rq
                                .iter()
                                .filter(|r| s_field(r, &["status"]).eq_ignore_ascii_case("queued"))
                                .count();
                            let is_empty = total_q == 0;
                            let lbl = if total_q > 0 {
                                format!("Execute Retention (Live · {total_q})")
                            } else {
                                "Execute Retention (Live)".to_string()
                            };
                            let title = if is_empty {
                                "Disabled: retention queue is currently empty"
                            } else {
                                "Review and execute due retention removals"
                            };
                            sk::btn_aria(
                                "btn sm danger",
                                lbl,
                                String::new(),
                                title.to_string(),
                                is_empty,
                                move || open_retention_confirm(app, total_q, due_q),
                            )
                        })),
                    ],
                ),
            ],
        )],
    );

    // Retention Dry-Run Evaluation Preview Card
    let preview_card = k::dyn_v(Box::new(move || {
        let Some(prev) = retention_preview.get() else {
            return sk::empty();
        };
        let dry = b_field(&prev, &["dry_run"]);
        let thresh = i_field(&prev, &["threshold_days"]);
        let total_eval = i_field(&prev, &["total_evaluated"]);
        let eligible = i_field(&prev, &["eligible_count"]);
        let blocked = i_field(&prev, &["blocked_by_safety_count"]);
        let cands = arr_field(&prev, &["candidates"]).to_vec();
        let raw_prev = prev.clone();

        let body = if cands.is_empty() {
            k::div_text(
                "field-hint",
                "No catalog items exceeded the unwatched retention threshold.".to_string(),
            )
        } else {
            let rows: Vec<AnyView> = cands
                .into_iter()
                .take(100)
                .map(|c| {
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
                    sk::tr_cells(vec![
                        sk::td_v("", k::span("sensitive-text trunc", title)),
                        sk::td_t("mono", format!("{days}d")),
                        sk::td_v(
                            "",
                            k::span(
                                if hnr || nlink > 1 {
                                    "badge ok"
                                } else {
                                    "badge info"
                                },
                                safety_txt,
                            ),
                        ),
                        sk::td_v(
                            "",
                            sk::status_badge(
                                if is_elig { "warn" } else { "ok" },
                                if is_elig {
                                    "Eligible".to_string()
                                } else {
                                    "Protected".to_string()
                                },
                            ),
                        ),
                        sk::td_v("", k::span("badge mono", action)),
                    ])
                })
                .collect();
            hk::table_raw(
                &["Title", "Unwatched", "Safety", "Verdict", "Action"],
                "max-height:var(--scroll-md);",
                rows,
            )
        };

        k::div(
            "card",
            vec![
                k::div(
                    "ops-callout info",
                    vec![
                        sk::el_s(
                            "stack",
                            "gap:6px;flex:1;",
                            vec![sk::el_s(
                                "flex wrap",
                                "gap:6px;",
                                vec![
                                    k::strong("Retention Dry-Run Preview".to_string()),
                                    sk::status_badge(
                                        if dry { "info" } else { "warn" },
                                        if dry {
                                            "Dry-Run".to_string()
                                        } else {
                                            "Live Eval".to_string()
                                        },
                                    ),
                                    k::span("badge mono", format!("Threshold: {thresh}d")),
                                    k::span("badge mono", format!("Evaluated: {total_eval}")),
                                    k::span(
                                        if eligible > 0 {
                                            "badge warn mono"
                                        } else {
                                            "badge ok mono"
                                        },
                                        format!("Eligible: {eligible}"),
                                    ),
                                    k::span("badge ok mono", format!("Safety-Blocked: {blocked}")),
                                ],
                            )],
                        ),
                        k::btn(
                            "btn xs ghost",
                            "Dismiss",
                            Box::new(move || retention_preview.set(None)),
                        ),
                    ],
                ),
                body,
                hk::raw_json(raw_prev, "Inspect raw retention preview JSON"),
            ],
        )
    }));

    // Left Card: Retention Queue & Rules
    let left_card = k::dyn_v(Box::new(move || {
        let rq = retention_q.get();
        let rq_len = rq.len();
        let rules = retention_rules.get();

        let queue_body = if rq.is_empty() {
            sk::empty_state(
                "Retention queue is currently empty",
                "Use Preview Retention (Dry-Run) above to inspect candidate items before queuing.",
            )
        } else {
            let rows: Vec<AnyView> = rq
                .into_iter()
                .map(|item| {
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

                    let mut top_row = vec![sk::el_s(
                        "flex wrap",
                        "gap:6px;min-width:0;flex:1;",
                        vec![
                            k::span("sensitive-text trunc", title),
                            sk::status_badge(st_tone, st_lbl),
                        ],
                    )];
                    if !id.is_empty() {
                        let id_dis = id.clone();
                        let id_clk = id;
                        top_row.push(hk::btn_busy_lbl(
                            "btn xs",
                            "Exempt",
                            "Exempting...",
                            Box::new(move || {
                                exempting_id.get().as_deref() == Some(id_dis.as_str())
                            }),
                            Box::new(move || {
                                let rid = id_clk.clone();
                                let _ = exempting_id.try_set(Some(rid.clone()));
                                spawn_local(async move {
                                    let res = api_post(
                                        &format!(
                                            "/api/v1/retention/items/{}/exempt",
                                            url_encode(&rid)
                                        ),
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
                            }),
                        ));
                    }

                    let mut row_kids = vec![
                        k::div("row", top_row),
                        k::div_text(
                            "field-hint mono",
                            if elig.is_empty() {
                                "Eligible: immediate".to_string()
                            } else {
                                format!("Eligible at: {elig}")
                            },
                        ),
                    ];
                    if !reasons.is_empty() {
                        row_kids.push(k::div_text("field-hint sensitive-text", reasons));
                    }
                    k::div("ops-job-row", row_kids)
                })
                .collect();
            k::div("ops-scroll-list", rows)
        };

        let mut card_kids = vec![
            k::div(
                "card-head",
                vec![k::div(
                    "",
                    vec![
                        k::div_text("card-title", format!("Retention Queue ({rq_len})")),
                        k::div_text(
                            "card-sub",
                            format!("{} configured retention rule(s)", rules.len()),
                        ),
                    ],
                )],
            ),
            queue_body,
        ];

        if !rules.is_empty() {
            let mut rule_kids = vec![k::div_text(
                "field-label",
                "Configured Retention Rules".to_string(),
            )];
            rule_kids.extend(rules.into_iter().map(|r| {
                let rname = s_field(&r, &["name"]).to_string();
                let kind = bundle_target_label(s_field(&r, &["media_kind"]));
                let days = i_field(&r, &["min_unwatched_days"]);
                let grace = i_field(&r, &["grace_days"]);
                let enabled = b_field(&r, &["enabled"]);
                let dry = b_field(&r, &["dry_run"]);
                let mut badges = Vec::new();
                if dry {
                    badges.push(k::span("badge info", "Dry-Run".to_string()));
                }
                badges.push(sk::status_badge(
                    if enabled { "ok" } else { "info" },
                    if enabled {
                        "Enabled".to_string()
                    } else {
                        "Paused".to_string()
                    },
                ));
                sk::el_s(
                    "subbox row",
                    "padding:8px 10px;",
                    vec![
                        sk::el_s(
                            "",
                            "min-width:0;flex:1;",
                            vec![
                                sk::div_ts("", "font-weight:600;", rname),
                                k::div_text(
                                    "field-hint mono",
                                    format!("{kind} · >={days}d unwatched · {grace}d grace"),
                                ),
                            ],
                        ),
                        sk::el_s("flex", "gap:4px;", badges),
                    ],
                )
            }));
            card_kids.push(sk::el_s("stack", "gap:6px;margin-top:4px;", rule_kids));
        }

        k::div("card", card_kids)
    }));

    // Right Card: Policy Bundles & Notification Channels
    let right_card = k::dyn_v(Box::new(move || {
        let blist = bundles.get();
        let nlist = notifs.get();
        let blist_len = blist.len();
        let nlist_len = nlist.len();

        let bundles_body = if blist.is_empty() {
            sk::empty_state(
                "No policy bundles loaded",
                "Enable policy-sync in Settings -> Setup & Modules to inspect quality bundles.",
            )
        } else {
            let rows: Vec<AnyView> = blist
                .into_iter()
                .map(|b| {
                    let spec = b.get("spec");
                    let prof = b.get("profile");
                    let id = spec.map_or("", |s| s_field(s, &["id"]));
                    let id = if id.is_empty() {
                        s_field(&b, &["id"])
                    } else {
                        id
                    }
                    .to_string();
                    let name = spec.map_or("", |s| s_field(s, &["name"]));
                    let name = if name.is_empty() {
                        s_field(&b, &["name", "id"])
                    } else {
                        name
                    }
                    .to_string();
                    let source = spec.map_or("", |s| s_field(s, &["source"]));
                    let target = spec.map_or("", |s| s_field(s, &["target_kind"]));
                    let target_disp = bundle_target_label(if target.is_empty() {
                        s_field(&b, &["target_kind", "scope"])
                    } else {
                        target
                    });
                    let prof_name = spec.map_or("", |s| s_field(s, &["profile_name"]));
                    let prof_name = if prof_name.is_empty() {
                        prof.map_or("", |p| s_field(p, &["name"]))
                    } else {
                        prof_name
                    }
                    .to_string();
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

                    let mut left = vec![
                        k::strong(name),
                        k::span("badge accent", target_disp),
                        k::span("badge mono", format!("{rule_cnt} rules")),
                    ];
                    if !revision.is_empty() {
                        left.push(k::span("badge mono", format!("v{revision}")));
                    }

                    let mut right = vec![sk::status_badge(st_tone, st_lbl)];
                    if !id.is_empty() {
                        let bid_dis = id.clone();
                        let bid_clk = id;
                        right.push(hk::btn_busy_lbl(
                            "btn xs",
                            "Dry-Run Sync",
                            "Previewing...",
                            Box::new(move || {
                                syncing_bundle_id.get().as_deref() == Some(bid_dis.as_str())
                            }),
                            Box::new(move || {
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
                            }),
                        ));
                    }

                    let mut row_kids = vec![k::div(
                        "row",
                        vec![
                            sk::el_s("flex wrap", "gap:6px;min-width:0;flex:1;", left),
                            sk::el_s("flex wrap", "gap:6px;", right),
                        ],
                    )];
                    if !desc.is_empty() {
                        row_kids.push(k::div_text("field-hint", desc));
                    }
                    k::div("ops-job-row", row_kids)
                })
                .collect();
            k::div("ops-scroll-list", rows)
        };

        let mut card_kids = vec![
            k::div(
                "card-head",
                vec![k::div(
                    "",
                    vec![
                        k::div_text("card-title", format!("Policy Bundles ({blist_len})")),
                        k::div_text(
                            "card-sub",
                            "TRaSH Guides / Monarr scoring & quality preset bundles".to_string(),
                        ),
                    ],
                )],
            ),
            bundles_body,
        ];

        if let Some(sp) = bundle_sync_preview.get() {
            let bname = s_field(&sp, &["profile_name", "bundle_id"]).to_string();
            let sum = s_field(&sp, &["drift_summary"]).to_string();
            let cf_cnt = i_field(&sp, &["custom_format_count"]);
            card_kids.push(k::div(
                "ops-callout info",
                vec![
                    sk::el_s(
                        "",
                        "flex:1;min-width:0;",
                        vec![
                            k::strong(format!("Bundle Dry-Run: {bname}")),
                            k::div_text("field-hint", format!("{cf_cnt} custom formats · {sum}")),
                        ],
                    ),
                    k::btn(
                        "btn xs ghost",
                        "Dismiss",
                        Box::new(move || bundle_sync_preview.set(None)),
                    ),
                ],
            ));
        }

        let notif_body = if !app.is_module_running("notifications") {
            k::div_text(
                "field-hint",
                "Notifications module is disabled.".to_string(),
            )
        } else if nlist.is_empty() {
            k::div_text(
                "field-hint",
                "No notification channels configured.".to_string(),
            )
        } else {
            let rows: Vec<AnyView> = nlist
                .into_iter()
                .map(|ch| {
                    let cname = s_field(&ch, &["name", "id"]).to_string();
                    let ckind = s_field(&ch, &["kind"]).to_string();
                    let enabled = b_field(&ch, &["enabled"]);
                    let err = s_field(&ch, &["last_error"]).to_string();
                    let mut top = vec![k::span("sensitive-text", cname)];
                    if !ckind.is_empty() {
                        top.push(k::span("badge mono", ckind));
                    }
                    let mut left = vec![sk::el_s("flex wrap", "gap:6px;", top)];
                    if !err.is_empty() {
                        left.push(sk::div_ts(
                            "field-hint sensitive-text",
                            "color:var(--danger-fg);",
                            err,
                        ));
                    }
                    sk::el_s(
                        "subbox row",
                        "padding:8px 10px;",
                        vec![
                            sk::el_s("", "min-width:0;flex:1;", left),
                            sk::status_badge(
                                if enabled { "ok" } else { "info" },
                                if enabled {
                                    "Enabled".to_string()
                                } else {
                                    "Disabled".to_string()
                                },
                            ),
                        ],
                    )
                })
                .collect();
            sk::el_s("stack", "gap:6px;", rows)
        };

        card_kids.push(sk::el_s(
            "stack",
            "gap:6px;margin-top:4px;",
            vec![
                k::div_text(
                    "field-label",
                    format!("Notification Channels ({nlist_len})"),
                ),
                notif_body,
            ],
        ));

        k::div("card", card_kids)
    }));

    k::div(
        "stack",
        vec![
            top_bar,
            preview_card,
            k::div("two-col", vec![left_card, right_card]),
        ],
    )
}
