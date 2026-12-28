use crate::api::{
    arr_field, b_field, copy_to_clipboard, fmt_duration, fmt_fixed2, fmt_trimmed2, i_field,
    s_field, short_iso_time, spawn_req_cb, spawn_req_res, url_encode, window,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Map, Value};
use crate::state::{AppState, ModuleStatus, Route};
use leptos::prelude::*;
use std::collections::BTreeSet;

const STANDARD_CATEGORIES: &[(u32, &str)] = &[
    (2000, "2000 Movies"),
    (5000, "5000 TV"),
    (5070, "5070 Anime"),
    (3000, "3000 Audio"),
    (1000, "1000 Console"),
    (4000, "4000 PC"),
    (7000, "7000 Books"),
    (6000, "6000 XXX"),
];

const ADAPTER_KINDS: &[(&str, &str)] = &[
    ("torznab", "Torznab"),
    ("newznab", "Newznab"),
    ("unit3d", "UNIT3D"),
    ("gazelle", "Gazelle"),
    ("btn_json_rpc", "BroadcasTheNet (JSON-RPC)"),
    ("ptp", "PassThePopcorn (PTP)"),
    ("hdbits", "HDBits"),
    ("beyond_hd", "BeyondHD (BHD)"),
    ("file_list", "FileList"),
    ("avistaz", "AvistaZ Network"),
    ("torrent_rss", "Torrent RSS / Atom"),
    ("nyaa", "Nyaa.si"),
];

const SAMPLE_RELEASES: &[(&str, &str)] = &[
    (
        "4K Movie REMUX",
        "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.HDR10.TrueHD.Atmos.7.1-FraMeSToR",
    ),
    (
        "4K TV WEB-DL",
        "Severance.S02E01.2160p.ATVP.WEB-DL.DDP5.1.Atmos.DV.H.265-NTb",
    ),
    (
        "1080p Season Pack",
        "Andor.S01.REPACK.1080p.BluRay.x264-DON",
    ),
    ("Rejected CAM", "Gladiator.II.2024.1080p.HDCAM.x264-CAMGRP"),
];

const FALLBACK_PROFILES: &[(&str, &str)] = &[
    ("default", "Preset: default"),
    ("uhd-remux", "Preset: uhd-remux"),
    ("hd-bluray-web", "Preset: hd-bluray-web"),
];

#[derive(Clone)]
struct CredField {
    field: String,
    label: String,
    placeholder: String,
    required: bool,
    vault_slot: Option<String>,
}

#[derive(Clone, Copy)]
struct CardActions {
    testing_id: RwSignal<Option<String>>,
    test_feedback: RwSignal<Option<(String, bool, String)>>,
    toggling_id: RwSignal<Option<String>>,
    resetting_id: RwSignal<Option<String>>,
    confirm_delete_id: RwSignal<Option<String>>,
}

#[derive(Clone, Copy)]
struct IndexerForm {
    open: RwSignal<bool>,
    step: RwSignal<u8>,
    editing_id: RwSignal<Option<String>>,
    preset_search: RwSignal<String>,
    preset_group: RwSignal<String>,
    preset_id: RwSignal<String>,
    name: RwSignal<String>,
    url: RwSignal<String>,
    url_redacted: RwSignal<bool>,
    url_redacted_preview: RwSignal<String>,
    kind: RwSignal<String>,
    privacy: RwSignal<String>,
    priority: RwSignal<String>,
    enabled: RwSignal<bool>,
    api_key: RwSignal<String>,
    api_user: RwSignal<String>,
    passkey: RwSignal<String>,
    cookie: RwSignal<String>,
    extra_pid: RwSignal<String>,
    show_api_key: RwSignal<bool>,
    show_api_user: RwSignal<bool>,
    show_passkey: RwSignal<bool>,
    show_cookie: RwSignal<bool>,
    show_pid: RwSignal<bool>,
    cfg_creds: RwSignal<[bool; 5]>,
    selected_cats: RwSignal<Vec<u32>>,
    custom_cats_csv: RwSignal<String>,
    rpm: RwSignal<String>,
    burst: RwSignal<String>,
    max_qph: RwSignal<String>,
    interactive_reserve: RwSignal<String>,
    hunt_enabled: RwSignal<bool>,
    seed_ratio: RwSignal<String>,
    seed_time_mins: RwSignal<String>,
    flaresolverr_enabled: RwSignal<bool>,
    flaresolverr_forbidden_srv: RwSignal<bool>,
    saving: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
    verify_result: RwSignal<Option<(bool, String)>>,
}

impl IndexerForm {
    fn new() -> Self {
        Self {
            open: d::sig_bool(false),
            step: RwSignal::new(0),
            editing_id: RwSignal::new(None),
            preset_search: d::sig_str(""),
            preset_group: d::sig_str("all"),
            preset_id: d::sig_str(""),
            name: d::sig_str(""),
            url: d::sig_str(""),
            url_redacted: d::sig_bool(false),
            url_redacted_preview: d::sig_str(""),
            kind: d::sig_str("torznab"),
            privacy: d::sig_str("private"),
            priority: d::sig_str("25"),
            enabled: d::sig_bool(true),
            api_key: d::sig_str(""),
            api_user: d::sig_str(""),
            passkey: d::sig_str(""),
            cookie: d::sig_str(""),
            extra_pid: d::sig_str(""),
            show_api_key: d::sig_bool(false),
            show_api_user: d::sig_bool(false),
            show_passkey: d::sig_bool(false),
            show_cookie: d::sig_bool(false),
            show_pid: d::sig_bool(false),
            cfg_creds: RwSignal::new([false; 5]),
            selected_cats: RwSignal::new(vec![2000, 5000]),
            custom_cats_csv: d::sig_str(""),
            rpm: d::sig_str("20"),
            burst: d::sig_str("5"),
            max_qph: d::sig_str("300"),
            interactive_reserve: d::sig_str(""),
            hunt_enabled: d::sig_bool(true),
            seed_ratio: d::sig_str(""),
            seed_time_mins: d::sig_str(""),
            flaresolverr_enabled: d::sig_bool(false),
            flaresolverr_forbidden_srv: d::sig_bool(false),
            saving: d::sig_bool(false),
            form_error: RwSignal::new(None),
            verify_result: RwSignal::new(None),
        }
    }

    fn clear_secret_inputs(self) {
        self.api_key.set(String::new());
        self.api_user.set(String::new());
        self.passkey.set(String::new());
        self.cookie.set(String::new());
        self.extra_pid.set(String::new());
        self.show_api_key.set(false);
        self.show_api_user.set(false);
        self.show_passkey.set(false);
        self.show_cookie.set(false);
        self.show_pid.set(false);
    }

    fn open_add(self) {
        self.step.set(0);
        self.editing_id.set(None);
        self.preset_search.set(String::new());
        self.preset_group.set("all".to_string());
        self.preset_id.set(String::new());
        self.name.set(String::new());
        self.url.set(String::new());
        self.url_redacted.set(false);
        self.url_redacted_preview.set(String::new());
        self.kind.set("torznab".to_string());
        self.privacy.set("private".to_string());
        self.priority.set("25".to_string());
        self.enabled.set(true);
        self.clear_secret_inputs();
        self.cfg_creds.set([false; 5]);
        self.selected_cats.set(vec![2000, 5000]);
        self.custom_cats_csv.set(String::new());
        self.rpm.set("20".to_string());
        self.burst.set("5".to_string());
        self.max_qph.set("300".to_string());
        self.interactive_reserve.set(String::new());
        self.hunt_enabled.set(true);
        self.seed_ratio.set(String::new());
        self.seed_time_mins.set(String::new());
        self.flaresolverr_enabled.set(false);
        self.flaresolverr_forbidden_srv.set(false);
        self.saving.set(false);
        self.form_error.set(None);
        self.verify_result.set(None);
        self.open.set(true);
    }

