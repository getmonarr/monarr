use super::*;

#[derive(Clone, Copy)]
struct ProviderCredDraft {
    api_key: RwSignal<String>,
    username: RwSignal<String>,
    password: RwSignal<String>,
}

impl ProviderCredDraft {
    fn new() -> Self {
        Self {
            api_key: sig_str(""),
            username: sig_str(""),
            password: sig_str(""),
        }
    }

    fn clear(self) {
        let _ = self.api_key.try_set(String::new());
        let _ = self.username.try_set(String::new());
        let _ = self.password.try_set(String::new());
    }
}

struct ProviderGuide {
    subtitle: &'static str,
    vault_service: Option<&'static str>,
    needs_key: bool,
    ext_url: Option<&'static str>,
    ext_label: &'static str,
    summary: &'static str,
    steps: &'static [&'static str],
}

fn provider_guide(pid: &str) -> ProviderGuide {
    match pid {
        "opensubtitles" => ProviderGuide {
            subtitle: "Movies and TV",
            vault_service: Some("OpenSubtitles"),
            needs_key: true,
            ext_url: Some("https://www.opensubtitles.com/en/consumers"),
            ext_label: "Open OpenSubtitles Consumers",
            summary: "Use your own API key. You can also add your OpenSubtitles sign-in.",
            steps: &[
                "1. Create an account at opensubtitles.com.",
                "2. Register a REST API Consumer and copy your API key.",
                "3. Optionally add your username & password for user-tier daily quota.",
            ],
        },
        "subdl" => ProviderGuide {
            subtitle: "Movies and TV",
            vault_service: Some("SubDL"),
            needs_key: true,
            ext_url: Some("https://subdl.com/panel/api"),
            ext_label: "Open SubDL API Panel",
            summary: "Fast search across movies and TV episodes with a free personal API key.",
            steps: &[
                "1. Create a free account at subdl.com.",
                "2. Copy your API key from the SubDL API panel and paste it below.",
            ],
        },
        "podnapisi" => ProviderGuide {
            subtitle: "Movies and TV",
            vault_service: None,
            needs_key: false,
            ext_url: None,
            ext_label: "",
            summary: "Community subtitle catalog with no API key or login needed.",
            steps: &[],
        },
        "gestdown" => ProviderGuide {
            subtitle: "TV episodes",
            vault_service: None,
            needs_key: false,
            ext_url: None,
            ext_label: "",
            summary: "Addic7ed TV subtitle mirror with no API key or login needed.",
            steps: &[],
        },
        _ => ProviderGuide {
            subtitle: "Subtitle provider",
            vault_service: None,
            needs_key: false,
            ext_url: None,
            ext_label: "",
            summary: "Configure and test this subtitle source.",
            steps: &[],
        },
    }
}

#[inline(never)]
fn secret_input(ph: &'static str, aria: &'static str, sig: RwSignal<String>) -> AnyView {
    view! {
        <input
            type="password"
            autocomplete="off"
            placeholder=ph
            aria-label=aria
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        />
    }
    .into_any()
}

#[inline(never)]
fn run_provider_test(
    app: AppState,
    pid: String,
    prov_busy: RwSignal<Option<String>>,
    local_tick: RwSignal<u64>,
) {
    let ep = crate::api::fmt_wrap("/api/v1/subtitles/providers/", &url_encode(&pid), "/test");
    spawn_req_res(
        "POST",
        ep,
        Some(j_obj(&[])),
        Box::new(move |res| {
            let _ = prov_busy.try_set(None);
            match res {
                Ok(v) if b_field(&v, &["ok"]) => app.toast(
                    "ok",
                    crate::api::sbuf!(
                        pid,
                        " OK (",
                        i_field(&v, &["results_count"]),
                        " results in ",
                        i_field(&v, &["latency_ms"]),
                        " ms)"
                    ),
                ),
                Ok(v) => {
                    let err = s_field(&v, &["error", "message"]);
                    app.toast(
                        "danger",
                        if err.is_empty() {
                            crate::api::fmt_suf(&pid, " connection failed")
                        } else {
                            crate::api::sbuf!(pid, ": ", err)
                        },
                    );
                }
                Err(e) => toast_api_err(app, e),
            }
            let _ = local_tick.try_update(|n| *n += 1);
        }),
    );
}

