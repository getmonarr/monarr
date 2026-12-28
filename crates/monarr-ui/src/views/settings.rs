use crate::api::{api_get, api_post, arr_field, b_field, s_field, url_encode};
use crate::components::dom as sk;
use crate::json_lite::{json, Value};
use crate::state::{AppState, LibraryTab, LiveTvSubTab, OpsTab, Route, SettingsTab};
use leptos::prelude::*;
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;

const SETTINGS_SECTIONS: [(SettingsTab, &str); 7] = [
    (SettingsTab::Setup, "Setup & modules"),
    (SettingsTab::Indexers, "Search sources"),
    (SettingsTab::Profiles, "Media preferences"),
    (SettingsTab::Vault, "Secrets Vault"),
    (SettingsTab::Notifications, "Notifications"),
    (SettingsTab::Transition, "Migration"),
    (SettingsTab::System, "System & MCP"),
];

#[inline(never)]
pub fn settings_view(tab: Signal<SettingsTab>) -> AnyView {
    let app = expect_context::<AppState>();
    sk::el4(
        "",
        super::ops::manage_nav(app),
        sk::dyn_v(move || {
            if app
                .status
                .with(|status| b_field(status, &["settings_recovery_required"]))
            {
                sk::div_s("banner warn", "Settings need recovery. Restart Monarr to reload the saved settings before making changes.")
            } else {
                sk::empty()
            }
        }),
        sk::el2(
            "subnav-bar sections",
            crate::shell::nav::section_picker(
                app,
                "Settings",
                &SETTINGS_SECTIONS
                    .iter()
                    .map(|(t, l)| (Route::Settings(*t), *l))
                    .collect::<Vec<_>>(),
            ),
            sk::el_role(
                "subnav-tabs",
                "group",
                "Settings sections".into(),
                false,
                SETTINGS_SECTIONS
                    .into_iter()
                    .map(|(section, label)| {
                        sk::subnav_tab(
                            Box::new(move || tab.get() == section),
                            label,
                            Box::new(move || app.navigate(Route::Settings(section))),
                        )
                    })
                    .collect(),
            ),
        ),
        sk::dyn_v(move || match tab.get() {
            SettingsTab::Indexers => crate::views::settings_indexers::indexers_workspace(),
            SettingsTab::Profiles => crate::views::settings_profiles::profiles_workspace(),
            SettingsTab::Vault => render_vault_workspace(app),
            SettingsTab::Setup => crate::views::settings_setup::setup_workspace(),
            SettingsTab::Notifications if app.auth.get().is_admin => sk::el1(
                "page-wrap",
                crate::views::requests::render_notifications_workspace(app),
            ),
            SettingsTab::Notifications => {
                sk::div_s("banner warn", "Administrator access required.")
            }
            SettingsTab::Transition => crate::views::transition::transition_workspace(),
            SettingsTab::System => crate::views::settings_system::system_workspace(),
        }),
    )
}

pub(crate) fn open_vault(app: AppState, service: &str) {
    app.vault_search.set(service.to_owned());
    app.navigate(Route::Settings(SettingsTab::Vault));
}

fn archive_password_slot(key: &str) -> bool {
    key.starts_with("usenet.archive.") && !key.ends_with(".password")
}

#[inline(never)]
fn push_hint_lines(items: &mut Vec<AnyView>, message: &str, desc: &str, hint: &str) {
    if !desc.is_empty() && desc != message {
        items.push(sk::div_t("vault-hint", desc.to_owned()));
    }
    if !hint.is_empty() && hint != message && hint != desc {
        items.push(sk::div_t("vault-hint", hint.to_owned()));
    }
}

fn remove_confirm_btn(
    app: AppState,
    entry: &Value,
    key: String,
    title: String,
    disabled: bool,
    on_open: Option<RwSignal<bool>>,
) -> AnyView {
    let archive = archive_password_slot(&key);
    let retired = s_field(entry, &["manage_mode"]) == "retired";
    let (btn_lbl, aria, req_title, blast, confirm_lbl, ack, done) = if archive {
        (
            "Forget",
            crate::api::sbuf!("Forget ZIP password for ", title),
            "Forget ZIP password?",
            "Reprocessing this archive will require the password again.",
            "Forget password",
            "I no longer need this saved password.",
            "ZIP password removed",
        )
    } else {
        (
            "Remove",
            crate::api::sbuf!("Remove ", title),
            "Remove saved credential?",
            if retired {
                "Removes this retired Prowlarr key from the Vault. Native indexers are unaffected."
            } else {
                "Removes the encrypted value from the Vault. Any integration using this slot will stop authenticating until replaced."
            },
            "Remove credential",
            "I understand this saved credential will be removed.",
            "Credential removed",
        )
    };
    sk::btn_aria(
        "btn xs danger",
        btn_lbl.into(),
        aria,
        String::new(),
        disabled,
        move || {
            if let Some(open) = on_open {
                open.set(false);
            }
            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                title: req_title.into(),
                subtitle: key.clone(),
                blast_summary: blast.into(),
                confirm_label: confirm_lbl.into(),
                ack_label: Some(ack.into()),
                endpoint: crate::api::fmt_pre("/api/v1/secrets/", &url_encode(&key)),
                method: "DELETE".into(),
                payload: Value::Null,
                on_done_msg: done.into(),
            }));
        },
    )
}

const OS_KEY: &str = "media.opensubtitles_api_key";
const OS_USER: &str = "media.opensubtitles_username";
const OS_PASS: &str = "media.opensubtitles_password";

fn entry_check_kind(entry: &Value) -> &str {
    let ck = s_field(entry, &["check_kind"]);
    if !ck.is_empty() {
        return ck;
    }
    if s_field(entry, &["key"]).ends_with(".passkey") {
        return "announce_key";
    }
    match s_field(entry, &["test_kind"]) {
        "service" => "live",
        "runtime" => "inbound_token",
        _ => "local",
    }
}

fn clamp_past_age(age: String, local_display: String, full_date: String) -> (String, String) {
    if matches!(age.as_str(), "in <1m" | "in 1m" | "in 2m") {
        ("just now".into(), full_date)
    } else if age.starts_with("in ") {
        (local_display, full_date)
    } else {
        (age, full_date)
    }
}

fn format_past_age(raw: &str) -> (String, String) {
    if raw.is_empty() {
        return (String::new(), String::new());
    }
    #[cfg(target_arch = "wasm32")]
    {
        let (age, local, full) = crate::api::format_local_time_parts(raw);
        clamp_past_age(age, local, full)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        clamp_past_age("just now".into(), raw.to_string(), raw.to_string())
    }
}

#[derive(Clone)]
struct VaultItem {
    primary: Value,
    secondary: Option<Value>,
    pair_id: String,
    pair_label: String,
}

impl VaultItem {
    fn is_paired(&self) -> bool {
        self.secondary.is_some()
    }

    fn key(&self) -> &str {
        s_field(&self.primary, &["key"])
    }

    fn secondary_key(&self) -> Option<&str> {
        self.secondary.as_ref().map(|v| s_field(v, &["key"]))
    }

    fn display_name(&self) -> &str {
        if self.is_paired() && !self.pair_label.is_empty() {
            &self.pair_label
        } else {
            s_field(&self.primary, &["credential", "label", "key"])
        }
    }

    fn service(&self) -> &str {
        s_field(&self.primary, &["service", "label", "key"])
    }

    fn category(&self) -> &str {
        s_field(&self.primary, &["category"])
    }

    fn settings_route(&self) -> &str {
        s_field(&self.primary, &["settings_route"])
    }

    fn check_kind(&self) -> &str {
        entry_check_kind(&self.primary)
    }

    fn temporary_sign_in_change(&self) -> bool {
        self.key() == "web.auth_token" && b_field(&self.primary, &["startup_override"])
    }

    fn primary_configured(&self) -> bool {
        b_field(&self.primary, &["configured"])
    }

    fn secondary_configured(&self) -> bool {
        self.secondary
            .as_ref()
            .is_some_and(|v| b_field(v, &["configured"]))
    }

    fn both_configured(&self) -> bool {
        self.primary_configured() && (self.secondary.is_none() || self.secondary_configured())
    }

    fn any_configured(&self) -> bool {
        self.primary_configured() || self.secondary_configured()
    }

    fn is_partial(&self) -> bool {
        self.is_paired() && self.primary_configured() != self.secondary_configured()
    }

    fn is_os_login(&self) -> bool {
        self.pair_id == "opensubtitles.account" || matches!(self.key(), OS_USER | OS_PASS)
    }

    fn test_blocked(&self) -> bool {
        if self.is_paired() {
            !self.both_configured()
                || b_field(&self.primary, &["test_blocked"])
                || self
                    .secondary
                    .as_ref()
                    .is_some_and(|s| b_field(s, &["test_blocked"]))
        } else {
            b_field(&self.primary, &["test_blocked"])
        }
    }

    fn effective_status(&self) -> &str {
        let p = s_field(&self.primary, &["status"]);
        if let Some(sec) = &self.secondary {
            let s = s_field(sec, &["status"]);
            if self.is_partial() {
                "attention"
            } else if self.both_configured() {
                if p == "attention" || s == "attention" {
                    "attention"
                } else if p == "verified" && s == "verified" {
                    "verified"
                } else if p == "local" && s == "local" {
                    "local"
                } else if p == "not_needed" || s == "not_needed" {
                    "not_needed"
                } else {
                    "untested"
                }
            } else if p == "attention" || s == "attention" {
                "attention"
            } else if p == "not_needed" && s == "not_needed" {
                "not_needed"
            } else {
                "optional"
            }
        } else if !p.is_empty() {
            p
        } else if self.primary_configured() {
            "untested"
        } else {
            "optional"
        }
    }