    fn open_edit(self, idx: &Value) {
        let id = s_field(idx, &["id"]).to_string();
        let name = s_field(idx, &["name"]).to_string();
        let raw_url = s_field(idx, &["redacted_url", "url", "base_url"]);
        let is_redacted = crate::views::ops::url_has_redaction(raw_url);
        let url = if is_redacted {
            String::new()
        } else {
            raw_url.to_string()
        };
        self.url_redacted.set(is_redacted);
        self.url_redacted_preview.set(if is_redacted {
            raw_url.to_string()
        } else {
            String::new()
        });
        let kind = normalize_kind_str(s_field(idx, &["kind"]));
        let preset_id = s_field(idx, &["preset_id"]).to_string();
        let privacy = {
            let p = s_field(idx, &["privacy"]);
            if p.is_empty() {
                if matches!(kind.as_str(), "nyaa" | "torrent_rss") {
                    "public".to_string()
                } else {
                    "private".to_string()
                }
            } else {
                p.to_ascii_lowercase()
            }
        };
        let priority = idx
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(25)
            .to_string();
        let enabled = idx.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let cats: Vec<u32> = arr_field(idx, &["categories"])
            .iter()
            .filter_map(Value::as_u64)
            .filter_map(|n| u32::try_from(n).ok())
            .collect();
        let (std_cats, extra_csv) = split_categories(&cats);
        let rpm = idx
            .get("requests_per_minute")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .unwrap_or(10)
            .to_string();
        let burst = idx
            .get("burst")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .unwrap_or(3)
            .to_string();
        let max_qph = idx
            .get("max_queries_per_hour")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let interactive_reserve = idx
            .get("interactive_reserve")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let hunt_enabled = idx
            .get("hunt_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let seed_ratio = idx
            .get("seed_ratio")
            .and_then(Value::as_f64)
            .filter(|&r| r > 0.0)
            .map(fmt_ratio_input)
            .unwrap_or_default();
        let seed_time_mins = idx
            .get("seed_time_mins")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let fs_forbidden = b_field(idx, &["flaresolverr_forbidden"])
            || is_flaresolverr_forbidden(&kind, &url, &name, &preset_id);
        let fs_enabled = !fs_forbidden && b_field(idx, &["flaresolverr_enabled"]);
        let creds_obj = idx.get("configured_credentials");
        let pid_set = idx
            .get("extra_params")
            .and_then(|v| v.get("pid"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let cfg_creds = [
            creds_obj.is_some_and(|c| b_field(c, &["api_key"])),
            creds_obj.is_some_and(|c| b_field(c, &["api_user"])),
            creds_obj.is_some_and(|c| b_field(c, &["passkey"])),
            creds_obj.is_some_and(|c| b_field(c, &["cookie"])),
            pid_set,
        ];

        self.step.set(1);
        self.editing_id.set(Some(id));
        self.preset_search.set(String::new());
        self.preset_group.set("all".to_string());
        self.preset_id.set(preset_id);
        self.name.set(name);
        self.url.set(url);
        self.kind.set(if kind.is_empty() {
            "torznab".to_string()
        } else {
            kind
        });
        self.privacy.set(privacy);
        self.priority.set(priority);
        self.enabled.set(enabled);
        self.clear_secret_inputs();
        self.cfg_creds.set(cfg_creds);
        self.selected_cats.set(std_cats);
        self.custom_cats_csv.set(extra_csv);
        self.rpm.set(rpm);
        self.burst.set(burst);
        self.max_qph.set(max_qph);
        self.interactive_reserve.set(interactive_reserve);
        self.hunt_enabled.set(hunt_enabled);
        self.seed_ratio.set(seed_ratio);
        self.seed_time_mins.set(seed_time_mins);
        self.flaresolverr_forbidden_srv.set(fs_forbidden);
        self.flaresolverr_enabled.set(fs_enabled);
        self.saving.set(false);
        self.form_error.set(None);
        self.verify_result.set(None);
        self.open.set(true);
    }

    fn apply_preset(self, p: &Value) {
        let pid = s_field(p, &["id"]).to_string();
        let pname = s_field(p, &["name"]).to_string();
        let purl = s_field(p, &["default_url", "base_url", "url"]).to_string();
        let pkind = normalize_kind_str(s_field(p, &["kind"]));
        let ppriv = {
            let pr = s_field(p, &["privacy"]);
            if pr.is_empty() {
                "private".to_string()
            } else {
                pr.to_ascii_lowercase()
            }
        };
        let cats: Vec<u32> = arr_field(p, &["default_categories", "categories"])
            .iter()
            .filter_map(Value::as_u64)
            .filter_map(|n| u32::try_from(n).ok())
            .collect();
        let (std_cats, extra_csv) = split_categories(&cats);
        let rpm = p
            .get("default_rpm")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .unwrap_or(10)
            .to_string();
        let burst = p
            .get("default_burst")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .unwrap_or(3)
            .to_string();
        let max_qph = p
            .get("default_max_qph")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n.to_string())
            .unwrap_or_default();

        self.preset_id.set(pid.clone());
        self.name.set(pname.clone());
        self.url.set(purl.clone());
        if !pkind.is_empty() {
            self.kind.set(pkind.clone());
        }
        self.privacy.set(ppriv);
        self.selected_cats.set(std_cats);
        self.custom_cats_csv.set(extra_csv);
        self.rpm.set(rpm);
        self.burst.set(burst);
        self.max_qph.set(max_qph);
        self.clear_secret_inputs();
        self.form_error.set(None);
        self.verify_result.set(None);
        if is_flaresolverr_forbidden(&pkind, &purl, &pname, &pid) {
            self.flaresolverr_enabled.set(false);
        }
    }

    fn apply_preset_and_advance(self, p: &Value) {
        self.apply_preset(p);
        self.step.set(1);
    }

    fn open_custom_source(self) {
        // Start clean even when returning from a preset with its own rate limits.
        self.open_add();
        self.step.set(1);
    }

    fn cred_signals(self, field: &str) -> (RwSignal<String>, RwSignal<bool>) {
        match field {
            "api_user" => (self.api_user, self.show_api_user),
            "passkey" => (self.passkey, self.show_passkey),
            "cookie" => (self.cookie, self.show_cookie),
            "extra_params.pid" | "pid" => (self.extra_pid, self.show_pid),
            _ => (self.api_key, self.show_api_key),
        }
    }
}

fn fmt_ratio_input(v: f64) -> String {
    fmt_trimmed2(v)
}

fn normalize_kind_str(raw: &str) -> String {
    let k = raw.trim().to_ascii_lowercase();
    if k == "filelist" {
        "file_list".to_string()
    } else {
        k
    }
}

fn is_nab_kind(kind: &str) -> bool {
    matches!(normalize_kind_str(kind).as_str(), "torznab" | "newznab")
}

fn adapter_short_label(kind: &str) -> &'static str {
    match normalize_kind_str(kind).as_str() {
        "torznab" => "Torznab",
        "newznab" => "Newznab",
        "unit3d" => "UNIT3D",
        "gazelle" => "Gazelle",
        "btn_json_rpc" => "BTN JSON-RPC",
        "ptp" => "PTP",
        "hdbits" => "HDBits",
        "beyond_hd" => "BeyondHD",
        "file_list" => "FileList",
        "avistaz" => "AvistaZ",
        "torrent_rss" => "RSS",
        "nyaa" => "Nyaa",
        "cardigann" => "Cardigann",
        _ => "Custom",
    }
}

fn title_case_chip(raw: &str) -> String {
    let mut chars = raw.trim().chars();
    match chars.next() {
        Some(c) => {
            let mut out = c.to_uppercase().to_string();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

fn extract_url_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .map(|s| crate::api::fmt_suf(s, "]"))
    } else {
        host_port.split(':').next().map(ToOwned::to_owned)
    }?;
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty() && !host.contains("example.") && !host.contains("[redacted]")).then_some(host)
}

fn preset_is_added(preset: &Value, existing: &[Value]) -> bool {
    let pid = s_field(preset, &["id"]).trim();
    if pid.is_empty() || pid.ends_with("-generic") || pid == "torrent-rss" {
        return false;
    }
    let p_host = extract_url_host(s_field(preset, &["default_url", "base_url", "url"]));
    existing.iter().any(|idx| {
        let idx_pid = s_field(idx, &["preset_id"]).trim();
        if !idx_pid.is_empty() && idx_pid.eq_ignore_ascii_case(pid) {
            return true;
        }
        if let Some(ref ph) = p_host {
            let idx_host =
                extract_url_host(s_field(idx, &["domain", "base_url", "url", "redacted_url"]));
            if idx_host.as_deref() == Some(ph.as_str()) {
                return true;
            }
        }
        false
    })
}

fn normalize_slug(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

fn is_flaresolverr_forbidden(kind: &str, url: &str, name: &str, preset_id: &str) -> bool {
    let k = kind.trim().to_ascii_lowercase();
    let p = preset_id.trim().to_ascii_lowercase();
    if matches!(k.as_str(), "btn_json_rpc" | "ptp") || matches!(p.as_str(), "btn" | "ptp") {
        return true;
    }
    let u = url.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    u.contains("broadcasthe.net")
        || u.contains("landof.tv")
        || u.contains("passthepopcorn.me")
        || n.contains("broadcasthenet")
        || n.contains("passthepopcorn")
}

fn split_categories(all: &[u32]) -> (Vec<u32>, String) {
    let mut std_cats = Vec::new();
    let mut extra = Vec::new();
    for &c in all {
        if STANDARD_CATEGORIES.iter().any(|(sc, _)| *sc == c) {
            if !std_cats.contains(&c) {
                std_cats.push(c);
            }
        } else {
            extra.push(c.to_string());
        }
    }
    (std_cats, extra.join(", "))
}

fn merge_categories(std_cats: &[u32], csv: &str) -> Vec<u32> {
    let mut set = BTreeSet::new();
    for &c in std_cats {
        set.insert(c);
    }
    for tok in csv.split([',', ' ', '\t']) {
        let t = tok.trim();
        if let Ok(n) = t.parse::<u32>() {
            if n > 0 {
                set.insert(n);
            }
        }
    }
    set.into_iter().collect()
}

fn resolve_preset<'a>(
    presets: &'a [Value],
    preset_id: &str,
    id: &str,
    kind: &str,
    url: &str,
    allow_fuzzy: bool,
) -> Option<&'a Value> {
    let pid = preset_id.trim();
    if !pid.is_empty() {
        if let Some(p) = presets
            .iter()
            .find(|p| s_field(p, &["id"]).eq_ignore_ascii_case(pid))
        {
            return Some(p);
        }
    }
    if !allow_fuzzy {
        return None;
    }
    let id_t = id.trim();
    if !id_t.is_empty() {
        if let Some(p) = presets
            .iter()
            .find(|p| s_field(p, &["id"]).eq_ignore_ascii_case(id_t))
        {
            return Some(p);
        }
    }
    let u_low = url.trim().trim_end_matches('/').to_ascii_lowercase();
    if !u_low.is_empty() {
        if let Some(p) = presets.iter().find(|p| {
            let def = s_field(p, &["default_url"])
                .trim()
                .trim_end_matches('/')
                .to_ascii_lowercase();
            !def.is_empty() && (u_low == def || u_low.starts_with(&def))
        }) {
            return Some(p);
        }
    }
    let k_norm = normalize_kind_str(kind);
    let kind_matches: Vec<&Value> = presets
        .iter()
        .filter(|p| normalize_kind_str(s_field(p, &["kind"])) == k_norm)
        .collect();
    if kind_matches.len() == 1 {
        return Some(kind_matches[0]);
    }
    kind_matches
        .into_iter()
        .find(|p| s_field(p, &["id"]).ends_with("-generic"))
}

fn cred_fields_for(matched_preset: Option<&Value>, kind: &str) -> Vec<CredField> {
    if let Some(p) = matched_preset {
        let mut out = Vec::new();
        for f in arr_field(p, &["fields"]) {
            let field = s_field(f, &["field"]).to_string();
            if field.is_empty() || field == "url" {
                continue;
            }
            let slot = s_field(f, &["vault_slot_default"]);
            out.push(CredField {
                field,
                label: s_field(f, &["label"]).to_string(),
                placeholder: s_field(f, &["placeholder"]).to_string(),
                required: b_field(f, &["required"]),
                vault_slot: (!slot.is_empty()).then(|| slot.to_string()),
            });
        }
        return out;
    }

    let make = |field: &str, label: &str, ph: &str, req: bool, slot: Option<&str>| CredField {
        field: field.to_string(),
        label: label.to_string(),
        placeholder: ph.to_string(),
        required: req,
        vault_slot: slot.map(ToString::to_string),
    };
    match normalize_kind_str(kind).as_str() {
        "ptp" => vec![
            make(
                "api_user",
                "ApiUser",
                "PTP ApiUser header token",
                true,
                Some("ptp.api_user"),
            ),
            make(
                "api_key",
                "ApiKey",
                "PTP ApiKey header token",
                true,
                Some("ptp.api_key"),
            ),
        ],
        "btn_json_rpc" => vec![make(
            "api_key",
            "API Key",
            "BTN JSON-RPC API key",
            true,
            Some("btn.api_key"),
        )],
        "hdbits" => vec![
            make(
                "api_user",
                "Username",
                "HDBits username",
                true,
                Some("hdbits.username"),
            ),
            make(
                "passkey",
                "Passkey",
                "HDBits passkey",
                true,
                Some("hdbits.passkey"),
            ),
        ],
        "beyond_hd" => vec![
            make(
                "api_key",
                "API Key",
                "BeyondHD API key",
                true,
                Some("bhd.api_key"),
            ),
            make(
                "passkey",
                "RSS Key",
                "BeyondHD RSS key (required for download URLs)",
                false,
                Some("bhd.rss_key"),
            ),
        ],
        "file_list" => vec![
            make(
                "api_user",
                "Username",
                "FileList username",
                true,
                Some("filelist.username"),
            ),
            make(
                "passkey",
                "Passkey",
                "FileList API passkey",
                true,
                Some("filelist.passkey"),
            ),
        ],
        "avistaz" => vec![
            make("api_user", "Username", "Tracker username", true, None),
            make(
                "passkey",
                "Password",
                "Tracker account password",
                true,
                None,
            ),
            make(
                "extra_params.pid",
                "Personal PID",
                "32-char PID token",
                true,
                None,
            ),
        ],
        "torrent_rss" | "nyaa" => Vec::new(),
        _ => vec![make(
            "api_key",
            "API Key",
            "Tracker API key or token",
            true,
            None,
        )],
    }
}