#[inline(never)]
fn render_provider_health(pr: &Value) -> AnyView {
    let mut badges: Vec<AnyView> = Vec::new();
    let mut details: Vec<String> = Vec::new();

    if let Some(rem) = pr.get("daily_remaining").and_then(Value::as_i64) {
        let tone = if rem <= 0 {
            "badge danger"
        } else {
            "badge info"
        };
        badges.push(sk::span_t(
            tone,
            crate::api::fmt_wrap("Quota ", &rem, " left"),
        ));
    } else if let Some(allowed) = pr.get("allowed_downloads").and_then(Value::as_i64) {
        badges.push(sk::span_t(
            "badge info",
            crate::api::fmt_wrap("Daily cap ", &allowed, ""),
        ));
    }

    let reset_raw = s_field(pr, &["daily_reset_at"]);
    if !reset_raw.is_empty() {
        let (rel, _, _) = format_local_time_parts(reset_raw);
        details.push(crate::api::fmt_pre("Quota resets ", &rel));
    }

    let backoff_raw = s_field(pr, &["backoff_until"]);
    if !backoff_raw.is_empty() {
        let (rel, _, _) = format_local_time_parts(backoff_raw);
        badges.push(sk::span_t(
            "badge warn",
            crate::api::fmt_pre("Backoff ", &rel),
        ));
    }

    let last_err = s_field(pr, &["last_error"]).to_string();
    let mut kids = Vec::new();
    if !badges.is_empty() {
        kids.push(sk::el("flex wrap", badges));
    }
    if !details.is_empty() {
        kids.push(sk::div_t("field-hint", details.join(" · ")));
    }
    if !last_err.is_empty() {
        kids.push(sk::el1(
            "banner danger",
            sk::span_t("sensitive-text", last_err),
        ));
    }
    if kids.is_empty() {
        sk::empty()
    } else {
        sk::el("stack g-4", kids)
    }
}