    fn tested_at(&self) -> &str {
        let p = s_field(&self.primary, &["tested_at"]);
        if !p.is_empty() {
            p
        } else {
            self.secondary
                .as_ref()
                .map(|v| s_field(v, &["tested_at"]))
                .unwrap_or("")
        }
    }

    fn evidence(&self) -> Option<&Value> {
        self.primary
            .get("evidence")
            .filter(|v| v.is_object())
            .or_else(|| {
                self.secondary
                    .as_ref()
                    .and_then(|s| s.get("evidence"))
                    .filter(|v| v.is_object())
            })
    }

    fn status_detail(&self) -> &str {
        if let Some(sec) = &self.secondary {
            if self.is_partial() {
                return if !self.primary_configured() {
                    s_field(&self.primary, &["status_detail"])
                } else {
                    s_field(sec, &["status_detail"])
                };
            }
            if s_field(&self.primary, &["status"]) == "attention" {
                let d = s_field(&self.primary, &["status_detail"]);
                if !d.is_empty() {
                    return d;
                }
            }
            if s_field(sec, &["status"]) == "attention" {
                let d = s_field(sec, &["status_detail"]);
                if !d.is_empty() {
                    return d;
                }
            }
        }
        let d = s_field(&self.primary, &["status_detail"]);
        if !d.is_empty() {
            d
        } else {
            self.secondary
                .as_ref()
                .map(|s| s_field(s, &["status_detail"]))
                .unwrap_or("")
        }
    }

    fn account_vip_val(&self) -> Option<bool> {
        self.primary["account_vip"].as_bool().or_else(|| {
            self.secondary
                .as_ref()
                .and_then(|s| s["account_vip"].as_bool())
        })
    }

    fn allowed_downloads(&self) -> Option<u64> {
        self.primary["allowed_downloads"].as_u64().or_else(|| {
            self.secondary
                .as_ref()
                .and_then(|s| s["allowed_downloads"].as_u64())
        })
    }

    fn matches_busy(&self, busy: &str) -> bool {
        !busy.is_empty() && (busy == self.key() || self.secondary_key() == Some(busy))
    }

    fn matches_query(&self, query: &str, spec_label: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let sec_key = self.secondary_key().unwrap_or("");
        let sec_lbl = self
            .secondary
            .as_ref()
            .map(|s| s_field(s, &["credential", "label"]))
            .unwrap_or("");
        let mem = match self.account_vip_val() {
            Some(true) => "VIP member",
            Some(false) => "Standard member",
            None => "",
        };
        let hay = crate::api::sbuf!(
            self.service(),
            " ",
            self.category(),
            " ",
            self.pair_label,
            " ",
            s_field(&self.primary, &["credential", "label"]),
            " ",
            self.key(),
            " ",
            sec_lbl,
            " ",
            sec_key,
            " ",
            mem,
            " ",
            api_access(&self.primary),
            " ",
            s_field(&self.primary, &["api_plan"]),
            " ",
            spec_label
        )
        .to_ascii_lowercase();
        query.split_ascii_whitespace().all(|p| hay.contains(p))
    }
}

fn build_vault_items(entries: &[Value]) -> Vec<VaultItem> {
    let mut consumed = BTreeSet::new();
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let key = s_field(entry, &["key"]);
        if key.is_empty() || consumed.contains(key) {
            continue;
        }
        let pid = s_field(entry, &["pair_id"]);
        let comp_key = s_field(entry, &["companion_key"]);
        if !pid.is_empty() && !comp_key.is_empty() && !consumed.contains(comp_key) {
            if let Some(comp) = entries.iter().find(|e| s_field(e, &["key"]) == comp_key) {
                consumed.insert(key.to_owned());
                consumed.insert(comp_key.to_owned());
                let (primary, secondary) = if s_field(comp, &["pair_role"]) == "primary" {
                    (comp.clone(), entry.clone())
                } else {
                    (entry.clone(), comp.clone())
                };
                let pair_label = s_field(&primary, &["pair_label"]).to_owned();
                items.push(VaultItem {
                    primary,
                    secondary: Some(secondary),
                    pair_id: pid.to_owned(),
                    pair_label,
                });
                continue;
            }
        }
        consumed.insert(key.to_owned());
        items.push(VaultItem {
            primary: entry.clone(),
            secondary: None,
            pair_id: String::new(),
            pair_label: String::new(),
        });
    }
    items
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyBucket {
    Verified,
    Attention,
    Untested,
    Local,
    Muted,
}

struct VerifySpec {
    bucket: VerifyBucket,
    state_attr: &'static str,
    badge_cls: &'static str,
    icon: sk::IconKind,
    label: &'static str,
    proof_sub: String,
    proof_title: String,
}

fn vspec(
    bucket: VerifyBucket,
    state_attr: &'static str,
    badge_cls: &'static str,
    icon: sk::IconKind,
    label: &'static str,
    proof_sub: String,
    proof_title: String,
) -> VerifySpec {
    VerifySpec {
        bucket,
        state_attr,
        badge_cls,
        icon,
        label,
        proof_sub,
        proof_title,
    }
}

fn verify_spec(item: &VaultItem, testing: bool) -> VerifySpec {
    let kind = item.check_kind();
    let local_kind = matches!(kind, "announce_key" | "local");
    if testing {
        return vspec(
            VerifyBucket::Untested,
            "testing",
            "vault-vbadge v-testing",
            sk::IconKind::Refresh,
            "Testing…",
            if local_kind {
                "Checking format…"
            } else {
                "Running live check…"
            }
            .into(),
            String::new(),
        );
    }
    if item.is_partial() {
        return vspec(
            VerifyBucket::Attention,
            "warn",
            "vault-vbadge v-warn",
            sk::IconKind::Warn,
            "Incomplete",
            "1 of 2 fields saved".into(),
            String::new(),
        );
    }
    let status = item.effective_status();
    let tested = item.tested_at();
    let (age, full_date) = format_past_age(tested);
    let ev = item.evidence();
    let has_err = ev.is_some_and(|e| !s_field(e, &["error"]).is_empty());
    let http_code = ev
        .and_then(|e| e.get("status_code"))
        .and_then(Value::as_u64);
    let latency = ev.and_then(|e| e.get("latency_ms")).and_then(Value::as_u64);
    let both = item.both_configured();
    let any = item.any_configured();

    if any && status == "attention" && (!tested.is_empty() || has_err) {
        let proof_sub = match (http_code, age.is_empty()) {
            (Some(c), false) => crate::api::sbuf!("HTTP ", c, " · ", age),
            (Some(c), true) => crate::api::fmt_pre("HTTP ", &c),
            (None, false) => crate::api::fmt_pre("Failed · ", &age),
            (None, true) => "Check failed".into(),
        };
        return vspec(
            VerifyBucket::Attention,
            "failed",
            "vault-vbadge v-failed",
            sk::IconKind::Alert,
            "Check failed",
            proof_sub,
            full_date,
        );
    }
    if !any && status == "attention" {
        return vspec(
            VerifyBucket::Attention,
            "warn",
            "vault-vbadge v-warn",
            sk::IconKind::Warn,
            "Required",
            "Not configured".into(),
            String::new(),
        );
    }
    if any && status == "attention" {
        return vspec(
            VerifyBucket::Attention,
            "warn",
            "vault-vbadge v-warn",
            sk::IconKind::Warn,
            "Needs setup",
            "Action required".into(),
            String::new(),
        );
    }
    if both && status == "verified" {
        let mut parts: Vec<String> = Vec::with_capacity(3);
        if !age.is_empty() {
            parts.push(age);
        }
        if kind != "inbound_token" {
            if let Some(c) = http_code {
                parts.push(c.to_string());
            }
        }
        if let Some(ms) = latency {
            parts.push(crate::api::fmt_suf(&ms, "ms"));
        }
        return vspec(
            VerifyBucket::Verified,
            "verified",
            "vault-vbadge v-verified",
            sk::IconKind::Verified,
            if kind == "inbound_token" {
                "Active"
            } else {
                "Verified"
            },
            parts.join(" · "),
            full_date,
        );
    }
    if both && local_kind {
        let announce = kind == "announce_key";
        let icon = if announce {
            sk::IconKind::Shield
        } else {
            sk::IconKind::Lock
        };
        return if status == "local" {
            let prefix = if announce { "No HTTP probe" } else { "Local" };
            let proof_sub = if age.is_empty() {
                prefix.into()
            } else {
                crate::api::sbuf!(prefix, " · ", age)
            };
            vspec(
                VerifyBucket::Local,
                "local",
                "vault-vbadge v-local",
                icon,
                "Format OK",
                proof_sub,
                full_date,
            )
        } else {
            vspec(
                VerifyBucket::Local,
                "local",
                "vault-vbadge v-local-idle",
                icon,
                if announce {
                    "Announce key"
                } else {
                    "Saved locally"
                },
                if announce {
                    "No HTTP probe"
                } else {
                    "Format unchecked"
                }
                .into(),
                String::new(),
            )
        };
    }
    if both {
        let proof_sub = if item.test_blocked() {
            "Needs API key first"
        } else if kind == "inbound_token" {
            "Check key to verify access"
        } else {
            ""
        };
        return vspec(
            VerifyBucket::Untested,
            "untested",
            "vault-vbadge v-untested",
            sk::IconKind::Clock,
            "Untested",
            proof_sub.into(),
            String::new(),
        );
    }
    vspec(
        VerifyBucket::Muted,
        "muted",
        "vault-vbadge v-muted",
        sk::IconKind::Info,
        if status == "not_needed" {
            "Not needed"
        } else {
            "Optional"
        },
        String::new(),
        String::new(),
    )
}

