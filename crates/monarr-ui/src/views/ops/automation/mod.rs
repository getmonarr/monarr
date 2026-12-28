mod irc;
mod maintenance;
mod network;
mod retention;
mod worker;

use crate::api::{
    arr_field, b_field, cap_first_ascii, format_local_time_parts, i_field, s_field, short_iso_time,
    spawn_req_res,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::Value;
use crate::state::AppState;
use leptos::prelude::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AutoSubTab {
    Irc,
    Worker,
    Maintenance,
    Retention,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MaintKind {
    Hygiene,
    Subtitles,
    Transcode,
    Integrity,
}

#[derive(Clone)]
pub(super) struct MaintOutput {
    pub(super) kind: MaintKind,
    pub(super) label: String,
    pub(super) is_dry_run: bool,
    pub(super) data: Value,
}

#[derive(Clone, Copy)]
pub(super) struct IrcState {
    pub(super) app: AppState,
    pub(super) racer_st: RwSignal<Value>,
    pub(super) racer_announces: RwSignal<Vec<Value>>,
    pub(super) racer_stats: RwSignal<Value>,
    pub(super) racer_networks: RwSignal<Vec<Value>>,
    pub(super) networks_loaded: RwSignal<bool>,
    pub(super) racer_filters: RwSignal<Vec<Value>>,
    pub(super) irc_search: RwSignal<String>,
    pub(super) irc_decision_filter: RwSignal<String>,
    pub(super) selected_announce_id: RwSignal<Option<String>>,
    pub(super) selected_channel: RwSignal<Option<String>>,
    pub(super) transcript_filter: RwSignal<String>,
    pub(super) replaying_id: RwSignal<Option<String>>,
    pub(super) reconnecting_net: RwSignal<Option<String>>,
    pub(super) toggling_mode: RwSignal<bool>,
    pub(super) filter_form_open: RwSignal<bool>,
    pub(super) filter_test_open: RwSignal<bool>,
    pub(super) busy_filter_id: RwSignal<Option<String>>,
}

#[derive(Clone, Copy)]
pub(super) struct WorkerState {
    pub(super) app: AppState,
    pub(super) jobs: RwSignal<Vec<Value>>,
    pub(super) job_counts_val: RwSignal<Value>,
    pub(super) job_status_filter: RwSignal<String>,
    pub(super) job_search: RwSignal<String>,
    pub(super) busy_job_id: RwSignal<Option<String>>,
    pub(super) retrying_bulk: RwSignal<bool>,
}

#[derive(Clone, Copy)]
pub(super) struct MaintState {
    pub(super) app: AppState,
    pub(super) jobs: RwSignal<Vec<Value>>,
    pub(super) maint_busy: RwSignal<Option<&'static str>>,
    pub(super) last_maint: RwSignal<Option<MaintOutput>>,
    pub(super) transcode_jobs: RwSignal<Vec<Value>>,
}

impl MaintState {
    pub(super) fn run(
        self,
        kind: MaintKind,
        ep: &'static str,
        body: Value,
        lbl: &'static str,
        is_dry: bool,
    ) {
        self.maint_busy.set(Some(lbl));
        spawn_req_res(
            "POST",
            ep.to_string(),
            Some(body),
            Box::new(move |res| {
                let _ = self.maint_busy.try_set(None);
                match res {
                    Ok(v) => {
                        if kind == MaintKind::Transcode {
                            let _ = self
                                .transcode_jobs
                                .try_set(arr_field(&v, &["jobs"]).to_vec());
                        }
                        let (tone, msg) = if b_field(&v, &["deferred"]) {
                            ("warn", summarize_maint_detail(kind, &v).0)
                        } else {
                            ("ok", crate::api::fmt_suf(&lbl, " complete"))
                        };
                        let _ = self.last_maint.try_set(Some(MaintOutput {
                            kind,
                            label: lbl.to_string(),
                            is_dry_run: is_dry,
                            data: v,
                        }));
                        self.app.toast(tone, msg);
                    }
                    Err(e) => self.app.toast("danger", e.to_string()),
                }
            }),
        );
    }
}

#[derive(Clone, Copy)]
pub(super) struct RetentionState {
    pub(super) app: AppState,
    pub(super) retention_q: RwSignal<Vec<Value>>,
    pub(super) retention_rules: RwSignal<Vec<Value>>,
    pub(super) bundles: RwSignal<Vec<Value>>,
    pub(super) notifs: RwSignal<Vec<Value>>,
    pub(super) retention_busy: RwSignal<bool>,
    pub(super) retention_exec_busy: RwSignal<bool>,
    pub(super) retention_preview: RwSignal<Option<Value>>,
    pub(super) retention_exec_preview: RwSignal<Option<Value>>,
    pub(super) exempting_id: RwSignal<Option<String>>,
    pub(super) syncing_bundle_id: RwSignal<Option<String>>,
    pub(super) bundle_sync_preview: RwSignal<Option<Value>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NetworkRow {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) server: String,
    pub(super) port: u16,
    pub(super) nick: String,
    pub(super) use_tls: bool,
    pub(super) enabled: bool,
    pub(super) connected: bool,
    pub(super) kill_switched: bool,
    pub(super) configured_channels: Vec<String>,
    pub(super) joined: Vec<String>,
    pub(super) announces_seen: i64,
    pub(super) reconnect_count: i64,
    pub(super) last_connected_at: String,
    pub(super) last_announce_at: String,
    pub(super) last_error: String,
}

pub(super) fn stat_pair(label: &'static str, value: String, fault: bool) -> AnyView {
    crate::components::dom::el2(
        "auto-stat",
        d::span_t("auto-stat-k", label.to_string()),
        d::span_t(
            if fault {
                "auto-stat-v fault"
            } else {
                "auto-stat-v"
            },
            value,
        ),
    )
}

pub(super) fn stat_strip(items: Vec<(&'static str, String, bool)>) -> AnyView {
    d::el(
        "auto-stat-list",
        items
            .into_iter()
            .map(|(l, v, f)| stat_pair(l, v, f))
            .collect(),
    )
}

pub(super) fn open_confirm(
    app: AppState,
    copy: (&str, &str, &str, &str),
    ack_label: Option<&str>,
    req: (&'static str, String, Value),
    on_done_msg: &str,
) {
    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
        title: copy.0.to_string(),
        subtitle: copy.1.to_string(),
        blast_summary: copy.2.to_string(),
        confirm_label: copy.3.to_string(),
        ack_label: ack_label.map(ToString::to_string),
        method: req.0.to_string(),
        endpoint: req.1,
        payload: req.2,
        on_done_msg: on_done_msg.to_string(),
    }));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct JobCounts {
    pub(super) total: usize,
    pub(super) running: usize,
    pub(super) queued: usize,
    pub(super) retry_wait: usize,
    pub(super) failed: usize,
    pub(super) blocked: usize,
    pub(super) done: usize,
    pub(super) server_backed: bool,
}

impl JobCounts {
    pub(super) fn from_jobs(list: &[Value]) -> Self {
        let mut counts = Self {
            total: list.len(),
            running: 0,
            queued: 0,
            retry_wait: 0,
            failed: 0,
            blocked: 0,
            done: 0,
            server_backed: false,
        };
        for job in list {
            let raw = s_field(job, &["status"]).trim().to_ascii_lowercase();
            if raw == "blocked" {
                counts.blocked += 1;
            }
            match job_filter_bucket(&raw) {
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

    /// Uses server-provided `counts` + `total` when present (compatible with peer
    /// `4dd2f94f`'s additive `/api/v1/postprocess/jobs` shape), falling back to `list`.
    pub(super) fn from_response(resp: &Value, list: &[Value]) -> Self {
        if let Some(c) = resp.get("counts").and_then(Value::as_object) {
            let g = |keys: &[&str]| -> usize {
                keys.iter()
                    .map(|k| c.get(k).and_then(Value::as_i64).unwrap_or(0).max(0) as usize)
                    .sum()
            };
            let running = g(&["running"]);
            let queued = g(&["queued", "planned"]);
            let retry_wait = g(&["retry_wait"]);
            let blocked = g(&["blocked"]);
            let failed = g(&["dead_letter", "failed", "error"]) + blocked;
            let done = g(&["succeeded", "done", "completed", "cancelled", "canceled"]);
            let sum = running + queued + retry_wait + failed + done;
            let total = resp
                .get("total")
                .and_then(Value::as_i64)
                .map_or(sum, |t| t.max(0) as usize)
                .max(sum);
            return Self {
                total,
                running,
                queued,
                retry_wait,
                failed,
                blocked,
                done,
                server_backed: true,
            };
        }
        Self::from_jobs(list)
    }

    pub(super) fn waiting_or_failed(self) -> usize {
        self.retry_wait + self.failed
    }
}

pub(super) fn postprocess_status_query(filter: &str) -> Option<&'static str> {
    match filter {
        "attn" => Some("retry_wait,dead_letter,blocked,failed,error"),
        "running" => Some("running"),
        "queued" => Some("queued,planned"),
        "retry_wait" => Some("retry_wait"),
        "failed" => Some("dead_letter,blocked,failed,error"),
        "done" => Some("succeeded,done,completed,cancelled,canceled"),
        _ => None,
    }
}

pub(super) fn retention_due(row: &Value) -> bool {
    s_field(row, &["status"]).eq_ignore_ascii_case("queued")
        && js_sys::Date::parse(s_field(row, &["eligible_at"])) <= js_sys::Date::now()
}

pub(super) fn retention_exec_preview_ready(prev: &Value) -> bool {
    !prev.is_null()
        && b_field(prev, &["dry_run"])
        && !s_field(prev, &["review_digest"]).trim().is_empty()
        && !s_field(prev, &["policy_digest"]).trim().is_empty()
}

pub(super) fn policy_review_tokens(prev: &Value) -> Option<(String, String, String)> {
    if prev.is_null() || !b_field(prev, &["dry_run"]) {
        return None;
    }
    let review_id = s_field(prev, &["review_id"]).trim().to_string();
    let preview_rev = s_field(prev, &["local_preview_revision"])
        .trim()
        .to_string();
    let digest = s_field(prev, &["content_digest"]).trim().to_string();
    if review_id.is_empty() && preview_rev.is_empty() {
        return None;
    }
    Some((review_id, preview_rev, digest))
}

pub(super) fn format_time_badge(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    let (rel, _local, tip) = format_local_time_parts(trimmed);
    let short = short_iso_time(trimmed);
    let clock = short.split_once(' ').map_or(short.as_str(), |(_, hm)| hm);
    let text = if rel.is_empty() {
        short
    } else if clock.is_empty() {
        rel
    } else {
        crate::api::sbuf!(rel, " · ", clock)
    };
    (text, tip)
}

pub(super) fn humanize_job_kind(raw: &str) -> String {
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
            .map(cap_first_ascii)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

pub(super) fn job_filter_bucket(raw_status: &str) -> &'static str {
    match raw_status.trim().to_ascii_lowercase().as_str() {
        "running" => "running",
        "queued" | "planned" => "queued",
        "retry_wait" => "retry_wait",
        "dead_letter" | "failed" | "error" | "blocked" => "failed",
        "succeeded" | "done" | "completed" | "cancelled" | "canceled" => "done",
        _ => "queued",
    }
}

pub(super) fn job_status_meta(raw_status: &str) -> (&'static str, String) {
    match raw_status.trim().to_ascii_lowercase().as_str() {
        "running" => ("info", "Running".to_string()),
        "queued" => ("info", "Queued".to_string()),
        "planned" => ("info", "Planned".to_string()),
        "retry_wait" => ("warn", "Retry Wait".to_string()),
        "dead_letter" => ("danger", "Dead Letter".to_string()),
        "failed" | "error" => ("danger", "Failed".to_string()),
        "blocked" => ("warn", "Blocked".to_string()),
        "succeeded" | "done" | "completed" => ("ok", "Succeeded".to_string()),
        "cancelled" | "canceled" => ("info", "Cancelled".to_string()),
        "" => ("info", "Unknown".to_string()),
        other => ("info", other.replace('_', " ")),
    }
}

pub(super) fn format_tracker_label(raw: &str) -> String {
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

pub(super) fn bundle_target_label(raw: &str) -> String {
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

pub(super) fn sort_transcript_keys(mut keys: Vec<String>) -> Vec<String> {
    crate::api::sort_slice_by(&mut keys, |a, b| {
        let a_ann = a
            .split_once(':')
            .map_or(a.as_str(), |(_, c)| c)
            .to_ascii_lowercase()
            .contains("announce");
        let b_ann = b
            .split_once(':')
            .map_or(b.as_str(), |(_, c)| c)
            .to_ascii_lowercase()
            .contains("announce");
        b_ann
            .cmp(&a_ann)
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
    });
    keys
}

/// Single source of truth merging DB network rows with live supervisor telemetry.
pub(super) fn merge_networks(st: &Value, db_nets: &[Value]) -> Vec<NetworkRow> {
    let tel_list = arr_field(st, &["networks"]);
    let net_ks_map = st.get("network_kill_switches").and_then(Value::as_object);
    let mut rows: Vec<NetworkRow> = Vec::new();
    let mut matched_tel_idx: HashSet<usize> = HashSet::new();

    for dbn in db_nets {
        let id = s_field(dbn, &["id"]).to_string();
        let name = s_field(dbn, &["name"]).to_string();
        let server = s_field(dbn, &["server"]).to_string();
        let port = i_field(dbn, &["port"]).max(0) as u16;
        let nick = s_field(dbn, &["nick"]).to_string();
        let use_tls = dbn.get("use_tls").and_then(Value::as_bool).unwrap_or(true);
        let enabled = b_field(dbn, &["enabled"]);
        let configured_channels: Vec<String> = arr_field(dbn, &["channels"])
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();

        let tel_pair = tel_list
            .iter()
            .enumerate()
            .find(|(_, t)| !id.is_empty() && s_field(t, &["network_id"]) == id)
            .or_else(|| {
                tel_list.iter().enumerate().find(|(_, t)| {
                    !name.is_empty() && s_field(t, &["name"]).eq_ignore_ascii_case(&name)
                })
            })
            .or_else(|| {
                tel_list.iter().enumerate().find(|(_, t)| {
                    !server.is_empty()
                        && s_field(t, &["server"]).eq_ignore_ascii_case(&server)
                        && s_field(t, &["nick"]).eq_ignore_ascii_case(&nick)
                })
            });

        let tel = tel_pair.map(|(idx, t)| {
            matched_tel_idx.insert(idx);
            t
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
        let announces_seen = tel.map_or(0, |t| i_field(t, &["announces_seen"]));
        let reconnect_count = tel.map_or(0, |t| i_field(t, &["reconnect_count"]));
        let last_connected_at = tel
            .map(|t| s_field(t, &["last_connected_at"]).to_string())
            .unwrap_or_default();
        let last_announce_at = tel
            .map(|t| s_field(t, &["last_announce_at"]).to_string())
            .unwrap_or_default();
        let last_error = tel
            .map(|t| s_field(t, &["last_error"]).to_string())
            .unwrap_or_default();

        rows.push(NetworkRow {
            id,
            name,
            server,
            port,
            nick,
            use_tls,
            enabled,
            connected,
            kill_switched: ks,
            configured_channels,
            joined,
            announces_seen,
            reconnect_count,
            last_connected_at,
            last_announce_at,
            last_error,
        });
    }

    for (idx, tel) in tel_list.iter().enumerate() {
        if matched_tel_idx.contains(&idx) {
            continue;
        }
        let server = s_field(tel, &["server"]).to_string();
        let nick = s_field(tel, &["nick"]).to_string();
        let raw_name = s_field(tel, &["name"]);
        let preset = s_field(tel, &["tracker_preset"]).to_string();
        let disp_name = if !raw_name.is_empty() {
            raw_name.to_string()
        } else if !preset.is_empty() {
            format_tracker_label(&preset)
        } else {
            server.clone()
        };
        let ks = net_ks_map.is_some_and(|m| {
            m.keys()
                .any(|k| k.eq_ignore_ascii_case(&disp_name) || k.eq_ignore_ascii_case(&preset))
        });
        let net_id = s_field(tel, &["network_id"]).to_string();
        let configured_channels: Vec<String> = arr_field(tel, &["configured_channels"])
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();
        let joined: Vec<String> = arr_field(tel, &["joined_channels"])
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();

        rows.push(NetworkRow {
            id: if net_id.is_empty() {
                disp_name.clone()
            } else {
                net_id
            },
            name: disp_name,
            server,
            port: i_field(tel, &["port"]).max(0) as u16,
            nick,
            use_tls: true,
            enabled: true,
            connected: b_field(tel, &["connected"]),
            kill_switched: ks,
            configured_channels,
            joined,
            announces_seen: i_field(tel, &["announces_seen"]),
            reconnect_count: i_field(tel, &["reconnect_count"]),
            last_connected_at: s_field(tel, &["last_connected_at"]).to_string(),
            last_announce_at: s_field(tel, &["last_announce_at"]).to_string(),
            last_error: s_field(tel, &["last_error"]).to_string(),
        });
    }

    rows
}

#[derive(Clone, Copy)]
pub(super) struct HeadlineInput {
    pub(super) racer_active: bool,
    pub(super) racer_loaded: bool,
    pub(super) global_ks: bool,
    pub(super) net_ks_count: usize,
    pub(super) filter_error: bool,
    pub(super) enabled_nets: usize,
    pub(super) connected_nets: usize,
    pub(super) listen_only: bool,
    pub(super) failed_jobs: usize,
    pub(super) retry_jobs: usize,
    pub(super) active_jobs: usize,
    pub(super) due_retention: usize,
}

/// Returns `(primary_sentence, is_fault, quiet_detail)` with strict ISA-18.2 priority.
pub(super) fn build_automation_headline(i: HeadlineInput) -> (String, bool, String) {
    let disconnected = i.enabled_nets.saturating_sub(i.connected_nets);
    let mut parts = Vec::new();
    if i.racer_active {
        if i.racer_loaded {
            if i.enabled_nets == 0 {
                parts.push("no IRC networks configured".to_string());
            } else {
                let mode = if i.listen_only {
                    "listen-only"
                } else {
                    "auto-snatch"
                };
                parts.push(crate::api::sbuf!(
                    i.connected_nets,
                    "/",
                    i.enabled_nets,
                    " IRC connected (",
                    mode,
                    ")"
                ));
            }
        } else {
            parts.push("loading IRC status".to_string());
        }
    } else {
        parts.push("IRC announcer off".to_string());
    }

    if i.failed_jobs > 0 || i.retry_jobs > 0 {
        parts.push(crate::api::sbuf!(
            i.failed_jobs,
            " attention · ",
            i.retry_jobs,
            " retrying"
        ));
    } else if i.active_jobs > 0 {
        parts.push(crate::api::fmt_suf(&i.active_jobs, " job(s) running"));
    } else {
        parts.push("queue clear".to_string());
    }

    if i.due_retention > 0 {
        parts.push(crate::api::fmt_suf(&i.due_retention, " retention due"));
    } else {
        parts.push("nothing due".to_string());
    }

    let detail = parts.join(" · ");

    if i.global_ks {
        return ("IRC speech guard tripped.".to_string(), true, detail);
    }
    if i.net_ks_count > 0 {
        let noun = if i.net_ks_count == 1 {
            "network kill-switched"
        } else {
            "networks kill-switched"
        };
        return (
            crate::api::sbuf!(i.net_ks_count, " IRC ", noun, "."),
            true,
            detail,
        );
    }
    if i.racer_active && i.racer_loaded && i.filter_error {
        return (
            "IRC filters failed to compile — matching paused.".to_string(),
            true,
            detail,
        );
    }
    if i.racer_active && i.racer_loaded && disconnected > 0 {
        let noun = if disconnected == 1 {
            "network"
        } else {
            "networks"
        };
        return (
            crate::api::sbuf!(disconnected, " IRC ", noun, " disconnected."),
            true,
            detail,
        );
    }
    if i.failed_jobs > 0 {
        let noun = if i.failed_jobs == 1 { "job" } else { "jobs" };
        return (
            crate::api::sbuf!(i.failed_jobs, " worker ", noun, " need attention."),
            true,
            detail,
        );
    }
    if i.due_retention > 0 {
        let noun = if i.due_retention == 1 {
            "item"
        } else {
            "items"
        };
        return (
            crate::api::sbuf!(i.due_retention, " retention ", noun, " due for review."),
            true,
            detail,
        );
    }
    if i.retry_jobs > 0 {
        let noun = if i.retry_jobs == 1 { "job" } else { "jobs" };
        return (
            crate::api::sbuf!(i.retry_jobs, " worker ", noun, " waiting to retry."),
            true,
            detail,
        );
    }
    if i.racer_active && !i.racer_loaded {
        return ("Checking automation status…".to_string(), false, detail);
    }
    ("Automation is running.".to_string(), false, detail)
}

pub(super) fn summarize_maint_detail(kind: MaintKind, v: &Value) -> (String, &'static str) {
    if b_field(v, &["deferred"]) {
        let reason = s_field(v, &["reason"]);
        return (
            if reason.is_empty() {
                "Deferred during active playback".to_string()
            } else {
                crate::api::fmt_pre("Deferred: ", &reason)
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
                crate::api::sbuf!(
                    "Evaluated ",
                    eval,
                    " · ",
                    flagged,
                    " flagged · ",
                    removed,
                    " removed"
                ),
                tone,
            )
        }
        MaintKind::Subtitles => {
            let scanned = i_field(v, &["scanned_files"]);
            let missing = i_field(v, &["missing_count"]);
            let queued = i_field(v, &["queued_count"]);
            let tone = if missing > 0 { "warn" } else { "ok" };
            (
                crate::api::sbuf!(
                    "Scanned ",
                    scanned,
                    " files · ",
                    missing,
                    " missing · ",
                    queued,
                    " queued"
                ),
                tone,
            )
        }
        MaintKind::Transcode => {
            let total = i_field(v, &["total_files"]);
            let jobs_len = arr_field(v, &["jobs"]).len();
            let codec = s_field(v, &["target_codec"]);
            let codec_s = if codec.is_empty() { "target" } else { codec };
            (
                crate::api::sbuf!(jobs_len, " planned of ", total, " files (", codec_s, ")"),
                if jobs_len > 0 { "info" } else { "ok" },
            )
        }
        MaintKind::Integrity => {
            let scanned = i_field(v, &["scanned"]);
            let healthy = i_field(v, &["healthy"]);
            let corrupt = i_field(v, &["corrupt"]);
            let tone = if corrupt > 0 { "danger" } else { "ok" };
            (
                crate::api::sbuf!(
                    "Scanned ",
                    scanned,
                    " · ",
                    healthy,
                    " healthy · ",
                    corrupt,
                    " corrupt"
                ),
                tone,
            )
        }
    }
}

/// Returns `(racer_ok, retention_ok, policy_ok)` once `/api/v1/modules` has hydrated.
fn automation_fetch_gates(modules: &[Value]) -> (bool, bool, bool) {
    if modules.is_empty() {
        return (false, false, false);
    }
    (
        crate::state::module_active_in(modules, "racer"),
        crate::state::module_active_in(modules, "retention"),
        crate::state::module_active_in(modules, "policy-sync"),
    )
}

pub fn automation_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let active_tab = RwSignal::new(AutoSubTab::Irc);

    let racer_st = d::sig_null();
    let racer_announces = d::sig_vals();
    let racer_stats = d::sig_null();
    let racer_networks = d::sig_vals();
    let networks_loaded = d::sig_bool(false);
    let racer_filters = d::sig_vals();
    let jobs = d::sig_vals();
    let job_counts_val = d::sig_null();
    let retention_q = d::sig_vals();
    let retention_rules = d::sig_vals();
    let bundles = d::sig_vals();
    let notifs = d::sig_vals();

    let irc_search = d::sig_str("");
    let irc_decision_filter = d::sig_str("all");
    let selected_announce_id = crate::components::dom::sig_opt_str();
    let selected_channel = crate::components::dom::sig_opt_str();
    let transcript_filter = d::sig_str("");
    let replaying_id = crate::components::dom::sig_opt_str();
    let reconnecting_net = crate::components::dom::sig_opt_str();
    let toggling_mode = d::sig_bool(false);
    let filter_form_open = d::sig_bool(false);
    let filter_test_open = d::sig_bool(false);
    let busy_filter_id = crate::components::dom::sig_opt_str();

    let job_status_filter = d::sig_str("all");
    let job_search = d::sig_str("");
    let busy_job_id = crate::components::dom::sig_opt_str();
    let retrying_bulk = d::sig_bool(false);

    let maint_busy = RwSignal::new(Option::<&'static str>::None);
    let last_maint = RwSignal::new(Option::<MaintOutput>::None);
    let transcode_jobs = d::sig_vals();

    let retention_busy = d::sig_bool(false);
    let retention_exec_busy = d::sig_bool(false);
    let retention_preview = crate::components::dom::sig_opt_val();
    let retention_exec_preview = crate::components::dom::sig_opt_val();
    let exempting_id = crate::components::dom::sig_opt_str();
    let syncing_bundle_id = crate::components::dom::sig_opt_str();
    let bundle_sync_preview = crate::components::dom::sig_opt_val();

    let auto_seq = crate::components::dom::sig_u64(0);
    let notif_seq = crate::components::dom::sig_u64(0);
    let pp_seq = crate::components::dom::sig_u64(0);
    let refreshing = d::sig_bool(false);
    let last_updated_iso = d::sig_str("");
    let load_err = d::sig_opt_str();
    let pp_err = d::sig_opt_str();

    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let seq = auto_seq.get_untracked().wrapping_add(1);
        auto_seq.set(seq);
        let _ = load_err.try_set(None);
        // Clear any prior retention execute preview receipt on refresh so stale digests are never reused.
        let _ = retention_exec_preview.try_set(None);
        let (racer_ok, retention_ok, policy_ok) =
            app.modules.with(|mods| automation_fetch_gates(mods));

        let expected = (if racer_ok { 4u8 } else { 0 })
            + (if retention_ok { 2 } else { 0 })
            + u8::from(policy_ok);
        let _ = refreshing.try_set(expected > 0);
        let rem = Arc::new(AtomicU8::new(expected));
        let mark_done = move |rem: &Arc<AtomicU8>, ok: bool| {
            if ok && auto_seq.try_get_untracked() == Some(seq) {
                let iso: String = js_sys::Date::new_0().to_iso_string().into();
                let _ = last_updated_iso.try_set(iso);
            }
            if rem.fetch_sub(1, Ordering::AcqRel) == 1 && auto_seq.try_get_untracked() == Some(seq)
            {
                let _ = refreshing.try_set(false);
            }
        };

        let record_err = move |label: &'static str, err: String| {
            let _ = load_err.try_update(|cur| {
                let entry = crate::api::sbuf!(label, ": ", err);
                match cur {
                    Some(existing) if !existing.is_empty() => {
                        existing.push_str(" · ");
                        existing.push_str(&entry);
                    }
                    _ => *cur = Some(entry),
                }
            });
        };

        if racer_ok {
            let r1 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/racer/status".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            let _ = racer_st.try_set(v);
                            true
                        }
                        Err(e) => {
                            record_err("racer status", e.to_string());
                            false
                        }
                    };
                    mark_done(&r1, ok);
                }),
            );
            let r2 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/racer/announces?limit=100".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            if let Some(stats) = v.get("stats") {
                                let _ = racer_stats.try_set(stats.clone());
                            }
                            let _ = racer_announces
                                .try_set(arr_field(&v, &["announces", "items"]).to_vec());
                            true
                        }
                        Err(e) => {
                            record_err("announces", e.to_string());
                            false
                        }
                    };
                    mark_done(&r2, ok);
                }),
            );
            let r3 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/racer/networks".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            let _ = networks_loaded.try_set(true);
                            let _ = racer_networks
                                .try_set(arr_field(&v, &["networks", "items"]).to_vec());
                            true
                        }
                        Err(e) => {
                            let _ = networks_loaded.try_set(false);
                            record_err("networks", e.to_string());
                            false
                        }
                    };
                    mark_done(&r3, ok);
                }),
            );
            let r4 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/racer/filters".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            let _ = racer_filters.try_set(
                                arr_field(&v, &["filters", "active_filters", "items"]).to_vec(),
                            );
                            true
                        }
                        Err(e) => {
                            record_err("filters", e.to_string());
                            false
                        }
                    };
                    mark_done(&r4, ok);
                }),
            );
        } else {
            let _ = racer_st.try_set(Value::Null);
            let _ = racer_announces.try_set(Vec::new());
            let _ = racer_stats.try_set(Value::Null);
            let _ = networks_loaded.try_set(false);
            let _ = racer_networks.try_set(Vec::new());
            let _ = racer_filters.try_set(Vec::new());
        }

        if retention_ok {
            let r5 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/retention/queue".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            let _ =
                                retention_q.try_set(arr_field(&v, &["queue", "items"]).to_vec());
                            true
                        }
                        Err(e) => {
                            record_err("retention queue", e.to_string());
                            false
                        }
                    };
                    mark_done(&r5, ok);
                }),
            );
            let r6 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/retention/rules".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            let _ = retention_rules
                                .try_set(arr_field(&v, &["rules", "items"]).to_vec());
                            true
                        }
                        Err(e) => {
                            record_err("retention rules", e.to_string());
                            false
                        }
                    };
                    mark_done(&r6, ok);
                }),
            );
        } else {
            let _ = retention_q.try_set(Vec::new());
            let _ = retention_rules.try_set(Vec::new());
        }

        if policy_ok {
            let r7 = Arc::clone(&rem);
            spawn_req_res(
                "GET",
                "/api/v1/policy/bundles".to_string(),
                None,
                Box::new(move |res| {
                    if auto_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let ok = match res {
                        Ok(v) => {
                            let _ = bundles.try_set(arr_field(&v, &["bundles", "items"]).to_vec());
                            true
                        }
                        Err(e) => {
                            record_err("policy bundles", e.to_string());
                            false
                        }
                    };
                    mark_done(&r7, ok);
                }),
            );
        } else {
            let _ = bundles.try_set(Vec::new());
        }
    }));

    // Notifications fetch (refresh tick / module gated)
    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let seq = notif_seq.get_untracked().wrapping_add(1);
        notif_seq.set(seq);
        if app.is_module_running("notifications") {
            spawn_req_res(
                "GET",
                "/api/v1/notifications".to_string(),
                None,
                Box::new(move |res| {
                    if notif_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let _ = notifs.try_set(
                                arr_field(&v, &["channels", "notifications", "items"]).to_vec(),
                            );
                        }
                        Err(e) => {
                            let _ =
                                pp_err.try_set(Some(crate::api::fmt_pre("notifications: ", &e)));
                        }
                    }
                }),
            );
        } else {
            let _ = notifs.try_set(Vec::new());
        }
    }));

    // Post-process jobs fetch (reacts to status chip + refresh_tick, with stale-response cancellation)
    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let filter = job_status_filter.get();
        let seq = pp_seq.get_untracked().wrapping_add(1);
        pp_seq.set(seq);
        let _ = pp_err.try_set(None);
        if app.has_postprocess_worker() {
            let url = match postprocess_status_query(&filter) {
                Some(st) => crate::api::fmt_pre("/api/v1/postprocess/jobs?limit=200&status=", st),
                None => "/api/v1/postprocess/jobs?limit=200".to_string(),
            };
            spawn_req_res(
                "GET",
                url,
                None,
                Box::new(move |res| {
                    if pp_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let iso: String = js_sys::Date::new_0().to_iso_string().into();
                            let _ = last_updated_iso.try_set(iso);
                            let list = arr_field(&v, &["jobs", "items"]).to_vec();
                            let _ = job_counts_val.try_set(v);
                            let _ = jobs.try_set(list);
                        }
                        Err(e) => {
                            let _ = pp_err.try_set(Some(crate::api::fmt_pre("jobs: ", &e)));
                        }
                    }
                }),
            );
        } else {
            let _ = job_counts_val.try_set(Value::Null);
            let _ = jobs.try_set(Vec::new());
        }
    }));

    let irc_state = IrcState {
        app,
        racer_st,
        racer_announces,
        racer_stats,
        racer_networks,
        networks_loaded,
        racer_filters,
        irc_search,
        irc_decision_filter,
        selected_announce_id,
        selected_channel,
        transcript_filter,
        replaying_id,
        reconnecting_net,
        toggling_mode,
        filter_form_open,
        filter_test_open,
        busy_filter_id,
    };
    let worker_state = WorkerState {
        app,
        jobs,
        job_counts_val,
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
        retention_exec_busy,
        retention_preview,
        retention_exec_preview,
        exempting_id,
        syncing_bundle_id,
        bundle_sync_preview,
    };

    let heading = crate::components::dom::el2(
        "workspace-heading",
        d::h2_cls(
            "workspace-title headline",
            vec![d::dyn_v_boxed(Box::new(move || {
                let st = racer_st.get();
                let db_nets = racer_networks.get();
                let merged = merge_networks(&st, &db_nets);
                let enabled_nets = merged.iter().filter(|n| n.enabled).count();
                let connected_nets = merged.iter().filter(|n| n.enabled && n.connected).count();
                let net_ks_count = st
                    .get("network_kill_switches")
                    .and_then(Value::as_object)
                    .map_or(0, |m| m.len());
                let jc = JobCounts::from_response(&job_counts_val.get(), &jobs.get());
                let due_ret = retention_q
                    .get()
                    .iter()
                    .filter(|r| retention_due(r))
                    .count();
                let (primary, is_fault, detail) = build_automation_headline(HeadlineInput {
                    racer_active: app.module_active("racer"),
                    racer_loaded: !st.is_null(),
                    global_ks: b_field(&st, &["kill_switched"]),
                    net_ks_count,
                    filter_error: !s_field(&st, &["filter_error"]).trim().is_empty(),
                    enabled_nets,
                    connected_nets,
                    listen_only: b_field(&st, &["listen_only"]),
                    failed_jobs: jc.failed,
                    retry_jobs: jc.retry_wait,
                    active_jobs: jc.running + jc.queued,
                    due_retention: due_ret,
                });
                vec![
                    d::span_t(if is_fault { "wrong-text" } else { "" }, primary),
                    d::span_t("quiet", crate::api::fmt_pre(" ", &detail)),
                ]
                .into_any()
            }))],
        ),
        crate::components::dom::el2(
            "ops-action-bar",
            d::dyn_v_boxed(Box::new(move || {
                let iso = last_updated_iso.get();
                if iso.is_empty() {
                    return d::empty();
                }
                let (lbl, tip) = format_time_badge(&iso);
                super::span_safe_title(
                    app,
                    "field-hint num",
                    tip,
                    crate::api::fmt_pre("Updated ", &lbl),
                )
            })),
            d::btn_icon_dis(
                "btn sm",
                IconKind::Refresh,
                14,
                Box::new(move || {
                    if refreshing.get() {
                        "Refreshing…".to_string()
                    } else {
                        "Refresh".to_string()
                    }
                }),
                Box::new(move || refreshing.get()),
                Box::new(move || app.trigger_refresh()),
            ),
        ),
    );

    let nav_bar = crate::components::dom::el1(
        "auto-nav-bar",
        d::el_role(
            "segmented",
            "tablist",
            "Automation workspaces".to_string(),
            false,
            vec![
                super::tab_btn_kids(
                    Box::new(move || active_tab.get() == AutoSubTab::Irc),
                    Box::new(move || active_tab.set(AutoSubTab::Irc)),
                    vec![
                        crate::components::dom::span_s("", "IRC Announcer"),
                        d::dyn_v_boxed(Box::new(move || {
                            let mods_empty = app.modules.get().is_empty();
                            if !mods_empty && !app.module_active("racer") {
                                return crate::components::dom::span_s("auto-tab-pill", "Off");
                            }
                            let st = racer_st.get();
                            if st.is_null() {
                                return d::empty();
                            }
                            let net_ks = st
                                .get("network_kill_switches")
                                .and_then(Value::as_object)
                                .map_or(0, |m| m.len());
                            if b_field(&st, &["kill_switched"]) || net_ks > 0 {
                                return crate::components::dom::span_s(
                                    "auto-tab-pill fault",
                                    "Kill-switched",
                                );
                            }
                            let merged = merge_networks(&st, &racer_networks.get());
                            let enabled = merged.iter().filter(|n| n.enabled).count();
                            let connected =
                                merged.iter().filter(|n| n.enabled && n.connected).count();
                            let offline = enabled.saturating_sub(connected);
                            if offline > 0 {
                                d::span_t(
                                    "auto-tab-pill fault",
                                    crate::api::fmt_suf(&offline, " offline"),
                                )
                            } else if enabled > 0 {
                                d::span_t(
                                    "auto-tab-pill",
                                    crate::api::sbuf!(connected, "/", enabled, " live"),
                                )
                            } else if b_field(&st, &["listen_only"]) {
                                crate::components::dom::span_s("auto-tab-pill", "Listen-only")
                            } else {
                                d::empty()
                            }
                        })),
                    ],
                ),
                super::tab_btn_kids(
                    Box::new(move || active_tab.get() == AutoSubTab::Worker),
                    Box::new(move || active_tab.set(AutoSubTab::Worker)),
                    vec![
                        crate::components::dom::span_s("", "Worker Queue"),
                        d::dyn_v_boxed(Box::new(move || {
                            let jc = JobCounts::from_response(&job_counts_val.get(), &jobs.get());
                            let wf = jc.waiting_or_failed();
                            if wf > 0 {
                                d::span_t("auto-tab-pill fault", crate::api::fmt_suf(&wf, " attn"))
                            } else if jc.running + jc.queued > 0 {
                                d::span_t(
                                    "auto-tab-pill",
                                    crate::api::fmt_suf(&(jc.running + jc.queued), " active"),
                                )
                            } else {
                                d::empty()
                            }
                        })),
                    ],
                ),
                super::tab_btn_kids(
                    Box::new(move || active_tab.get() == AutoSubTab::Maintenance),
                    Box::new(move || active_tab.set(AutoSubTab::Maintenance)),
                    vec![
                        crate::components::dom::span_s("", "Maintenance"),
                        d::dyn_v_boxed(Box::new(move || {
                            if maint_busy.get().is_some() {
                                return crate::components::dom::span_s("auto-tab-pill", "Running");
                            }
                            match last_maint.get() {
                                Some(out) => {
                                    let (_, tone) = summarize_maint_detail(out.kind, &out.data);
                                    if matches!(tone, "warn" | "danger") {
                                        crate::components::dom::span_s(
                                            "auto-tab-pill fault",
                                            "Review",
                                        )
                                    } else {
                                        d::empty()
                                    }
                                }
                                None => d::empty(),
                            }
                        })),
                    ],
                ),
                super::tab_btn_kids(
                    Box::new(move || active_tab.get() == AutoSubTab::Retention),
                    Box::new(move || active_tab.set(AutoSubTab::Retention)),
                    vec![
                        crate::components::dom::span_s("", "Retention & Policies"),
                        d::dyn_v_boxed(Box::new(move || {
                            let due = retention_q
                                .get()
                                .iter()
                                .filter(|r| retention_due(r))
                                .count();
                            let drift = bundles
                                .get()
                                .iter()
                                .filter(|b| b_field(b, &["drift_detected"]))
                                .count();
                            if due > 0 {
                                d::span_t("auto-tab-pill fault", crate::api::fmt_suf(&due, " due"))
                            } else if drift > 0 {
                                d::span_t(
                                    "auto-tab-pill fault",
                                    crate::api::fmt_suf(&drift, " drift"),
                                )
                            } else {
                                d::empty()
                            }
                        })),
                    ],
                ),
            ],
        ),
    );

    let alert_banners = d::dyn_v_boxed(Box::new(move || {
        let mut items = Vec::new();
        let combined = match (load_err.get(), pp_err.get()) {
            (Some(a), Some(b)) => Some(crate::api::sbuf!(a, " · ", b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(msg) = combined {
            items.push(d::el_role(
                "banner warn",
                "alert",
                String::new(),
                false,
                vec![
                    d::span_t(
                        "sensitive-text",
                        crate::api::fmt_pre("Some automation data failed to load: ", &msg),
                    ),
                    d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                ],
            ));
        }

        let st = racer_st.get();
        let global_ks = b_field(&st, &["kill_switched"]);
        let net_ks: Vec<(String, String)> = st
            .get("network_kill_switches")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("tripped").to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if global_ks || !net_ks.is_empty() {
            let reason = if global_ks {
                let r = s_field(&st, &["kill_switch_reason"]);
                if r.is_empty() {
                    "Global IRC speech guard tripped.".to_string()
                } else {
                    crate::api::fmt_pre("Global IRC speech guard tripped: ", r)
                }
            } else {
                let summary = net_ks
                    .iter()
                    .map(|(n, r)| crate::api::sbuf!(n, ": ", r))
                    .collect::<Vec<_>>()
                    .join(" · ");
                crate::api::fmt_pre("Network kill-switch active — ", &summary)
            };
            let mut kids = vec![crate::components::dom::el2(
                "f-1 mw-0",
                crate::components::dom::strong_s("IRC Speech Guard Tripped"),
                d::div_t("field-hint sensitive-text", reason),
            )];
            if active_tab.get() != AutoSubTab::Irc {
                kids.push(d::btn("btn xs", "Review IRC Networks", move || {
                    active_tab.set(AutoSubTab::Irc)
                }));
            }
            items.push(d::el_role(
                "banner danger",
                "alert",
                String::new(),
                false,
                kids,
            ));
        }
        if items.is_empty() {
            d::empty()
        } else {
            d::el("stack g-8", items)
        }
    }));

    let tab_body = d::dyn_v_boxed(Box::new(move || match active_tab.get() {
        AutoSubTab::Irc => irc::render(irc_state),
        AutoSubTab::Worker => worker::render(worker_state),
        AutoSubTab::Maintenance => maintenance::render(maint_state),
        AutoSubTab::Retention => retention::render(retention_state),
    }));

    crate::components::dom::el4(
        "page-wrap automation-page",
        heading,
        nav_bar,
        alert_banners,
        super::role_tabpanel("automation-panel", "automation-tab", tab_body),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_lite::json;

    #[test]
    fn automation_fetch_gates_wait_for_modules_and_respect_active_status() {
        assert_eq!(automation_fetch_gates(&[]), (false, false, false));

        let all_disabled = vec![
            json!({"id": "racer", "compiled": true, "state": "disabled"}),
            json!({"id": "retention", "compiled": true, "state": "disabled"}),
            json!({"id": "policy-sync", "compiled": true, "state": "disabled"}),
        ];
        assert_eq!(automation_fetch_gates(&all_disabled), (false, false, false));

        let active = vec![
            json!({"id": "racer", "compiled": true, "state": "running"}),
            json!({"id": "retention", "compiled": true, "state": "degraded", "dependency_satisfied": true}),
            json!({"id": "policy_sync", "compiled": true, "state": "running"}),
        ];
        assert_eq!(automation_fetch_gates(&active), (true, true, true));

        let blocked = vec![
            json!({"id": "racer", "compiled": true, "state": "running", "dependency_satisfied": false}),
            json!({"id": "retention", "compiled": false, "state": "not_compiled"}),
            json!({"id": "policy-sync", "compiled": true, "state": "failed"}),
        ];
        assert_eq!(automation_fetch_gates(&blocked), (false, false, false));
    }

    #[test]
    fn job_counts_prefers_server_counts_and_falls_back_to_list() {
        let slice = vec![json!({"status": "succeeded"})];
        let resp = json!({
            "total": 900,
            "counts": {
                "running": 1,
                "queued": 2,
                "retry_wait": 3,
                "dead_letter": 199,
                "blocked": 500,
                "succeeded": 195
            }
        });
        let jc = JobCounts::from_response(&resp, &slice);
        assert!(jc.server_backed);
        assert_eq!(jc.total, 900);
        assert_eq!(jc.running, 1);
        assert_eq!(jc.queued, 2);
        assert_eq!(jc.retry_wait, 3);
        assert_eq!(jc.blocked, 500);
        assert_eq!(jc.failed, 699);
        assert_eq!(jc.done, 195);

        let fb = JobCounts::from_response(&Value::Null, &slice);
        assert!(!fb.server_backed);
        assert_eq!(fb.total, 1);
        assert_eq!(fb.done, 1);
    }

    #[test]
    fn merge_networks_matches_by_id_name_and_keeps_disconnected_truthful() {
        let st = json!({
            "networks": [
                {
                    "name": "btn",
                    "network_id": "net-1",
                    "connected": true,
                    "tracker_preset": "btn",
                    "server": "irc.broadcasthe.net",
                    "port": 6697,
                    "nick": "user1",
                    "joined_channels": ["#btn-announce"],
                    "announces_seen": 12,
                    "reconnect_count": 2,
                    "last_announce_at": "2026-12-25T15:16:00Z"
                }
            ],
            "network_kill_switches": { "ptp": "guard" }
        });
        let db = vec![
            json!({
                "id": "net-1",
                "name": "BTN",
                "server": "irc.broadcasthe.net",
                "port": 6697,
                "nick": "renamed_user",
                "enabled": true,
                "use_tls": true
            }),
            json!({
                "id": "net-2",
                "name": "ptp",
                "server": "irc.passthepopcorn.me",
                "port": 6697,
                "nick": "user2",
                "enabled": true,
                "use_tls": true
            }),
        ];
        let rows = merge_networks(&st, &db);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].connected);
        assert_eq!(rows[0].announces_seen, 12);
        assert_eq!(rows[0].joined, vec!["#btn-announce"]);
        assert!(!rows[1].connected);
        assert!(rows[1].kill_switched);
    }

    #[test]
    fn sort_transcript_keys_puts_announce_channels_first() {
        let sorted = sort_transcript_keys(vec![
            "btn:#BTN".to_string(),
            "ptp:#ptp".to_string(),
            "btn:#btn-announce".to_string(),
            "ptp:#ptp-announce".to_string(),
        ]);
        assert_eq!(
            sorted,
            vec![
                "btn:#btn-announce",
                "ptp:#ptp-announce",
                "btn:#BTN",
                "ptp:#ptp"
            ]
        );
    }

    #[test]
    fn headline_prioritizes_faults_and_stays_calm_when_healthy() {
        let base = HeadlineInput {
            racer_active: true,
            racer_loaded: true,
            global_ks: false,
            net_ks_count: 0,
            filter_error: false,
            enabled_nets: 1,
            connected_nets: 1,
            listen_only: false,
            failed_jobs: 0,
            retry_jobs: 0,
            active_jobs: 0,
            due_retention: 0,
        };
        let (h, fault, d) = build_automation_headline(base);
        assert_eq!(h, "Automation is running.");
        assert!(!fault);
        assert!(d.contains("1/1 IRC connected"));

        let (h, fault, _) = build_automation_headline(HeadlineInput {
            connected_nets: 0,
            ..base
        });
        assert_eq!(h, "1 IRC network disconnected.");
        assert!(fault);

        let (h, fault, _) = build_automation_headline(HeadlineInput {
            connected_nets: 0,
            net_ks_count: 1,
            failed_jobs: 2,
            ..base
        });
        assert_eq!(h, "1 IRC network kill-switched.");
        assert!(fault);

        let (h, fault, _) = build_automation_headline(HeadlineInput {
            global_ks: true,
            net_ks_count: 1,
            ..base
        });
        assert_eq!(h, "IRC speech guard tripped.");
        assert!(fault);

        let (h, fault, _) = build_automation_headline(HeadlineInput {
            failed_jobs: 3,
            due_retention: 1,
            ..base
        });
        assert_eq!(h, "3 worker jobs need attention.");
        assert!(fault);
    }

    #[test]
    fn retention_and_policy_preview_guards_require_server_tokens() {
        assert!(!retention_exec_preview_ready(&Value::Null));
        assert!(!retention_exec_preview_ready(&json!({
            "dry_run": true,
            "review_digest": "rd1"
        })));
        assert!(!retention_exec_preview_ready(&json!({
            "dry_run": false,
            "review_digest": "rd1",
            "policy_digest": "pd1"
        })));
        assert!(retention_exec_preview_ready(&json!({
            "dry_run": true,
            "review_digest": "rd1",
            "policy_digest": "pd1"
        })));

        assert!(policy_review_tokens(&json!({"dry_run": true})).is_none());
        assert_eq!(
            policy_review_tokens(&json!({
                "dry_run": true,
                "review_id": "rev-1",
                "local_preview_revision": "lp-1",
                "content_digest": "sha-1"
            })),
            Some(("rev-1".into(), "lp-1".into(), "sha-1".into()))
        );
    }
}
