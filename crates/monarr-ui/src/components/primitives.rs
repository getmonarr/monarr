use crate::api::{arr_field, b_field, cat2, i_field, s_field};
use crate::components::icons::{icon, IconKind};
use crate::json_lite::Value;
use leptos::prelude::*;
use wasm_bindgen::JsCast;

// ---------------------------------------------------------------------------
// Pure-Rust Fixed-Row Viewport Virtualizer (~25-40 DOM rows for 1,500+ items)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VirtualWindow {
    pub start: usize,
    pub end: usize,
    pub top_pad_px: f64,
    pub bottom_pad_px: f64,
    pub row_h: f64,
}

pub fn calc_virtual_window(
    total: usize,
    scroll_top: f64,
    viewport_h: f64,
    row_h: f64,
    overscan: usize,
) -> VirtualWindow {
    if total == 0 || row_h <= 0.0 {
        return VirtualWindow {
            start: 0,
            end: 0,
            top_pad_px: 0.0,
            bottom_pad_px: 0.0,
            row_h: row_h.max(1.0),
        };
    }
    let first_visible = (scroll_top.max(0.0) / row_h).floor() as usize;
    let visible_count = (viewport_h / row_h).ceil() as usize + 1;
    let start = first_visible.saturating_sub(overscan).min(total);
    let end = (first_visible + visible_count + overscan).min(total);
    let top_pad_px = (start as f64) * row_h;
    let bottom_pad_px = (total.saturating_sub(end) as f64) * row_h;
    VirtualWindow {
        start,
        end,
        top_pad_px,
        bottom_pad_px,
        row_h,
    }
}

pub fn on_virtual_scroll(sig: RwSignal<f64>) -> impl Fn(web_sys::Event) + Copy {
    move |ev: web_sys::Event| {
        if let Some(el) = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        {
            sig.set(el.scroll_top() as f64);
        }
    }
}

#[inline(never)]
pub fn badge_icon(tone: &'static str, label: String, ico: IconKind) -> AnyView {
    let cls = cat2("badge ", tone);
    view! {
        <span class=cls>
            {icon(ico, 12)}
            <span>{label}</span>
        </span>
    }
    .into_any()
}

#[inline(never)]
pub fn status_badge(tone: &'static str, label: String) -> AnyView {
    let icon_kind = match tone {
        "ok" => IconKind::Check,
        "warn" => IconKind::Warn,
        "danger" => IconKind::Alert,
        "accent" => IconKind::Play,
        "violet" => IconKind::Shield,
        _ => IconKind::Info,
    };
    badge_icon(tone, label, icon_kind)
}