fn collect_live_test_targets(entries: &[Value]) -> Vec<(String, Option<String>)> {
    build_vault_items(entries)
        .into_iter()
        .filter(|it| it.both_configured() && it.check_kind() == "live" && !it.test_blocked())
        .map(|it| {
            (
                it.key().to_owned(),
                it.secondary_key().map(ToOwned::to_owned),
            )
        })
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

fn test_button_label(item: &VaultItem) -> &'static str {
    match item.check_kind() {
        "inbound_token" => "Check key",
        "announce_key" => {
            if !s_field(&item.primary, &["sibling_api_key"]).is_empty() {
                "Test API"
            } else {
                "Check format"
            }
        }
        "live" if item.is_os_login() || item.pair_id.ends_with(".account") => "Test login",
        "live" => "Test",
        _ => "Verify",
    }
}

fn save_test_label(item: &VaultItem) -> &'static str {
    match item.check_kind() {
        "inbound_token" => "Save & check key",
        "live" if item.is_os_login() || item.pair_id.ends_with(".account") => "Save & test login",
        "live" => "Save & test",
        _ => "Save & verify",
    }
}

fn vault_destination(raw: &str) -> Option<(&'static str, Route)> {
    let route = raw.trim().trim_start_matches('/');
    Some(match route {
        "settings/indexers" => ("Search sources", Route::Settings(SettingsTab::Indexers)),
        "settings/profiles?tab=subtitles" => ("Subtitles", Route::Settings(SettingsTab::Profiles)),
        "settings/profiles" => ("Media preferences", Route::Settings(SettingsTab::Profiles)),
        "settings/setup" => ("Setup & modules", Route::Settings(SettingsTab::Setup)),
        "settings/notifications" => ("Notifications", Route::Settings(SettingsTab::Notifications)),
        "settings/transition" => ("Migration", Route::Settings(SettingsTab::Transition)),
        "settings/system" => ("System & MCP", Route::Settings(SettingsTab::System)),
        "ops/automation?tab=irc" => ("IRC networks", Route::Ops(OpsTab::Automation)),
        "ops/automation" => ("Automation", Route::Ops(OpsTab::Automation)),
        "ops/plex" => ("Plex", Route::Ops(OpsTab::Plex)),
        "ops/livetv" => (
            "Live TV",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)),
        ),
        "library/youtube" => ("YouTube & Feeds", Route::Library(LibraryTab::Youtube)),
        _ => return None,
    })
}

// An account may have VIP benefits with a standard key, or the reverse.
fn membership(entry: &Value) -> &'static str {
    match entry["account_vip"].as_bool() {
        Some(true) => "VIP member",
        Some(false) => "Standard member",
        None => "",
    }
}

fn api_access(entry: &Value) -> &'static str {
    match entry["consumer_vip"].as_bool() {
        Some(true) => "Pro API access",
        Some(false) => "Standard API access",
        None => "",
    }
}

pub(super) fn opensubtitles_badges(entry: &Value) -> AnyView {
    let plan = match entry["api_plan"].as_str() {
        Some("paid") => "Paid API · manual",
        Some("free") => "Free API · manual",
        _ => "",
    };
    sk::el(
        "flex wrap",
        [membership(entry), api_access(entry), plan]
            .into_iter()
            .filter(|text| !text.is_empty())
            .map(|text| sk::span_t("badge info", text.to_string()))
            .collect(),
    )
}

const VAULT_SCOPES: &[(&str, &str)] = &[
    ("active_attention", "Saved or needs attention"),
    ("all", "All credentials"),
    ("available", "Available to add"),
    ("attention", "Needs attention"),
    ("untested", "Untested"),
    ("verified", "Verified"),
    ("active", "Saved"),
    ("local", "Checked locally"),
    ("inbound", "Monarr access keys"),
];