fn check_cred_sealed(
    field: &str,
    vault_slot: Option<&str>,
    effective_id: &str,
    cfg_creds: [bool; 5],
    secrets: &[Value],
) -> (bool, String) {
    let from_cfg = match field {
        "api_key" => cfg_creds[0],
        "api_user" => cfg_creds[1],
        "passkey" => cfg_creds[2],
        "cookie" => cfg_creds[3],
        "extra_params.pid" | "pid" => cfg_creds[4],
        _ => false,
    };
    let short_field = field.strip_prefix("extra_params.").unwrap_or(field);
    let dyn_slot = (!effective_id.is_empty())
        .then(|| crate::api::sbuf!("indexer.", effective_id, ".", short_field));
    for sec in secrets {
        let key = s_field(sec, &["key", "name"]);
        let matches_slot = vault_slot.is_some_and(|s| key.eq_ignore_ascii_case(s))
            || dyn_slot
                .as_deref()
                .is_some_and(|s| key.eq_ignore_ascii_case(s));
        if matches_slot && b_field(sec, &["configured", "is_set", "present"]) {
            let hint = s_field(sec, &["hint"]).to_string();
            return (true, hint);
        }
    }
    (from_cfg, String::new())
}

fn submit_indexer(app: AppState, form: IndexerForm, presets: Vec<Value>, verify: bool) {
    let name = form.name.get_untracked().trim().to_string();
    let url = form.url.get_untracked().trim().to_string();
    let kind = normalize_kind_str(&form.kind.get_untracked());
    let preset_id = form.preset_id.get_untracked().trim().to_string();
    let privacy = form.privacy.get_untracked().trim().to_ascii_lowercase();
    if name.is_empty() {
        form.form_error
            .set(Some("Enter a name for this search source.".to_string()));
        return;
    }
    let editing_existing = form.editing_id.get_untracked().is_some();
    let keep_stored_url = editing_existing && form.url_redacted.get_untracked() && url.is_empty();
    let url_low = url.to_ascii_lowercase();
    if !keep_stored_url {
        if !(url_low.starts_with("http://") || url_low.starts_with("https://")) {
            form.form_error.set(Some(
                "Enter a full address starting with http:// or https://.".to_string(),
            ));
            return;
        }
        if crate::views::ops::url_has_redaction(&url) {
            form.form_error.set(Some(
                "Enter the full address without [REDACTED], or leave it blank to keep the saved address.".to_string(),
            ));
            return;
        }
    }

    let priority: i32 = match crate::views::ops::parse_req_i64(
        &form.priority.get_untracked(),
        "Priority",
        Some(0),
        Some(1000),
    ) {
        Ok(n) => n as i32,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let rpm: u32 = match crate::views::ops::parse_req_u64(
        &form.rpm.get_untracked(),
        "Requests / Min",
        1,
        Some(u32::MAX as u64),
    ) {
        Ok(n) => n as u32,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let burst: u32 = match crate::views::ops::parse_req_u64(
        &form.burst.get_untracked(),
        "Burst",
        1,
        Some(u32::MAX as u64),
    ) {
        Ok(n) => n as u32,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let max_qph_val = match crate::views::ops::parse_opt_u64(
        &form.max_qph.get_untracked(),
        "Max Queries / Hour",
        false,
    ) {
        Ok(Some(n)) => json!(n),
        Ok(None) => Value::Null,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let int_res_val = match crate::views::ops::parse_opt_u64(
        &form.interactive_reserve.get_untracked(),
        "Interactive Reserve",
        false,
    ) {
        Ok(Some(n)) => json!(n),
        Ok(None) => Value::Null,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let seed_ratio_val = match crate::views::ops::parse_opt_f64(
        &form.seed_ratio.get_untracked(),
        "Min Seed Ratio",
        false,
    ) {
        Ok(Some(r)) => json!(r),
        Ok(None) => Value::Null,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let seed_time_val = match crate::views::ops::parse_opt_u64(
        &form.seed_time_mins.get_untracked(),
        "Min Seed Time (mins)",
        false,
    ) {
        Ok(Some(m)) => json!(m),
        Ok(None) => Value::Null,
        Err(msg) => {
            form.form_error.set(Some(msg));
            return;
        }
    };
    let categories = merge_categories(
        &form.selected_cats.get_untracked(),
        &form.custom_cats_csv.get_untracked(),
    );
    let forbidden = is_flaresolverr_forbidden(&kind, &url, &name, &preset_id)
        || form.flaresolverr_forbidden_srv.get_untracked();
    let flaresolverr_enabled = !forbidden && form.flaresolverr_enabled.get_untracked();

    let mut creds = Map::new();
    for (k, sig) in [
        ("api_key", form.api_key),
        ("api_user", form.api_user),
        ("passkey", form.passkey),
        ("cookie", form.cookie),
    ] {
        let val = sig.get_untracked();
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            creds.insert(k.to_string(), json!(trimmed));
        }
    }

    let mut payload = Map::new();
    if let Some(eid) = form.editing_id.get_untracked() {
        payload.insert("id".to_string(), json!(eid));
    } else if !preset_id.is_empty() {
        let preset_name = presets
            .iter()
            .find(|p| s_field(p, &["id"]).eq_ignore_ascii_case(&preset_id))
            .map(|p| s_field(p, &["name"]))
            .unwrap_or("");
        if (preset_id.ends_with("-generic") || preset_id == "torrent-rss")
            && !name.eq_ignore_ascii_case(preset_name)
        {
            let slug = normalize_slug(&name);
            if !slug.is_empty() {
                payload.insert("id".to_string(), json!(slug));
            }
        }
    }
    payload.insert("name".to_string(), json!(name));
    if !keep_stored_url {
        payload.insert("url".to_string(), json!(url));
    }
    payload.insert("kind".to_string(), json!(kind));
    if !preset_id.is_empty() {
        payload.insert("preset_id".to_string(), json!(preset_id));
    }
    if !privacy.is_empty() {
        payload.insert("privacy".to_string(), json!(privacy));
    }
    payload.insert("priority".to_string(), json!(priority));
    payload.insert("enabled".to_string(), json!(form.enabled.get_untracked()));
    payload.insert("categories".to_string(), json!(categories));
    payload.insert("requests_per_minute".to_string(), json!(rpm));
    payload.insert("burst".to_string(), json!(burst));
    payload.insert("max_queries_per_hour".to_string(), max_qph_val);
    payload.insert("interactive_reserve".to_string(), int_res_val);
    payload.insert(
        "hunt_enabled".to_string(),
        json!(form.hunt_enabled.get_untracked()),
    );
    payload.insert("seed_ratio".to_string(), seed_ratio_val);
    payload.insert("seed_time_mins".to_string(), seed_time_val);
    payload.insert(
        "flaresolverr_enabled".to_string(),
        json!(flaresolverr_enabled),
    );
    payload.insert("credentials".to_string(), Value::Object(creds));
    payload.insert("verify".to_string(), json!(verify));

    let pid_val = form.extra_pid.get_untracked();
    let pid_trimmed = pid_val.trim();
    if !pid_trimmed.is_empty() && pid_trimmed != "***" {
        payload.insert("extra_params".to_string(), json!({ "pid": pid_trimmed }));
    }

    form.form_error.set(None);
    form.verify_result.set(None);
    form.saving.set(true);

    spawn_req_res(
        "POST",
        "/api/v1/indexers".to_string(),
        Some(Value::Object(payload)),
        Box::new(move |res| {
            let _ = form.saving.try_set(false);
            match res {
                Ok(v) => {
                    app.trigger_refresh();
                    let saved_id = s_field(&v, &["id"]).to_string();
                    if !saved_id.is_empty() && form.editing_id.get_untracked().is_none() {
                        let _ = form.editing_id.try_set(Some(saved_id));
                    }
                    form.clear_secret_inputs();
                    if let Some(idx_view) = v.get("indexer") {
                        let creds_obj = idx_view.get("configured_credentials");
                        let has_pid = idx_view
                            .get("extra_params")
                            .and_then(|ep| ep.get("pid"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        let _ = form.cfg_creds.try_set([
                            creds_obj.is_some_and(|c| b_field(c, &["api_key"])),
                            creds_obj.is_some_and(|c| b_field(c, &["api_user"])),
                            creds_obj.is_some_and(|c| b_field(c, &["passkey"])),
                            creds_obj.is_some_and(|c| b_field(c, &["cookie"])),
                            has_pid,
                        ]);
                    }

                    if verify {
                        if let Some(vr) = v.get("verify_result") {
                            let ok = b_field(vr, &["ok"]);
                            let base_msg = if ok {
                                let m = s_field(vr, &["message"]);
                                if m.is_empty() {
                                    "Connection succeeded.".to_string()
                                } else {
                                    m.to_string()
                                }
                            } else {
                                let e = s_field(vr, &["error", "message"]);
                                if e.is_empty() {
                                    "Couldn’t connect. Check the address and credentials."
                                        .to_string()
                                } else {
                                    e.to_string()
                                }
                            };
                            let lat = vr
                                .get("latency_ms")
                                .and_then(Value::as_u64)
                                .map(|ms| crate::api::fmt_wrap(" (", &ms, " ms)"))
                                .unwrap_or_default();
                            let hint = s_field(vr, &["recovery_hint"]);
                            let msg = if !ok && !hint.is_empty() {
                                crate::api::sbuf!(base_msg, lat, " · ", hint)
                            } else {
                                crate::api::sbuf!(base_msg, lat)
                            };
                            let _ = form.verify_result.try_set(Some((ok, msg.clone())));
                            app.toast(if ok { "ok" } else { "warn" }, msg);
                        } else {
                            let msg="The server saved this source but returned no test result. Test the connection again.";
                            let _ = form.verify_result.try_set(Some((false, msg.into())));
                            app.toast("warn", msg);
                        }
                    } else {
                        let _ = form.open.try_set(false);
                        app.toast("ok", "Search source saved");
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = form.form_error.try_set(Some(msg.clone()));
                    app.toast("danger", msg);
                }
            }
        }),
    );
}

fn btn_approval_link(approval: &Value) -> AnyView {
    let mut href = "https://broadcasthe.net/user.php?action=edit".to_string();
    if let Some(id) = approval
        .get("user_id")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
    {
        href.push_str("&userid=");
        href.push_str(&id.to_string());
    }
    href.push_str("#section5.editprofile");
    d::ext_link("btn xs sensitive-text", href, "Authorize IP on BTN ↗")
}

fn render_indexer_card(
    app: AppState,
    idx: Value,
    form: IndexerForm,
    actions: CardActions,
) -> AnyView {
    let testing_id = actions.testing_id;
    let test_feedback = actions.test_feedback;
    let toggling_id = actions.toggling_id;
    let resetting_id = actions.resetting_id;
    let id = s_field(&idx, &["id"]).to_string();
    let name = s_field(&idx, &["name"]).to_string();
    let kind = s_field(&idx, &["kind"]).to_string();
    let is_btn = kind == "btn_json_rpc";
    let protocol = s_field(&idx, &["protocol"]).to_string();
    let privacy = s_field(&idx, &["privacy"]).to_string();
    let source_app = s_field(&idx, &["source_app"]).to_string();
    let priority = i_field(&idx, &["priority"]);
    let enabled = b_field(&idx, &["enabled"]);
    let url = s_field(&idx, &["redacted_url", "domain", "base_url", "url"]).to_string();
    let torznab_path = s_field(&idx, &["torznab_path"]).to_string();
    let consecutive_failures = i_field(&idx, &["consecutive_failures"]).max(0);
    let circuit_open_until = s_field(&idx, &["circuit_open_until"]).to_string();
    let last_error = s_field(&idx, &["last_error"]).to_string();
    let degraded = consecutive_failures > 0 || !circuit_open_until.is_empty();

    let stats = idx.get("stats");
    let queries = stats.map(|s| i_field(s, &["queries"])).unwrap_or(0);
    let avg_ms = stats
        .map(|s| i_field(s, &["avgResponseTimeMs"]))
        .unwrap_or(0);
    let failed = stats.map(|s| i_field(s, &["failedQueries"])).unwrap_or(0);

    let quota = idx.get("hourly_quota");
    let q_cap = quota.map(|q| i_field(q, &["cap"])).unwrap_or(0);
    let q_used = quota.map(|q| i_field(q, &["used"])).unwrap_or(0);
    let q_reserve = quota
        .map(|q| i_field(q, &["interactive_reserve"]))
        .unwrap_or(0);
    let q_reset = quota.map(|q| i_field(q, &["reset_in_secs"])).unwrap_or(0);

    let seed_ratio = idx
        .get("seed_ratio")
        .and_then(Value::as_f64)
        .filter(|&r| r > 0.0);
    let seed_time_mins = idx
        .get("seed_time_mins")
        .and_then(Value::as_u64)
        .filter(|&m| m > 0);
    let flaresolverr = b_field(&idx, &["flaresolverr_enabled"]);
    let hunt_enabled = idx
        .get("hunt_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let (status_tone, status_label) = if !enabled {
        ("info", "Disabled".to_string())
    } else if !circuit_open_until.is_empty() {
        ("danger", "Circuit Open".to_string())
    } else if consecutive_failures > 0 {
        (
            "warn",
            crate::api::fmt_wrap("Degraded (", &(consecutive_failures), ")"),
        )
    } else if idx.get("searchable").and_then(Value::as_bool) == Some(false) {
        ("warn", "Search unavailable".to_string())
    } else {
        ("info", "Enabled".to_string())
    };

    let idx_for_edit = idx.clone();
    let id_tog = id.clone();
    let id_tst = id.clone();
    let id_rst = id.clone();
    let id_del_arm = id.clone();
    let id_tst_busy = id.clone();
    let id_tog_busy = id.clone();
    let id_rst_busy = id.clone();
    let name_aria = name.clone();
    let id_fb = id;
    let tz_copy = torznab_path;

    let name_title = name.clone();
    let url_title = url.clone();
    let mut head_left = vec![crate::views::ops::div_safe_title(
        app,
        "card-title sensitive-text",
        name_title,
        name,
    )];
    if !url.is_empty() {
        head_left.push(crate::views::ops::div_safe_title(
            app,
            "field-hint trunc sensitive-text",
            url_title,
            url,
        ));
    }

    let mut badges: Vec<AnyView> = Vec::new();
    if !kind.is_empty() {
        badges.push(d::span_t("badge mono", kind));
    }
    if !protocol.is_empty() {
        badges.push(d::span_t("badge", protocol));
    }
    if !privacy.is_empty() {
        let cls = if privacy.eq_ignore_ascii_case("private") {
            "badge violet"
        } else {
            "badge info"
        };
        badges.push(d::span_t(cls, privacy));
    }
    badges.push(d::span_t(
        "badge mono",
        crate::api::fmt_pre("P", &(priority)),
    ));
    if !source_app.is_empty() && !source_app.eq_ignore_ascii_case("monarr") {
        badges.push(d::span_t("badge accent", source_app));
    }
    if !hunt_enabled {
        badges.push(crate::components::dom::span_s("badge", "No Hunt"));
    }
    if flaresolverr {
        badges.push(crate::components::dom::span_s("badge warn", "FlareSolverr"));
    }

    let mut card_kids = vec![
        crate::components::dom::el2(
            "flex ai-start jc-sb g-10",
            d::el("mw-0 f-1", head_left),
            crate::components::dom::el1("shrink-0", d::status_badge(status_tone, status_label)),
        ),
        d::el("flex wrap g-6", badges),
        d::div_t(
            "field-hint mono",
            if stats.is_none_or(Value::is_null) {
                "No query statistics reported".to_string()
            } else {
                crate::api::sbuf!(
                    queries,
                    " queries · avg ",
                    avg_ms,
                    " ms · ",
                    failed,
                    " failed"
                )
            },
        ),
    ];

    if q_cap > 0 {
        let pct = ((q_used as f64 / q_cap as f64) * 100.0).clamp(0.0, 100.0);
        let q_tone = if pct >= 90.0 {
            "danger"
        } else if pct >= 70.0 {
            "warn"
        } else {
            "ok"
        };
        let mut detail = crate::api::sbuf!(q_used, " / ", q_cap, " calls/hr");
        if q_reserve > 0 {
            detail.push_str(&crate::api::fmt_pre(" · res ", &(q_reserve)));
        }
        if q_reset > 0 {
            detail.push_str(&crate::api::fmt_pre(" · resets ", &(fmt_duration(q_reset))));
        }
        card_kids.push(crate::components::dom::el2(
            "stack g-4",
            crate::components::dom::el2(
                "row fs-xs",
                crate::components::dom::span_s("field-label", "Hourly Quota"),
                d::span_t("mono field-hint", detail),
            ),
            d::progress_bar(pct, "progress-track sm", q_tone, q_used, q_cap),
        ));
    }

    if seed_ratio.is_some() || seed_time_mins.is_some() {
        let mut s_badges = Vec::new();
        if let Some(r) = seed_ratio {
            s_badges.push(d::span_t(
                "badge info mono",
                crate::api::fmt_pre("Ratio >= ", &(fmt_fixed2(r))),
            ));
        }
        if let Some(m) = seed_time_mins {
            s_badges.push(d::span_t(
                "badge info mono",
                crate::api::fmt_pre("Seed >= ", &(fmt_duration((m as i64) * 60))),
            ));
        }
        card_kids.push(d::el("flex wrap g-6", s_badges));
    }

    if degraded {
        let until_txt = if circuit_open_until.is_empty() {
            String::new()
        } else {
            crate::api::fmt_wrap(
                " · Circuit open until ",
                &(short_iso_time(&circuit_open_until)),
                " (local time)",
            )
        };
        let mut deg_kids = vec![d::div_t(
            "fw-600",
            crate::api::sbuf!(
                if enabled {
                    "Consecutive failures · "
                } else {
                    "Previous failures · "
                },
                consecutive_failures,
                until_txt
            ),
        )];
        if let Some(approval) = idx.get("btn_ip_approval").filter(|_| is_btn) {
            deg_kids.push(crate::components::dom::div_s(
                "",
                "BTN last rejected this server’s public IP (-32004).",
            ));
            deg_kids.push(btn_approval_link(approval));
            deg_kids.push(crate::components::dom::div_s(
                "",
                "After approval, select Test connection.",
            ));
            deg_kids.push(d::details_box(
                "",
                "",
                d::text("Error details"),
                vec![d::div_t("sensitive-text brk-word", last_error.clone())],
            ));
        } else if !last_error.is_empty() {
            deg_kids.push(d::div_t("sensitive-text brk-word", last_error.clone()));
        }
        card_kids.push(d::el(
            if enabled {
                "banner warn p-8-10 col-start g-4"
            } else {
                "field-hint"
            },
            deg_kids,
        ));
    }

    card_kids.push(d::dyn_v_boxed(Box::new(move || {
        match test_feedback.get() {
            Some((fid, false, msg))
                if fid == id_fb && !last_error.is_empty() && msg.ends_with(&last_error) =>
            {
                d::empty()
            }
            Some((fid, ok, msg)) if fid == id_fb => crate::components::dom::el1(
                if ok {
                    "banner ok p-7-10 fs-xs"
                } else {
                    "banner danger p-7-10 fs-xs"
                },
                d::span_t("sensitive-text", msg),
            ),
            _ => d::empty(),
        }
    })));

    let toggle_lbl = if enabled { "Disable" } else { "Enable" };
    let mut foot_btns = vec![
        d::btn_aria_boxed(
            "btn xs",
            "Edit".to_string(),
            crate::api::fmt_pre("Edit ", &name_aria),
            String::new(),
            false,
            Box::new(move || form.open_edit(&idx_for_edit)),
        ),
        d::btn_aria_boxed(
            "btn xs",
            toggle_lbl.to_string(),
            crate::api::sbuf!(toggle_lbl, " ", name_aria),
            String::new(),
            toggling_id.get_untracked().as_deref() == Some(id_tog_busy.as_str()),
            Box::new(move || {
                let i = id_tog.clone();
                toggling_id.set(Some(i.clone()));
                spawn_req_res(
                    "PATCH",
                    crate::api::fmt_pre("/api/v1/indexers/", &(url_encode(&i))),
                    Some(json!({ "enabled": !enabled })),
                    Box::new(move |res| {
                        let _ = toggling_id.try_set(None);
                        match res {
                            Ok(_) => {
                                app.toast(
                                    "ok",
                                    if enabled {
                                        "Indexer disabled"
                                    } else {
                                        "Indexer enabled"
                                    },
                                );
                                app.trigger_refresh();
                            }
                            Err(e) => app.toast("danger", e.to_string()),
                        }
                    }),
                );
            }),
        ),
        d::btn_busy_lbl(
            "btn xs",
            "Test connection",
            "Testing...",
            Box::new(move || testing_id.get().as_deref() == Some(id_tst_busy.as_str())),
            Box::new(move || {
                let i = id_tst.clone();
                testing_id.set(Some(i.clone()));
                test_feedback.set(None);
                spawn_req_res(
                    "POST",
                    crate::api::fmt_wrap("/api/v1/indexers/", &(url_encode(&i)), "/test"),
                    Some(json!({})),
                    Box::new(move |res| {
                        let _ = testing_id.try_set(None);
                        match res {
                            Ok(v) if b_field(&v, &["ok"]) => {
                                let msg = s_field(&v, &["message"]);
                                let text = if msg.is_empty() {
                                    "Indexer probe passed".to_string()
                                } else {
                                    msg.to_string()
                                };
                                let _ = test_feedback.try_set(Some((i, true, text.clone())));
                                app.toast("ok", text);
                            }
                            Ok(v) => {
                                let err = s_field(&v, &["error", "message"]);
                                let text = if err.is_empty() {
                                    "Indexer probe failed".to_string()
                                } else {
                                    err.to_string()
                                };
                                let _ = test_feedback.try_set(Some((i, false, text.clone())));
                                app.toast("danger", text);
                            }
                            Err(e) => {
                                let text = e.to_string();
                                let _ = test_feedback.try_set(Some((i, false, text.clone())));
                                app.toast("danger", text);
                            }
                        }
                        app.trigger_refresh();
                    }),
                );
            }),
        ),
    ];

    if degraded {
        let reset = d::btn_aria_boxed(
            "btn xs warning",
            "Reset Circuit".to_string(),
            crate::api::fmt_pre("Reset circuit breaker for ", &name_aria),
            String::new(),
            resetting_id.get_untracked().as_deref() == Some(id_rst_busy.as_str()),
            Box::new(move || {
                let i = id_rst.clone();
                resetting_id.set(Some(i.clone()));
                spawn_req_res(
                    "POST",
                    crate::api::fmt_wrap("/api/v1/indexers/", &(url_encode(&i)), "/reset-circuit"),
                    Some(json!({})),
                    Box::new(move |res| {
                        let _ = resetting_id.try_set(None);
                        match res {
                            Ok(v) if b_field(&v, &["reset"]) => {
                                let _ = test_feedback.try_update(|feedback| {
                                    if matches!(feedback, Some((id, _, _)) if id == &i) {
                                        *feedback = None;
                                    }
                                });
                                app.toast("ok", "Circuit breaker reset");
                                app.trigger_refresh();
                            }
                            Ok(_) => app
                                .toast("warn", "Circuit was not reset. Refresh the indexer list."),
                            Err(e) => app.toast("danger", e.to_string()),
                        }
                    }),
                );
            }),
        );
        card_kids.push(d::details_box(
            "fs-xs",
            "",
            d::text("Manual override"),
            vec![
                crate::components::dom::p_s(
                    "field-hint",
                    "Clear the pause without testing the connection.",
                ),
                reset,
            ],
        ));
    }

    if !tz_copy.is_empty() {
        foot_btns.push(d::btn_aria_boxed(
            "btn xs",
            "Copy Torznab URL".to_string(),
            crate::api::fmt_pre("Copy Torznab URL for ", &name_aria),
            String::new(),
            false,
            Box::new(move || {
                let origin = window().location().origin().unwrap_or_default();
                copy_to_clipboard(
                    app,
                    crate::api::sbuf!(origin, tz_copy),
                    "Copied Torznab URL",
                );
            }),
        ));
    }

    let del_title = name_aria.clone();
    foot_btns.push(d::btn_aria_boxed(
        "btn xs danger",
        "Delete".to_string(),
        crate::api::fmt_pre("Delete ", &name_aria),
        String::new(),
        false,
        Box::new(move || {
            let i = id_del_arm.clone();
            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                title: crate::api::fmt_wrap("Delete indexer ", &del_title, "?"),
                subtitle: crate::api::fmt_pre("Indexer ID: ", &i),
                blast_summary: "Removes this indexer definition, disables its Torznab endpoint, and impacts future Prowlarr/search syncs. Stored Vault credentials remain until rotated or removed.".to_string(),
                confirm_label: "Delete Indexer".to_string(),
                ack_label: Some("I understand deleting this indexer removes it from active search and sync.".to_string()),
                endpoint: crate::api::fmt_pre("/api/v1/indexers/", &(url_encode(&i))),
                method: "DELETE".to_string(),
                payload: Value::Null,
                on_done_msg: "Indexer deleted".to_string(),
            }));
        }),
    ));

    card_kids.push(d::el("flex wrap mt-a pt-4", foot_btns));
    d::el("card", card_kids)
}

#[inline(never)]
fn render_preset_picker(
    form: IndexerForm,
    presets: RwSignal<Vec<Value>>,
    preset_groups: RwSignal<Vec<Value>>,
    existing_indexers: RwSignal<Option<Vec<Value>>>,
) -> AnyView {
    d::el2(
        "stack g-10",
        d::el2(
            "two-col",
            d::field_input_ty(
                "Search by name or protocol",
                "search",
                "Find a source",
                form.preset_search,
            ),
            d::dyn_v_boxed(Box::new(move || {
                let list = presets.get();
                let groups = preset_groups.get();
                let group_items: Vec<(String, String)> = if !groups.is_empty() {
                    groups
                        .into_iter()
                        .map(|g| {
                            (
                                s_field(&g, &["id"]).to_string(),
                                s_field(&g, &["label"]).to_string(),
                            )
                        })
                        .filter(|(id, _)| !id.is_empty())
                        .collect()
                } else {
                    let mut seen = Vec::<(String, String)>::new();
                    for p in &list {
                        let gid = s_field(p, &["group"]).to_string();
                        let glbl = s_field(p, &["group_label"]).to_string();
                        if !gid.is_empty() && !seen.iter().any(|(x, _)| x == &gid) {
                            seen.push((
                                gid,
                                if glbl.is_empty() {
                                    s_field(p, &["group"]).to_string()
                                } else {
                                    glbl
                                },
                            ));
                        }
                    }
                    seen
                };
                let mut options = vec![(
                    "all".into(),
                    crate::api::fmt_wrap("All sources (", &list.len(), ")"),
                )];
                for (id, label) in group_items {
                    let count = list.iter().filter(|p| s_field(p, &["group"]) == id).count();
                    if count > 0 {
                        options.push((id, crate::api::sbuf!(label, " (", count, ")")));
                    }
                }
                d::labelled_control(
                    "Source group",
                    d::select_sig("", options, form.preset_group),
                )
            })),
        ),
        crate::components::dom::el1(
            "provider-grid",
            d::dyn_v_boxed(Box::new(move || {
                let q = form.preset_search.get().trim().to_ascii_lowercase();
                let grp = form.preset_group.get();
                let sel = form.preset_id.get();
                let existing = existing_indexers.get().unwrap_or_default();
                let custom = || {
                    d::btn_kids(
                        "provider-card",
                        "Enter a feed URL".to_string(),
                        String::new(),
                        Box::new(move || form.open_custom_source()),
                        vec![
                            d::span_s("provider-card-title", "Enter a feed URL"),
                            d::div_s(
                                "provider-card-desc",
                                "Torznab, Newznab or torrent RSS / Atom",
                            ),
                        ],
                    )
                };
                let mut cards = Vec::new();
                if q.is_empty() && grp == "all" {
                    cards.push(custom());
                }
                let filtered: Vec<Value> = presets
                    .get()
                    .into_iter()
                    .filter(|p| {
                        if grp != "all" && s_field(p, &["group"]) != grp {
                            return false;
                        }
                        if q.is_empty() {
                            return true;
                        }
                        [
                            s_field(p, &["name"]),
                            s_field(p, &["id"]),
                            s_field(p, &["description"]),
                            s_field(p, &["kind"]),
                            s_field(p, &["protocol"]),
                            s_field(p, &["group_label"]),
                        ]
                        .iter()
                        .any(|s| s.to_ascii_lowercase().contains(&q))
                    })
                    .collect();
                if filtered.is_empty() && (!q.is_empty() || grp != "all") {
                    cards.push(d::el2(
                        "stack g-6",
                        d::div_s("field-hint", "No presets match this search."),
                        d::btn("btn sm", "Show all sources", move || {
                            form.preset_search.set(String::new());
                            form.preset_group.set("all".into());
                        }),
                    ));
                    cards.push(custom());
                    return cards.into_any();
                }
                for p in filtered {
                    let pid = s_field(&p, &["id"]).to_string();
                    let pname = s_field(&p, &["name"]).to_string();
                    let pdesc = s_field(&p, &["description"]).to_string();
                    let proto = title_case_chip(s_field(&p, &["protocol"]));
                    let priv_str = title_case_chip(s_field(&p, &["privacy"]));
                    let adapter = adapter_short_label(s_field(&p, &["kind"]));
                    let added = preset_is_added(&p, &existing);
                    let active = sel.eq_ignore_ascii_case(&pid);
                    let head_kids = if added {
                        vec![
                            d::span_t("provider-card-title", pname.clone()),
                            crate::components::dom::span_s("badge ok shrink-0", "Added"),
                        ]
                    } else {
                        vec![d::span_t("provider-card-title", pname.clone())]
                    };
                    let mut meta_kids = Vec::new();
                    if !proto.is_empty() {
                        meta_kids.push(d::span_t("badge", proto));
                    }
                    if !priv_str.is_empty() {
                        meta_kids.push(d::span_t(
                            if priv_str.eq_ignore_ascii_case("private") {
                                "badge violet"
                            } else {
                                "badge info"
                            },
                            priv_str,
                        ));
                    }
                    meta_kids.push(d::span_t("badge mono", adapter.to_string()));
                    let mut inner = vec![d::el("provider-card-head", head_kids)];
                    if !pdesc.is_empty() {
                        inner.push(d::div_t("provider-card-desc", pdesc));
                    }
                    inner.push(d::el("provider-card-meta", meta_kids));
                    let aria = if added {
                        crate::api::fmt_suf(&pname, " (Already added)")
                    } else {
                        pname.clone()
                    };
                    let p_click = p;
                    cards.push(d::btn_kids(
                        if active {
                            "provider-card active"
                        } else {
                            "provider-card"
                        },
                        aria,
                        pname,
                        Box::new(move || form.apply_preset_and_advance(&p_click)),
                        inner,
                    ));
                }
                cards.into_any()
            })),
        ),
    )
}

fn render_cred_field_row(
    field_spec: CredField,
    form: IndexerForm,
    is_edit: bool,
    secrets: RwSignal<Vec<Value>>,
) -> AnyView {
    let (val_sig, show_sig) = form.cred_signals(&field_spec.field);
    let field_name = field_spec.field;
    let slot_name = field_spec.vault_slot;
    let placeholder_base = field_spec.placeholder;
    let required = field_spec.required;
    let label_txt = if required {
        field_spec.label
    } else {
        crate::api::fmt_suf(&(field_spec.label), " (optional)")
    };

    let sealed_now = move || {
        let eid = form.editing_id.get().unwrap_or_default();
        let pid = form.preset_id.get();
        let eff_id = if !eid.is_empty() {
            eid
        } else if !pid.is_empty() {
            normalize_slug(&pid)
        } else {
            normalize_slug(&form.name.get_untracked())
        };
        let secs = secrets.get();
        check_cred_sealed(
            &field_name,
            slot_name.as_deref(),
            &eff_id,
            form.cfg_creds.get(),
            &secs,
        )
    };
    let sealed_for_ph = sealed_now.clone();

    let ctrl_id = crate::views::ops::next_ctrl_id("idx-cred");
    let ctrl_id_for = ctrl_id.clone();
    let label_aria = label_txt.clone();
    crate::components::dom::el2(
        "field",
        crate::components::dom::el2(
            "row g-6",
            d::label_for_dyn(ctrl_id_for, label_txt),
            d::dyn_v_boxed(Box::new(move || {
                let (sealed, hint) = sealed_now();
                let badge_label = if sealed {
                    if hint.is_empty() {
                        "Stored".to_string()
                    } else {
                        crate::api::fmt_wrap("Stored (", &(hint), ")")
                    }
                } else {
                    "Not set".to_string()
                };
                let badge_tone = if sealed {
                    "ok"
                } else if required {
                    "warn"
                } else {
                    "info"
                };
                crate::components::dom::el1(
                    "sensitive-text",
                    d::badge_icon(
                        badge_tone,
                        badge_label,
                        if sealed {
                            IconKind::Lock
                        } else {
                            IconKind::Info
                        },
                    ),
                )
            })),
        ),
        crate::components::dom::el2(
            "flex g-6",
            view! {
                <input
                    id=ctrl_id
                    class="f-1"
                    type=move || if show_sig.get() { "text" } else { "password" }
                    aria-label=label_aria
                    placeholder=move || {
                        let (sealed, _) = sealed_for_ph();
                        if is_edit && sealed {
                            crate::api::fmt_wrap(
                                "Leave blank to keep existing (",
                                &(placeholder_base),
                                ")",
                            )
                        } else {
                            placeholder_base.clone()
                        }
                    }
                    prop:value=move || val_sig.get()
                    on:input=move |ev| val_sig.set(event_target_value(&ev))
                />
            }
            .into_any(),
            d::btn_kids(
                "btn sm icon-btn",
                "Toggle visibility".to_string(),
                "Toggle visibility".to_string(),
                Box::new(move || show_sig.update(|v| *v = !*v)),
                vec![d::dyn_v_boxed(Box::new(move || {
                    d::icon(
                        if show_sig.get() {
                            IconKind::EyeOff
                        } else {
                            IconKind::Eye
                        },
                        15,
                    )
                }))],
            ),
        ),
    )
}

#[inline(never)]
fn render_indexer_modal(
    app: AppState,
    form: IndexerForm,
    presets: RwSignal<Vec<Value>>,
    preset_groups: RwSignal<Vec<Value>>,
    secrets: RwSignal<Vec<Value>>,
    existing_indexers: RwSignal<Option<Vec<Value>>>,
) -> AnyView {
    let head_left = Box::new(move || {
        vec![crate::components::dom::el2(
            "stack g-2 mw-0 f-1",
            crate::components::dom::el2(
                "flex wrap ai-c g-6",
                d::h3_dyn(Box::new(move || {
                    if form.editing_id.get().is_some() {
                        "Edit Search Source"
                    } else {
                        "Add Search Source"
                    }
                    .to_string()
                })),
                d::dyn_v_boxed(Box::new(move || {
                    form.editing_id
                        .get()
                        .map(|id| d::span_t("badge mono sensitive-text", id))
                        .unwrap_or_else(d::empty)
                })),
            ),
            d::div_t(
                "card-sub",
                if form.editing_id.get().is_some() {
                    "Step 2 of 2 · Enter connection details"
                } else if form.step.get() == 0 {
                    "Step 1 of 2 · Choose a source or enter a feed URL"
                } else {
                    "Step 2 of 2 · Enter connection details"
                }
                .to_string(),
            ),
        )]
    });

    let body = Box::new(move || {
        if form.editing_id.get().is_none() && form.step.get() == 0 {
            return vec![render_preset_picker(
                form,
                presets,
                preset_groups,
                existing_indexers,
            )];
        }

        let preset_banner = d::dyn_v_boxed(Box::new(move || {
            let list = presets.get();
            let pid = form.preset_id.get();
            let is_edit = form.editing_id.get().is_some();
            let eid = form.editing_id.get().unwrap_or_default();
            let kind = form.kind.get();
            let url = form.url.get();
            let matched = resolve_preset(&list, &pid, &eid, &kind, &url, is_edit);
            let pname = matched
                .map(|p| s_field(p, &["name"]).to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let cur = form.name.get();
                    if cur.trim().is_empty() {
                        "Custom feed".to_string()
                    } else {
                        cur
                    }
                });
            let desc = matched
                .map(|p| s_field(p, &["description"]).to_string())
                .unwrap_or_default();
            let hint = matched
                .map(|p| s_field(p, &["setup_hint"]).to_string())
                .unwrap_or_default();
            let proto = matched
                .map(|p| title_case_chip(s_field(p, &["protocol"])))
                .unwrap_or_default();
            let priv_s = matched
                .map(|p| title_case_chip(s_field(p, &["privacy"])))
                .unwrap_or_else(|| title_case_chip(&form.privacy.get()));
            let adapter = adapter_short_label(&kind);
            let mut top = vec![d::strong_t(pname)];
            if !proto.is_empty() {
                top.push(d::span_t("badge", proto));
            }
            if !priv_s.is_empty() {
                top.push(d::span_t("badge violet", priv_s));
            }
            top.push(d::span_t("badge mono", adapter.to_string()));
            let mut left = vec![d::el("flex wrap ai-c g-6", top)];
            if !desc.is_empty() {
                left.push(d::div_t("explainer-banner-text", desc));
            }
            if !hint.is_empty() {
                left.push(crate::components::dom::el2(
                    "explainer-banner-text",
                    crate::components::dom::strong_s("Setup: "),
                    hint.into_any(),
                ));
            }
            crate::components::dom::el1(
                "explainer-banner accent",
                crate::components::dom::el2(
                    "flex wrap ai-start jc-sb g-8 w-full",
                    d::el("explainer-banner-body f-1 mw-0", left),
                    d::empty(),
                ),
            )
        }));

        let creds_section = d::dyn_v_boxed(Box::new(move || {
            let list = presets.get();
            let pid = form.preset_id.get();
            let eid_opt = form.editing_id.get();
            let is_edit = eid_opt.is_some();
            let eid = eid_opt.unwrap_or_default();
            let kind = form.kind.get();
            let url = form.url.get_untracked();
            let matched = resolve_preset(&list, &pid, &eid, &kind, &url, is_edit);
            let fields = cred_fields_for(matched, &kind);
            if fields.is_empty() {
                return d::div_s(
                    "field-hint",
                    if kind == "torrent_rss" {
                        "Use the full RSS or Atom feed address, including any access token in the URL."
                    } else {
                        "This source doesn’t need separate sign-in details."
                    },
                );
            }

            let mut kids = vec![d::el2(
                "flex wrap ai-c jc-sb g-6",
                d::span_s("field-label", "Sign-in details"),
                d::badge_icon("info", "Stored in the vault".to_string(), IconKind::Lock),
            )];
            if is_edit {
                kids.push(crate::components::dom::div_s(
                    "field-hint",
                    "Leave any saved credential blank to keep it.",
                ));
            }
            kids.push(d::el(
                "two-col",
                fields
                    .into_iter()
                    .map(|f| render_cred_field_row(f, form, is_edit, secrets))
                    .collect(),
            ));
            d::el("subbox stack g-8", kids)
        }));
        let manual =
            form.preset_id.get_untracked().is_empty() && form.editing_id.get_untracked().is_none();
        let source_kind = move || {
            crate::components::dom::el2(
                "field",
                d::label_for("idx-adapter-kind", "Source type".to_string()),
                d::select_ex(
                    "idx-adapter-kind",
                    "",
                    "",
                    Box::new(move || form.kind.get()),
                    Box::new(move |raw| {
                        let next_k = normalize_kind_str(&raw);
                        form.kind.set(next_k.clone());
                        let cur_pid = form.preset_id.get_untracked();
                        if !cur_pid.is_empty() {
                            let matches_preset = presets.get_untracked().iter().any(|p| {
                                s_field(p, &["id"]).eq_ignore_ascii_case(&cur_pid)
                                    && normalize_kind_str(s_field(p, &["kind"])) == next_k
                            });
                            if !matches_preset {
                                form.preset_id.set(String::new());
                            }
                        }
                        if matches!(next_k.as_str(), "btn_json_rpc" | "ptp") {
                            form.flaresolverr_enabled.set(false);
                        }
                    }),
                    Box::new(move || {
                        let mut opts: Vec<(String, String)> = ADAPTER_KINDS
                            .iter()
                            .map(|&(v, lbl)| (v.to_string(), lbl.to_string()))
                            .collect();
                        if form.kind.get() == "cardigann" {
                            opts.push(("cardigann".to_string(), "Cardigann".to_string()));
                        }
                        opts
                    }),
                ),
            )
        };
        let privacy = move || {
            d::field_select(
                "Privacy",
                form.privacy,
                &[
                    ("private", "Private"),
                    ("semi-private", "Semi-private"),
                    ("public", "Public"),
                ],
            )
        };
        let essential_section = d::el4(
            "subbox stack g-10",
            if manual {
                d::el2("two-col", source_kind(), privacy())
            } else {
                d::empty()
            },
            crate::components::dom::el2(
                "two-col sensitive-text",
                d::field_input_ty("Name", "text", "e.g. BroadcasTheNet (BTN)", form.name),
                crate::components::dom::el2(
                    "stack g-4",
                    d::dyn_v_boxed(Box::new(move || {
                        if form.kind.get() == "torrent_rss" {
                            d::field_input_ty(
                                "Feed URL",
                                "url",
                                "https://tracker.example.org/rss",
                                form.url,
                            )
                        } else {
                            d::field_input_ty(
                                "Base URL",
                                "url",
                                "https://tracker.example.org",
                                form.url,
                            )
                        }
                    })),
                    d::dyn_v_boxed(Box::new(move || {
                        if form.editing_id.get().is_some() && form.url_redacted.get() {
                            let pv = form.url_redacted_preview.get();
                            d::div_t(
                                "field-hint sensitive-text",
                                crate::api::fmt_wrap(
                                    "Stored URL contains redacted secret (",
                                    &pv,
                                    "). Leave blank to keep unchanged, or enter a full replacement URL.",
                                ),
                            )
                        } else {
                            d::empty()
                        }
                    })),
                ),
            ),
            creds_section,
            d::checkbox_row(
                "check-row",
                "Use for automatic searches and feed updates",
                form.enabled,
            ),
        );

        let cats_box = move || {
            crate::components::dom::el3(
                "subbox stack g-8",
                crate::components::dom::div_s("field-label", "Categories"),
                d::el(
                    "chip-bar",
                    STANDARD_CATEGORIES
                        .iter()
                        .map(|&(cat_id, label)| {
                            d::chip_btn_dyn(
                                Box::new(move || form.selected_cats.get().contains(&cat_id)),
                                Box::new(move || label.to_string()),
                                Box::new(move || {
                                    form.selected_cats.update(|cats| {
                                        if let Some(pos) = cats.iter().position(|&c| c == cat_id) {
                                            cats.remove(pos);
                                        } else {
                                            cats.push(cat_id);
                                        }
                                    });
                                }),
                            )
                        })
                        .collect(),
                ),
                d::field_input_ty(
                    "Other category IDs, separated by commas",
                    "text",
                    "e.g. 2040, 2045, 5040",
                    form.custom_cats_csv,
                ),
            )
        };

        let visible_cats = d::dyn_v_boxed(Box::new(move || {
            if is_nab_kind(&form.kind.get()) {
                cats_box()
            } else {
                d::empty()
            }
        }));

        let advanced_section = d::details_box(
            "subbox",
            "field-label ptr nosel",
            d::text("Advanced settings"),
            vec![d::el(
                "stack g-10 mt-10",
                vec![
                    d::dyn_v_boxed(Box::new(move || {
                        if !is_nab_kind(&form.kind.get()) {
                            cats_box()
                        } else {
                            d::empty()
                        }
                    })),
                    crate::components::dom::el3(
                        "three-col",
                        if manual { d::empty() } else { source_kind() },
                        if manual { d::empty() } else { privacy() },
                        d::num_field("Priority (1 = highest)", "", "", "", form.priority),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        d::num_field("Requests / Minute", "1", "", "", form.rpm),
                        d::num_field("Burst", "1", "", "", form.burst),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        d::num_field(
                            "Max Queries / Hour",
                            "1",
                            "",
                            "Unlimited (e.g. 150 for BTN)",
                            form.max_qph,
                        ),
                        d::num_field(
                            "Interactive Reserve (calls/hr)",
                            "0",
                            "",
                            "Optional reserve before BacklogHunt yields",
                            form.interactive_reserve,
                        ),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        d::num_field(
                            "Seed Ratio Goal",
                            "0",
                            "0.1",
                            "Optional (e.g. 1.0)",
                            form.seed_ratio,
                        ),
                        d::num_field(
                            "Min Seed Time (minutes)",
                            "0",
                            "",
                            "Optional (e.g. 4320 for 72h)",
                            form.seed_time_mins,
                        ),
                    ),
                    d::checkbox_row(
                        "check-row",
                        "Allow BacklogHunt background automation to query this indexer",
                        form.hunt_enabled,
                    ),
                    d::dyn_v_boxed(Box::new(move || {
                        let forbidden = form.flaresolverr_forbidden_srv.get()
                            || is_flaresolverr_forbidden(
                                &form.kind.get(),
                                &form.url.get(),
                                &form.name.get(),
                                &form.preset_id.get(),
                            );
                        let mut fs_kids = vec![d::check_ex(
                            "Enable FlareSolverr / Byparr fallback for Cloudflare interstitials",
                            Box::new(move || !forbidden && form.flaresolverr_enabled.get()),
                            Box::new(move || forbidden),
                            Box::new(move |checked| {
                                if !forbidden {
                                    form.flaresolverr_enabled.set(checked);
                                }
                            }),
                        )];
                        if forbidden {
                            fs_kids.push(crate::components::dom::el1(
                                "banner warn p-7-10 fs-xs",
                                d::span_kids(
                                    "",
                                    vec![
                                        crate::components::dom::strong_s("Compliance Block: "),
                                        d::text(
                                            "FlareSolverr is strictly forbidden on BroadcasTheNet (BTN) and PassThePopcorn (PTP).",
                                        ),
                                    ],
                                ),
                            ));
                        }
                        d::el("stack g-4", fs_kids)
                    })),
                ],
            )],
        );

        let err_banner = d::dyn_v_boxed(Box::new(move || match form.form_error.get() {
            Some(err) => d::el_role(
                "banner danger",
                "alert",
                String::new(),
                false,
                vec![d::span_t("sensitive-text", err)],
            ),
            None => d::empty(),
        }));

        let verify_banner = d::dyn_v_boxed(Box::new(move || match form.verify_result.get() {
            Some((ok, msg)) => d::el_role(
                if ok { "banner ok" } else { "banner warn" },
                "status",
                String::new(),
                false,
                vec![
                    d::status_badge(
                        if ok { "ok" } else { "warn" },
                        if ok {
                            "Saved and connected"
                        } else {
                            "Saved · connection unverified"
                        }
                        .to_string(),
                    ),
                    d::span_t("sensitive-text f-1", msg),
                ],
            ),
            None => d::empty(),
        }));

        let reset_result = move || {
            if form.verify_result.with_untracked(Option::is_some) {
                form.verify_result.set(None);
            }
            if form.form_error.with_untracked(Option::is_some) {
                form.form_error.set(None);
            }
        };
        vec![view! {
            <fieldset class="source-fields stack g-10" disabled=move ||form.saving.get()
                on:input=move |_|reset_result() on:change=move |_|reset_result()>
                {if manual {d::div_s("field-hint","Use Torznab for torrents, Newznab for Usenet, or RSS / Atom for a feed. Choose the type your provider lists.")}else{preset_banner}}
                {essential_section}
                {visible_cats}
                {advanced_section}
                {d::div_s("field-hint","Save & Test stores the settings, then contacts this provider to check the connection.")}
            </fieldset>
        }.into_any(),err_banner,verify_banner]
    });

    let foot = Box::new(move || {
        let is_edit = form.editing_id.get().is_some();
        if !is_edit && form.step.get() == 0 {
            return vec![crate::components::dom::el2(
                "flex wrap g-8 w-full jc-sb ai-c",
                d::btn_boxed(
                    "btn",
                    "Cancel".to_string(),
                    false,
                    Box::new(move || {
                        form.clear_secret_inputs();
                        form.open.set(false);
                    }),
                ),
                d::empty(),
            )];
        }
        let left = if is_edit {
            d::btn_boxed(
                "btn",
                "Cancel".to_string(),
                false,
                Box::new(move || {
                    form.clear_secret_inputs();
                    form.open.set(false);
                }),
            )
        } else {
            d::btn_boxed(
                "btn",
                "← Back".to_string(),
                false,
                Box::new(move || form.step.set(0)),
            )
        };
        let right = crate::components::dom::el2(
            "flex wrap g-8",
            d::btn_busy_lbl(
                "btn",
                "Save",
                "Saving...",
                Box::new(move || form.saving.get()),
                Box::new(move || submit_indexer(app, form, presets.get_untracked(), false)),
            ),
            d::btn_busy_lbl(
                "btn primary",
                "Save & Test",
                "Saving & Testing...",
                Box::new(move || form.saving.get()),
                Box::new(move || submit_indexer(app, form, presets.get_untracked(), true)),
            ),
        );
        vec![crate::components::dom::el2(
            "flex wrap g-8 w-full jc-sb ai-c",
            left,
            right,
        )]
    });

    d::modal_wide(form.open, "Add Search Source", head_left, body, foot)
}

fn evaluate_scorer_lab(
    (title, kind, profile, size_gb): (String, String, String, String),
    busy: RwSignal<bool>,
    out: RwSignal<Value>,
    revision: RwSignal<u64>,
) {
    revision.update(|n| *n += 1);
    let epoch = revision.get_untracked();
    busy.set(false);
    out.set(Value::Null);
    let trimmed = title.trim().to_string();
    if trimmed.is_empty() {
        out.set(json!({"error":"Paste a release name or try an example."}));
        return;
    }
    let mut url = crate::api::sbuf!(
        "/api/v1/scoring/explain?title=",
        url_encode(&trimmed),
        "&profile=",
        url_encode(&profile)
    );
    if kind == "tv" || kind == "movie" {
        url.push_str(&crate::api::fmt_pre("&kind=", &(kind)));
    }
    if !size_gb.trim().is_empty() {
        let bytes = (size_gb.trim().parse::<f64>().unwrap_or(0.) * 1_073_741_824.).round();
        if !(1.0..u64::MAX as f64).contains(&bytes) {
            out.set(json!({"error":"Enter a positive size in GiB or leave the field blank."}));
            return;
        }
        url.push_str(&crate::api::fmt_pre("&size_bytes=", &(bytes as u64)));
    }
    busy.set(true);
    spawn_req_res(
        "GET",
        url,
        None,
        Box::new(move |res| {
            if revision.try_get_untracked() != Some(epoch) {
                return;
            }
            let _ = busy.try_set(false);
            let _ = out.try_set(res.unwrap_or_else(|e| json!({"error":e.to_string()})));
        }),
    );
}

fn render_scorer_lab(
    tv_profiles: RwSignal<Vec<Value>>,
    movie_profiles: RwSignal<Vec<Value>>,
) -> AnyView {
    let lab_title = d::sig_str("");
    let lab_kind = d::sig_str("auto");
    let lab_profile = d::sig_str("default");
    let lab_size_gb = d::sig_str("");
    let lab_busy = d::sig_bool(false);
    let lab_out = d::sig_null();

    let revision = crate::components::dom::sig_u64(0);
    let submitted = RwSignal::new(None);
    let inputs = move || {
        (
            lab_title.get(),
            lab_kind.get(),
            lab_profile.get(),
            lab_size_gb.get(),
        )
    };
    let run_eval = move || {
        let data = untrack(inputs);
        submitted.set(Some(data.clone()));
        evaluate_scorer_lab(data, lab_busy, lab_out, revision);
    };

    let mut sample_chips = vec![crate::components::dom::span_s("field-hint", "Samples:")];
    for &(label, title) in SAMPLE_RELEASES {
        sample_chips.push(d::btn_boxed(
            "chip",
            label.to_string(),
            false,
            Box::new(move || {
                lab_title.set(title.to_string());
                run_eval();
            }),
        ));
    }

    crate::components::dom::el4(
        "card",
        d::card_head(
            "Release simulation",
            "See how a quality profile scores a release title without searching or downloading.",
            vec![d::el_role(
                "segmented",
                "group",
                "Media Kind".to_string(),
                false,
                vec![
                    d::seg_btn(lab_kind, "auto", "Auto"),
                    d::seg_btn(lab_kind, "tv", "TV"),
                    d::seg_btn(lab_kind, "movie", "Movie"),
                ],
            )],
        ),
        crate::components::dom::el4(
            "flex wrap g-8",
            d::input_ex(d::InputCfg {
                id: "",
                cls: "f-2 mw-260",
                min: "",
                step: "",
                ty: Box::new(|| "text"),
                placeholder: Box::new(|| {
                    "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR"
                        .to_string()
                }),
                value: Box::new(move || lab_title.get()),
                on_input: Box::new(move |v| lab_title.set(v)),
                on_enter: Some(Box::new(run_eval)),
            }),
            d::select_ex(
                "scorer-lab-profile",
                "mw-190",
                "Scoring profile",
                Box::new(move || lab_profile.get()),
                Box::new(move |v| lab_profile.set(v)),
                Box::new(move || {
                    let tvs = tv_profiles.get();
                    let movies = movie_profiles.get();
                    let mut seen = BTreeSet::<String>::new();
                    let mut opts: Vec<(String, String)> = Vec::new();
                    for (tag, rows) in [("TV", tvs), ("Movie", movies)] {
                        for p in rows {
                            let name = s_field(&p, &["name"]).to_string();
                            let id = s_field(&p, &["id"]).to_string();
                            let val = if !id.is_empty() { id } else { name.clone() };
                            if !val.is_empty() && seen.insert(val.to_ascii_lowercase()) {
                                opts.push((val, crate::api::sbuf!("[", tag, "] ", name)));
                            }
                        }
                    }
                    for &(val, label) in FALLBACK_PROFILES {
                        if seen.insert(val.to_ascii_lowercase()) {
                            opts.push((val.to_string(), label.to_string()));
                        }
                    }
                    opts
                }),
            ),
            d::input_num_aria(
                Box::new(|| "w-125"),
                "0.1",
                "0",
                "Size (GiB)",
                "Release size in GiB".into(),
                Box::new(move || lab_size_gb.get()),
                Box::new(move |v| lab_size_gb.set(v)),
            ),
            d::btn_busy_lbl(
                "btn primary",
                "Evaluate",
                "Evaluating...",
                Box::new(move || lab_busy.get()),
                Box::new(run_eval),
            ),
        ),
        d::el("chip-bar", sample_chips),
        d::dyn_v_boxed(Box::new(move || {
            if submitted.get() == Some(inputs()) {
                d::score_breakdown(lab_out.get())
            } else {
                d::empty()
            }
        })),
    )
}

pub fn indexers_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let active = Memo::new(move |_| app.module_active("indexers"));
    let indexers = RwSignal::new(None::<Vec<Value>>);
    let failed = d::sig_bool(false);
    let generation = crate::components::dom::sig_u64(0);
    let presets = d::sig_vals();
    let preset_groups = d::sig_vals();
    let secrets = d::sig_vals();
    let tv_profiles = d::sig_vals();
    let movie_profiles = d::sig_vals();
    let syncing_arr = d::sig_bool(false);
    let actions = CardActions {
        testing_id: crate::components::dom::sig_opt_str(),
        test_feedback: RwSignal::new(Option::<(String, bool, String)>::None),
        toggling_id: crate::components::dom::sig_opt_str(),
        resetting_id: crate::components::dom::sig_opt_str(),
        confirm_delete_id: crate::components::dom::sig_opt_str(),
    };
    let form = IndexerForm::new();
    crate::components::modals::ui_kit::effect(Box::new(move || {
        if !form.open.get() {
            form.clear_secret_inputs();
        }
    }));
    let aux_seq = crate::components::dom::sig_u64(0);
    let prof_seq = crate::components::dom::sig_u64(0);
    let aux_err = d::sig_opt_str();

    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _esc = app.escape_tick.get();
        form.clear_secret_inputs();
        form.open.set(false);
        actions.confirm_delete_id.set(None);
    }));

    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let request = generation.get_untracked().wrapping_add(1);
        generation.set(request);
        let aseq = aux_seq.get_untracked().wrapping_add(1);
        aux_seq.set(aseq);
        if !active.get() {
            form.clear_secret_inputs();
            form.open.set(false);
            indexers.set(None);
            failed.set(false);
            aux_err.set(None);
            return;
        }
        spawn_req_res(
            "GET",
            "/api/v1/indexers?view=settings".to_string(),
            None,
            Box::new(move |res| {
                if generation.try_get_untracked() != Some(request) {
                    return;
                }
                let list = res.ok().and_then(|v| {
                    v.as_array()
                        .or_else(|| v.get("indexers")?.as_array())
                        .or_else(|| v.get("items")?.as_array())
                        .cloned()
                });
                failed.set(list.is_none());
                indexers.set(list);
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/indexers/presets".to_string(),
            None,
            Box::new(move |res| {
                if aux_seq.try_get_untracked() != Some(aseq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = presets.try_set(arr_field(&v, &["presets", "items"]).to_vec());
                        let _ = preset_groups.try_set(arr_field(&v, &["groups"]).to_vec());
                        let _ = aux_err.try_set(None);
                    }
                    Err(e) => {
                        let _ =
                            aux_err.try_set(Some(crate::api::fmt_pre("Presets unavailable: ", &e)));
                    }
                }
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/secrets".to_string(),
            None,
            Box::new(move |res| {
                if aux_seq.try_get_untracked() != Some(aseq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = secrets.try_set(arr_field(&v, &["secrets", "items"]).to_vec());
                    }
                    Err(e) => {
                        let _ = aux_err
                            .try_set(Some(crate::api::fmt_pre("Vault status unavailable: ", &e)));
                    }
                }
            }),
        );
    }));

    // The scorer still works when indexer search is disabled.
    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let pseq = prof_seq.get_untracked().wrapping_add(1);
        prof_seq.set(pseq);
        if app.module_active("media-tv") {
            spawn_req_res(
                "GET",
                "/api/v1/profiles/quality?kind=tv".to_string(),
                None,
                Box::new(move |res| {
                    if prof_seq.try_get_untracked() == Some(pseq) {
                        if let Ok(v) = res {
                            let _ =
                                tv_profiles.try_set(arr_field(&v, &["profiles", "items"]).to_vec());
                        }
                    }
                }),
            );
        } else {
            tv_profiles.set(Vec::new());
        }
        if app.module_active("media-movies") {
            spawn_req_res(
                "GET",
                "/api/v1/profiles/quality?kind=movie".to_string(),
                None,
                Box::new(move |res| {
                    if prof_seq.try_get_untracked() == Some(pseq) {
                        if let Ok(v) = res {
                            let _ = movie_profiles
                                .try_set(arr_field(&v, &["profiles", "items"]).to_vec());
                        }
                    }
                }),
            );
        } else {
            movie_profiles.set(Vec::new());
        }
    }));

    let toolbar = d::show_if_boxed(
        Box::new(move || {
            active.get() && indexers.with(|v| v.as_ref().is_some_and(|list| !list.is_empty()))
        }),
        Box::new(move || {
            crate::components::dom::el4(
                "flex wrap",
                d::btn_boxed(
                    "btn primary",
                    "Add Search Source".to_string(),
                    false,
                    Box::new(move || form.open_add()),
                ),
                d::btn("btn", "Tracker seeding rules", move || {
                    app.navigate(Route::Ops(crate::state::OpsTab::Guardian))
                }),
                d::btn_busy_lbl(
                    "btn",
                    "Reload sources",
                    "Reloading...",
                    Box::new(move || syncing_arr.get()),
                    Box::new(move || {
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/indexers/sync".to_string(),
                            Some(json!({})),
                            Some(syncing_arr),
                            "Indexer reload failed",
                            Box::new(move |v| {
                                let cnt = i_field(&v, &["total_indexers"]);
                                app.toast(
                                    "ok",
                                    crate::api::fmt_wrap("Reloaded ", &(cnt), " indexer(s)"),
                                );
                                app.trigger_refresh();
                            }),
                        );
                    }),
                ),
                d::btn_boxed(
                    "btn",
                    "Copy Torznab URL".to_string(),
                    false,
                    Box::new(move || {
                        let origin = window().location().origin().unwrap_or_default();
                        copy_to_clipboard(
                            app,
                            crate::api::fmt_suf(&(origin), "/torznab/all/api"),
                            "Copied Torznab URL",
                        );
                    }),
                ),
            )
        }),
    );

    let grid = d::dyn_v(move || {
        if !active.get() {
            let status = app.module_status("indexers");
            if app.modules.with(Vec::is_empty)
                || matches!(status, ModuleStatus::Starting | ModuleStatus::Stopping)
            {
                let title = match status {
                    ModuleStatus::Starting => "Starting Indexers…",
                    ModuleStatus::Stopping => "Stopping Indexers…",
                    _ => "Checking indexer status…",
                };
                return d::section(
                    "card",
                    vec![
                        d::h3_t("card-title", title.into()),
                        d::btn("btn", "Refresh", move || {
                            super::settings_setup::refresh_modules(app)
                        }),
                    ],
                );
            }
            let blocked = app.modules.with(|modules| {
                modules.iter().any(|m| {
                    s_field(m, &["id", "name"]).eq_ignore_ascii_case("indexers")
                        && m.get("dependency_satisfied").and_then(Value::as_bool) == Some(false)
                })
            });
            let (title, detail) = match status {
                ModuleStatus::NotCompiled => (
                    "This build doesn’t include Indexers",
                    "Install a Monarr build with Indexers to connect and manage search sources.",
                ),
                _ if blocked => (
                    "Indexer setup is blocked",
                    "Open setup to see which modules to enable first.",
                ),
                ModuleStatus::Disabled => (
                    "Indexer searches are disabled",
                    "Enable Indexers to connect and manage search sources.",
                ),
                ModuleStatus::Failed => (
                    "Indexers couldn’t start",
                    "Check the error in setup before trying again.",
                ),
                _ => (
                    "Indexer searches are unavailable",
                    "Check the module status in setup.",
                ),
            };
            let mut body = vec![
                d::h3_t("card-title", title.into()),
                d::p_s("workspace-description", detail),
            ];
            if status != ModuleStatus::NotCompiled {
                body.push(d::btn("btn primary", "Open indexer setup", move || {
                    app.open_modules("indexers")
                }));
            }
            return d::section("card", body);
        }
        let Some(list) = indexers.get() else {
            if failed.get() {
                return d::el_role(
                    "banner warn",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::strong_s("Couldn’t load your search sources."),
                        d::btn("btn", "Retry", move || app.trigger_refresh()),
                    ],
                );
            }
            return crate::components::dom::p_s("workspace-description", "Loading search sources…");
        };
        if list.is_empty() {
            return d::empty_state_actions("Connect a search source",
                "Choose a tracker or Usenet provider to search for releases. You can also enter your own feed URL.",
                vec![d::btn("btn primary","Add Search Source",move || form.open_add())]);
        }

        // Keep source ordering within each group without sorting large records.
        let mut issues = Vec::new();
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        for idx in list {
            let cards = if !b_field(&idx, &["enabled"]) {
                &mut disabled
            } else if i_field(&idx, &["consecutive_failures"]) > 0
                || !s_field(&idx, &["circuit_open_until"]).is_empty()
                || idx.get("searchable").and_then(Value::as_bool) == Some(false)
            {
                &mut issues
            } else {
                &mut enabled
            };
            cards.push(render_indexer_card(app, idx, form, actions));
        }
        let counts = crate::api::sbuf!(
            enabled.len() + issues.len(),
            " enabled · ",
            disabled.len(),
            " disabled · ",
            issues.len(),
            " need attention"
        );
        let mut cards = issues;
        cards.append(&mut enabled);
        cards.append(&mut disabled);
        crate::components::dom::el2(
            "stack",
            crate::components::dom::el3(
                "flex wrap",
                d::strong_t(counts),
                crate::shell::tools::button("indexers", "Check search sources"),
                d::btn_icon("btn sm", IconKind::Refresh, 14, "Refresh", move || {
                    app.trigger_refresh()
                }),
            ),
            d::el("auto-grid indexer-list", cards),
        )
    });

    let advanced = d::details_box(
        "work-disclosure",
        "",
        d::text("Check how a release name scores"),
        vec![render_scorer_lab(tv_profiles, movie_profiles)],
    );
    crate::components::dom::el4(
        "page-wrap indexer-page",
        crate::components::dom::el2(
            "workspace-heading",
            crate::components::dom::el2(
                "",
                d::h2_cls("workspace-title", vec![d::text("Search sources")]),
                crate::components::dom::p_s(
                    "workspace-description",
                    "Manage where Monarr looks for releases.",
                ),
            ),
            toolbar,
        ),
        d::dyn_v_boxed(Box::new(move || {
            if let Some(err) = aux_err.get() {
                d::el_role(
                    "banner warn",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        d::span_t("sensitive-text", err),
                        d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                    ],
                )
            } else {
                d::empty()
            }
        })),
        crate::components::dom::el2("stack", grid, advanced),
        render_indexer_modal(app, form, presets, preset_groups, secrets, indexers),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_categories_only_visible_for_nab_kinds() {
        assert!(is_nab_kind("torznab"));
        assert!(is_nab_kind("newznab"));
        assert!(is_nab_kind("TORZNAB"));
        for native in [
            "btn_json_rpc",
            "ptp",
            "unit3d",
            "gazelle",
            "hdbits",
            "beyond_hd",
            "file_list",
            "avistaz",
            "torrent_rss",
            "nyaa",
        ] {
            assert!(!is_nab_kind(native), "{native} should tuck categories");
        }
    }

    #[test]
    fn preset_added_detection_matches_id_and_domain_only_for_specific_presets() {
        let btn = json!({
            "id": "btn",
            "name": "BroadcasTheNet (BTN)",
            "default_url": "https://api.broadcasthe.net"
        });
        let ptp = json!({
            "id": "ptp",
            "name": "PassThePopcorn (PTP)",
            "default_url": "https://passthepopcorn.me"
        });
        let generic = json!({
            "id": "torznab-generic",
            "name": "Generic Torznab",
            "default_url": "http://localhost:9696"
        });
        let existing = vec![
            json!({"id": "btn-rpc", "preset_id": "btn", "url": "https://api.broadcasthe.net"}),
            json!({"id": "ptp-1", "preset_id": "", "domain": "https://passthepopcorn.me/torrents.php"}),
            json!({"id": "custom-1", "preset_id": "torznab-generic", "url": "http://localhost:9696"}),
        ];
        assert!(preset_is_added(&btn, &existing));
        assert!(preset_is_added(&ptp, &existing));
        assert!(!preset_is_added(&generic, &existing));
        let hdb = json!({
            "id": "hdbits",
            "name": "HDBits",
            "default_url": "https://hdbits.org/api/torrents"
        });
        assert!(!preset_is_added(&hdb, &existing));
    }

    #[test]
    fn two_step_form_flow_transitions_cleanly() {
        let form = IndexerForm::new();
        form.open_add();
        assert_eq!(form.step.get_untracked(), 0);
        assert!(form.open.get_untracked());

        let p = json!({
            "id": "btn",
            "name": "BroadcasTheNet (BTN)",
            "kind": "btn_json_rpc",
            "default_url": "https://api.broadcasthe.net",
            "privacy": "private",
            "default_categories": [5000]
        });
        form.apply_preset_and_advance(&p);
        assert_eq!(form.step.get_untracked(), 1);
        assert_eq!(form.preset_id.get_untracked(), "btn");
        assert_eq!(form.kind.get_untracked(), "btn_json_rpc");

        form.open_custom_source();
        assert_eq!(form.step.get_untracked(), 1);
        assert_eq!(form.preset_id.get_untracked(), "");
        assert_eq!(form.kind.get_untracked(), "torznab");

        form.open_edit(&json!({
            "id": "ptp-1",
            "name": "PTP",
            "kind": "ptp",
            "url": "https://passthepopcorn.me"
        }));
        assert_eq!(form.step.get_untracked(), 1);
        assert_eq!(form.editing_id.get_untracked().as_deref(), Some("ptp-1"));
    }
}