#[inline(never)]
pub fn kpi_tone(label: &'static str, value: String, detail: String, tone: &'static str) -> AnyView {
    let val_cls = if tone.is_empty() {
        "kpi-value".to_string()
    } else {
        cat2("kpi-value ", tone)
    };
    view! {
        <div class="kpi-card">
            <div class="kpi-label"><span>{label}</span></div>
            <div class=val_cls>{value}</div>
            {(!detail.is_empty()).then(|| view! { <div class="kpi-detail">{detail}</div> })}
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn kpi_card(label: &'static str, value: String, detail: String) -> AnyView {
    kpi_tone(label, value, detail, "")
}

#[inline(never)]
pub fn empty_state_s(title: String, detail: String) -> AnyView {
    view! {
        <div class="empty-state">
            {icon(IconKind::Info, 22)}
            <div class="fw-600 fg-1">{title}</div>
            {(!detail.is_empty()).then(|| view! { <div class="field-hint">{detail}</div> })}
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn empty_state(title: &'static str, detail: &'static str) -> AnyView {
    empty_state_s(title.to_string(), detail.to_string())
}

#[inline(never)]
pub fn sensitive(text: String) -> AnyView {
    view! { <span class="sensitive-text">{text}</span> }.into_any()
}

fn humanize_key(k: &str) -> String {
    k.replace('_', " ")
}

fn format_scalar(v: &Value) -> String {
    match v {
        Value::Null => "—".to_string(),
        Value::Bool(b) => {
            if *b {
                "Yes".to_string()
            } else {
                "No".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if s.is_empty() {
                "—".to_string()
            } else {
                s.clone()
            }
        }
        Value::Array(a) => crate::api::fmt_suf(&(a.len()), " item(s)"),
        Value::Object(m) => crate::api::fmt_suf(&(m.len()), " field(s)"),
    }
}

#[inline(never)]
pub fn raw_json(value: Value, label: &'static str) -> AnyView {
    if value.is_null() {
        return view! { <span></span> }.into_any();
    }
    let pretty = crate::json_lite::to_string_pretty(&value).unwrap_or_default();
    view! {
        <details class="debug-raw">
            <summary>{label}</summary>
            <pre class="code-block sensitive-text scroll-sm mt-6">{pretty}</pre>
        </details>
    }
    .into_any()
}

#[inline(never)]
pub fn structured(value: Value, empty_hint: &'static str, show_raw: bool) -> AnyView {
    let empty_hint = empty_hint.to_string();
    if value.is_null() {
        return view! {
            <div class="field-hint">
                {if empty_hint.is_empty() { "No data available yet.".to_string() } else { empty_hint }}
            </div>
        }
        .into_any();
    }

    let raw_clone = value.clone();
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return view! {
                    <div class="field-hint">
                        {if empty_hint.is_empty() { "Empty response.".to_string() } else { empty_hint }}
                    </div>
                }
                .into_any();
            }
            let mut scalars = Vec::new();
            let mut nested = Vec::new();
            for (k, v) in map {
                match v {
                    Value::Object(_) | Value::Array(_) => nested.push((k, v)),
                    _ => scalars.push((k, v)),
                }
            }

            view! {
                <div class="stack">
                    {(!scalars.is_empty()).then(|| view! {
                        <div class="kv-grid">
                            {scalars.into_iter().map(|(k, v)| {
                                let key_lbl = humanize_key(&k);
                                let body = match v {
                                    Value::Bool(b) => status_badge(
                                        if b { "ok" } else { "info" },
                                        if b { "Enabled / Yes" } else { "No" }.to_string(),
                                    ),
                                    other => view! {
                                        <div class="kv-val sensitive-text">{format_scalar(&other)}</div>
                                    }.into_any(),
                                };
                                view! {
                                    <div class="kv-item">
                                        <div class="kv-key">{key_lbl}</div>
                                        {body}
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    })}

                    {nested.into_iter().map(|(k, v)| {
                        let key_lbl = humanize_key(&k);
                        match v {
                            Value::Array(items) => view! {
                                <div class="subbox stack">
                                    <div class="row">
                                        <strong class="fs-125 caps">{key_lbl}</strong>
                                        <span class="badge mono">{crate::api::fmt_suf(&(items.len()), " item(s)")}</span>
                                    </div>
                                    {(!items.is_empty()).then(|| view! {
                                        <div class="stack">
                                            {items.into_iter().take(25).map(|it| {
                                                let title = s_field(&it, &["app_name", "name", "title", "path", "url", "release", "reason", "id"]).to_string();
                                                let sub = s_field(&it, &["stop_command", "start_command", "status", "state", "detail", "explanation", "tracker", "category", "domain"]).to_string();
                                                let line = if !title.is_empty() {
                                                    title
                                                } else {
                                                    format_scalar(&it)
                                                };
                                                view! {
                                                    <div class="row fs-125">
                                                        <span class="trunc sensitive-text">{line}</span>
                                                        {(!sub.is_empty()).then(|| view! { <span class="badge sensitive-text">{sub}</span> })}
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    })}
                                </div>
                            }.into_any(),
                            Value::Object(inner) => view! {
                                <div class="subbox stack">
                                    <div class="row">
                                        <strong class="fs-125 caps">{key_lbl}</strong>
                                        <span class="badge mono">{crate::api::fmt_suf(&(inner.len()), " fields")}</span>
                                    </div>
                                    <div class="kv-grid">
                                        {inner.into_iter().take(12).map(|(ik, iv)| view! {
                                            <div class="kv-item">
                                                <div class="kv-key">{humanize_key(&ik)}</div>
                                                <div class="kv-val sensitive-text">{format_scalar(&iv)}</div>
                                            </div>
                                        }).collect_view()}
                                    </div>
                                </div>
                            }.into_any(),
                            _ => view! { <span></span> }.into_any(),
                        }
                    }).collect_view()}

                    {show_raw.then(|| raw_json(raw_clone.clone(), "Inspect raw JSON"))}
                </div>
            }.into_any()
        }
        Value::Array(items) => {
            if items.is_empty() {
                return view! {
                    <div class="field-hint">
                        {if empty_hint.is_empty() { "No entries returned.".to_string() } else { empty_hint }}
                    </div>
                }
                .into_any();
            }
            view! {
                <div class="stack">
                    {items.into_iter().take(40).map(|it| {
                        let title = s_field(&it, &["app_name", "name", "title", "path", "release", "url", "id"]).to_string();
                        let sub = s_field(&it, &["stop_command", "start_command", "status", "state", "reason", "detail", "tracker", "domain"]).to_string();
                        let line = if !title.is_empty() { title } else { format_scalar(&it) };
                        view! {
                            <div class="subbox row">
                                <span class="trunc sensitive-text fw-500">{line}</span>
                                {(!sub.is_empty()).then(|| view! { <span class="badge sensitive-text">{sub}</span> })}
                            </div>
                        }
                    }).collect_view()}
                    {show_raw.then(|| raw_json(raw_clone.clone(), "Inspect raw JSON"))}
                </div>
            }.into_any()
        }
        other => view! {
            <div class="subbox sensitive-text">{format_scalar(&other)}</div>
        }
        .into_any(),
    }
}

fn detect_audio_channels(raw_title: &str) -> Option<&'static str> {
    let lower = raw_title.to_ascii_lowercase();
    for ch in ["7.1", "5.1", "2.0", "1.0"] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(ch) {
            let idx = search_from + rel;
            let after = idx + ch.len();
            let prefix = &lower[..idx];
            let before_ok = idx == 0
                || prefix
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_ascii_alphanumeric())
                || ["ddp", "dd", "ac3", "dts", "aac", "flac", "lpcm", "pcm"]
                    .iter()
                    .any(|pfx| prefix.ends_with(pfx));
            let after_ok = after == lower.len()
                || lower[after..]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_ascii_alphanumeric());
            if before_ok && after_ok {
                return Some(ch);
            }
            search_from = idx + 1;
        }
    }
    None
}

fn fmt_parsed_token(kind: &str, raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() || norm == "unknown" {
        return None;
    }
    let mapped = match (kind, norm.as_str()) {
        ("res", "r2160p" | "2160p") => "2160p",
        ("res", "r1080p" | "1080p") => "1080p",
        ("res", "r720p" | "720p") => "720p",
        ("res", "r576p" | "576p") => "576p",
        ("res", "r480p" | "480p") => "480p",
        ("src", "remux") => "REMUX",
        ("src", "blu_ray" | "bluray") => "Blu-ray",
        ("src", "web_dl" | "webdl") => "WEB-DL",
        ("src", "web_rip" | "webrip") => "WEBRip",
        ("src", "hdtv") => "HDTV",
        ("src", "dvd") => "DVD",
        ("src", "cam") => "CAM",
        ("src", "cd") => "CD",
        ("src", "vinyl") => "Vinyl",
        ("src", "web_audio") => "WEB Audio",
        ("vcodec", "av1") => "AV1",
        ("vcodec", "hevc" | "h265" | "x265") => "HEVC",
        ("vcodec", "h264" | "x264" | "avc") => "H.264",
        ("vcodec", "xvid") => "XviD",
        ("hdr", "sdr") => return None,
        ("hdr", "dolby_vision" | "dv") => "Dolby Vision",
        ("hdr", "hdr10_plus" | "hdr10+") => "HDR10+",
        ("hdr", "hdr10") => "HDR10",
        ("audio", "true_hd_atmos") => "TrueHD Atmos",
        ("audio", "true_hd") => "TrueHD",
        ("audio", "dts_hd_ma") => "DTS-HD MA",
        ("audio", "dts_hd_hra") => "DTS-HD HRA",
        ("audio", "dts") => "DTS",
        ("audio", "ddp_atmos") => "DD+ Atmos",
        ("audio", "ddp") => "DD+",
        ("audio", "ac3") => "AC-3",
        ("audio", "lpcm") => "LPCM",
        ("audio", "flac24") => "FLAC 24-bit",
        ("audio", "flac") => "FLAC",
        ("audio", "mp3320") => "MP3 320",
        ("audio", "aac") => "AAC",
        _ => return Some(raw.trim().to_string()),
    };
    Some(mapped.to_string())
}

fn fmt_season_episode_pack(parsed: &Value, sonarr: &Value) -> Option<String> {
    let season = parsed.get("season").and_then(Value::as_u64).or_else(|| {
        sonarr
            .get("season_numbers")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_i64)
            .and_then(|n| u64::try_from(n).ok())
    });
    let mut eps: Vec<u64> = arr_field(parsed, &["episodes"])
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    if eps.is_empty() {
        eps = arr_field(sonarr, &["episode_numbers"])
            .iter()
            .filter_map(Value::as_i64)
            .filter_map(|n| u64::try_from(n).ok())
            .collect();
    }
    let episode = parsed
        .get("episode")
        .and_then(Value::as_u64)
        .or_else(|| eps.first().copied());
    let abs_eps: Vec<u64> = arr_field(parsed, &["absolute_episodes"])
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    let is_pack = b_field(parsed, &["is_season_pack"]) || b_field(sonarr, &["full_season"]);
    let air_date = {
        let a = s_field(parsed, &["air_date"]);
        if a.is_empty() {
            s_field(sonarr, &["air_date"])
        } else {
            a
        }
    };

    if let Some(s) = season {
        let mut out = if eps.len() > 1 {
            crate::api::sbuf!(
                "S",
                crate::api::PadVal(&(s), 2),
                "E",
                crate::api::PadVal(&(eps[0]), 2),
                "-E",
                crate::api::PadVal(&(eps[eps.len() - 1]), 2)
            )
        } else if let Some(e) = episode {
            crate::api::sbuf!(
                "S",
                crate::api::PadVal(&(s), 2),
                "E",
                crate::api::PadVal(&(e), 2)
            )
        } else {
            crate::api::fmt_pre("S", &(crate::api::PadVal(&(s), 2)))
        };
        if is_pack {
            out.push_str(" (Season Pack)");
        }
        return Some(out);
    }
    if is_pack {
        return Some("Season Pack".to_string());
    }
    if !abs_eps.is_empty() {
        return Some(if abs_eps.len() > 1 {
            crate::api::sbuf!("Abs ", abs_eps[0], "-", abs_eps[abs_eps.len() - 1])
        } else {
            crate::api::fmt_pre("Abs ", &(abs_eps[0]))
        });
    }
    if !air_date.is_empty() {
        return Some(crate::api::fmt_pre("Air ", &(air_date)));
    }
    None
}

fn first_non_empty(candidates: &[&str]) -> String {
    candidates
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

fn collect_parsed_tokens(value: &Value) -> (String, Vec<(&'static str, String, bool)>) {
    let parsed = value.get("parsed").unwrap_or(value);
    let sonarr = value.get("sonarr_parse").unwrap_or(&Value::Null);
    let radarr = value.get("radarr_parse").unwrap_or(&Value::Null);
    let raw_title = s_field(parsed, &["raw_title"]);
    let clean_title = first_non_empty(&[
        s_field(parsed, &["clean_title"]),
        s_field(radarr, &["clean_title", "primary_movie_title"]),
        s_field(sonarr, &["clean_series_title", "series_title"]),
    ]);

    let mut tokens: Vec<(&'static str, String, bool)> = Vec::new();
    let res_raw = s_field(parsed, &["resolution", "quality"]);
    if let Some(res) = fmt_parsed_token("res", res_raw) {
        tokens.push(("Resolution", res, false));
    }
    let src_raw = s_field(parsed, &["source", "media_source"]);
    if let Some(src) = fmt_parsed_token("src", src_raw) {
        tokens.push(("Source", src, false));
    }
    let vc_raw = s_field(parsed, &["video_codec"]);
    if let Some(vc) = fmt_parsed_token("vcodec", vc_raw) {
        tokens.push(("Video Codec", vc, false));
    }
    let hdr_raw = s_field(parsed, &["hdr"]);
    if let Some(hdr) = fmt_parsed_token("hdr", hdr_raw) {
        tokens.push(("HDR", hdr, false));
    }
    let audio_raw = s_field(parsed, &["audio"]);
    if let Some(mut audio) = fmt_parsed_token("audio", audio_raw) {
        let ch = s_field(parsed, &["audio_channels"]);
        let ch_disp = if !ch.is_empty() {
            Some(ch)
        } else {
            detect_audio_channels(raw_title)
        };
        if let Some(c) = ch_disp {
            audio.push_str(&crate::api::fmt_pre(" ", &(c)));
        }
        if b_field(parsed, &["is_lossless_audio"]) {
            audio.push_str(" · Lossless");
        }
        tokens.push(("Audio", audio, false));
    }
    let group = first_non_empty(&[
        s_field(parsed, &["release_group", "group"]),
        s_field(sonarr, &["release_group"]),
        s_field(radarr, &["release_group"]),
    ]);
    if !group.is_empty() {
        tokens.push(("Release Group", group, true));
    }
    if let Some(ep_pack) = fmt_season_episode_pack(parsed, sonarr) {
        tokens.push(("Episode / Pack", ep_pack, false));
    }
    let year = parsed
        .get("year")
        .and_then(Value::as_u64)
        .or_else(|| radarr.get("year").and_then(Value::as_u64))
        .unwrap_or(0);
    if year > 0 {
        tokens.push(("Year", year.to_string(), false));
    }
    let edition = first_non_empty(&[s_field(parsed, &["edition"]), s_field(radarr, &["edition"])]);
    if !edition.is_empty() {
        tokens.push(("Edition", edition, false));
    }
    let is_proper = b_field(parsed, &["is_proper"]);
    let is_repack = b_field(parsed, &["is_repack"]);
    if is_proper || is_repack {
        let rev = match (is_proper, is_repack) {
            (true, true) => "PROPER · REPACK",
            (true, false) => "PROPER",
            (false, true) => "REPACK",
            (false, false) => "",
        };
        tokens.push(("Revision", rev.to_string(), false));
    }
    let fmt_tag = s_field(parsed, &["format_tag"]);
    if !fmt_tag.is_empty() {
        tokens.push(("Format", fmt_tag.to_ascii_uppercase(), false));
    }
    let hc_subs = s_field(parsed, &["hardcoded_subs"]);
    if !hc_subs.is_empty() {
        tokens.push(("Hardcoded Subs", hc_subs.to_string(), false));
    }
    (clean_title, tokens)
}

fn sb_banner(cls: &'static str, role: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <div class=cls role=role>{kids}</div> }.into_any()
}

fn sb_ul_sensitive(items: Vec<String>) -> AnyView {
    let lis: Vec<AnyView> = items
        .into_iter()
        .map(|reason| view! { <li class="sensitive-text">{reason}</li> }.into_any())
        .collect();
    view! { <ul class="list-compact">{lis}</ul> }.into_any()
}

#[inline(never)]
pub fn score_breakdown(value: Value) -> AnyView {
    use crate::components::dom;

    if value.is_null() {
        return dom::div_t(
            "field-hint",
            "Enter any release title above to inspect parsed tokens and custom-format weights."
                .to_string(),
        );
    }

    let raw_clone = value.clone();
    let err_msg = s_field(&value, &["error", "message"]).to_string();
    if !err_msg.is_empty() && value.get("parsed").is_none() && value.get("total_score").is_none() {
        return dom::el(
            "stack",
            vec![
                sb_banner(
                    "banner danger",
                    "alert",
                    vec![
                        status_badge("danger", "Evaluation Error".to_string()),
                        dom::span_t("sensitive-text", err_msg),
                    ],
                ),
                raw_json(raw_clone, "Inspect raw JSON"),
            ],
        );
    }

    let reject_reasons: Vec<String> = arr_field(&value, &["reject_reasons", "rejections"])
        .iter()
        .filter_map(|r| {
            if let Some(s) = r.as_str() {
                (!s.trim().is_empty()).then(|| s.to_string())
            } else {
                let m = s_field(r, &["message", "reason", "detail"]);
                (!m.trim().is_empty()).then(|| m.to_string())
            }
        })
        .collect();

    let accepted = value
        .get("accepted")
        .and_then(Value::as_bool)
        .or_else(|| {
            value
                .get("decision")
                .and_then(|d| d.get("approved"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(reject_reasons.is_empty());
    let meets_cutoff = b_field(&value, &["meets_cutoff"]);
    let profile = s_field(&value, &["profile", "profile_name"]).to_string();
    let base_score = i_field(&value, &["base_quality_score", "base_score"]);
    let cf_score = i_field(&value, &["custom_format_score", "cf_score"]);
    let cf_cls = if cf_score > 0 {
        "badge ok mono"
    } else if cf_score < 0 {
        "badge danger mono"
    } else {
        "badge mono"
    };

    let (clean_title, tokens) = collect_parsed_tokens(&value);
    let hits = {
        let primary = arr_field(&value, &["hits"]);
        if !primary.is_empty() {
            primary.to_vec()
        } else {
            arr_field(&value, &["custom_formats", "matched_formats", "formats"]).to_vec()
        }
    };

    let mut left_badges = vec![status_badge(
        if accepted { "ok" } else { "danger" },
        if accepted { "Accepted" } else { "Rejected" }.to_string(),
    )];
    if accepted {
        left_badges.push(if meets_cutoff {
            badge_icon("ok", "Meets upgrade cutoff".to_string(), IconKind::Check)
        } else {
            badge_icon("warn", "Eligible for upgrades".to_string(), IconKind::Play)
        });
    }
    if !profile.is_empty() {
        left_badges.push(dom::span_t(
            "badge accent",
            crate::api::fmt_pre("Profile: ", &(profile)),
        ));
    }

    let right_badges = dom::el(
        "flex wrap",
        vec![
            dom::span_t(
                cf_cls,
                crate::api::fmt_pre("Format points: ", &(crate::api::SignedVal(&(cf_score)))),
            ),
            dom::span_t(
                "badge mono",
                crate::api::fmt_pre("Base Quality: ", &(base_score)),
            ),
        ],
    );

    let mut sections = vec![dom::el(
        "subbox flex wrap jc-sb g-8",
        vec![dom::el("flex wrap", left_badges), right_badges],
    )];

    if let Some(sim) = value.get("simulation") {
        let name = s_field(sim, &["profile"]);
        let kind = s_field(sim, &["kind"]).to_uppercase();
        let action = if accepted { "accepts" } else { "skips" };
        let quality = value
            .get("parsed")
            .map(|v| s_field(v, &["resolution", "quality"]))
            .unwrap_or("");
        let size = i_field(sim, &["size_bytes"]);
        let size = if size > 0 {
            format!("{:.2} GiB", size as f64 / 1_073_741_824.)
        } else {
            "size unknown".to_string()
        };
        sections.insert(
            0,
            dom::div_t(
                "sensitive-text",
                format!(
                    "{kind} profile {name} ({}) {action} {}.",
                    s_field(sim, &["source"]),
                    if quality.is_empty() {
                        "this release"
                    } else {
                        quality
                    }
                ),
            ),
        );
        sections.push(dom::div_t("overview-detail",format!("Simulation · {} min · {size} · 10 seeders and 10 peers · assumed available with no library or queue conflicts. No search or download.", i_field(sim,&["runtime_minutes"]))));
    }

    if !reject_reasons.is_empty() {
        let cnt = reject_reasons.len();
        sections.push(sb_banner(
            "banner danger col-start g-6",
            "alert",
            vec![
                status_badge(
                    "danger",
                    crate::api::fmt_wrap("Rejection Reasons (", &(cnt), ")"),
                ),
                sb_ul_sensitive(reject_reasons),
            ],
        ));
    }

    let mut tok_head = vec![dom::span_t(
        "field-label",
        "Parsed Release Tokens".to_string(),
    )];
    if !clean_title.is_empty() {
        tok_head.push(dom::span_t(
            "field-hint trunc sensitive-text",
            crate::api::fmt_pre("Title: ", &(clean_title)),
        ));
    }
    let tok_body = if tokens.is_empty() {
        dom::div_t(
            "field-hint",
            "No structured release tokens detected.".to_string(),
        )
    } else {
        dom::kv_grid(
            tokens
                .into_iter()
                .map(|(k, v, sensitive)| {
                    (
                        k,
                        v,
                        if sensitive {
                            "kv-val mono sensitive-text"
                        } else {
                            "kv-val"
                        },
                    )
                })
                .collect(),
        )
    };
    sections.push(dom::el(
        "subbox stack g-8",
        vec![dom::el("row", tok_head), tok_body],
    ));

    let hits_cnt = hits.len();
    let hits_body = if hits.is_empty() {
        dom::div_t(
            "field-hint",
            "No custom formats matched this release".to_string(),
        )
    } else {
        dom::el(
            "flex wrap",
            hits.into_iter()
                .map(|cf| {
                    let name = s_field(&cf, &["name", "title", "id"]).to_string();
                    let pts = i_field(&cf, &["score", "weight"]);
                    let cls = if pts > 0 {
                        "badge ok mono"
                    } else if pts < 0 {
                        "badge danger mono"
                    } else {
                        "badge info mono"
                    };
                    dom::span_t(
                        cls,
                        crate::api::sbuf!(name, " (", crate::api::SignedVal(&(pts)), ")"),
                    )
                })
                .collect(),
        )
    };
    sections.push(dom::el(
        "subbox stack g-8",
        vec![
            dom::el(
                "row",
                vec![
                    dom::span_t("field-label", "Matched Custom Formats".to_string()),
                    dom::span_t("badge mono", hits_cnt.to_string()),
                ],
            ),
            hits_body,
        ],
    ));

    sections.push(raw_json(raw_clone, "Inspect raw JSON"));
    dom::el("stack", sections)
}