#[inline(never)]
fn render_provider_card(
    app: AppState,
    pr: Value,
    draft: ProviderCredDraft,
    prov_busy: RwSignal<Option<String>>,
    local_tick: RwSignal<u64>,
) -> AnyView {
    let pid = s_field(&pr, &["provider", "id"]).to_string();
    let pname = s_field(&pr, &["name"]).to_string();
    let enabled = b_field(&pr, &["enabled"]);
    let configured = b_field(&pr, &["configured"]);
    let guide = provider_guide(&pid);

    let (key_style, key_status) = if !guide.needs_key {
        ("badge", "No login needed")
    } else if configured {
        ("badge ok", "Key saved")
    } else {
        ("badge", "Needs a key")
    };

    let pid_tog = pid.clone();
    let pid_tog_cmp = pid.clone();
    let pid_tst = pid.clone();
    let pid_tst_cmp = pid.clone();
    let pid_save = pid.clone();
    let pid_save_cmp = pid.clone();

    let mut header_badges = vec![
        sk::span_t(
            if enabled { "badge ok" } else { "badge info" },
            if enabled {
                "Enabled".to_string()
            } else {
                "Disabled".to_string()
            },
        ),
        sk::span_t(key_style, key_status.to_string()),
    ];
    if pid == "opensubtitles" {
        header_badges.push(crate::views::settings::opensubtitles_badges(&pr));
    }

    let head = sk::el(
        "stack g-4",
        vec![
            sk::el2(
                "row",
                sk::strong_t(pname),
                sk::span_t("badge", guide.subtitle.to_string()),
            ),
            sk::el("flex wrap", header_badges),
        ],
    );

    let health = render_provider_health(&pr);

    let mk_toggle_btn = |next_enabled: bool, lbl: &'static str| {
        let p_tog = pid_tog.clone();
        let p_cmp = pid_tog_cmp.clone();
        sk::btn_dis_fn(
            "btn xs",
            lbl,
            Box::new(move || prov_busy.get().as_deref() == Some(p_cmp.as_str())),
            "",
            Box::new(move || {
                if prov_busy.get_untracked().is_some() {
                    return;
                }
                let p = p_tog.clone();
                prov_busy.set(Some(p.clone()));
                spawn_req_res(
                    "PATCH",
                    crate::api::fmt_pre("/api/v1/subtitles/providers/", &url_encode(&p)),
                    Some(j_obj(&[("enabled", j_b(next_enabled))])),
                    Box::new(move |res| {
                        let _ = prov_busy.try_set(None);
                        match res {
                            Ok(_) => {
                                app.toast(
                                    "ok",
                                    if next_enabled {
                                        "Provider enabled"
                                    } else {
                                        "Provider disabled"
                                    },
                                );
                                let _ = local_tick.try_update(|n| *n += 1);
                            }
                            Err(e) => toast_api_err(app, e),
                        }
                    }),
                );
            }),
        )
    };

    let mut acts = Vec::new();
    if guide.needs_key {
        if configured || enabled {
            acts.push(mk_toggle_btn(
                !enabled,
                if enabled { "Disable" } else { "Enable" },
            ));
        }
        if configured {
            acts.push(sk::btn_dis_fn(
                "btn xs primary",
                "Test provider",
                Box::new(move || {
                    !app.is_module_running("media-subtitles")
                        || prov_busy.get().as_deref() == Some(pid_tst_cmp.as_str())
                }),
                "Run a sample subtitle search",
                Box::new(move || {
                    if prov_busy.get_untracked().is_some() {
                        return;
                    }
                    prov_busy.set(Some(pid_tst.clone()));
                    run_provider_test(app, pid_tst.clone(), prov_busy, local_tick);
                }),
            ));
            if let Some(service) = guide.vault_service {
                acts.push(sk::btn_aria_boxed(
                    "btn xs ghost",
                    "Manage in Vault".into(),
                    crate::api::fmt_pre("Manage in Vault for ", service),
                    String::new(),
                    false,
                    Box::new(move || crate::views::settings::open_vault(app, service)),
                ));
            }
        }
    } else {
        let btn_lbl = if enabled { "Test" } else { "Enable & Test" };
        acts.push(sk::btn_dis_fn(
            "btn xs primary",
            btn_lbl,
            Box::new(move || {
                !app.is_module_running("media-subtitles")
                    || prov_busy.get().as_deref() == Some(pid_save_cmp.as_str())
            }),
            "Enable and verify provider",
            Box::new(move || {
                if prov_busy.get_untracked().is_some() {
                    return;
                }
                let p = pid_save.clone();
                prov_busy.set(Some(p.clone()));
                if enabled {
                    run_provider_test(app, p, prov_busy, local_tick);
                } else {
                    let p_test = p.clone();
                    spawn_req_res(
                        "PATCH",
                        crate::api::fmt_pre("/api/v1/subtitles/providers/", &url_encode(&p)),
                        Some(j_obj(&[("enabled", j_b(true))])),
                        Box::new(move |res| match res {
                            Ok(_) => run_provider_test(app, p_test, prov_busy, local_tick),
                            Err(e) => {
                                let _ = prov_busy.try_set(None);
                                toast_api_err(app, e);
                            }
                        }),
                    );
                }
            }),
        ));
        if enabled {
            acts.push(mk_toggle_btn(false, "Disable"));
        }
    }

    let onboard = if guide.needs_key {
        let mut body: Vec<AnyView> = guide
            .steps
            .iter()
            .map(|s| sk::div_s("field-hint", s))
            .collect();
        body.push(sk::div_s("field-hint", guide.summary));
        if let Some(url) = guide.ext_url {
            body.push(sk::ext_link("btn xs", url.to_string(), guide.ext_label));
        }
        body.push(sk::div_s("field-hint", "Saving enables this provider, stores credentials in the vault and runs a sample search."));
        body.push(ctrl_field(
            "API Key",
            if configured {
                "Leave blank to keep the saved key"
            } else {
                "Required to query this provider"
            },
            secret_input("Paste API key", "Subtitle provider API key", draft.api_key),
        ));
        if pid == "opensubtitles" {
            body.push(sk::el2(
                "stack g-6",
                ctrl_field(
                    "Username (optional)",
                    "Use your account’s daily quota",
                    sig_input("text", "OpenSubtitles username", draft.username),
                ),
                ctrl_field(
                    "Password (optional)",
                    "Stored in the vault",
                    secret_input("Password", "OpenSubtitles password", draft.password),
                ),
            ));
        }
        let p_submit = pid.clone();
        let p_submit_cmp = pid;
        body.push(sk::btn_dis_fn(
            "btn sm primary",
            if enabled {
                "Save and test"
            } else {
                "Save, enable and test"
            },
            Box::new(move || {
                !app.is_module_running("media-subtitles")
                    || prov_busy.get().as_deref() == Some(p_submit_cmp.as_str())
            }),
            "Save credentials to the vault and test the connection",
            Box::new(move || {
                if prov_busy.get_untracked().is_some() {
                    return;
                }
                let ak = draft.api_key.get_untracked().trim().to_string();
                let u = draft.username.get_untracked().trim().to_string();
                let pw = draft.password.get_untracked();
                if !configured && ak.is_empty() {
                    app.toast("warn", "Enter an API key before saving.");
                    return;
                }
                let mut pairs = vec![("enabled", j_b(true))];
                if !ak.is_empty() {
                    pairs.push(("api_key", j_s(ak)));
                }
                if p_submit == "opensubtitles" {
                    if !u.is_empty() {
                        pairs.push(("username", j_s(u)));
                    }
                    if !pw.is_empty() {
                        pairs.push(("password", j_s(pw)));
                    }
                }
                let p = p_submit.clone();
                let p_test = p_submit.clone();
                prov_busy.set(Some(p.clone()));
                spawn_req_res(
                    "PATCH",
                    crate::api::fmt_pre("/api/v1/subtitles/providers/", &url_encode(&p)),
                    Some(j_obj(&pairs)),
                    Box::new(move |res| match res {
                        Ok(_) => {
                            draft.clear();
                            app.toast("ok", "Provider enabled. Testing the connection…");
                            run_provider_test(app, p_test, prov_busy, local_tick);
                        }
                        Err(e) => {
                            let _ = prov_busy.try_set(None);
                            toast_api_err(app, e);
                        }
                    }),
                );
            }),
        ));
        let open = draft.api_key.with_untracked(|v| !v.is_empty())
            || draft.username.with_untracked(|v| !v.is_empty())
            || draft.password.with_untracked(|v| !v.is_empty());
        sk::details_box_open(
            "provider-onboard",
            "",
            open,
            sk::text(if configured {
                "Change sign-in details"
            } else {
                "Set up provider"
            }),
            vec![sk::fieldset_dis(
                "subtitle-profile-editor stack g-6",
                Box::new(move || prov_busy.get().is_some()),
                body,
            )],
        )
    } else {
        sk::div_s("field-hint", guide.summary)
    };

    sk::el4(
        "provider-card",
        head,
        health,
        onboard,
        sk::el("flex wrap", acts),
    )
}