fn vault_scope(scope: &'static str, query: &str, category: &str) -> &'static str {
    if !scope.is_empty() {
        scope
    } else if !query.trim().is_empty() || !category.is_empty() {
        "all"
    } else {
        "active_attention"
    }
}

fn matches_filter(tab: &str, item: &VaultItem, bucket: VerifyBucket) -> bool {
    match tab {
        "verified" => bucket == VerifyBucket::Verified,
        "attention" => bucket == VerifyBucket::Attention,
        "untested" => bucket == VerifyBucket::Untested,
        "local" => bucket == VerifyBucket::Local,
        "active_attention" => item.any_configured() || bucket == VerifyBucket::Attention,
        "active" => item.any_configured(),
        "available" => !item.both_configured(),
        "inbound" => item.check_kind() == "inbound_token",
        _ => true,
    }
}

fn compact_pair_key_display(primary: &str, secondary: &str) -> String {
    let p_prefix = primary
        .rsplit_once('_')
        .or_else(|| primary.rsplit_once('.'));
    let s_prefix = secondary
        .rsplit_once('_')
        .or_else(|| secondary.rsplit_once('.'));
    match (p_prefix, s_prefix) {
        (Some((pa, _)), Some((sa, sb))) if pa == sa => crate::api::sbuf!(primary, " · ", sb),
        _ => crate::api::sbuf!(primary, " · ", secondary),
    }
}

fn short_slot_label(entry: &Value) -> &str {
    let raw = s_field(entry, &["credential", "label", "key"]);
    if let Some(rest) = raw.strip_prefix("Account ") {
        if rest == "username" {
            return "Username";
        }
        if rest == "password" {
            return "Password";
        }
    }
    raw
}

fn apply_test_response(list: &mut [Value], key: &str, companion: Option<&str>, v: &Value) {
    let vr = v.get("verify_result");
    let ev = v
        .get("evidence")
        .filter(|e| e.is_object())
        .or_else(|| vr.and_then(|r| r.get("evidence")).filter(|e| e.is_object()));
    for s in list.iter_mut() {
        let sk = s_field(s, &["key"]);
        if sk != key && companion != Some(sk) {
            continue;
        }
        if v["status"].is_string() {
            s["status"] = v["status"].clone();
        }
        if v["status_detail"].is_string() {
            s["status_detail"] = v["status_detail"].clone();
        }
        if v["tested_at"].is_string() {
            s["tested_at"] = v["tested_at"].clone();
        }
        if let Some(e) = ev {
            s["evidence"] = e.clone();
        }
        for f in ["account_vip", "consumer_vip", "allowed_downloads"] {
            if let Some(val) = v
                .get(f)
                .filter(|x| !x.is_null())
                .or_else(|| vr.and_then(|r| r.get(f)).filter(|x| !x.is_null()))
            {
                s[f] = val.clone();
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Vault {
    app: AppState,
    entries: RwSignal<Vec<Value>>,
    loading: RwSignal<bool>,
    failed: RwSignal<bool>,
    busy: RwSignal<String>,
    batch_progress: RwSignal<Option<(usize, usize)>>,
    announce: RwSignal<String>,
    editing: RwSignal<Option<VaultItem>>,
    edit_open: RwSignal<bool>,
    filter: RwSignal<&'static str>,
    query: RwSignal<String>,
    category: RwSignal<String>,
    open_inspect: RwSignal<BTreeSet<String>>,
}

fn mark_incomplete(list: &mut [Value], key: &str, companion: Option<&str>) {
    for s in list.iter_mut() {
        let sk = s_field(s, &["key"]);
        if sk == key || companion == Some(sk) {
            s["status"] = json!("attention");
            s["status_detail"] = json!("Test incomplete. Check the connection and retry.");
            s["tested_at"] = Value::Null;
        }
    }
}

#[inline(never)]
fn vault_input(
    ty: &'static str,
    cls: &'static str,
    aria: String,
    ph: String,
    ac: &'static str,
    sig: RwSignal<String>,
    autofocus: bool,
) -> AnyView {
    view! {
        <input
            type=ty
            class=cls
            aria-label=aria
            placeholder=ph
            autocomplete=ac
            autocapitalize="off"
            spellcheck="false"
            autofocus=autofocus
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        />
    }
    .into_any()
}

impl Vault {
    #[inline(never)]
    fn api_plan(self, entry: &Value) -> AnyView {
        let current = entry["api_plan"].as_str().unwrap_or("unknown").to_owned();
        let revision = entry["updated_at"].clone();
        sk::el3(
            "vault-plan",
            sk::text("API plan (manual)"),
            sk::select_ex(
                "",
                "",
                "OpenSubtitles API plan (manual)",
                Box::new(move || current.clone()),
                Box::new(move |plan| {
                    if !self.busy.get_untracked().is_empty() {
                        return;
                    }
                    self.busy.set("plan".into());
                    let body = json!({"action":"set_api_plan","api_plan":plan,"updated_at":revision.clone()});
                    spawn_local(async move {
                        let result =
                            api_post("/api/v1/secrets/media.opensubtitles_api_key", body).await;
                        self.busy.try_set(String::new());
                        if result.is_err() {
                            self.app.toast(
                                "danger",
                                "Could not confirm the API plan. Check the current key.",
                            );
                        }
                        self.app.trigger_refresh();
                    });
                }),
                Box::new(|| {
                    vec![
                        ("unknown".into(), "Unspecified".into()),
                        ("free".into(), "Free API".into()),
                        ("paid".into(), "Paid API".into()),
                    ]
                }),
            ),
            sk::ext_link(
                "",
                "https://www.opensubtitles.com/en/consumers".into(),
                "Check plan ↗",
            ),
        )
    }

    fn reset(self) {
        self.query.set(String::new());
        self.category.set(String::new());
        self.filter.set("");
    }

    fn toggle_inspect(self, key: &str) {
        self.open_inspect.update(|set| {
            if !set.insert(key.to_owned()) {
                set.remove(key);
            }
        });
    }

    fn test(self, key: String, companion: Option<String>) {
        if !self.busy.get_untracked().is_empty() {
            return;
        }
        self.busy.set(key.clone());
        spawn_local(async move {
            let path = crate::api::fmt_wrap("/api/v1/secrets/", &url_encode(&key), "/test");
            let result = api_post(&path, json!({})).await;
            if self.busy.is_disposed() {
                return;
            }
            self.busy.set(String::new());
            match result {
                Ok(v) if v["status"].as_str().is_some() => {
                    self.announce.set(crate::api::sbuf!(
                        key,
                        " ",
                        s_field(&v, &["status_detail", "error"])
                    ));
                    self.entries
                        .update(|list| apply_test_response(list, &key, companion.as_deref(), &v));
                    self.app.trigger_refresh();
                }
                _ => {
                    self.announce
                        .set("Test incomplete. Check the connection and retry.".into());
                    self.entries
                        .update(|list| mark_incomplete(list, &key, companion.as_deref()));
                }
            }
        });
    }

    fn test_all_live(self) {
        if !self.busy.get_untracked().is_empty() {
            return;
        }
        let targets = collect_live_test_targets(&self.entries.get_untracked());
        if targets.is_empty() {
            self.app
                .toast("info", "No configured live credentials to test.");
            return;
        }
        let total = targets.len();
        self.batch_progress.set(Some((0, total)));
        self.busy.set(targets[0].0.clone());
        spawn_local(async move {
            let mut ok_count = 0usize;
            for (idx, (key, companion)) in targets.into_iter().enumerate() {
                if self.busy.is_disposed() {
                    return;
                }
                self.busy.set(key.clone());
                self.batch_progress.set(Some((idx + 1, total)));
                let path = crate::api::fmt_wrap("/api/v1/secrets/", &url_encode(&key), "/test");
                match api_post(&path, json!({})).await {
                    Ok(v) => {
                        if b_field(&v, &["ok"]) {
                            ok_count += 1;
                        }
                        let _ = self.entries.try_update(|list| {
                            apply_test_response(list, &key, companion.as_deref(), &v);
                        });
                    }
                    Err(_) => {
                        let _ = self.entries.try_update(|list| {
                            mark_incomplete(list, &key, companion.as_deref());
                        });
                    }
                }
            }
            let _ = self.batch_progress.try_set(None);
            let _ = self.busy.try_set(String::new());
            self.app.toast(
                if ok_count == total { "ok" } else { "warn" },
                crate::api::sbuf!("Live probes finished: ", ok_count, "/", total, " passed."),
            );
            self.app.trigger_refresh();
        });
    }

    #[inline(never)]
    fn inspect_drawer(self, item: &VaultItem, key: String) -> AnyView {
        let ev = item.evidence();
        let ep = ev
            .map(|e| s_field(e, &["endpoint_preview"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| s_field(&item.primary, &["endpoint_preview"]));
        let auth = ev
            .map(|e| s_field(e, &["auth_scheme"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| s_field(&item.primary, &["auth_scheme"]));
        let http_code = ev
            .and_then(|e| e.get("status_code"))
            .and_then(Value::as_u64)
            .map(|c| c.to_string())
            .unwrap_or_else(|| "—".into());
        let latency = ev
            .and_then(|e| e.get("latency_ms"))
            .and_then(Value::as_u64)
            .map(|ms| crate::api::fmt_suf(&ms, " ms"))
            .unwrap_or_else(|| "—".into());
        let summary = ev
            .map(|e| s_field(e, &["summary"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| item.status_detail());
        let tested = item.tested_at();
        let tested_txt = if tested.is_empty() {
            "Never".into()
        } else {
            let (age, date) = format_past_age(tested);
            crate::api::sbuf!(date, " (", age, ")")
        };
        let err_txt = ev.map(|e| s_field(e, &["error"])).unwrap_or("");
        let hint_txt = ev.map(|e| s_field(e, &["recovery_hint"])).unwrap_or("");
        let kv = |k: &'static str, v: String| {
            sk::el2(
                "mw-0",
                sk::div_s("vault-inspect-k", k),
                sk::div_t("vault-inspect-v sensitive-text", v),
            )
        };
        let mut cells = vec![kv("Credential key", item.key().into())];
        for (label, value) in [
            ("Endpoint", ep),
            ("Authentication", auth),
            ("HTTP status", &http_code),
            ("Response time", &latency),
            ("Last tested", &tested_txt),
        ] {
            if !matches!(value, "" | "—" | "Never") {
                cells.push(kv(label, value.to_string()));
            }
        }
        if let Some(sec_key) = item.secondary_key() {
            cells.push(kv("Second credential key", sec_key.into()));
        }
        if !err_txt.is_empty() {
            cells.push(kv("Error", err_txt.into()));
        }
        if !hint_txt.is_empty() {
            cells.push(kv("Recovery Hint", hint_txt.into()));
        }
        let mut help = Vec::new();
        push_hint_lines(
            &mut help,
            summary,
            s_field(&item.primary, &["description"]),
            s_field(&item.primary, &["setup_hint"]),
        );
        let k_open = key.clone();
        let k_toggle = key;
        view! {
            <details class="vault-inspect" prop:open=move || self.open_inspect.get().contains(&k_open)>
                <summary on:click=move |ev| {
                    ev.prevent_default();
                    self.toggle_inspect(&k_toggle);
                }>"Setup and test details"</summary>
                {help}
                <div class="vault-inspect-grid">{cells}</div>
            </details>
        }
        .into_any()
    }

    #[inline(never)]
    fn row(self, item: VaultItem, spec: VerifySpec) -> AnyView {
        let k = item.key().to_owned();
        let sec_k = item.secondary_key().map(ToOwned::to_owned);
        let busy = self.busy.get_untracked();
        let testing = item.matches_busy(&busy);
        let kind = item.check_kind().to_owned();
        let name = item.display_name().to_owned();
        let title = crate::api::sbuf!(item.service(), " ", name);

        let mut field_kids = vec![sk::strong_cls("sensitive-text", name)];
        if let Some(sec) = &item.secondary {
            let p_saved = item.primary_configured();
            let s_saved = item.secondary_configured();
            let slot_pill = |entry: &Value, saved: bool| {
                let lbl = short_slot_label(entry);
                let txt = crate::api::sbuf!(lbl, " · ", if saved { "Saved" } else { "Missing" });
                sk::span_t(
                    if saved {
                        "vault-slot-pill is-saved"
                    } else {
                        "vault-slot-pill is-missing"
                    },
                    txt,
                )
            };
            field_kids.push(sk::el2(
                "vault-pair-slots",
                slot_pill(&item.primary, p_saved),
                slot_pill(sec, s_saved),
            ));
            let s_key = s_field(sec, &["key"]);
            let compact = compact_pair_key_display(&k, s_key);
            let full = crate::api::sbuf!(k, " + ", s_key);
            field_kids.push(sk::div_t_title(
                "vault-key mono sensitive-text",
                full,
                compact,
            ));
        } else {
            field_kids.push(sk::div_t_title(
                "vault-key mono sensitive-text",
                k.clone(),
                k.clone(),
            ));
        }
        let field = sk::el("vault-field", field_kids);

        let mut status_items = vec![vault_vbadge(&spec)];
        if !spec.proof_sub.is_empty() {
            status_items.push(sk::span_t_title(
                "vault-proof",
                spec.proof_title.clone(),
                spec.proof_sub.clone(),
            ));
        }

        let message = item.status_detail().to_owned();
        let desc = s_field(&item.primary, &["description"]);
        let setup_hint = s_field(&item.primary, &["setup_hint"]);
        let mut detail_kids = Vec::new();
        let is_os_key = k == OS_KEY;
        let is_os_login = item.is_os_login();
        if spec.state_attr == "failed" && !testing {
            detail_kids.push(sk::div_t(
                "vault-detail vault-detail-fail sensitive-text",
                message.clone(),
            ));
            if let Some(hint) = item
                .evidence()
                .map(|e| s_field(e, &["recovery_hint"]))
                .filter(|s| !s.is_empty())
            {
                detail_kids.push(sk::div_t("vault-recovery-hint", hint.into()));
            }
        } else if item.both_configured() && (is_os_key || is_os_login) {
            let mut items = Vec::new();
            if spec.state_attr == "verified" && !testing {
                let lbl = if is_os_key {
                    api_access(&item.primary)
                } else {
                    match item.account_vip_val() {
                        Some(true) => "VIP member",
                        Some(false) => "Standard member",
                        None => "",
                    }
                };
                let text = if !lbl.is_empty() {
                    lbl
                } else if is_os_key {
                    "API tier unreported"
                } else {
                    "Membership unreported"
                };
                items.push(sk::span_t("vault-meta-tag", text.into()));
                if let Some(n) = item.allowed_downloads() {
                    items.push(sk::span_t(
                        "vault-meta-quota",
                        crate::api::sbuf!(n, " downloads/day"),
                    ));
                }
                if is_os_login && !message.is_empty() {
                    items.push(sk::div_t(
                        "vault-detail-note sensitive-text",
                        message.clone(),
                    ));
                }
            } else if !testing {
                items.push(sk::span_t("vault-detail-note", message.clone()));
            }
            if is_os_key && busy.is_empty() {
                items.push(self.api_plan(&item.primary));
            }

            detail_kids.push(sk::el("vault-detail vault-access", items));
        } else {
            let short = match k.as_str() {
                "web.auth_token" => "Used to sign in to Monarr and connect API clients.",
                "mcp.auth_token" => "Used by MCP clients to connect to Monarr.",
                "media.tmdb_api_key" => "Find movie and series details, artwork and release dates.",
                _ if !message.is_empty()
                    && (item.is_partial()
                        || !item.both_configured()
                        || item.evidence().is_some()) =>
                {
                    &message
                }
                _ if !desc.is_empty() => desc,
                _ => setup_hint,
            };
            if !short.is_empty() {
                detail_kids.push(sk::div_t("vault-detail sensitive-text", short.to_string()));
            }
        }
        if item.any_configured() || !desc.is_empty() || !setup_hint.is_empty() {
            detail_kids.push(self.inspect_drawer(&item, k.clone()));
        }
        let detail = sk::el("mw-0", detail_kids);

        let check_lbl = test_button_label(&item);
        let blocked = item.test_blocked();
        let edit_lbl = if item.is_partial() {
            "Complete"
        } else if item.both_configured() {
            "Replace"
        } else {
            "Add"
        };
        let sibling = s_field(&item.primary, &["sibling_api_key"]).to_owned();
        let act_key = k.clone();
        let act_sec = sec_k;
        let hint = if kind == "inbound_token" {
            "Verify this token matches the active Monarr runtime"
        } else if kind == "announce_key" {
            "Never probed over HTML; jump to tracker API key test"
        } else if item.is_partial() {
            "Save both fields before testing sign-in"
        } else if blocked {
            "Sign-in requires the API key, username and password"
        } else if !item.both_configured() {
            "Save a value first"
        } else {
            "Run verification check"
        };
        let primary_btn = if kind == "announce_key" && !sibling.is_empty() {
            sk::btn_aria(
                "btn",
                check_lbl.into(),
                crate::api::sbuf!(check_lbl, " · ", title),
                hint.to_string(),
                !busy.is_empty(),
                move || {
                    self.reset();
                    self.query.set(sibling.clone());
                    self.app.toast(
                        "info",
                        crate::api::fmt_wrap("Use ", &sibling, " for live API verification."),
                    );
                },
            )
        } else {
            let disabled = !item.both_configured() || blocked || !busy.is_empty();
            sk::btn_aria(
                "btn",
                check_lbl.into(),
                crate::api::sbuf!(check_lbl, " · ", title),
                hint.to_string(),
                disabled,
                move || self.test(act_key.clone(), act_sec.clone()),
            )
        };
        let edit_item = item.clone();
        let mut btns = Vec::new();
        if item.both_configured() && !blocked {
            btns.push(primary_btn);
        }
        btns.push(sk::btn_aria(
            "btn vault-edit",
            edit_lbl.to_string(),
            crate::api::sbuf!(edit_lbl, " ", title),
            String::new(),
            !busy.is_empty(),
            move || {
                self.editing.set(Some(edit_item.clone()));
                self.edit_open.set(true);
            },
        ));
        if item.any_configured() && !item.is_paired() && b_field(&item.primary, &["removable"]) {
            btns.push(remove_confirm_btn(
                self.app,
                &item.primary,
                k.clone(),
                title,
                !busy.is_empty(),
                None,
            ));
        }
        let status = sk::el("vault-state", status_items);
        let actions = sk::el("vault-actions", btns);
        let row_cls = match spec.state_attr {
            "verified" => "vault-row is-verified",
            "failed" => "vault-row is-failed",
            "warn" => "vault-row is-warn",
            "untested" => "vault-row is-untested",
            "local" => "vault-row is-local",
            "testing" => "vault-row is-testing",
            _ => "vault-row",
        };
        sk::el4(row_cls, field, status, detail, actions)
    }

    #[inline(never)]
    fn catalog(self) -> AnyView {
        if self.loading.get() {
            return sk::empty_state("Loading credentials…", "");
        }
        if self.failed.get() {
            return sk::el2(
                "banner warn",
                sk::text("Could not refresh the vault."),
                sk::btn("btn", "Retry", move || self.app.trigger_refresh()),
            );
        }
        let busy = self.busy.get();
        let query = self.query.get().trim().to_ascii_lowercase();
        let selected = self.category.get();
        let filter = vault_scope(self.filter.get(), &query, &selected);
        let entries = self.entries.get();
        let all_items = build_vault_items(&entries);

        let mut attention_n = 0usize;
        let mut shown = 0usize;
        let mut groups = Vec::new();
        let mut current = String::new();
        let mut current_meta = (String::new(), String::new());
        let mut rows: Vec<(VerifyBucket, AnyView)> = Vec::new();

        let flush_group = |groups: &mut Vec<AnyView>,
                           svc: String,
                           cat: String,
                           route: String,
                           rows: Vec<(VerifyBucket, AnyView)>| {
            let mut svc_ok = 0usize;
            let mut svc_attn = 0usize;
            let mut svc_untested = 0usize;
            let mut svc_local = 0usize;
            let mut row_views = Vec::with_capacity(rows.len());
            for (b, view) in rows {
                match b {
                    VerifyBucket::Verified => svc_ok += 1,
                    VerifyBucket::Attention => svc_attn += 1,
                    VerifyBucket::Untested => svc_untested += 1,
                    VerifyBucket::Local => svc_local += 1,
                    VerifyBucket::Muted => {}
                }
                row_views.push(view);
            }
            let tracked = svc_ok + svc_attn + svc_untested;
            let health_el = if row_views.len() < 2 {
                sk::empty()
            } else if svc_attn > 0 {
                sk::span_t(
                    "vault-service-health is-warn",
                    crate::api::fmt_suf(&svc_attn, " needs attention"),
                )
            } else if tracked > 0 && svc_ok == tracked {
                sk::span_t(
                    "vault-service-health is-ok",
                    crate::api::sbuf!(svc_ok, "/", tracked, " verified"),
                )
            } else if svc_untested > 0 {
                sk::span_t(
                    "vault-service-health is-untested",
                    crate::api::fmt_suf(&svc_untested, " untested"),
                )
            } else if svc_local > 0 {
                sk::span_t(
                    "vault-service-health is-local",
                    crate::api::fmt_suf(&svc_local, " local"),
                )
            } else {
                sk::empty()
            };
            let app = self.app;
            let link = if let Some((label, target)) = vault_destination(&route) {
                sk::btn_aria(
                    "btn ghost vault-service-link",
                    crate::api::fmt_suf(label, " →"),
                    crate::api::sbuf!("Open ", label, " for ", svc),
                    String::new(),
                    false,
                    move || {
                        if route.ends_with("?tab=subtitles") {
                            app.open_profiles("subtitles");
                        } else {
                            app.navigate(target.clone());
                        }
                    },
                )
            } else {
                sk::empty()
            };
            let heading = sk::el3(
                "vault-service",
                sk::el2("vault-service-head", sk::h3_t("sensitive-text", svc), link),
                sk::span_t("vault-service-cat", cat),
                health_el,
            );
            groups.push(service_group(heading, row_views));
        };

        for item in all_items {
            if !selected.is_empty() && selected != item.category() {
                continue;
            }
            let base_spec = verify_spec(&item, false);
            if !item.matches_query(&query, base_spec.label) {
                continue;
            }
            if base_spec.bucket == VerifyBucket::Attention {
                attention_n += 1;
            }
            if !matches_filter(filter, &item, base_spec.bucket) {
                continue;
            }
            shown += 1;
            let svc = item.service().to_owned();
            if current != svc {
                if !rows.is_empty() {
                    let (cat, route) = std::mem::take(&mut current_meta);
                    flush_group(
                        &mut groups,
                        std::mem::take(&mut current),
                        cat,
                        route,
                        std::mem::take(&mut rows),
                    );
                }
                current = svc;
                current_meta = (item.category().to_owned(), item.settings_route().to_owned());
            }
            let testing = item.matches_busy(&busy);
            let display_spec = if testing {
                verify_spec(&item, true)
            } else {
                base_spec
            };
            let bucket = if testing {
                verify_spec(&item, false).bucket
            } else {
                display_spec.bucket
            };
            rows.push((bucket, self.row(item, display_spec)));
        }
        if !rows.is_empty() {
            let (cat, route) = current_meta;
            flush_group(&mut groups, current, cat, route, rows);
        }

        let count = match shown {
            0 => {
                return sk::el2(
                    "vault-empty",
                    sk::text(
                        if filter == "available" && query.is_empty() && selected.is_empty() {
                            "All available credentials are set up."
                        } else {
                            "No credentials match your search and filters."
                        },
                    ),
                    sk::btn("btn", "Show all credentials", move || {
                        self.reset();
                        self.filter.set("all");
                    }),
                );
            }
            1 => "1 credential".to_string(),
            n => crate::api::fmt_suf(&n, " credentials"),
        };
        let attention = if attention_n > 0 && filter != "attention" {
            sk::btn_aria(
                "btn xs",
                crate::api::fmt_suf(
                    &attention_n,
                    if attention_n == 1 {
                        " needs attention"
                    } else {
                        " need attention"
                    },
                ),
                "Show credentials that need attention".into(),
                String::new(),
                false,
                move || self.filter.set("attention"),
            )
        } else {
            sk::empty()
        };
        sk::el3(
            "vault-results",
            sk::el2(
                "vault-filters",
                sk::el_role(
                    "field-hint",
                    "status",
                    String::new(),
                    false,
                    vec![sk::text_s(count)],
                ),
                attention,
            ),
            sk::el(
                "vault-columns",
                vec![
                    sk::span_s("", "Service"),
                    sk::span_s("", "Credential"),
                    sk::span_s("", "Verification"),
                    sk::span_s("", "Details"),
                    sk::span_s("", "Actions"),
                ],
            ),
            sk::el("vault-list", groups),
        )
    }
}

#[inline(never)]
fn vault_vbadge(spec: &VerifySpec) -> AnyView {
    sk::el2(
        spec.badge_cls,
        sk::icon(spec.icon, 13),
        sk::span_s("", spec.label),
    )
}

fn service_group(heading: AnyView, rows: Vec<AnyView>) -> AnyView {
    sk::el2("vault-group", heading, sk::el("vault-fields", rows))
}

fn sign_in_token_issue(value: &str) -> Option<&'static str> {
    let token = value.trim();
    if token == "[REDACTED]" || token.starts_with("${secret:") {
        return Some("Enter the sign-in token itself. Configuration references and hidden values won’t work.");
    }
    const DASHBOARD_PREFIX: &str = "monarr_dash_";
    if token
        .get(..DASHBOARD_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(DASHBOARD_PREFIX))
    {
        return Some(
            "Choose a different token. The monarr_dash_ prefix is reserved for dashboards.",
        );
    }
    // Match HTTP HeaderValue::to_str, including spaces and horizontal tabs.
    if !token.bytes().all(|b| matches!(b, b' '..=b'~' | b'\t')) {
        return Some("Use English letters, numbers and standard punctuation on one line.");
    }
    None
}

#[inline(never)]
fn save_item_button(
    v: Vault,
    item: VaultItem,
    val1: RwSignal<String>,
    val2: RwSignal<String>,
    saving: RwSignal<bool>,
    run_test: bool,
) -> AnyView {
    let primary_key = item.key().to_owned();
    let archive = !item.is_paired() && archive_password_slot(&primary_key);
    let sign_in = primary_key == "web.auth_token";
    let temporary = item.temporary_sign_in_change();
    let skip_test = sign_in || item.check_kind() == "announce_key";
    let os_key_present = !item.is_os_login()
        || v.entries.with_untracked(|list| {
            list.iter()
                .any(|e| s_field(e, &["key"]) == OS_KEY && b_field(e, &["configured"]))
        });
    if run_test && (skip_test || !os_key_present) {
        return sk::empty();
    }
    let sec_key = item.secondary_key().map(ToOwned::to_owned);
    let p_cfg = item.primary_configured();
    let s_cfg = item.secondary_configured();
    let is_paired = item.is_paired();
    let p_lbl = short_slot_label(&item.primary).to_owned();
    let s_lbl = item
        .secondary
        .as_ref()
        .map(|s| short_slot_label(s).to_owned())
        .unwrap_or_default();
    let label = if run_test {
        save_test_label(&item)
    } else if temporary {
        "Replace until restart"
    } else if sign_in && p_cfg {
        "Replace sign-in token"
    } else {
        "Save"
    };
    let cls = if run_test || skip_test || !os_key_present {
        "btn primary"
    } else {
        "btn"
    };
    sk::btn_dis_fn(
        cls,
        label,
        Box::new(move || {
            if saving.get() || !v.busy.get().is_empty() {
                return true;
            }
            let has1 = val1.with(|s| {
                if archive {
                    !s.is_empty()
                } else {
                    !s.trim().is_empty()
                }
            });
            let has2 = is_paired && val2.with(|s| !s.trim().is_empty());
            if (!has1 && !has2) || (sign_in && val1.with(|s| sign_in_token_issue(s).is_some())) {
                return true;
            }
            if run_test && is_paired {
                let will_have_1 = p_cfg || has1;
                let will_have_2 = s_cfg || has2;
                if !will_have_1 || !will_have_2 {
                    return true;
                }
            }
            false
        }),
        "",
        Box::new(move || {
            if saving.get_untracked() {
                return;
            }
            let raw1 = val1.get_untracked();
            let v1 = if archive {
                raw1
            } else {
                raw1.trim().to_owned()
            };
            let v2 = if is_paired {
                val2.get_untracked().trim().to_owned()
            } else {
                String::new()
            };
            if (v1.is_empty() && v2.is_empty()) || (sign_in && sign_in_token_issue(&v1).is_some()) {
                return;
            }
            let k1 = primary_key.clone();
            let k2 = sec_key.clone();
            let lbl1 = p_lbl.clone();
            let lbl2 = s_lbl.clone();
            saving.set(true);
            val1.set(String::new());
            val2.set(String::new());
            spawn_local(async move {
                let mut saved_first = false;
                if !v1.is_empty() {
                    let previous = if sign_in
                        && p_cfg
                        && v.app.current_session()
                        && v.app.auth.get_untracked().kind == "admin_token"
                    {
                        crate::api::get_token()
                    } else {
                        None
                    };
                    let res1 = api_post(
                        &crate::api::fmt_pre("/api/v1/secrets/", &url_encode(&k1)),
                        json!({"value": v1.as_str()}),
                    )
                    .await;
                    if res1.is_err() {
                        v.app.trigger_refresh();
                        if !saving.is_disposed() {
                            saving.set(false);
                        }
                        v.app.toast(
                            "danger",
                            "Save could not be confirmed. Check the vault before retrying.",
                        );
                        return;
                    }
                    if let Some(old) = previous.filter(|_| v.app.current_session()) {
                        crate::api::replace_current_token(&old, &v1);
                    }
                    saved_first = true;
                }
                if let Some(ref key2) = k2 {
                    if !v2.is_empty() {
                        let res2 = api_post(
                            &crate::api::fmt_pre("/api/v1/secrets/", &url_encode(key2)),
                            json!({"value": v2}),
                        )
                        .await;
                        if res2.is_err() {
                            v.app.trigger_refresh();
                            if !saving.is_disposed() {
                                saving.set(false);
                            }
                            let msg = if saved_first {
                                crate::api::sbuf!(
                                    "Saved ",
                                    lbl1,
                                    ", but could not save ",
                                    lbl2,
                                    ". Retry."
                                )
                            } else {
                                "Save could not be confirmed. Check the vault before retrying."
                                    .into()
                            };
                            v.app.toast("danger", msg);
                            return;
                        }
                    }
                }
                v.app.trigger_refresh();
                if saving.is_disposed() {
                    return;
                }
                saving.set(false);
                if v.editing
                    .get_untracked()
                    .as_ref()
                    .is_some_and(|e| e.key() == k1)
                {
                    v.edit_open.set(false);
                }
                if run_test {
                    v.test(k1, k2);
                } else {
                    v.app.toast(
                        "ok",
                        if temporary {
                            "Token saved. Restarting will restore the configured token."
                        } else if k2.is_some() {
                            "Credentials saved."
                        } else {
                            "Credential saved."
                        },
                    );
                }
            });
        }),
    )
}

#[inline(never)]
fn render_vault_workspace(app: AppState) -> AnyView {
    let initial_query = app.vault_search.get_untracked();
    let v = Vault {
        app,
        entries: sk::sig_vals(),
        loading: sk::sig_bool(true),
        failed: sk::sig_bool(false),
        busy: sk::sig_str(""),
        batch_progress: RwSignal::new(None),
        announce: sk::sig_str(""),
        editing: RwSignal::new(None),
        edit_open: sk::sig_bool(false),
        filter: RwSignal::new(""),
        query: RwSignal::new(initial_query),
        category: sk::sig_str(""),
        open_inspect: sk::sig_set_str(),
    };
    app.vault_search.set(String::new());
    let import_open = sk::sig_bool(false);
    let replace_existing = sk::sig_bool(false);
    Effect::new(move |_| {
        let _ = app.escape_tick.get();
        v.edit_open.set(false);
        import_open.set(false);
    });
    let edit_val = sk::sig_str("");
    let edit_val2 = sk::sig_str("");
    let saving = sk::sig_bool(false);
    let announce_url = sk::sig_str("");
    Effect::new(move |_| {
        if !v.edit_open.get() {
            edit_val.set(String::new());
            edit_val2.set(String::new());
        }
        if !import_open.get() {
            announce_url.set(String::new());
            replace_existing.set(false);
        }
    });
    let generation = sk::sig_u64(0);
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let request = generation.get_untracked() + 1;
        generation.set(request);
        spawn_local(async move {
            let result = api_get("/api/v1/secrets").await;
            if generation.try_get_untracked() != Some(request) {
                return;
            }
            v.loading.set(false);
            v.failed.set(result.is_err());
            if let Ok(data) = result {
                let mut entries: Vec<_> = arr_field(&data, &["secrets"])
                    .iter()
                    .filter(|s| !b_field(s, &["alias_only"]))
                    .cloned()
                    .collect();
                // Keep groups in place while testing. Reprioritize on the next visit.
                v.entries.with_untracked(|prev| {
                    if !prev.is_empty() {
                        crate::api::sort_slice_by_key(&mut entries, |row| {
                            prev.iter()
                                .position(|r| r["service"] == row["service"])
                                .unwrap_or(prev.len())
                        });
                    }
                });
                v.entries.set(entries);
            }
        });
    });

    let seal_modal = sk::modal_narrow(v.edit_open, "Save credential", move || {
        let Some(item) = v.editing.get_untracked() else {
            return sk::empty();
        };
        if let Some(sec) = &item.secondary {
            let k1 = item.key().to_owned();
            let k2 = s_field(sec, &["key"]).to_owned();
            let l1 = short_slot_label(&item.primary).to_owned();
            let l2 = short_slot_label(sec).to_owned();
            let c1 = item.primary_configured();
            let c2 = item.secondary_configured();
            let ph1 = if c1 {
                "Leave blank to keep saved value".into()
            } else {
                crate::api::fmt_pre("Enter ", &l1)
            };
            let ph2 = if c2 {
                "Leave blank to keep saved value".into()
            } else {
                crate::api::fmt_pre("Enter ", &l2)
            };
            let is_text1 = k1.ends_with("username");
            let input1 = vault_input(
                if is_text1 { "text" } else { "password" },
                if is_text1 { "sensitive-text" } else { "" },
                l1.clone(),
                ph1,
                if is_text1 { "off" } else { "new-password" },
                edit_val,
                true,
            );
            let input2 = vault_input(
                "password",
                "",
                l2.clone(),
                ph2,
                "new-password",
                edit_val2,
                false,
            );
            let slot_head = |entry: &Value, lbl: String, saved: bool, key: String| {
                let mut right = vec![sk::span_t_title(
                    "vault-key vault-modal-key mono",
                    key.clone(),
                    key.clone(),
                )];
                if b_field(entry, &["removable"]) {
                    let full_title = crate::api::sbuf!(item.service(), " ", lbl);
                    right.push(remove_confirm_btn(
                        app,
                        entry,
                        key,
                        full_title,
                        !v.busy.get_untracked().is_empty(),
                        Some(v.edit_open),
                    ));
                }
                sk::el2(
                    "vault-modal-field-head",
                    sk::el2(
                        "flex g-6",
                        sk::strong_t(lbl),
                        sk::span_t(
                            if saved {
                                "vault-slot-pill is-saved"
                            } else {
                                "vault-slot-pill is-missing"
                            },
                            if saved { "Saved" } else { "Missing" }.into(),
                        ),
                    ),
                    sk::el("flex g-6", right),
                )
            };
            let heading = crate::api::sbuf!(item.service(), " · ", item.display_name());
            return sk::el(
                "stack",
                vec![
                    sk::strong_t(heading),
                    sk::div_t("field-hint", s_field(&item.primary, &["setup_hint"]).to_string()),
                    sk::el2(
                        "vault-modal-slot",
                        slot_head(&item.primary, l1, c1, k1),
                        input1,
                    ),
                    sk::el2("vault-modal-slot", slot_head(sec, l2, c2, k2), input2),
                    sk::div_s(
                        "field-hint",
                        "Leave saved fields blank to keep their values. Saving changes clears the previous test result.",
                    ),
                    sk::el2(
                        "flex wrap",
                        save_item_button(v, item.clone(), edit_val, edit_val2, saving, true),
                        save_item_button(v, item, edit_val, edit_val2, saving, false),
                    ),
                ],
            );
        }
        let key = item.key().to_owned();
        let archive = archive_password_slot(&key);
        let desc = s_field(&item.primary, &["description"]);
        let setup_hint = s_field(&item.primary, &["setup_hint"]);
        let label = item.display_name();
        let heading = if item.service().is_empty() || label.starts_with(item.service()) {
            label.to_string()
        } else {
            crate::api::sbuf!(item.service(), " · ", label)
        };
        let mut kids = vec![sk::strong_t(heading)];
        match key.as_str() {
            "web.auth_token" => kids.push(sk::div_s("field-hint","Use a long random token made of English letters, numbers and standard punctuation.")),
            "media.tmdb_api_key" => kids.push(sk::div_s("field-hint","Get a v3 API key in your TMDB account under Settings → API. Monarr uses it for movie and series details and artwork.")),
            _ => {
                if !desc.is_empty() { kids.push(sk::div_t("", desc.to_owned())); }
                if !setup_hint.is_empty() && setup_hint != desc {
                    kids.push(sk::div_t("field-hint", setup_hint.to_owned()));
                }
            }
        }
        match s_field(&item.primary, &["manage_mode"]) {
            "oauth_managed" => {
                kids.push(sk::div_t(
                    "banner info",
                    "Reconnect this account from YouTube & Feeds in your library.".into(),
                ));
                kids.push(sk::btn("btn", "Open YouTube & Feeds", move || {
                    v.edit_open.set(false);
                    app.navigate(Route::Library(LibraryTab::Youtube));
                }));
            }
            "oauth_or_token" => {
                kids.push(sk::btn("btn", "Open Plex setup", move || {
                    v.edit_open.set(false);
                    app.navigate(Route::Ops(OpsTab::Plex));
                }));
            }
            "passkey_import" => {
                kids.push(sk::btn("btn", "Import passkeys", move || {
                    v.edit_open.set(false);
                    import_open.set(true);
                }));
            }
            _ => {}
        }
        if item.temporary_sign_in_change() {
            kids.push(sk::div_s("banner warn", "The new token works immediately. Restarting Monarr will bring back the token from your startup configuration. Save the new token somewhere safe before continuing."));
            kids.push(sk::div_s("field-hint", r#"To keep the new token, save it here, then change auth_token under [web] in monarr.toml to "${secret:web.auth_token}" before restarting. Update any connected apps."#));
        } else if item.key() == "web.auth_token" && item.primary_configured() {
            kids.push(sk::div_s("banner warn", "Keep the new token somewhere safe. The old token stops working immediately. You may need to sign in again and update any connected apps."));
        } else if item.key() == "web.auth_token" {
            kids.push(sk::div_s(
                "field-hint",
                "Keep a copy in a safe place. You won’t be able to view this token after saving.",
            ));
        }
        kids.push(sk::labelled_control(
            "New credential value",
            vault_input(
                "password",
                "",
                "New credential value".into(),
                "New value".into(),
                "new-password",
                edit_val,
                true,
            ),
        ));
        if item.key() == "web.auth_token" {
            kids.push(sk::dyn_v(move || {
                match edit_val.with(|s| sign_in_token_issue(s)) {
                    Some(msg) => sk::div_s("banner danger", msg),
                    None => sk::empty(),
                }
            }));
        } else {
            kids.push(sk::div_s(
                "field-hint",
                if archive {
                    "Spaces are preserved. Resume the transfer after saving."
                } else if item.primary_configured() {
                    "Saving replaces the current value and clears its test result."
                } else {
                    "Monarr encrypts this value. You can replace it later."
                },
            ));
        }
        kids.push(sk::el2(
            "flex wrap",
            save_item_button(v, item.clone(), edit_val, edit_val2, saving, true),
            save_item_button(v, item, edit_val, edit_val2, saving, false),
        ));
        sk::el("stack", kids)
    });

    let import_busy = sk::sig_bool(false);
    let importer = sk::modal_narrow(import_open, "Import tracker passkeys", move || {
        let run = move |mut body: Value| {
            let overwrite = replace_existing.get_untracked();
            body["overwrite"] = json!(overwrite);
            if overwrite {
                announce_url.set(String::new());
                import_open.set(false);
                let src = if body.get("from_transfers").and_then(Value::as_bool) == Some(true) {
                    "active transfers"
                } else {
                    "announce URL"
                };
                app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                    title: "Replace existing tracker passkeys?".into(),
                    subtitle: crate::api::fmt_pre("Source: ", src),
                    blast_summary: "Existing tracker passkeys in the AES-256-GCM Vault matching extracted trackers will be overwritten.".into(),
                    confirm_label: "Replace Passkeys".into(),
                    ack_label: Some("I understand matching Vault tracker passkeys will be overwritten.".into()),
                    endpoint: "/api/v1/secrets/extract-passkey".into(),
                    method: "POST".into(),
                    payload: body,
                    on_done_msg: "Passkey import completed".into(),
                }));
                return;
            }
            if import_busy.get_untracked() {
                return;
            }
            import_busy.set(true);
            announce_url.set(String::new());
            spawn_local(async move {
                let res = api_post("/api/v1/secrets/extract-passkey", body).await;
                let _ = import_busy.try_set(false);
                match res {
                    Ok(r) => {
                        let _ = import_open.try_set(false);
                        app.toast(
                            "info",
                            crate::api::sbuf!(
                                crate::api::i_field(&r, &["stored_count"]),
                                " added, ",
                                crate::api::i_field(&r, &["updated_count"]),
                                " replaced, ",
                                crate::api::i_field(&r, &["skipped_count"])
                                    + crate::api::i_field(&r, &["unchanged_count"]),
                                " unchanged"
                            ),
                        );
                        app.trigger_refresh();
                    }
                    Err(_) => app.toast(
                        "danger",
                        "Could not import passkeys. Check the source and retry.",
                    ),
                }
            });
        };
        sk::el("stack",vec![
            sk::div_s("field-hint", "Find private tracker keys in active transfers or paste one announce URL. Existing keys stay unchanged unless you choose to replace them."),
            sk::checkbox_row("check-row", "Replace existing passkeys", replace_existing),
            sk::btn_busy_dis(
                "btn",
                "Import from active transfers",
                "Importing...",
                Box::new(move || import_busy.get()),
                Box::new(move || import_busy.get()),
                Box::new(move || run(json!({"from_transfers":true}))),
            ),
            sk::labelled_control("Tracker announce URL",
                vault_input("password", "", "Tracker announce URL".into(), "https://tracker.example/…".into(), "off", announce_url, false)),
            sk::btn_busy_dis(
                "btn primary",
                "Import from URL",
                "Importing...",
                Box::new(move || import_busy.get()),
                Box::new(move || import_busy.get() || announce_url.with(|v| v.trim().is_empty())),
                Box::new(move || {
                    let url = announce_url.get_untracked();
                    if url.trim().is_empty() {
                        app.toast("warn", "Enter a tracker announce URL first.");
                        return;
                    }
                    run(json!({"announce_url":url}));
                }),
            ),
        ])
    });

    let head_actions = sk::el3(
        "vault-head-actions",
        sk::btn("btn primary", "Add credential", move || {
            v.reset();
            v.filter.set("available");
            if let Some(search) = crate::api::document().get_element_by_id("vault-search") {
                use wasm_bindgen::JsCast;
                if let Ok(input) = search.dyn_into::<web_sys::HtmlInputElement>() {
                    let _ = input.focus();
                }
            }
        }),
        sk::dyn_v(move || {
            let progress = v.batch_progress.get();
            let busy = !v.busy.get().is_empty();
            let count = v.entries.with(|rows| collect_live_test_targets(rows).len());
            if count < 2 && progress.is_none() {
                return sk::empty();
            }
            let label = match progress {
                Some((done, total)) => crate::api::sbuf!("Testing ", done, "/", total, "…"),
                None => crate::api::fmt_wrap("Test ", &count, " connections"),
            };
            sk::btn_aria(
                "btn",
                label,
                "Test all saved service connections".into(),
                String::new(),
                busy,
                move || v.test_all_live(),
            )
        }),
        sk::btn("btn", "Import tracker passkeys", move || {
            import_open.set(true)
        }),
    );

    let batch_bar = sk::dyn_v(move || match v.batch_progress.get() {
        Some((done, total)) => {
            let txt = crate::api::sbuf!("Testing live credentials: ", done, " of ", total, "…");
            view! {
                <div class="vault-batch-bar" role="status">
                    <span class="vault-batch-text">{txt}</span>
                    <progress class="vault-progress" value=done.to_string() max=total.max(1).to_string()></progress>
                </div>
            }
            .into_any()
        }
        None => sk::empty(),
    });

    sk::el(
        "page-wrap vault-page",
        vec![
            sk::el2(
                "vault-head",
                sk::el2(
                    "",
                    sk::h2_cls("", vec![sk::text("Secrets Vault")]),
                    sk::el2(
                        "vault-note",
                        sk::icon(sk::IconKind::Lock, 14),
                        sk::text("Monarr encrypts saved credentials. You can replace them, but you can’t view their values."),
                    ),
                ),
                head_actions,
            ),
            batch_bar,
            sk::el("vault-search", vec![
                sk::icon(sk::IconKind::Search, 18),
                sk::label_for("vault-search", "Search credentials".into()),
                sk::input_ex(sk::InputCfg {
                    id: "vault-search", cls:"", min:"", step:"",
                    ty: Box::new(|| "search"),
                    placeholder: Box::new(|| "Search by service or key".into()),
                    value: Box::new(move || v.query.get()),
                    on_input: Box::new(move |query| v.query.set(query)),
                    on_enter: None,
                }),
                sk::select_ex("", "vault-category", "Credential status",
                    Box::new(move || vault_scope(v.filter.get(), &v.query.get(), &v.category.get()).into()),
                    Box::new(move |id| {
                        if let Some(&(key, _)) = VAULT_SCOPES.iter().find(|(key, _)| *key == id) {
                            v.filter.set(key);
                        }
                    }),
                    Box::new(|| VAULT_SCOPES.iter().map(|&(val, label)| (val.to_string(), label.to_string())).collect())),
                sk::select_ex(
                    "",
                    "vault-category",
                    "Filter by category",
                    Box::new(move || v.category.get()),
                    Box::new(move |id| v.category.set(id)),
                    Box::new(move || {
                        v.entries.with(|entries| {
                            let mut names: Vec<_> = entries
                                .iter()
                                .map(|s| s_field(s, &["category"]))
                                .filter(|s| !s.is_empty())
                                .collect();
                            crate::api::sort_slice(&mut names);
                            names.dedup();
                            let mut choices = vec![(String::new(), "All categories".into())];
                            choices.extend(names.into_iter().map(|s| (s.to_owned(), s.to_owned())));
                            choices
                        })
                    }),
                ),
                sk::show_if(
                    move || {
                        !v.filter.get().is_empty()
                            || !v.category.get().is_empty()
                            || !v.query.get().is_empty()
                    },
                    move || sk::btn("btn ghost", "Clear filters", move || v.reset()),
                ),
            ]),
            sk::el_role(
                "sr-only",
                "status",
                String::new(),
                false,
                vec![sk::span_dyn("", Box::new(move || v.announce.get()))],
            ),
            sk::dyn_v(move || v.catalog()),
            seal_modal,
            importer,
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_web_token_hints_match_http_and_dashboard_rules() {
        for invalid in [
            " Monarr_Dash_demo",
            "a\nb",
            "a\u{7f}b",
            "café",
            "[REDACTED]",
            "${secret:web.auth_token}",
            "${secret:custom.inbound}",
        ] {
            assert!(sign_in_token_issue(invalid).is_some());
        }
        for valid in ["service token\t+/@=", "x_monarr_dash_", "monarr_dash"] {
            assert!(sign_in_token_issue(valid).is_none());
        }
    }

    fn os_pair(
        user_cfg: bool,
        pass_cfg: bool,
        user_status: &str,
        pass_status: &str,
        tested_at: Option<&str>,
    ) -> Vec<Value> {
        let mut u = json!({
            "key": OS_USER,
            "service": "OpenSubtitles",
            "category": "Subtitles",
            "credential": "Account username",
            "check_kind": "live",
            "configured": user_cfg,
            "status": user_status,
            "companion_key": OS_PASS,
            "pair_id": "opensubtitles.account",
            "pair_label": "Account login",
            "pair_role": "primary",
        });
        let mut p = json!({
            "key": OS_PASS,
            "service": "OpenSubtitles",
            "category": "Subtitles",
            "credential": "Account password",
            "check_kind": "live",
            "configured": pass_cfg,
            "status": pass_status,
            "companion_key": OS_USER,
            "pair_id": "opensubtitles.account",
            "pair_label": "Account login",
            "pair_role": "secondary",
        });
        if let Some(t) = tested_at {
            u["tested_at"] = json!(t);
            p["tested_at"] = json!(t);
        }
        vec![p, u]
    }

    #[test]
    fn vault_search_includes_new_services_unless_users_choose_a_scope() {
        assert_eq!(vault_scope("", "", ""), "active_attention");
        assert_eq!(vault_scope("", "tmdb", ""), "all");
        assert_eq!(vault_scope("", "", "Subtitles"), "all");
        assert_eq!(vault_scope("verified", "tmdb", ""), "verified");
        assert!(vault_destination("settings/vault").is_none());
        assert_eq!(
            vault_destination("/settings/profiles?tab=subtitles")
                .unwrap()
                .0,
            "Subtitles"
        );
        assert!(matches!(
            vault_destination("/library/youtube"),
            Some((_, Route::Library(LibraryTab::Youtube)))
        ));
    }

    #[test]
    fn build_vault_items_folds_pairs_in_role_order_and_falls_back_cleanly() {
        let entries = os_pair(
            true,
            true,
            "verified",
            "verified",
            Some("2026-12-26T12:00:00Z"),
        );
        let items = build_vault_items(&entries);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key(), OS_USER);
        assert_eq!(items[0].secondary_key(), Some(OS_PASS));
        assert_eq!(items[0].display_name(), "Account login");
        assert!(items[0].both_configured());
        assert!(!items[0].is_partial());

        let single_only = vec![entries[1].clone()];
        let fallback = build_vault_items(&single_only);
        assert_eq!(fallback.len(), 1);
        assert!(!fallback[0].is_paired());
    }

    #[test]
    fn verify_spec_distinguishes_all_states() {
        let verified = build_vault_items(&os_pair(
            true,
            true,
            "verified",
            "verified",
            Some("2026-12-26T12:00:00Z"),
        ));
        let vs = verify_spec(&verified[0], false);
        assert_eq!(vs.state_attr, "verified");
        assert_eq!(vs.label, "Verified");
        assert!(matches!(vs.bucket, VerifyBucket::Verified));

        let partial = build_vault_items(&os_pair(true, false, "untested", "attention", None));
        let ps = verify_spec(&partial[0], false);
        assert_eq!(ps.state_attr, "warn");
        assert_eq!(ps.label, "Incomplete");
        assert!(matches!(ps.bucket, VerifyBucket::Attention));

        let failed = build_vault_items(&os_pair(
            true,
            true,
            "attention",
            "attention",
            Some("2026-12-26T12:00:00Z"),
        ));
        let fs = verify_spec(&failed[0], false);
        assert_eq!(fs.state_attr, "failed");
        assert_eq!(fs.label, "Check failed");
        assert!(matches!(fs.bucket, VerifyBucket::Attention));

        let required = build_vault_items(&[json!({
            "key": "btn.api_key",
            "service": "BTN",
            "check_kind": "live",
            "configured": false,
            "status": "attention",
        })]);
        let rs = verify_spec(&required[0], false);
        assert_eq!(rs.state_attr, "warn");
        assert_eq!(rs.label, "Required");

        let untested = build_vault_items(&os_pair(true, true, "untested", "untested", None));
        let us = verify_spec(&untested[0], false);
        assert_eq!(us.state_attr, "untested");
        assert_eq!(us.label, "Untested");
        assert!(matches!(us.bucket, VerifyBucket::Untested));

        let local_ok = build_vault_items(&[json!({
            "key": "btn.passkey",
            "service": "BTN",
            "check_kind": "announce_key",
            "configured": true,
            "status": "local",
            "tested_at": "2026-12-26T12:00:00Z",
        })]);
        let ls = verify_spec(&local_ok[0], false);
        assert_eq!(ls.state_attr, "local");
        assert_eq!(ls.label, "Format OK");
        assert!(matches!(ls.bucket, VerifyBucket::Local));

        let muted = build_vault_items(&[json!({
            "key": "policy.github_token",
            "service": "GitHub",
            "check_kind": "live",
            "configured": false,
            "status": "optional",
        })]);
        let ms = verify_spec(&muted[0], false);
        assert_eq!(ms.state_attr, "muted");
        assert_eq!(ms.label, "Optional");
        assert!(matches!(ms.bucket, VerifyBucket::Muted));
    }

    #[test]
    fn collect_live_test_targets_deduplicates_pairs() {
        let mut entries = os_pair(true, true, "untested", "untested", None);
        entries.push(json!({
            "key": OS_KEY,
            "service": "OpenSubtitles",
            "check_kind": "live",
            "configured": true,
            "status": "verified",
        }));
        entries.push(json!({
            "key": "btn.passkey",
            "service": "BTN",
            "check_kind": "announce_key",
            "configured": true,
            "status": "local",
        }));
        let targets = collect_live_test_targets(&entries);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0], (OS_USER.to_string(), Some(OS_PASS.to_string())));
        assert_eq!(targets[1], (OS_KEY.to_string(), None));
    }

    #[test]
    fn clamp_past_age_prevents_future_tense_skew() {
        let (age, tip) = clamp_past_age("in <1m".into(), "Dec 26, 08:35 AM".into(), "full".into());
        assert_eq!(age, "just now");
        assert_eq!(tip, "full");
        let (age2, _) = clamp_past_age("in 12m".into(), "Dec 26, 08:47 AM".into(), "full".into());
        assert_eq!(age2, "Dec 26, 08:47 AM");
        let (age3, _) = clamp_past_age("5d ago".into(), "Dec 21, 08:35 AM".into(), "full".into());
        assert_eq!(age3, "5d ago");
    }
}
