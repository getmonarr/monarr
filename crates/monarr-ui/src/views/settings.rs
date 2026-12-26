use crate::api::{api_get, api_post, arr_field, b_field, s_field, url_encode};
use crate::components::dom as sk;
use crate::json_lite::{json, Value};
use crate::state::{AppState, LibraryTab, OpsTab, Route, SettingsTab};
use leptos::prelude::*;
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
    crate::components::dom::el3(
        "",
        super::ops::manage_nav(app),
        crate::components::dom::el1(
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
            SettingsTab::Notifications if app.auth.get().is_admin => crate::components::dom::el1(
                "page-wrap",
                crate::views::requests::render_notifications_workspace(app),
            ),
            SettingsTab::Notifications => {
                crate::components::dom::div_s("banner warn", "Administrator access required.")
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

fn test_labels(entry: &Value) -> (&'static str, &'static str) {
    if !b_field(entry, &["verifies_live"]) {
        ("Check locally", "Save and check locally")
    } else if matches!(s_field(entry, &["key"]), OS_USER | OS_PASS) {
        ("Test login", "Save and test login")
    } else {
        ("Test", "Save and test")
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

const FILTERS: &[(&str, &str, &str)] = &[
    ("", "All", ""),
    ("attention", "Needs attention", "warn"),
    ("untested", "Untested", "info"),
    ("verified", "Verified", "ok"),
    ("local", "Verified locally", "violet"),
    ("optional", "Optional", ""),
    ("not_needed", "Not needed", ""),
];

#[derive(Clone, Copy)]
struct Vault {
    app: AppState,
    entries: RwSignal<Vec<Value>>,
    loading: RwSignal<bool>,
    failed: RwSignal<bool>,
    busy: RwSignal<String>,
    announce: RwSignal<String>,
    editing: RwSignal<Value>,
    edit_open: RwSignal<bool>,
    filter: RwSignal<&'static str>,
    query: RwSignal<String>,
    category: RwSignal<String>,
}

impl Vault {
    #[inline(never)]
    fn api_plan(self, entry: &Value) -> AnyView {
        let current = entry["api_plan"].as_str().unwrap_or("unknown").to_owned();
        let revision = entry["updated_at"].clone();
        crate::components::dom::el3(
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
                    if !self.filter.get_untracked().is_empty()
                        && self.filter.get_untracked() != s_field(&v, &["status"])
                    {
                        self.filter.set("");
                        self.query.set(key.clone());
                    }
                    self.announce.set(crate::api::sbuf!(
                        key,
                        " ",
                        s_field(&v, &["status_detail", "error"])
                    ));
                    self.app.trigger_refresh();
                }
                _ => {
                    if !self.filter.get_untracked().is_empty() {
                        self.filter.set("");
                        self.query.set(key.clone());
                    }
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

    #[inline(never)]
    fn row(self, entry: Value) -> AnyView {
        let k = s_field(&entry, &["key"]).to_owned();
        let set = b_field(&entry, &["configured"]);
        let busy = self.busy.get_untracked();
        let testing = busy == k;
        let status = s_field(&entry, &["status"]);
        let (_, label, tone) = FILTERS
            .iter()
            .find(|f| f.0 == status && !status.is_empty())
            .unwrap_or(&FILTERS[if set { 2 } else { 5 }]);
        let name = s_field(&entry, &["credential", "label", "key"]);
        let title = crate::api::sbuf!(s_field(&entry, &["service"]), " ", name);
        let field = crate::components::dom::el2(
            "vault-field",
            sk::strong_cls("sensitive-text", name.to_string()),
            sk::div_t_title("vault-key mono sensitive-text", k.clone(), k.clone()),
        );
        let mut status_items = vec![if testing {
            crate::components::dom::badge_s("info", "Checking…")
        } else {
            sk::status_badge(tone, label.to_string())
        }];
        let tested = s_field(&entry, &["tested_at"]);
        if !tested.is_empty() && !testing {
            let (age, _, date) = crate::api::format_local_time_parts(tested);
            status_items.push(sk::span_t_title("vault-date", date, age));
        }
        let message = s_field(&entry, &["status_detail"]).to_owned();
        let desc = s_field(&entry, &["description"]);
        let setup_hint = s_field(&entry, &["setup_hint"]);
        let detail = if set && (k == OS_KEY || k == OS_USER) {
            let mut items = Vec::new();
            let mut shown_msg = "";
            if status == "verified" && !testing {
                let label = if k == OS_KEY {
                    api_access(&entry)
                } else {
                    membership(&entry)
                };
                let text = if !label.is_empty() {
                    label
                } else if k == OS_KEY {
                    "API tier unreported"
                } else {
                    "Membership unreported"
                };
                items.push(sk::span_t(
                    if label.is_empty() {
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
            sk::el("vault-detail vault-access", items)
        } else {
            let mut items = vec![sk::div_t("sensitive-text", message.clone())];
            push_hint_lines(&mut items, &message, desc, setup_hint);
            sk::el("vault-detail", items)
        };
        let test_key = k.clone();
        let (check, _) = test_labels(&entry);
        let blocked = b_field(&entry, &["test_blocked"]);
        let edit = if set { "Replace" } else { "Add" };
        let hint = if blocked {
            "Sign-in requires the API key, username and password"
        } else if !set {
            "Save a value first"
        } else {
            match s_field(&entry, &["test_kind"]) {
                "local" => "Check encrypted storage only",
                "runtime" => "Compare with the active configuration",
                _ => "Test access with the service",
            }
        };
        let removable = b_field(&entry, &["removable"]);
        let retired = s_field(&entry, &["manage_mode"]) == "retired";
        let mut btns = vec![
            sk::btn_aria(
                "btn",
                check.into(),
                crate::api::sbuf!(check, " · ", title),
                hint.to_string(),
                !set || blocked || !busy.is_empty(),
                move || self.test(test_key.clone()),
            ),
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
            return crate::components::dom::el2(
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
        let mut counts = [0usize; FILTERS.len()];
        let mut current = String::new();
        let mut rows = Vec::new();
        let mut heading = sk::empty();
        for entry in entries {
            let key = s_field(&entry, &["key"]);
            let service = s_field(&entry, &["service", "label", "key"]);
            let category = s_field(&entry, &["category"]);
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
            let status = s_field(&entry, &["status"]);
            counts[0] += 1;
            if let Some(idx) = FILTERS
                .iter()
                .position(|f| f.0 == status && !f.0.is_empty())
            {
                counts[idx] += 1;
            }
            if !filter.is_empty() && status != filter {
                continue;
            }
            if current != service {
                if !rows.is_empty() {
                    groups.push(service_group(heading, std::mem::take(&mut rows)));
                }
                current = service.to_owned();
                heading = crate::components::dom::el2(
                    "vault-service",
                    sk::h3_t("sensitive-text", current.clone()),
                    sk::span_t("", category.to_owned()),
                );
            }
            rows.push(self.row(entry));
        }
        if !rows.is_empty() {
            groups.push(service_group(heading, rows));
        }
        let chips = FILTERS
            .iter()
            .zip(counts)
            .map(|(&(id, label, _), n)| {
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
            groups.push(crate::components::dom::el2(
                "vault-empty",
                sk::text("No matching credentials"),
                sk::btn("btn", "Clear filters", move || self.reset()),
            ));
        }
        crate::components::dom::el3(
            "vault-results",
            sk::el("vault-filters", chips),
            sk::el(
                "vault-columns",
                vec![
                    crate::components::dom::span_s("", "Service"),
                    crate::components::dom::span_s("", "Credential"),
                    crate::components::dom::span_s("", "Status"),
                    crate::components::dom::span_s("", "Details"),
                    crate::components::dom::span_s("", "Actions"),
                ],
            ),
            sk::el("vault-list", groups),
        )
    }
}

fn service_group(heading: AnyView, rows: Vec<AnyView>) -> AnyView {
    crate::components::dom::el2("vault-group", heading, sk::el("vault-fields", rows))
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
    let (blocked, save_test) = v
        .editing
        .with_untracked(|entry| (b_field(entry, &["test_blocked"]), test_labels(entry).1));
    if test && blocked {
        return sk::empty();
    }
    sk::btn_dis_fn(
        if test || blocked {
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
                    if !v.filter.get_untracked().is_empty() {
                        v.filter.set("");
                        v.query.set(k.clone());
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
    let v = Vault {
        app,
        entries: sk::sig_vals(),
        loading: sk::sig_bool(true),
        failed: sk::sig_bool(false),
        busy: sk::sig_str(""),
        announce: sk::sig_str(""),
        editing: sk::sig_null(),
        edit_open: sk::sig_bool(false),
        filter: RwSignal::new(""),
        query: RwSignal::new(app.vault_search.get_untracked()),
        category: sk::sig_str(""),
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
    let generation = crate::components::dom::sig_u64(0);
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
                        entries.sort_by_cached_key(|row| {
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
            sk::div_t_title("vault-key mono", key.clone(), key.clone()),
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
        kids.push(crate::components::dom::el2(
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
                    subtitle: format!("Source: {src}"),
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
        crate::components::dom::el4(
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
    sk::el(
        "page-wrap vault-page",
        vec![
            crate::components::dom::el2(
                "vault-head",
                crate::components::dom::el2(
                    "",
                    sk::h2_cls("", vec![sk::text("Secrets Vault")]),
                    crate::components::dom::el2(
                        "vault-note",
                        sk::icon(sk::IconKind::Lock, 14),
                        sk::text("Write-only · AES-256-GCM encryption"),
                    ),
                ),
                sk::btn("btn", "Import passkeys", move || import_open.set(true)),
            ),
            crate::components::dom::el4(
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
                            names.sort_unstable();
                            names.dedup();
                            let mut choices = vec![(String::new(), "All categories".into())];
                            choices.extend(names.into_iter().map(|s| (s.to_owned(), s.to_owned())));
                            choices
                        })
                    }),
                ),
                sk::show_if(
                    move || !v.filter.get().is_empty() || !v.category.get().is_empty(),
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
