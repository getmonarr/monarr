use crate::api::{
    api_delete, api_get, api_patch, api_post, arr_field, b_field, copy_to_clipboard, fmt_duration,
    i_field, s_field, short_iso_time, url_encode, window,
};
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::state::AppState;
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;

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
    ("hd-web", "Preset: hd-web"),
    ("lossless-flac", "Preset: lossless-flac"),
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
    deleting_id: RwSignal<Option<String>>,
}

#[derive(Clone, Copy)]
struct IndexerForm {
    open: RwSignal<bool>,
    editing_id: RwSignal<Option<String>>,
    preset_search: RwSignal<String>,
    preset_group: RwSignal<String>,
    preset_id: RwSignal<String>,
    name: RwSignal<String>,
    url: RwSignal<String>,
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
            open: hk::sig_bool(false),
            editing_id: RwSignal::new(None),
            preset_search: hk::sig_str(""),
            preset_group: hk::sig_str("all"),
            preset_id: hk::sig_str(""),
            name: hk::sig_str(""),
            url: hk::sig_str(""),
            kind: hk::sig_str("torznab"),
            privacy: hk::sig_str("private"),
            priority: hk::sig_str("25"),
            enabled: hk::sig_bool(true),
            api_key: hk::sig_str(""),
            api_user: hk::sig_str(""),
            passkey: hk::sig_str(""),
            cookie: hk::sig_str(""),
            extra_pid: hk::sig_str(""),
            show_api_key: hk::sig_bool(false),
            show_api_user: hk::sig_bool(false),
            show_passkey: hk::sig_bool(false),
            show_cookie: hk::sig_bool(false),
            show_pid: hk::sig_bool(false),
            cfg_creds: RwSignal::new([false; 5]),
            selected_cats: RwSignal::new(vec![2000, 5000]),
            custom_cats_csv: hk::sig_str(""),
            rpm: hk::sig_str("20"),
            burst: hk::sig_str("5"),
            max_qph: hk::sig_str("300"),
            interactive_reserve: hk::sig_str(""),
            hunt_enabled: hk::sig_bool(true),
            seed_ratio: hk::sig_str(""),
            seed_time_mins: hk::sig_str(""),
            flaresolverr_enabled: hk::sig_bool(false),
            flaresolverr_forbidden_srv: hk::sig_bool(false),
            saving: hk::sig_bool(false),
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
        self.editing_id.set(None);
        self.preset_search.set(String::new());
        self.preset_group.set("all".to_string());
        self.preset_id.set(String::new());
        self.name.set(String::new());
        self.url.set(String::new());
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
        let raw_url = s_field(idx, &["url", "base_url", "redacted_url"]);
        let url = if raw_url == "[REDACTED_URL]" {
            String::new()
        } else {
            raw_url.to_string()
        };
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
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn normalize_kind_str(raw: &str) -> String {
    let k = raw.trim().to_ascii_lowercase();
    if k == "filelist" {
        "file_list".to_string()
    } else {
        k
    }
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
    let dyn_slot =
        (!effective_id.is_empty()).then(|| format!("indexer.{effective_id}.{short_field}"));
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
            .set(Some("Indexer name is required.".to_string()));
        return;
    }
    let url_low = url.to_ascii_lowercase();
    if !(url_low.starts_with("http://") || url_low.starts_with("https://")) {
        form.form_error.set(Some(
            "Base URL must start with http:// or https://.".to_string(),
        ));
        return;
    }

