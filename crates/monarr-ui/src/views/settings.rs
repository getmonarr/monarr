use crate::api::{api_get, api_post, arr_field, b_field, s_field, url_encode};
use crate::components::dom as sk;
use crate::json_lite::{json, Value};
use crate::state::{AppState, LibraryTab, LiveTvSubTab, OpsTab, Route, SettingsTab};
use leptos::prelude::*;
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;

const SETTINGS_SECTIONS: [(SettingsTab, &str); 7] = [
    (SettingsTab::Indexers, "Indexers"),
    (SettingsTab::Profiles, "Media preferences"),
    (SettingsTab::Vault, "Secrets Vault"),
    (SettingsTab::Setup, "Setup & modules"),
    (SettingsTab::Notifications, "Notifications"),
    (SettingsTab::Transition, "Migration"),
    (SettingsTab::System, "System & MCP"),
];

#[inline(never)]
pub fn settings_view(tab: Signal<SettingsTab>) -> AnyView {
    let app = expect_context::<AppState>();
    sk::el3(
        "",
        super::ops::manage_nav(app),
        sk::el1(
            "subnav-bar sections",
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

const OS_KEY: &str = "media.opensubtitles_api_key";
const OS_USER: &str = "media.opensubtitles_username";
const OS_PASS: &str = "media.opensubtitles_password";

fn entry_check_kind(entry: &Value) -> &str {
    let ck = s_field(entry, &["check_kind"]);
    if !ck.is_empty() {
        return ck;
    }
    match s_field(entry, &["test_kind"]) {
        "service" => "live",
        "runtime" => "inbound_token",
        _ => "local",
    }
}

fn test_labels(entry: &Value) -> (&'static str, &'static str) {
    match entry_check_kind(entry) {
        "inbound_token" => ("Auth Usage", "Save & inspect usage"),
        "announce_key" => ("Test via API", "Save"),
        "live" if matches!(s_field(entry, &["key"]), OS_USER | OS_PASS) => {
            ("Test Live", "Save & test login")
        }
        "live" => ("Test Live", "Save & test live"),
        _ => ("Verify Format", "Save & verify format"),
    }
}

fn status_badge_spec(entry: &Value) -> (&'static str, &'static str) {
    let kind = entry_check_kind(entry);
    let status = s_field(entry, &["status"]);
    let set = b_field(entry, &["configured"]);
    match kind {
        "inbound_token" if status == "attention" => ("warn", "Needs Attention"),
        "inbound_token" => ("info", "Inbound Key"),
        "announce_key" if status == "attention" => ("warn", "Needs Attention"),
        "announce_key" => ("violet", "Announce Passkey"),
        _ => match status {
            "verified" => ("ok", "Live Verified"),
            "attention" => ("warn", "Needs Attention"),
            "not_needed" => ("", "Not needed"),
            "optional" => ("", "Optional"),
            "untested" => ("info", "Untested"),
            _ if set => ("info", "Untested"),
            _ => ("", "Optional"),
        },
    }
}

fn navigate_settings_route(app: AppState, raw: &str) {
    let trimmed = raw.trim().trim_start_matches('/');
    let (path, has_query) = match trimmed.split_once('?') {
        Some((p, _)) => (p, true),
        None => (trimmed, false),
    };
    let target = match path {
        "settings/indexers" => Route::Settings(SettingsTab::Indexers),
        "settings/profiles" => Route::Settings(SettingsTab::Profiles),
        "settings/setup" => Route::Settings(SettingsTab::Setup),
        "settings/notifications" => Route::Settings(SettingsTab::Notifications),
        "settings/transition" => Route::Settings(SettingsTab::Transition),
        "settings/system" => Route::Settings(SettingsTab::System),
        "ops/automation" => Route::Ops(OpsTab::Automation),
        "ops/plex" => Route::Ops(OpsTab::Plex),
        "ops/livetv" => Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)),
        "library/youtube" => Route::Library(LibraryTab::Youtube),
        _ => Route::Settings(SettingsTab::Vault),
    };
    app.navigate(target);
    if has_query {
        let full = crate::api::fmt_pre("/", trimmed);
        if let Ok(hist) = crate::api::window().history() {
            let _ = hist.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&full));
        }
    }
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