#[inline(never)]
pub(super) fn render_subtitles_tab(ctx: ProfilesCtx) -> AnyView {
    let app = ctx.app;
    let profiles = sig_vals();
    let providers = sig_vals();
    let local_tick = crate::components::dom::sig_u64(0);
    let saving = sig_bool(false);

    let editing = sig_bool(false);
    let profile_error = sig_bool(false);
    let provider_error = sig_bool(false);
    let edit_base = crate::components::dom::sig_opt_val();
    let p_name = sig_str("");
    let languages = SubtitleLanguages::new();
    let p_cutoff = sig_str("");
    let p_min_ep = sig_str("70");
    let p_min_mv = sig_str("75");
    let p_default = sig_bool(false);
    let p_upgrade = sig_bool(true);
    let p_sync = sig_bool(false);

    let os_draft = ProviderCredDraft::new();
    let subdl_draft = ProviderCredDraft::new();

    let reset_form = move || {
        editing.set(false);
        edit_base.set(None);
        p_name.set(String::new());
        languages.load(Vec::new());
        p_cutoff.set(String::new());
        p_min_ep.set("70".to_string());
        p_min_mv.set("75".to_string());
        p_default.set(false);
        p_upgrade.set(true);
        p_sync.set(false);
    };

    let sub_seq = crate::components::dom::sig_u64(0);
    let prov_busy = crate::components::dom::sig_opt_str();
    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let seq = sub_seq.get_untracked().wrapping_add(1);
        sub_seq.set(seq);
        if app.is_module_running("media-subtitles") {
            spawn_req_res(
                "GET",
                "/api/v1/subtitles/profiles".into(),
                None,
                Box::new(move |res| {
                    if sub_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let _ = profile_error.try_set(false);
                            let _ = languages.catalog.try_set(
                                v.get("language_catalog")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default(),
                            );
                            let _ =
                                profiles.try_set(arr_field(&v, &["profiles", "items"]).to_vec());
                        }
                        Err(_) => {
                            let _ = profile_error.try_set(true);
                        }
                    }
                }),
            );
        } else {
            profiles.set(Vec::new());
            providers.set(Vec::new());
            return;
        }
        spawn_req_res(
            "GET",
            "/api/v1/subtitles/providers".into(),
            None,
            Box::new(move |res| {
                if sub_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = provider_error.try_set(false);
                        let _ = providers.try_set(arr_field(&v, &["providers", "items"]).to_vec());
                    }
                    Err(_) => {
                        let _ = provider_error.try_set(true);
                    }
                }
            }),
        );
    }));

    let save_profile = move || {
        if saving.get_untracked() {
            return;
        }
        let name = p_name.get_untracked().trim().to_string();
        if name.is_empty() {
            app.toast("warn", "Enter a language profile name");
            return;
        }
        let forced = languages.forced.get_untracked();
        let items = languages.items.get_untracked();
        if items.is_empty() {
            app.toast("warn", "Select at least one subtitle language");
            return;
        }
        if languages.catalog.with_untracked(|catalog| {
            items
                .iter()
                .enumerate()
                .any(|(i, item)| has_slot(catalog, &items[..i], item))
        }) {
            app.toast("warn", "Remove duplicate subtitle selections before saving");
            return;
        }
        let cutoff = p_cutoff.get_untracked().trim().to_string();
        if !cutoff.is_empty()
            && !items
                .iter()
                .any(|it| s_field(it, &["lang"]).eq_ignore_ascii_case(&cutoff))
        {
            app.toast(
                "warn",
                "Choose a stopping language from this profile or select All languages.",
            );
            return;
        }
        let min_ep = match crate::views::ops::parse_req_i64(
            &p_min_ep.get_untracked(),
            "Minimum episode match (%)",
            Some(0),
            Some(100),
        ) {
            Ok(v) => v as i32,
            Err(msg) => {
                app.toast("warn", msg);
                return;
            }
        };
        let min_mv = match crate::views::ops::parse_req_i64(
            &p_min_mv.get_untracked(),
            "Minimum movie match (%)",
            Some(0),
            Some(100),
        ) {
            Ok(v) => v as i32,
            Err(msg) => {
                app.toast("warn", msg);
                return;
            }
        };
        let editing_val = edit_base.get_untracked();
        let editing_id = editing_val
            .as_ref()
            .map(|v| s_field(v, &["id"]).to_string())
            .filter(|s| !s.is_empty());
        let mut body = editing_val.unwrap_or_else(|| j_obj(&[]));
        if let Some(o) = body.as_object_mut() {
            o.insert("name".into(), j_s(name));
            o.insert("is_default".into(), j_b(p_default.get_untracked()));
            o.insert("items".into(), Value::Array(items));
            o.insert(
                "cutoff_lang".into(),
                if cutoff.is_empty() {
                    Value::Null
                } else {
                    j_s(cutoff)
                },
            );
            o.insert("only_forced".into(), j_b(forced));
            o.insert("min_score_episode".into(), Value::from(min_ep));
            o.insert("min_score_movie".into(), Value::from(min_mv));
            o.insert("upgrade_enabled".into(), j_b(p_upgrade.get_untracked()));
            o.insert("auto_sync_enabled".into(), j_b(p_sync.get_untracked()));
        }
        let (method, url) = match editing_id {
            Some(id) => (
                "PUT",
                crate::api::fmt_pre("/api/v1/subtitles/profiles/", &url_encode(&id)),
            ),
            None => ("POST", "/api/v1/subtitles/profiles".to_string()),
        };
        crate::api::spawn_req_cb(
            app,
            method,
            url,
            Some(body),
            Some(saving),
            "Couldn’t save subtitle profile",
            Box::new(move |_| {
                app.toast("ok", "Subtitle profile saved");
                if local_tick.try_update(|n| *n += 1).is_some() {
                    reset_form();
                }
            }),
        );
    };

    let editor = sk::el(
        "subbox stack",
        vec![
            sk::dyn_v_boxed(Box::new(move || {
                sk::div_t(
                    "field-label",
                    if edit_base.get().is_some() {
                        "Edit Subtitle Profile".to_string()
                    } else {
                        "Create Subtitle Profile".to_string()
                    },
                )
            })),
            sk::field_input_ty("Name", "text", "English + Spanish", p_name),
            languages.picker(),
            sk::checkbox_row("check-row", "Use as the library default", p_default),
            sk::details_box(
                "subbox",
                "field-label",
                sk::text("Matching, upgrades and timing"),
                vec![sk::el(
                    "stack g-8",
                    vec![
                        sk::labelled_control(
                            "Stop checking later languages when these subtitles are present",
                            sk::select_ex(
                                "",
                                "",
                                "",
                                Box::new(move || p_cutoff.get()),
                                Box::new(move |v| p_cutoff.set(v)),
                                Box::new(move || {
                                    let mut options = vec![(String::new(), "All languages".into())];
                                    for item in languages.items.get() {
                                        let code = s_field(&item, &["lang"]);
                                        if !options.iter().any(|(key, _)| key == code) {
                                            options.push((
                                                code.to_string(),
                                                languages
                                                    .catalog
                                                    .with(|c| language_display(c, code).1),
                                            ));
                                        }
                                    }
                                    let prev = p_cutoff.get();
                                    if !options.iter().any(|(key, _)| key == &prev) {
                                        options.push((
                                            prev.clone(),
                                            crate::api::fmt_suf(&prev, " (no longer selected)"),
                                        ));
                                    }
                                    options
                                }),
                            ),
                        ),
                        sk::el2(
                            "two-col",
                            sk::field_input_ty(
                                "Minimum match for episodes (%)",
                                "number",
                                "70",
                                p_min_ep,
                            ),
                            sk::field_input_ty(
                                "Minimum match for movies (%)",
                                "number",
                                "75",
                                p_min_mv,
                            ),
                        ),
                        languages.check(
                            "Only forced subtitles for foreign-language dialogue",
                            "forced",
                            languages.forced,
                        ),
                        languages.check(
                            "Include captions for deaf and hard-of-hearing viewers",
                            "hi",
                            languages.hi,
                        ),
                        languages.check(
                            "Skip full subtitles when the audio matches",
                            "audio_exclude",
                            languages.audio,
                        ),
                        sk::checkbox_row(
                            "check-row",
                            "Replace subtitles with better matches",
                            p_upgrade,
                        ),
                        sk::checkbox_row("check-row", "Automatically sync subtitle timing", p_sync),
                    ],
                )],
            ),
            sk::el2(
                "flex",
                sk::btn_busy_dis(
                    "btn sm primary",
                    "Save Profile",
                    "Saving…",
                    Box::new(move || saving.get()),
                    Box::new(move || saving.get() || !app.is_module_running("media-subtitles")),
                    Box::new(save_profile),
                ),
                sk::btn("btn sm", "Cancel", reset_form),
            ),
        ],
    );

    let profiles_card = sk::el3(
        "card",
        sk::card_head(
            "Subtitle languages",
            "Choose which languages Monarr should look for.",
            vec![sk::show_if(
                move || !editing.get() && !profile_error.get(),
                move || {
                    sk::btn("btn sm", "New profile", move || {
                        reset_form();
                        editing.set(true);
                    })
                },
            )],
        ),
        sk::dyn_v_boxed(Box::new(move || {
            if profile_error.get() {
                return sk::empty_state_actions(
                    "Couldn’t load language profiles",
                    "Retry before editing saved profiles.",
                    vec![sk::btn("btn", "Retry", move || {
                        local_tick.update(|v| *v += 1)
                    })],
                );
            }
            if editing.get() {
                return sk::empty();
            }
            let list = profiles.get();
            if list.is_empty() {
                return sk::div_s(
                    "field-hint",
                    "Create a profile to choose languages for your library.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|p| {
                    let id = s_field(&p, &["id"]).to_string();
                    let name = s_field(&p, &["name"]).to_string();
                    let is_def = b_field(&p, &["is_default"]);
                    let icons = languages.catalog.with(|c| {
                        arr_field(&p, &["items"])
                            .iter()
                            .map(|it| {
                                let tag = s_field(it, &["lang"]);
                                let (icon, label) = language_display(c, tag);
                                sk::span_t_title("language-summary", label.clone(), crate::api::sbuf!(icon, " ", label))
                            })
                            .collect()
                    });
                    let score_hint = crate::api::sbuf!(
                        "Minimum match · episodes ",
                        i_field(&p, &["min_score_episode"]),
                        "% · movies ",
                        i_field(&p, &["min_score_movie"]),
                        "%"
                    );
                    let p_for_edit = p;
                    let name_del = name.clone();
                    let mut tags = vec![sk::strong_t(name)];
                    if is_def {
                        tags.push(sk::span_s("badge accent", "Default"));
                    }
                    tags.push(sk::el("flex wrap g-4", icons));
                    let acts = sk::el2(
                        "flex",
                        sk::btn_boxed(
                            "btn xs",
                            "Edit".to_string(),
                            false,
                            Box::new(move || {
                                let pf = &p_for_edit;
                                editing.set(true);
                            edit_base.set(Some(pf.clone()));
                                p_name.set(s_field(pf, &["name"]).to_string());
                                languages.load(arr_field(pf, &["items"]).to_vec());
                                p_cutoff.set(s_field(pf, &["cutoff_lang"]).to_string());
                                p_min_ep.set(i_field(pf, &["min_score_episode"]).to_string());
                                p_min_mv.set(i_field(pf, &["min_score_movie"]).to_string());
                                p_default.set(b_field(pf, &["is_default"]));
                                p_upgrade.set(b_field(pf, &["upgrade_enabled"]));
                                p_sync.set(b_field(pf, &["auto_sync_enabled"]));
                            }),
                        ),
                        sk::btn_dis_fn(
                            "btn xs danger",
                            "Delete",
                            Box::new(move || !app.is_module_running("media-subtitles")),
                            "",
                            Box::new(move || {
                                app.confirm_delete(
                                    "Delete Subtitle Profile?",
                                    name_del.clone(),
                                    "Removes this subtitle language profile. Existing downloaded subtitles are kept, but media assigned to this profile will need a replacement.".to_string(),
                                    "Delete Profile",
                                    crate::api::fmt_pre(
                                        "/api/v1/subtitles/profiles/",
                                        &url_encode(&id),
                                    ),
                                    "Subtitle profile deleted",
                                );
                            }),
                        ),
                    );
                    sk::el2(
                        "subbox row",
                        sk::el2("", sk::el("flex wrap", tags), sk::div_t("field-hint mono", score_hint)),
                        acts,
                    )
                })
                .collect();
            sk::el("stack", rows)
        })),
        sk::hide_when(
            Box::new(move || !editing.get() || profile_error.get()),
            editor,
        ),
    );
    let profiles_card = sk::fieldset_dis(
        "subtitle-profile-editor",
        Box::new(move || saving.get()),
        vec![profiles_card],
    );

    let providers_card = sk::el2(
        "card stack",
        sk::card_head(
            "Subtitle Providers",
            "Enabled providers supply search results. A test sends a sample search to that provider.",
            vec![],
        ),
        sk::dyn_v_boxed(Box::new(move || {
            if provider_error.get() {return sk::empty_state_actions("Couldn’t load subtitle providers","Check the connection and try again.",
                vec![sk::btn("btn","Retry",move ||local_tick.update(|v|*v+=1))]);}
            let mut rows=providers.get();
            rows.sort_by_key(|pr|!b_field(pr,&["enabled"]));
            let cards: Vec<AnyView> = rows.into_iter()
                .map(|pr| {
                    let pid = s_field(&pr, &["provider", "id"]);
                    let draft = if pid == "subdl" {
                        subdl_draft
                    } else {
                        os_draft
                    };
                    render_provider_card(app, pr, draft, prov_busy, local_tick)
                })
                .collect();
            if cards.is_empty() {
                sk::empty_state("Loading subtitle providers…", "")
            } else {
                sk::el("provider-grid-unclipped", cards)
            }
        })),
    );

    sk::el2(
        "stack",
        sk::show_if(
            move || !app.is_module_running("media-subtitles"),
            move || {
                sk::empty_state_actions(
                    "Subtitles are off",
                    "Turn on subtitles to choose languages and connect providers.",
                    vec![sk::btn("btn primary", "Open module settings", move || {
                        app.open_modules("media-subtitles")
                    })],
                )
            },
        ),
        sk::hide_when(
            Box::new(move || !app.is_module_running("media-subtitles")),
            sk::el2("stack", profiles_card, providers_card),
        ),
    )
}