    let priority: i32 = form.priority.get_untracked().trim().parse().unwrap_or(25);
    let rpm: u32 = form
        .rpm
        .get_untracked()
        .trim()
        .parse::<u32>()
        .unwrap_or(10)
        .max(1);
    let burst: u32 = form
        .burst
        .get_untracked()
        .trim()
        .parse::<u32>()
        .unwrap_or(3)
        .max(1);
    let max_qph_val = match form.max_qph.get_untracked().trim().parse::<u32>() {
        Ok(n) if n > 0 => json!(n),
        _ => Value::Null,
    };
    let int_res_val = match form
        .interactive_reserve
        .get_untracked()
        .trim()
        .parse::<u32>()
    {
        Ok(n) if n > 0 => json!(n),
        _ => Value::Null,
    };
    let seed_ratio_val = match form.seed_ratio.get_untracked().trim().parse::<f64>() {
        Ok(r) if r.is_finite() && r > 0.0 => json!(r),
        _ => Value::Null,
    };
    let seed_time_val = match form.seed_time_mins.get_untracked().trim().parse::<u64>() {
        Ok(m) if m > 0 => json!(m),
        _ => Value::Null,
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
    payload.insert("url".to_string(), json!(url));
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

    spawn_local(async move {
        let res = api_post("/api/v1/indexers", Value::Object(payload)).await;
        form.saving.set(false);
        match res {
            Ok(v) => {
                app.trigger_refresh();
                let saved_id = s_field(&v, &["id"]).to_string();
                if !saved_id.is_empty() && form.editing_id.get_untracked().is_none() {
                    form.editing_id.set(Some(saved_id));
                }
                form.clear_secret_inputs();
                if let Some(idx_view) = v.get("indexer") {
                    let creds_obj = idx_view.get("configured_credentials");
                    let has_pid = idx_view
                        .get("extra_params")
                        .and_then(|ep| ep.get("pid"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    form.cfg_creds.set([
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
                        let msg = if ok {
                            let m = s_field(vr, &["message"]);
                            if m.is_empty() {
                                "Live probe passed.".to_string()
                            } else {
                                m.to_string()
                            }
                        } else {
                            let e = s_field(vr, &["error", "message"]);
                            if e.is_empty() {
                                "Live probe failed.".to_string()
                            } else {
                                e.to_string()
                            }
                        };
                        form.verify_result.set(Some((ok, msg.clone())));
                        app.toast(if ok { "ok" } else { "warn" }, msg);
                    } else {
                        form.verify_result
                            .set(Some((true, "Indexer saved.".to_string())));
                        app.toast("ok", "Indexer saved");
                    }
                } else {
                    form.open.set(false);
                    app.toast("ok", "Indexer saved");
                }
            }
            Err(e) => {
                let msg = e.to_string();
                form.form_error.set(Some(msg.clone()));
                app.toast("danger", msg);
            }
        }
    });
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
    let confirm_delete_id = actions.confirm_delete_id;
    let deleting_id = actions.deleting_id;
    let id = s_field(&idx, &["id"]).to_string();
    let name = s_field(&idx, &["name"]).to_string();
    let kind = s_field(&idx, &["kind"]).to_string();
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

    let (status_tone, status_label) = if !circuit_open_until.is_empty() {
        ("danger", "Circuit Open".to_string())
    } else if consecutive_failures > 0 {
        ("warn", format!("Degraded ({consecutive_failures})"))
    } else if enabled {
        ("ok", "Enabled".to_string())
    } else {
        ("info", "Disabled".to_string())
    };

    let idx_for_edit = idx.clone();
    let id_tog = id.clone();
    let id_tst = id.clone();
    let id_rst = id.clone();
    let id_del_cmp = id.clone();
    let id_del_arm = id.clone();
    let id_del_exec = id.clone();
    let id_tst_busy = id.clone();
    let id_tog_busy = id.clone();
    let id_rst_busy = id.clone();
    let id_del_busy = id.clone();
    let id_fb = id;
    let tz_copy = torznab_path;

    let name_title = name.clone();
    let url_title = url.clone();
    let mut head_left = vec![hk::div_t_ex(
        "card-title sensitive-text",
        "",
        name_title,
        name,
    )];
    if !url.is_empty() {
        head_left.push(hk::div_t_ex(
            "field-hint trunc sensitive-text",
            "",
            url_title,
            url,
        ));
    }

    let mut badges: Vec<AnyView> = Vec::new();
    if !kind.is_empty() {
        badges.push(k::span("badge mono", kind));
    }
    if !protocol.is_empty() {
        badges.push(k::span("badge", protocol));
    }
    if !privacy.is_empty() {
        let cls = if privacy.eq_ignore_ascii_case("private") {
            "badge violet"
        } else {
            "badge info"
        };
        badges.push(k::span(cls, privacy));
    }
    badges.push(k::span("badge mono", format!("P{priority}")));
    if !source_app.is_empty() && !source_app.eq_ignore_ascii_case("monarr") {
        badges.push(k::span("badge accent", source_app));
    }
    if !hunt_enabled {
        badges.push(k::span("badge", "No Hunt".to_string()));
    }
    if flaresolverr {
        badges.push(k::span("badge warn", "FlareSolverr".to_string()));
    }

    let mut card_kids = vec![
        sk::el_s(
            "",
            "display:flex;align-items:flex-start;justify-content:space-between;gap:10px;flex-wrap:nowrap;",
            vec![
                sk::el_s("", "min-width:0;flex:1;", head_left),
                sk::el_s("", "flex-shrink:0;", vec![sk::status_badge(status_tone, status_label)]),
            ],
        ),
        sk::el_s("flex wrap", "gap:6px;", badges),
        k::div_text(
            "field-hint mono",
            format!("{queries} queries · avg {avg_ms} ms · {failed} failed"),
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
        let mut detail = format!("{q_used} / {q_cap} calls/hr");
        if q_reserve > 0 {
            detail.push_str(&format!(" · res {q_reserve}"));
        }
        if q_reset > 0 {
            detail.push_str(&format!(" · resets {}", fmt_duration(q_reset)));
        }
        card_kids.push(sk::el_s(
            "stack",
            "gap:4px;",
            vec![
                sk::el_s(
                    "row",
                    "font-size:var(--text-xs);",
                    vec![
                        k::span("field-label", "Hourly Quota".to_string()),
                        k::span("mono field-hint", detail),
                    ],
                ),
                hk::progress_bar(pct, "progress-track sm", q_tone, q_used, q_cap),
            ],
        ));
    }

    if seed_ratio.is_some() || seed_time_mins.is_some() {
        let mut s_badges = Vec::new();
        if let Some(r) = seed_ratio {
            s_badges.push(k::span("badge info mono", format!("Ratio >= {r:.2}")));
        }
        if let Some(m) = seed_time_mins {
            s_badges.push(k::span(
                "badge info mono",
                format!("Seed >= {}", fmt_duration((m as i64) * 60)),
            ));
        }
        card_kids.push(sk::el_s("flex wrap", "gap:6px;", s_badges));
    }

    if degraded {
        let until_txt = if circuit_open_until.is_empty() {
            String::new()
        } else {
            format!(
                " · Circuit open until {}",
                short_iso_time(&circuit_open_until)
            )
        };
        let mut deg_kids = vec![sk::div_ts(
            "",
            "font-weight:600;",
            format!("Degraded ({consecutive_failures} consecutive failure(s)){until_txt}"),
        )];
        if !last_error.is_empty() {
            deg_kids.push(sk::div_ts(
                "sensitive-text",
                "word-break:break-word;",
                last_error,
            ));
        }
        card_kids.push(sk::el_s(
            "banner warn",
            "padding:8px 10px;font-size:var(--text-xs);flex-direction:column;align-items:flex-start;gap:4px;",
            deg_kids,
        ));
    }

    card_kids.push(k::dyn_v(Box::new(move || match test_feedback.get() {
        Some((fid, ok, msg)) if fid == id_fb => sk::el_s(
            if ok { "banner ok" } else { "banner danger" },
            "padding:7px 10px;font-size:var(--text-xs);",
            vec![k::span("sensitive-text", msg)],
        ),
        _ => sk::empty(),
    })));

    let mut foot_btns = vec![
        k::btn(
            "btn xs",
            "Edit",
            Box::new(move || form.open_edit(&idx_for_edit)),
        ),
        k::btn_dis(
            "btn xs",
            if enabled { "Disable" } else { "Enable" },
            Box::new(move || toggling_id.get().as_deref() == Some(id_tog_busy.as_str())),
            "",
            Box::new(move || {
                let i = id_tog.clone();
                toggling_id.set(Some(i.clone()));
                spawn_local(async move {
                    let res = api_patch(
                        &format!("/api/v1/indexers/{}", url_encode(&i)),
                        json!({ "enabled": !enabled }),
                    )
                    .await;
                    toggling_id.set(None);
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
                });
            }),
        ),
        hk::btn_busy_lbl(
            "btn xs primary",
            "Test",
            "Testing...",
            Box::new(move || testing_id.get().as_deref() == Some(id_tst_busy.as_str())),
            Box::new(move || {
                let i = id_tst.clone();
                testing_id.set(Some(i.clone()));
                spawn_local(async move {
                    let res = api_post(
                        &format!("/api/v1/indexers/{}/test", url_encode(&i)),
                        json!({}),
                    )
                    .await;
                    testing_id.set(None);
                    match res {
                        Ok(v) if b_field(&v, &["ok"]) => {
                            let msg = s_field(&v, &["message"]);
                            let text = if msg.is_empty() {
                                "Indexer probe passed".to_string()
                            } else {
                                msg.to_string()
                            };
                            test_feedback.set(Some((i, true, text.clone())));
                            app.toast("ok", text);
                        }
                        Ok(v) => {
                            let err = s_field(&v, &["error", "message"]);
                            let text = if err.is_empty() {
                                "Indexer probe failed".to_string()
                            } else {
                                err.to_string()
                            };
                            test_feedback.set(Some((i, false, text.clone())));
                            app.toast("danger", text);
                        }
                        Err(e) => {
                            let text = e.to_string();
                            test_feedback.set(Some((i, false, text.clone())));
                            app.toast("danger", text);
                        }
                    }
                });
            }),
        ),
        k::btn_dis(
            if degraded { "btn xs warning" } else { "btn xs" },
            "Reset Circuit",
            Box::new(move || resetting_id.get().as_deref() == Some(id_rst_busy.as_str())),
            "",
            Box::new(move || {
                let i = id_rst.clone();
                resetting_id.set(Some(i.clone()));
                spawn_local(async move {
                    let res = api_post(
                        &format!("/api/v1/indexers/{}/reset-circuit", url_encode(&i)),
                        json!({}),
                    )
                    .await;
                    resetting_id.set(None);
                    match res {
                        Ok(_) => {
                            app.toast("ok", "Circuit breaker reset");
                            app.trigger_refresh();
                        }
                        Err(e) => app.toast("danger", e.to_string()),
                    }
                });
            }),
        ),
    ];

    if !tz_copy.is_empty() {
        foot_btns.push(k::btn(
            "btn xs",
            "Copy Torznab URL",
            Box::new(move || {
                let origin = window().location().origin().unwrap_or_default();
                copy_to_clipboard(app, format!("{origin}{tz_copy}"), "Copied Torznab URL");
            }),
        ));
    }

    foot_btns.push(k::dyn_v(Box::new(move || {
        if confirm_delete_id.get().as_deref() == Some(id_del_cmp.as_str()) {
            let i_exec = id_del_exec.clone();
            let i_busy = id_del_busy.clone();
            sk::el_s(
                "flex",
                "gap:4px;",
                vec![
                    k::btn_dis(
                        "btn xs danger",
                        "Confirm Delete",
                        Box::new(move || deleting_id.get().as_deref() == Some(i_busy.as_str())),
                        "",
                        Box::new(move || {
                            let i = i_exec.clone();
                            deleting_id.set(Some(i.clone()));
                            spawn_local(async move {
                                let res =
                                    api_delete(&format!("/api/v1/indexers/{}", url_encode(&i)))
                                        .await;
                                deleting_id.set(None);
                                confirm_delete_id.set(None);
                                match res {
                                    Ok(_) => {
                                        app.toast("ok", "Indexer deleted");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }),
                    ),
                    k::btn(
                        "btn xs",
                        "Cancel",
                        Box::new(move || confirm_delete_id.set(None)),
                    ),
                ],
            )
        } else {
            let i_arm = id_del_arm.clone();
            k::btn(
                "btn xs danger",
                "Delete",
                Box::new(move || confirm_delete_id.set(Some(i_arm.clone()))),
            )
        }
    })));

    card_kids.push(sk::el_s(
        "flex wrap",
        "margin-top:auto;padding-top:4px;",
        foot_btns,
    ));
    k::div("card", card_kids)
}

fn render_preset_picker(
    form: IndexerForm,
    presets: RwSignal<Vec<Value>>,
    preset_groups: RwSignal<Vec<Value>>,
) -> AnyView {
    sk::el_s(
        "subbox stack",
        "gap:10px;",
        vec![
            k::div(
                "row",
                vec![
                    k::span("field-label", "Select Tracker or Usenet Preset".to_string()),
                    k::dyn_v(Box::new(move || {
                        k::span("badge mono", format!("{} presets", presets.get().len()))
                    })),
                ],
            ),
            sk::el_s(
                "flex wrap",
                "gap:8px;",
                vec![sk::input_sig(
                    "search",
                    "",
                    "flex:1;min-width:220px;",
                    "Filter presets by name, kind, or protocol...",
                    form.preset_search,
                )],
            ),
            k::div(
                "chip-bar",
                vec![
                    hk::chip_btn_dyn(
                        Box::new(move || form.preset_group.get() == "all"),
                        Box::new(move || format!("All ({})", presets.get().len())),
                        Box::new(move || form.preset_group.set("all".to_string())),
                    ),
                    k::dyn_v(Box::new(move || {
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
                        group_items
                            .into_iter()
                            .map(|(gid, glbl)| {
                                let cnt = list
                                    .iter()
                                    .filter(|p| s_field(p, &["group"]) == gid)
                                    .count();
                                let g_cmp = gid.clone();
                                let g_set = gid;
                                let lbl = format!("{glbl} ({cnt})");
                                hk::chip_btn_dyn(
                                    Box::new(move || form.preset_group.get() == g_cmp),
                                    Box::new(move || lbl.clone()),
                                    Box::new(move || form.preset_group.set(g_set.clone())),
                                )
                            })
                            .collect::<Vec<AnyView>>()
                            .into_any()
                    })),
                ],
            ),
            sk::el_s(
                "",
                "display:grid;grid-template-columns:repeat(auto-fill,minmax(210px,1fr));gap:6px;max-height:var(--scroll-sm);overflow-y:auto;padding-right:2px;",
                vec![k::dyn_v(Box::new(move || {
                    let q = form.preset_search.get().trim().to_ascii_lowercase();
                    let grp = form.preset_group.get();
                    let sel = form.preset_id.get();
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
                    if filtered.is_empty() {
                        return k::div_text(
                            "field-hint",
                            "No presets match that filter.".to_string(),
                        );
                    }
                    filtered
                        .into_iter()
                        .map(|p| {
                            let pid = s_field(&p, &["id"]).to_string();
                            let pname = s_field(&p, &["name"]).to_string();
                            let proto = s_field(&p, &["protocol"]).to_string();
                            let priv_str = s_field(&p, &["privacy"]).to_string();
                            let active = sel.eq_ignore_ascii_case(&pid);
                            let p_click = p;
                            hk::btn_kids(
                                if active {
                                    "picker-option active"
                                } else {
                                    "picker-option"
                                },
                                "border:1px solid var(--border);background:var(--bg-surface);",
                                String::new(),
                                String::new(),
                                Box::new(move || form.apply_preset(&p_click)),
                                vec![
                                    hk::span_ex(
                                        "trunc",
                                        "font-weight:600;",
                                        String::new(),
                                        pname,
                                    ),
                                    hk::span_ex(
                                        "badge mono",
                                        "flex-shrink:0;",
                                        String::new(),
                                        format!("{proto}/{priv_str}"),
                                    ),
                                ],
                            )
                        })
                        .collect::<Vec<AnyView>>()
                        .into_any()
                }))],
            ),
        ],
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
        format!("{} (optional)", field_spec.label)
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

    k::div(
        "field",
        vec![
            sk::el_s(
                "row",
                "gap:6px;",
                vec![
                    hk::label_for("", label_txt),
                    k::dyn_v(Box::new(move || {
                        let (sealed, hint) = sealed_now();
                        let badge_label = if sealed {
                            if hint.is_empty() {
                                "Sealed in Vault".to_string()
                            } else {
                                format!("Sealed in Vault ({hint})")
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
                        hk::badge_icon(
                            badge_tone,
                            badge_label,
                            if sealed {
                                IconKind::Lock
                            } else {
                                IconKind::Info
                            },
                        )
                    })),
                ],
            ),
            sk::el_s(
                "flex",
                "gap:6px;",
                vec![
                    hk::input_ex(hk::InputCfg {
                        id: "",
                        cls: "",
                        style: "flex:1;",
                        min: "",
                        step: "",
                        ty: Box::new(move || if show_sig.get() { "text" } else { "password" }),
                        placeholder: Box::new(move || {
                            let (sealed, _) = sealed_for_ph();
                            if is_edit && sealed {
                                format!("Leave blank to keep existing ({placeholder_base})")
                            } else {
                                placeholder_base.clone()
                            }
                        }),
                        value: Box::new(move || val_sig.get()),
                        on_input: Box::new(move |v| val_sig.set(v)),
                        on_enter: None,
                    }),
                    hk::btn_kids(
                        "btn sm icon-btn",
                        "",
                        "Toggle visibility".to_string(),
                        "Toggle visibility".to_string(),
                        Box::new(move || show_sig.update(|v| *v = !*v)),
                        vec![k::dyn_v(Box::new(move || {
                            sk::icon(
                                if show_sig.get() {
                                    IconKind::EyeOff
                                } else {
                                    IconKind::Eye
                                },
                                15,
                            )
                        }))],
                    ),
                ],
            ),
        ],
    )
}

fn render_indexer_modal(
    app: AppState,
    form: IndexerForm,
    presets: RwSignal<Vec<Value>>,
    preset_groups: RwSignal<Vec<Value>>,
    secrets: RwSignal<Vec<Value>>,
) -> AnyView {
    let head_left = Box::new(move || {
        vec![
            k::div(
                "flex wrap",
                vec![
                    hk::h3_dyn(Box::new(move || {
                        if form.editing_id.get().is_some() {
                            "Edit Native Indexer"
                        } else {
                            "Add Native Indexer"
                        }
                        .to_string()
                    })),
                    k::dyn_v(Box::new(move || {
                        form.editing_id
                            .get()
                            .map(|id| k::span("badge mono", id))
                            .unwrap_or_else(sk::empty)
                    })),
                ],
            ),
            k::div_text(
                "card-sub",
                "Credentials are sealed into the write-only AES-256-GCM Vault and never echoed back."
                    .to_string(),
            ),
        ]
    });

    let body = Box::new(move || {
        let preset_picker = k::dyn_v(Box::new(move || {
            if form.editing_id.get().is_none() {
                render_preset_picker(form, presets, preset_groups)
            } else {
                sk::empty()
            }
        }));

        let preset_banner = k::dyn_v(Box::new(move || {
            let list = presets.get();
            let pid = form.preset_id.get();
            let eid = form.editing_id.get().unwrap_or_default();
            let kind = form.kind.get();
            let url = form.url.get();
            let allow_fuzzy = form.editing_id.get().is_some();
            let Some(p) = resolve_preset(&list, &pid, &eid, &kind, &url, allow_fuzzy) else {
                return sk::empty();
            };
            let pname = s_field(p, &["name"]).to_string();
            let desc = s_field(p, &["description"]).to_string();
            let hint = s_field(p, &["setup_hint"]).to_string();
            let proto = s_field(p, &["protocol"]).to_string();
            let priv_s = s_field(p, &["privacy"]).to_string();
            let mut top = vec![k::strong(pname)];
            if !proto.is_empty() {
                top.push(k::span("badge", proto));
            }
            if !priv_s.is_empty() {
                top.push(k::span("badge violet", priv_s));
            }
            let mut inner = vec![k::div("flex wrap", top)];
            if !desc.is_empty() {
                inner.push(k::div_text("explainer-banner-text", desc));
            }
            if !hint.is_empty() {
                inner.push(k::div(
                    "explainer-banner-text",
                    vec![k::strong("Setup: ".to_string()), hint.into_any()],
                ));
            }
            k::div(
                "explainer-banner accent",
                vec![k::div("explainer-banner-body", inner)],
            )
        }));

        let identity_section = sk::el_s(
            "subbox stack",
            "gap:10px;",
            vec![
                k::div_text("field-label", "Identity & Connection".to_string()),
                k::div(
                    "two-col",
                    vec![
                        k::input(
                            "Indexer Name",
                            "text",
                            "e.g. BroadcasTheNet (BTN)",
                            form.name,
                        ),
                        k::input("Base URL", "url", "https://tracker.example.org", form.url),
                    ],
                ),
                k::div(
                    "three-col",
                    vec![
                        k::div(
                            "field",
                            vec![
                                hk::label_for("", "Adapter Kind".to_string()),
                                hk::select_ex(
                                    "",
                                    "",
                                    "",
                                    Box::new(move || form.kind.get()),
                                    Box::new(move |raw| {
                                        let next_k = normalize_kind_str(&raw);
                                        form.kind.set(next_k.clone());
                                        let cur_pid = form.preset_id.get_untracked();
                                        if !cur_pid.is_empty() {
                                            let matches_preset =
                                                presets.get_untracked().iter().any(|p| {
                                                    s_field(p, &["id"])
                                                        .eq_ignore_ascii_case(&cur_pid)
                                                        && normalize_kind_str(s_field(p, &["kind"]))
                                                            == next_k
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
                                            opts.push((
                                                "cardigann".to_string(),
                                                "Cardigann".to_string(),
                                            ));
                                        }
                                        opts
                                    }),
                                ),
                            ],
                        ),
                        k::select(
                            "Privacy",
                            form.privacy,
                            &[
                                ("private", "private"),
                                ("semi-private", "semi-private"),
                                ("public", "public"),
                            ],
                        ),
                        hk::num_field("Priority (1 = highest)", "", "", "", form.priority),
                    ],
                ),
                k::check(
                    "Enabled for automated search, RSS sync, and interactive search",
                    form.enabled,
                ),
            ],
        );

        let creds_section = sk::el_s(
            "subbox stack",
            "gap:10px;",
            vec![
                k::div(
                    "row",
                    vec![
                        k::span(
                            "field-label",
                            "Authentication & Vault Credentials".to_string(),
                        ),
                        k::dyn_v(Box::new(move || {
                            if form.editing_id.get().is_some() {
                                k::span(
                                    "field-hint",
                                    "Leave blank to keep existing Vault secret".to_string(),
                                )
                            } else {
                                sk::empty()
                            }
                        })),
                    ],
                ),
                k::dyn_v(Box::new(move || {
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
                        return k::div_text(
                            "field-hint",
                            "No API credentials required for this public feed.".to_string(),
                        );
                    }
                    k::div(
                        "two-col",
                        fields
                            .into_iter()
                            .map(|f| render_cred_field_row(f, form, is_edit, secrets))
                            .collect(),
                    )
                })),
            ],
        );

        let cats_section = sk::el_s(
            "subbox stack",
            "gap:8px;",
            vec![
                k::div_text("field-label", "Newznab / Torznab Categories".to_string()),
                k::div(
                    "chip-bar",
                    STANDARD_CATEGORIES
                        .iter()
                        .map(|&(cat_id, label)| {
                            hk::chip_btn_dyn(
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
                k::input(
                    "Custom Category IDs (CSV)",
                    "text",
                    "e.g. 2040, 2045, 5040",
                    form.custom_cats_csv,
                ),
            ],
        );

        let rate_section = hk::details_box(
            "subbox",
            "",
            "field-label",
            "cursor:pointer;user-select:none;",
            "Rate Limits, Automation & Seeding Goals".to_string(),
            vec![sk::el_s(
                "stack",
                "gap:10px;margin-top:10px;",
                vec![
                    k::div(
                        "two-col",
                        vec![
                            hk::num_field("Requests / Minute", "1", "", "", form.rpm),
                            hk::num_field("Burst", "1", "", "", form.burst),
                        ],
                    ),
                    k::div(
                        "two-col",
                        vec![
                            hk::num_field(
                                "Max Queries / Hour",
                                "1",
                                "",
                                "Unlimited (e.g. 150 for BTN)",
                                form.max_qph,
                            ),
                            hk::num_field(
                                "Interactive Reserve (calls/hr)",
                                "0",
                                "",
                                "Optional reserve before BacklogHunt yields",
                                form.interactive_reserve,
                            ),
                        ],
                    ),
                    k::div(
                        "two-col",
                        vec![
                            hk::num_field(
                                "Seed Ratio Goal",
                                "0",
                                "0.1",
                                "Optional (e.g. 1.0)",
                                form.seed_ratio,
                            ),
                            hk::num_field(
                                "Min Seed Time (minutes)",
                                "0",
                                "",
                                "Optional (e.g. 4320 for 72h)",
                                form.seed_time_mins,
                            ),
                        ],
                    ),
                    k::check(
                        "Allow BacklogHunt background automation to query this indexer",
                        form.hunt_enabled,
                    ),
                    k::dyn_v(Box::new(move || {
                        let forbidden = form.flaresolverr_forbidden_srv.get()
                            || is_flaresolverr_forbidden(
                                &form.kind.get(),
                                &form.url.get(),
                                &form.name.get(),
                                &form.preset_id.get(),
                            );
                        let mut fs_kids = vec![hk::check_ex(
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
                            fs_kids.push(sk::el_s(
                                "banner warn",
                                "padding:7px 10px;font-size:var(--text-xs);",
                                vec![sk::span_kids(
                                    "",
                                    vec![
                                        k::strong("Compliance Block: ".to_string()),
                                        sk::text(
                                            "FlareSolverr is strictly forbidden on BroadcasTheNet (BTN) and PassThePopcorn (PTP).",
                                        ),
                                    ],
                                )],
                            ));
                        }
                        sk::el_s("stack", "gap:4px;", fs_kids)
                    })),
                ],
            )],
        );

        let err_banner = k::dyn_v(Box::new(move || match form.form_error.get() {
            Some(err) => hk::div_role(
                "banner danger",
                "",
                "alert",
                "",
                vec![k::span("sensitive-text", err)],
            ),
            None => sk::empty(),
        }));

        let verify_banner = k::dyn_v(Box::new(move || match form.verify_result.get() {
            Some((ok, msg)) => hk::div_role(
                if ok { "banner ok" } else { "banner warn" },
                "",
                "status",
                "",
                vec![
                    sk::status_badge(
                        if ok { "ok" } else { "warn" },
                        if ok {
                            "Saved & Probe Passed"
                        } else {
                            "Saved (Probe Failed)"
                        }
                        .to_string(),
                    ),
                    hk::span_ex("sensitive-text", "flex:1;", String::new(), msg),
                ],
            ),
            None => sk::empty(),
        }));

        vec![
            preset_picker,
            preset_banner,
            identity_section,
            creds_section,
            cats_section,
            rate_section,
            err_banner,
            verify_banner,
        ]
    });

    let foot = Box::new(move || {
        vec![
            k::btn("btn", "Close", Box::new(move || form.open.set(false))),
            hk::btn_busy_lbl(
                "btn",
                "Save",
                "Saving...",
                Box::new(move || form.saving.get()),
                Box::new(move || submit_indexer(app, form, presets.get_untracked(), false)),
            ),
            hk::btn_busy_lbl(
                "btn primary",
                "Save & Test",
                "Saving & Testing...",
                Box::new(move || form.saving.get()),
                Box::new(move || submit_indexer(app, form, presets.get_untracked(), true)),
            ),
        ]
    });

    hk::modal_wide(
        form.open,
        "Native Indexer Configuration",
        head_left,
        body,
        foot,
    )
}

fn evaluate_scorer_lab(
    app: AppState,
    title: String,
    kind: String,
    profile: String,
    size_gb: String,
    busy: RwSignal<bool>,
    out: RwSignal<Value>,
) {
    let trimmed = title.trim().to_string();
    if trimmed.is_empty() {
        app.toast("warn", "Enter a release title to evaluate");
        return;
    }
    let mut url = format!(
        "/api/v1/scoring/explain?title={}&profile={}",
        url_encode(&trimmed),
        url_encode(&profile),
    );
    if kind == "tv" || kind == "movie" {
        url.push_str(&format!("&kind={kind}"));
    }
    if let Ok(gb) = size_gb.trim().parse::<f64>() {
        if gb.is_finite() && gb > 0.0 {
            let bytes = (gb * 1_073_741_824.0).round() as u64;
            url.push_str(&format!("&size_bytes={bytes}"));
        }
    }
    busy.set(true);
    spawn_local(async move {
        let res = api_get(&url).await;
        busy.set(false);
        match res {
            Ok(v) => out.set(v),
            Err(e) => {
                out.set(json!({ "error": e.to_string() }));
                app.toast("danger", e.to_string());
            }
        }
    });
}

fn render_scorer_lab(
    app: AppState,
    tv_profiles: RwSignal<Vec<Value>>,
    movie_profiles: RwSignal<Vec<Value>>,
) -> AnyView {
    let lab_title = hk::sig_str("");
    let lab_kind = hk::sig_str("auto");
    let lab_profile = hk::sig_str("default");
    let lab_size_gb = hk::sig_str("");
    let lab_busy = hk::sig_bool(false);
    let lab_out = hk::sig_null();

    let run_eval = move || {
        evaluate_scorer_lab(
            app,
            lab_title.get_untracked(),
            lab_kind.get_untracked(),
            lab_profile.get_untracked(),
            lab_size_gb.get_untracked(),
            lab_busy,
            lab_out,
        );
    };

    let mut sample_chips = vec![k::span("field-hint", "Samples:".to_string())];
    for &(label, title) in SAMPLE_RELEASES {
        sample_chips.push(k::btn(
            "chip",
            label,
            Box::new(move || {
                lab_title.set(title.to_string());
                evaluate_scorer_lab(
                    app,
                    title.to_string(),
                    lab_kind.get_untracked(),
                    lab_profile.get_untracked(),
                    lab_size_gb.get_untracked(),
                    lab_busy,
                    lab_out,
                );
            }),
        ));
    }

    k::div(
        "card",
        vec![
            sk::card_head(
                "Release Scorer & Parser Lab",
                "Dry-run release title parser and Custom Format scorer against your Quality Profiles without grabbing anything.",
                vec![hk::div_role(
                    "segmented",
                    "",
                    "group",
                    "Media Kind",
                    vec![
                        hk::seg_btn(lab_kind, "auto", "Auto"),
                        hk::seg_btn(lab_kind, "tv", "TV"),
                        hk::seg_btn(lab_kind, "movie", "Movie"),
                    ],
                )],
            ),
            sk::el_s(
                "flex wrap",
                "gap:8px;",
                vec![
                    hk::input_ex(hk::InputCfg {
                        id: "",
                        cls: "",
                        style: "flex:2;min-width:260px;",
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
                    hk::select_ex(
                        "",
                        "",
                        "min-width:190px;",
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
                                        opts.push((val, format!("[{tag}] {name}")));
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
                    hk::input_ex(hk::InputCfg {
                        id: "",
                        cls: "",
                        style: "width:125px;",
                        min: "0",
                        step: "0.1",
                        ty: Box::new(|| "number"),
                        placeholder: Box::new(|| "Size (GB)".to_string()),
                        value: Box::new(move || lab_size_gb.get()),
                        on_input: Box::new(move |v| lab_size_gb.set(v)),
                        on_enter: None,
                    }),
                    hk::btn_busy_lbl(
                        "btn primary",
                        "Evaluate",
                        "Evaluating...",
                        Box::new(move || lab_busy.get()),
                        Box::new(run_eval),
                    ),
                ],
            ),
            k::div("chip-bar", sample_chips),
            k::dyn_v(Box::new(move || sk::score_breakdown(lab_out.get()))),
        ],
    )
}

#[component]
pub fn IndexersWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let indexers = hk::sig_vals();
    let presets = hk::sig_vals();
    let preset_groups = hk::sig_vals();
    let secrets = hk::sig_vals();
    let tv_profiles = hk::sig_vals();
    let movie_profiles = hk::sig_vals();
    let syncing_arr = hk::sig_bool(false);
    let actions = CardActions {
        testing_id: RwSignal::new(Option::<String>::None),
        test_feedback: RwSignal::new(Option::<(String, bool, String)>::None),
        toggling_id: RwSignal::new(Option::<String>::None),
        resetting_id: RwSignal::new(Option::<String>::None),
        confirm_delete_id: RwSignal::new(Option::<String>::None),
        deleting_id: RwSignal::new(Option::<String>::None),
    };
    let form = IndexerForm::new();

    Effect::new(move |_| {
        let _esc = app.escape_tick.get();
        form.open.set(false);
        actions.confirm_delete_id.set(None);
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/indexers").await {
                indexers.set(arr_field(&v, &["indexers", "items"]).to_vec());
            }
        });
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/indexers/presets").await {
                presets.set(arr_field(&v, &["presets", "items"]).to_vec());
                preset_groups.set(arr_field(&v, &["groups"]).to_vec());
            }
        });
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/secrets").await {
                secrets.set(arr_field(&v, &["secrets", "items"]).to_vec());
            }
        });
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/profiles/quality?kind=tv").await {
                tv_profiles.set(arr_field(&v, &["profiles", "items"]).to_vec());
            }
        });
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/profiles/quality?kind=movie").await {
                movie_profiles.set(arr_field(&v, &["profiles", "items"]).to_vec());
            }
        });
    });

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div(
                "toolbar-group",
                vec![
                    k::btn(
                        "btn sm primary",
                        "+ Add Indexer",
                        Box::new(move || form.open_add()),
                    ),
                    hk::btn_busy_lbl(
                        "btn sm",
                        "Sync *arr",
                        "Syncing...",
                        Box::new(move || syncing_arr.get()),
                        Box::new(move || {
                            syncing_arr.set(true);
                            spawn_local(async move {
                                let res = api_post("/api/v1/indexers/sync", json!({})).await;
                                syncing_arr.set(false);
                                match res {
                                    Ok(v) => {
                                        let cnt = i_field(&v, &["synced_count", "total_indexers"]);
                                        app.toast("ok", format!("Synced {cnt} *arr indexer(s)"));
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }),
                    ),
                    k::btn(
                        "btn sm",
                        "Copy Torznab URL",
                        Box::new(move || {
                            let origin = window().location().origin().unwrap_or_default();
                            copy_to_clipboard(
                                app,
                                format!("{origin}/torznab/all/api"),
                                "Copied Torznab URL",
                            );
                        }),
                    ),
                ],
            ),
            k::div(
                "flex wrap",
                vec![k::dyn_v(Box::new(move || {
                    let list = indexers.get();
                    let total = list.len();
                    let degraded = list
                        .iter()
                        .filter(|i| {
                            i_field(i, &["consecutive_failures"]) > 0
                                || !s_field(i, &["circuit_open_until"]).is_empty()
                        })
                        .count();
                    let mut badges = vec![k::span("badge mono", format!("{total} indexer(s)"))];
                    if degraded > 0 {
                        badges.push(sk::status_badge("warn", format!("{degraded} degraded")));
                    }
                    badges.into_any()
                }))],
            ),
        ],
    );

    let grid = k::dyn_v(Box::new(move || {
        let list = indexers.get();
        if list.is_empty() {
            return sk::empty_state(
                "No indexers configured yet",
                "Click '+ Add Indexer' to configure one of 32 native presets or Torznab/Newznab feeds.",
            );
        }
        k::div(
            "auto-grid",
            list.into_iter()
                .map(|idx| render_indexer_card(app, idx, form, actions))
                .collect(),
        )
    }));

    k::div(
        "page-wrap",
        vec![
            toolbar,
            grid,
            render_scorer_lab(app, tv_profiles, movie_profiles),
            render_indexer_modal(app, form, presets, preset_groups, secrets),
        ],
    )
}