const TABS: &[(&str, &str)] = &[
    ("active_attention", "Active & Needs Attention"),
    ("active", "Active"),
    ("attention", "Needs Attention"),
    ("inbound", "Inbound Access Keys"),
    ("all", "All Slots"),
];

fn matches_tab(tab: &str, entry: &Value) -> bool {
    let set = b_field(entry, &["configured"]);
    let status = s_field(entry, &["status"]);
    match tab {
        "active_attention" => set || status == "attention",
        "active" => set,
        "attention" => status == "attention",
        "inbound" => entry_check_kind(entry) == "inbound_token",
        _ => true,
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
    editing: RwSignal<Value>,
    edit_open: RwSignal<bool>,
    filter: RwSignal<&'static str>,
    query: RwSignal<String>,
    category: RwSignal<String>,
    open_inspect: RwSignal<BTreeSet<String>>,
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
        self.filter.set("all");
    }

    fn toggle_inspect(self, key: &str) {
        self.open_inspect.update(|set| {
            if !set.insert(key.to_owned()) {
                set.remove(key);
            }
        });
    }

    fn test(self, key: String) {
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
                    self.entries.update(|list| {
                        if let Some(s) = list.iter_mut().find(|s| s_field(s, &["key"]) == key) {
                            s["status"] = v["status"].clone();
                            s["status_detail"] = v["status_detail"].clone();
                            s["tested_at"] = v["tested_at"].clone();
                            if v["evidence"].is_object() {
                                s["evidence"] = v["evidence"].clone();
                            }
                        }
                    });
                    self.app.trigger_refresh();
                }
                _ => {
                    self.announce
                        .set("Test incomplete. Check the connection and retry.".into());
                    self.entries.update(|list| {
                        if let Some(s) = list.iter_mut().find(|s| s_field(s, &["key"]) == key) {
                            s["status"] = json!("attention");
                            s["status_detail"] =
                                json!("Test incomplete. Check the connection and retry.");
                            s["tested_at"] = Value::Null;
                        }
                    });
                }
            }
        });
    }

    fn test_all_live(self) {
        if !self.busy.get_untracked().is_empty() {
            return;
        }
        let targets: Vec<String> = self
            .entries
            .get_untracked()
            .into_iter()
            .filter(|e| {
                b_field(e, &["configured"])
                    && entry_check_kind(e) == "live"
                    && !b_field(e, &["test_blocked"])
            })
            .map(|e| s_field(&e, &["key"]).to_owned())
            .filter(|k| !k.is_empty())
            .collect();
        if targets.is_empty() {
            self.app
                .toast("info", "No configured live credentials to test.");
            return;
        }
        let total = targets.len();
        self.batch_progress.set(Some((0, total)));
        self.busy.set("__batch__".into());
        spawn_local(async move {
            let mut ok_count = 0usize;
            for (idx, key) in targets.into_iter().enumerate() {
                if self.busy.is_disposed() {
                    return;
                }
                self.batch_progress.set(Some((idx + 1, total)));
                let path = crate::api::fmt_wrap("/api/v1/secrets/", &url_encode(&key), "/test");
                match api_post(&path, json!({})).await {
                    Ok(v) => {
                        if b_field(&v, &["ok"]) {
                            ok_count += 1;
                        }
                        let _ = self.entries.try_update(|list| {
                            if let Some(s) = list.iter_mut().find(|s| s_field(s, &["key"]) == key) {
                                if v["status"].is_string() {
                                    s["status"] = v["status"].clone();
                                }
                                if v["status_detail"].is_string() {
                                    s["status_detail"] = v["status_detail"].clone();
                                }
                                if v["tested_at"].is_string() {
                                    s["tested_at"] = v["tested_at"].clone();
                                }
                                if v["evidence"].is_object() {
                                    s["evidence"] = v["evidence"].clone();
                                }
                            }
                        });
                    }
                    Err(_) => {
                        let _ = self.entries.try_update(|list| {
                            if let Some(s) = list.iter_mut().find(|s| s_field(s, &["key"]) == key) {
                                s["status"] = json!("attention");
                                s["status_detail"] =
                                    json!("Test incomplete. Check the connection and retry.");
                                s["tested_at"] = Value::Null;
                            }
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
    fn inspect_drawer(self, entry: &Value, key: String) -> AnyView {
        let ev = entry.get("evidence");
        let ep = ev
            .map(|e| s_field(e, &["endpoint_preview"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| s_field(entry, &["endpoint_preview"]));
        let auth = ev
            .map(|e| s_field(e, &["auth_scheme"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| s_field(entry, &["auth_scheme"]));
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
            .unwrap_or_else(|| s_field(entry, &["status_detail"]));
        let tested = s_field(entry, &["tested_at"]);
        let tested_txt = if tested.is_empty() {
            "Never".into()
        } else {
            let (age, _, date) = crate::api::format_local_time_parts(tested);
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
        let mut cells = vec![
            kv(
                "Endpoint",
                if ep.is_empty() {
                    "—".into()
                } else {
                    ep.into()
                },
            ),
            kv(
                "Auth Scheme",
                if auth.is_empty() {
                    "—".into()
                } else {
                    auth.into()
                },
            ),
            kv("HTTP Status", http_code),
            kv("Latency", latency),
            kv(
                "Summary / Quota",
                if summary.is_empty() {
                    "—".into()
                } else {
                    summary.into()
                },
            ),
            kv("Last Tested", tested_txt),
        ];
        if !err_txt.is_empty() {
            cells.push(kv("Error", err_txt.into()));
        }
        if !hint_txt.is_empty() {
            cells.push(kv("Recovery Hint", hint_txt.into()));
        }
        let k_open = key.clone();
        let k_toggle = key;
        view! {
            <details class="vault-inspect" prop:open=move || self.open_inspect.get().contains(&k_open)>
                <summary on:click=move |ev| {
                    ev.prevent_default();
                    self.toggle_inspect(&k_toggle);
                }>"Inspect API"</summary>
                <div class="vault-inspect-grid">{cells}</div>
            </details>
        }
        .into_any()
    }

    #[inline(never)]
    fn row(self, entry: Value) -> AnyView {
        let k = s_field(&entry, &["key"]).to_owned();
        let set = b_field(&entry, &["configured"]);
        let busy = self.busy.get_untracked();
        let testing = busy == k;
        let kind = entry_check_kind(&entry).to_owned();
        let (tone, badge_label) = status_badge_spec(&entry);
        let name = s_field(&entry, &["credential", "label", "key"]);
        let title = crate::api::sbuf!(s_field(&entry, &["service"]), " ", name);
        let field = sk::el2(
            "vault-field",
            sk::strong_cls("sensitive-text", name.to_string()),
            sk::div_t_title("vault-key mono sensitive-text", k.clone(), k.clone()),
        );
        let mut status_items = vec![if testing {
            sk::badge_s("info", "Testing…")
        } else {
            sk::status_badge(tone, badge_label.to_string())
        }];
        let tested = s_field(&entry, &["tested_at"]);
        if !tested.is_empty() && !testing {
            let (age, _, date) = crate::api::format_local_time_parts(tested);
            status_items.push(sk::span_t_title("vault-date", date, age));
        }
        let status_val = s_field(&entry, &["status"]);
        let message = s_field(&entry, &["status_detail"]).to_owned();
        let desc = s_field(&entry, &["description"]);
        let setup_hint = s_field(&entry, &["setup_hint"]);
        let mut detail_kids = Vec::new();
        if set && (k == OS_KEY || k == OS_USER) {
            let mut items = Vec::new();
            let mut shown_msg = "";
            if status_val == "verified" && !testing {
                let lbl = if k == OS_KEY {
                    api_access(&entry)
                } else {
                    membership(&entry)
                };
                let text = if !lbl.is_empty() {
                    lbl
                } else if k == OS_KEY {
                    "API tier unreported"
                } else {
                    "Membership unreported"
                };
                items.push(sk::span_t(
                    if lbl.is_empty() {
                        "badge"
                    } else {
                        "badge info"
                    },
                    text.into(),
                ));
                if let Some(n) = entry["allowed_downloads"].as_u64() {
                    items.push(sk::span_t("", crate::api::sbuf!(n, " downloads/day")));
                }
            } else if !testing {
                shown_msg = message.as_str();
                items.push(sk::span_t("", message.clone()));
            }
            if k == OS_KEY && busy.is_empty() {
                items.push(self.api_plan(&entry));
            }
            push_hint_lines(&mut items, shown_msg, desc, setup_hint);
            detail_kids.push(sk::el("vault-detail vault-access", items));
        } else {
            let mut items = vec![sk::div_t("sensitive-text", message.clone())];
            push_hint_lines(&mut items, &message, desc, setup_hint);
            detail_kids.push(sk::el("vault-detail", items));
        }
        detail_kids.push(self.inspect_drawer(&entry, k.clone()));
        let detail = sk::el("mw-0", detail_kids);

        let (check_lbl, _) = test_labels(&entry);
        let blocked = b_field(&entry, &["test_blocked"]);
        let edit = if set { "Replace" } else { "Add" };
        let sibling = s_field(&entry, &["sibling_api_key"]).to_owned();
        let act_key = k.clone();
        let hint = if kind == "inbound_token" {
            "Inspect endpoint and auth header usage"
        } else if kind == "announce_key" {
            "Never probed over HTML; jump to tracker API key test"
        } else if blocked {
            "Sign-in requires the API key, username and password"
        } else if !set {
            "Save a value first"
        } else {
            "Run a live verification probe"
        };
        let removable = b_field(&entry, &["removable"]);
        let retired = s_field(&entry, &["manage_mode"]) == "retired";
        let primary_btn = if kind == "inbound_token" {
            sk::btn_aria(
                "btn",
                check_lbl.into(),
                crate::api::sbuf!(check_lbl, " · ", title),
                hint.to_string(),
                false,
                move || self.toggle_inspect(&act_key),
            )
        } else if kind == "announce_key" {
            sk::btn_aria(
                "btn",
                check_lbl.into(),
                crate::api::sbuf!(check_lbl, " · ", title),
                hint.to_string(),
                !busy.is_empty() && sibling.is_empty(),
                move || {
                    if !sibling.is_empty() {
                        self.filter.set("all");
                        self.query.set(sibling.clone());
                        self.app.toast(
                            "info",
                            crate::api::fmt_wrap("Use ", &sibling, " for live API verification."),
                        );
                    } else {
                        self.test(act_key.clone());
                    }
                },
            )
        } else {
            sk::btn_aria(
                "btn",
                check_lbl.into(),
                crate::api::sbuf!(check_lbl, " · ", title),
                hint.to_string(),
                !set || blocked || !busy.is_empty(),
                move || self.test(act_key.clone()),
            )
        };
        let mut btns = vec![
            primary_btn,
            sk::btn_aria(
                "btn vault-edit",
                edit.to_string(),
                crate::api::sbuf!(edit, " ", title),
                String::new(),
                !busy.is_empty(),
                move || {
                    self.editing.set(entry.clone());
                    self.edit_open.set(true);
                },
            ),
        ];
        let app = self.app;
        if removable {
            let key = k.clone();
            let archive = archive_password_slot(&k);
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
            btns.push(sk::btn_aria(
                "btn xs danger",
                btn_lbl.into(),
                aria,
                String::new(),
                !busy.is_empty(),
                move || {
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
            ));
        }
        let status = sk::el("vault-state", status_items);
        let actions = sk::el("vault-actions", btns);
        view! { <div class="vault-row" data-key=k>{field}{status}{detail}{actions}</div> }
            .into_any()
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
        let _busy = self.busy.get();
        let filter = self.filter.get();
        let query = self.query.get().to_ascii_lowercase();
        let selected = self.category.get();
        let entries = self.entries.get();
        let mut groups = Vec::new();
        let mut counts = [0usize; TABS.len()];
        let mut current = String::new();
        let mut rows = Vec::new();
        let mut heading = sk::empty();
        let make_heading = |app: AppState, svc: String, cat: String, route: String| {
            let link = if !route.is_empty() && route != "settings/vault" {
                sk::btn_aria(
                    "btn ghost vault-service-link",
                    "Open Settings →".into(),
                    crate::api::fmt_pre("Open settings for ", &svc),
                    String::new(),
                    false,
                    move || navigate_settings_route(app, &route),
                )
            } else {
                sk::empty()
            };
            sk::el2(
                "vault-service",
                sk::el2("vault-service-head", sk::h3_t("sensitive-text", svc), link),
                sk::span_t("", cat),
            )
        };
        for entry in entries {
            let key = s_field(&entry, &["key"]);
            let service = s_field(&entry, &["service", "label", "key"]);
            let category = s_field(&entry, &["category"]);
            let route = s_field(&entry, &["settings_route"]);
            if !selected.is_empty() && selected != category {
                continue;
            }
            let label = s_field(&entry, &["label"]);
            let field = s_field(&entry, &["credential"]);
            let haystack = crate::api::sbuf!(
                service,
                " ",
                category,
                " ",
                label,
                " ",
                field,
                " ",
                key,
                " ",
                s_field(&entry, &["description"]),
                " ",
                s_field(&entry, &["setup_hint"]),
                " ",
                membership(&entry),
                " ",
                api_access(&entry),
                " ",
                s_field(&entry, &["api_plan"])
            )
            .to_ascii_lowercase();
            if !query
                .split_ascii_whitespace()
                .all(|part| haystack.contains(part))
            {
                continue;
            }
            for (idx, &(tab_id, _)) in TABS.iter().enumerate() {
                if matches_tab(tab_id, &entry) {
                    counts[idx] += 1;
                }
            }
            if !matches_tab(filter, &entry) {
                continue;
            }
            if current != service {
                if !rows.is_empty() {
                    groups.push(service_group(heading, std::mem::take(&mut rows)));
                }
                current = service.to_owned();
                heading = make_heading(
                    self.app,
                    current.clone(),
                    category.to_owned(),
                    route.to_owned(),
                );
            }
            rows.push(self.row(entry));
        }
        if !rows.is_empty() {
            groups.push(service_group(heading, rows));
        }
        let chips = TABS
            .iter()
            .zip(counts)
            .map(|(&(id, label), n)| {
                let selected = filter == id;
                let class = if selected { "chip active" } else { "chip" };
                view! {
                    <button type="button" class=class aria-pressed=selected.to_string()
                        on:click=move |_| self.filter.set(id)>
                        {label}" "<span class="num">{n}</span>
                    </button>
                }
                .into_any()
            })
            .collect();
        if groups.is_empty() {
            groups.push(sk::el2(
                "vault-empty",
                sk::text("No matching credentials"),
                sk::btn("btn", "Show All Slots", move || self.reset()),
            ));
        }
        sk::el3(
            "vault-results",
            sk::el("vault-filters", chips),
            sk::el(
                "vault-columns",
                vec![
                    sk::span_s("", "Service"),
                    sk::span_s("", "Credential"),
                    sk::span_s("", "Status"),
                    sk::span_s("", "Details"),
                    sk::span_s("", "Actions"),
                ],
            ),
            sk::el("vault-list", groups),
        )
    }
}

fn service_group(heading: AnyView, rows: Vec<AnyView>) -> AnyView {
    sk::el2("vault-group", heading, sk::el("vault-fields", rows))
}

#[inline(never)]
fn save_button(
    v: Vault,
    key: String,
    value: RwSignal<String>,
    saving: RwSignal<bool>,
    test: bool,
) -> AnyView {
    let archive = archive_password_slot(&key);
    let (blocked, skip_test, save_test) = v.editing.with_untracked(|entry| {
        (
            b_field(entry, &["test_blocked"]),
            entry_check_kind(entry) == "announce_key",
            test_labels(entry).1,
        )
    });
    if test && (blocked || skip_test) {
        return sk::empty();
    }
    sk::btn_dis_fn(
        if test || blocked || skip_test {
            "btn primary"
        } else {
            "btn"
        },
        if test { save_test } else { "Save" },
        Box::new(move || {
            saving.get()
                || !v.busy.get().is_empty()
                || value.with(|s| {
                    if archive {
                        s.is_empty()
                    } else {
                        s.trim().is_empty()
                    }
                })
        }),
        "",
        Box::new(move || {
            let raw = value.get_untracked();
            let val = if archive { raw } else { raw.trim().to_owned() };
            if val.is_empty() || saving.get_untracked() {
                return;
            }
            let k = key.clone();
            saving.set(true);
            value.set(String::new());
            spawn_local(async move {
                let res = api_post(
                    &crate::api::fmt_pre("/api/v1/secrets/", &url_encode(&k)),
                    json!({"value":val}),
                )
                .await;
                v.app.trigger_refresh();
                if saving.is_disposed() {
                    return;
                }
                saving.set(false);
                if res.is_ok() {
                    if s_field(&v.editing.get_untracked(), &["key"]) == k {
                        v.edit_open.set(false);
                    }
                    if test {
                        v.test(k);
                    } else {
                        v.app.toast("ok", "Credential saved.");
                    }
                } else {
                    v.app.toast(
                        "danger",
                        "Save could not be confirmed. Check the vault before retrying.",
                    );
                }
            });
        }),
    )
}

#[inline(never)]
fn render_vault_workspace(app: AppState) -> AnyView {
    let initial_query = app.vault_search.get_untracked();
    let initial_filter = if initial_query.is_empty() {
        "active_attention"
    } else {
        "all"
    };
    let v = Vault {
        app,
        entries: sk::sig_vals(),
        loading: sk::sig_bool(true),
        failed: sk::sig_bool(false),
        busy: sk::sig_str(""),
        batch_progress: RwSignal::new(None),
        announce: sk::sig_str(""),
        editing: sk::sig_null(),
        edit_open: sk::sig_bool(false),
        filter: RwSignal::new(initial_filter),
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
    let saving = sk::sig_bool(false);
    let announce_url = sk::sig_str("");
    Effect::new(move |_| {
        if !v.edit_open.get() {
            edit_val.set(String::new());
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
        let entry = v.editing.get_untracked();
        let key = s_field(&entry, &["key"]).to_string();
        let archive = archive_password_slot(&key);
        let desc = s_field(&entry, &["description"]);
        let setup_hint = s_field(&entry, &["setup_hint"]);
        let label = s_field(&entry, &["label"]);
        let heading = if label.is_empty() || label == key {
            s_field(&entry, &["credential", "label", "key"])
        } else {
            label
        };
        let mut kids = vec![
            sk::strong_t(heading.to_string()),
            sk::div_t_title("vault-key vault-modal-key mono", key.clone(), key.clone()),
        ];
        if !desc.is_empty() {
            kids.push(sk::div_t("", desc.to_owned()));
        }
        if !setup_hint.is_empty() && setup_hint != desc {
            kids.push(sk::div_t("field-hint", setup_hint.to_owned()));
        }
        match s_field(&entry, &["manage_mode"]) {
            "oauth_managed" => {
                kids.push(sk::div_t(
                    "banner info",
                    "OAuth tokens are managed by YouTube sign-in. Reconnect or manage this account in Library → YouTube.".into(),
                ));
                kids.push(sk::btn("btn", "Open Library → YouTube", move || {
                    v.edit_open.set(false);
                    app.navigate(Route::Library(LibraryTab::Youtube));
                }));
            }
            "oauth_or_token" => {
                kids.push(sk::btn("btn", "Open Ops → Plex", move || {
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
        kids.push(
            view! {
                <input type="password" aria-label="New credential value" placeholder="New value"
                    autocomplete="new-password" autocapitalize="off" spellcheck="false" autofocus
                    prop:value=move || edit_val.get() on:input=move |ev| edit_val.set(event_target_value(&ev)) />
            }
            .into_any(),
        );
        kids.push(sk::div_t(
            "field-hint",
            if archive {
                "Spaces are preserved. Resume the transfer after saving."
            } else if b_field(&entry, &["configured"]) {
                "Saving replaces the current value and clears its test result."
            } else {
                "Monarr encrypts this value. You can replace it later."
            }
            .to_string(),
        ));
        kids.push(sk::el2(
            "flex wrap",
            save_button(v, key.clone(), edit_val, saving, true),
            save_button(v, key, edit_val, saving, false),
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
        sk::el4(
            "stack",
            sk::checkbox_row("check-row", "Replace existing passkeys", replace_existing),
            sk::btn_busy_dis(
                "btn",
                "Import from active transfers",
                "Importing...",
                Box::new(move || import_busy.get()),
                Box::new(move || import_busy.get()),
                Box::new(move || run(json!({"from_transfers":true}))),
            ),
            sk::input_aria(
                "password",
                "",
                "Or paste a tracker announce URL",
                "Tracker announce URL",
                announce_url,
                None,
            ),
            sk::btn_busy_dis(
                "btn primary",
                "Import from URL",
                "Importing...",
                Box::new(move || import_busy.get()),
                Box::new(move || import_busy.get()),
                Box::new(move || {
                    let url = announce_url.get_untracked();
                    if url.trim().is_empty() {
                        app.toast("warn", "Enter a tracker announce URL first.");
                        return;
                    }
                    run(json!({"announce_url":url}));
                }),
            ),
        )
    });
    let head_actions = sk::el2(
        "vault-head-actions",
        sk::dyn_v(move || {
            let progress = v.batch_progress.get();
            let busy = !v.busy.get().is_empty();
            let label = match progress {
                Some((done, total)) => crate::api::sbuf!("Testing ", done, "/", total, "…"),
                None => "Test All Live".to_string(),
            };
            sk::btn_aria(
                "btn primary",
                label,
                "Test all configured live credentials".into(),
                String::new(),
                busy,
                move || v.test_all_live(),
            )
        }),
        sk::btn("btn", "Import passkeys", move || import_open.set(true)),
    );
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
                        sk::text("Write-only · AES-256-GCM encryption"),
                    ),
                ),
                head_actions,
            ),
            sk::el4(
                "vault-search",
                sk::icon(sk::IconKind::Search, 18),
                sk::input_aria(
                    "search",
                    "",
                    "Search by service, credential or key",
                    "Search credentials",
                    v.query,
                    None,
                ),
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
                        v.filter.get() != "active_attention"
                            || !v.category.get().is_empty()
                            || !v.query.get().is_empty()
                    },
                    move || sk::btn("btn ghost", "Clear filters", move || v.reset()),
                ),
            ),
            view! { <span role="status" class="sr-only">{move || v.announce.get()}</span> }
                .into_any(),
            sk::dyn_v(move || v.catalog()),
            seal_modal,
            importer,
        ],
    )
}
