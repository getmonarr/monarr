use crate::api::{
    arr_field, b_field, f_field, fetch_qbit_instances, fetch_qbit_ip_audit, fmt_fixed1, i_field,
    qbit_freshness_visual, qbit_vpn_visual, s_field, spawn_req_cb, spawn_req_res, url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{
    canonical_mod_id, parse_module_status, AppState, LibraryTab, ModuleStatus, OpsTab, PipelineTab,
    Route, SettingsTab,
};
use crate::views::qbit_drawers::{
    is_valid_qbit_api_key_fmt, render_instance_diag, render_ip_audit_card,
    render_path_verify_report, render_whitelist_badges,
};
use leptos::prelude::*;

/// Temporary bridge while remaining view files migrate to `crate::components::dom`.
pub(crate) mod set_kit {
    use crate::components::dom::{self, IconKind};
    use crate::json_lite::Value;
    use leptos::prelude::*;

    pub fn badge_icon(tone: &'static str, label: String, icon: IconKind) -> AnyView {
        dom::badge_icon(tone, label, icon)
    }

    pub fn kpi_tone(
        label: &'static str,
        value: String,
        detail: String,
        tone: &'static str,
    ) -> AnyView {
        dom::kpi_tone(label, value, detail, tone)
    }

    pub fn div_role(
        cls: &'static str,
        _style: &'static str,
        role: &'static str,
        aria_label: &'static str,
        kids: Vec<AnyView>,
    ) -> AnyView {
        dom::el_role(cls, role, aria_label.to_string(), false, kids)
    }

    pub fn div_t_ex(
        cls: &'static str,
        _style: &'static str,
        title: String,
        text: String,
    ) -> AnyView {
        dom::div_t_title(cls, title, text)
    }

    pub fn span_ex(
        cls: &'static str,
        _style: &'static str,
        title: String,
        text: String,
    ) -> AnyView {
        dom::span_t_title(cls, title, text)
    }

    pub fn progress_bar(
        pct: f64,
        track_cls: &'static str,
        tone: &'static str,
        now: i64,
        max: i64,
    ) -> AnyView {
        dom::progress_bar(pct, track_cls, tone, now, max)
    }

    pub fn label_for(for_id: &'static str, text: String) -> AnyView {
        dom::label_for(for_id, text)
    }

    pub fn num_field(
        label: &'static str,
        min: &'static str,
        step: &'static str,
        ph: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        dom::num_field(label, min, step, ph, sig)
    }

    pub fn check_ex(
        label: &'static str,
        checked: Box<dyn Fn() -> bool + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_change: Box<dyn Fn(bool)>,
    ) -> AnyView {
        dom::check_ex(label, checked, disabled, on_change)
    }

    pub fn select_ex(
        id: &'static str,
        cls: &'static str,
        _style: &'static str,
        val: Box<dyn Fn() -> String + Send + Sync>,
        on_change: Box<dyn Fn(String)>,
        opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    ) -> AnyView {
        dom::select_ex(id, cls, "", val, on_change, opts)
    }

    pub fn btn_busy_lbl(
        cls: &'static str,
        idle: &'static str,
        busy_lbl: &'static str,
        busy: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_busy_lbl(cls, idle, busy_lbl, busy, on_click)
    }

    pub fn btn_busy_dis(
        cls: &'static str,
        idle: &'static str,
        busy_lbl: &'static str,
        busy: Box<dyn Fn() -> bool + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_busy_dis(cls, idle, busy_lbl, busy, disabled, on_click)
    }

    pub fn seg_btn(active: RwSignal<String>, val: &'static str, label: &'static str) -> AnyView {
        dom::seg_btn(active, val, label)
    }

    pub fn td_ex(
        cls: &'static str,
        _style: &'static str,
        title: String,
        kids: Vec<AnyView>,
    ) -> AnyView {
        dom::td_ex(cls, title, kids)
    }

    pub fn td_t_ex(
        cls: &'static str,
        _style: &'static str,
        title: String,
        text: String,
    ) -> AnyView {
        dom::td_t_title(cls, title, text)
    }

    pub fn table_raw(
        headers: &'static [&'static str],
        _max_h: &'static str,
        rows: Vec<AnyView>,
    ) -> AnyView {
        dom::table_wrap(headers, "", rows)
    }

    pub(crate) fn sig_str(s: &str) -> RwSignal<String> {
        dom::sig_str(s)
    }

    pub(crate) fn sig_bool(v: bool) -> RwSignal<bool> {
        dom::sig_bool(v)
    }

    pub(crate) fn sig_vals() -> RwSignal<Vec<Value>> {
        dom::sig_vals()
    }

    pub(crate) fn sig_null() -> RwSignal<Value> {
        dom::sig_null()
    }
}

#[derive(Clone, Copy)]
struct ModDomain {
    title: &'static str,
    ids: &'static [&'static str],
}

const MODULE_DOMAINS: &[ModDomain] = &[
    ModDomain {
        title: "Core & Web",
        ids: &["web", "mcp"],
    },
    ModDomain {
        title: "Media & Metadata",
        ids: &[
            "media-tv",
            "media-movies",
            "media-subtitles",
            "media-feeds",
            "collections",
            "media-server",
            "plex",
            "live-tv",
        ],
    },
    ModDomain {
        title: "Indexers & Discovery",
        ids: &["indexers", "horizon", "policy-sync"],
    },
    ModDomain {
        title: "Downloads & Protection",
        ids: &["bt-external", "usenet", "cross-seed", "guardian"],
    },
    ModDomain {
        title: "Automation & Companion",
        ids: &[
            "racer",
            "transcode",
            "integrity",
            "requests",
            "retention",
            "notifications",
        ],
    },
];

fn pct_of(done: i64, total: i64) -> f64 {
    if total <= 0 {
        0.0
    } else {
        ((done.max(0) as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
    }
}

fn str_list(v: &Value, key: &str) -> Vec<String> {
    arr_field(v, &[key])
        .iter()
        .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
        .map(ToString::to_string)
        .collect()
}

fn human_sidecar_policy(raw: &str) -> &'static str {
    match raw {
        "read_write" => "Read & Write",
        "read_only" => "Read-Only",
        "write_only" => "Write-Only",
        "disabled" => "Disabled",
        _ => "Default",
    }
}

fn mod_domain_title(id: &str) -> &'static str {
    let canon = canonical_mod_id(id);
    for dom in MODULE_DOMAINS {
        if dom.ids.iter().any(|d| d.eq_ignore_ascii_case(canon)) {
            return dom.title;
        }
    }
    "Other Modules"
}

fn mod_matches_query(m: &Value, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    let id = s_field(m, &["id", "name"]).to_ascii_lowercase();
    let dn = s_field(m, &["display_name"]).to_ascii_lowercase();
    let desc = s_field(m, &["description"]).to_ascii_lowercase();
    let dom = mod_domain_title(&id).to_ascii_lowercase();
    id.contains(q) || dn.contains(q) || desc.contains(q) || dom.contains(q)
}

fn nav_btn(cls: &'static str, label: &'static str, app: AppState, route: Route) -> AnyView {
    d::btn_boxed(
        cls,
        label.to_string(),
        false,
        Box::new(move || app.navigate(route.clone())),
    )
}

fn readiness_tile(
    title: &'static str,
    badge: AnyView,
    mut body: Vec<AnyView>,
    footer: AnyView,
) -> AnyView {
    let mut kids = Vec::with_capacity(body.len() + 2);
    kids.push(d::el("row", vec![d::strong_t(title.to_string()), badge]));
    kids.append(&mut body);
    kids.push(footer);
    d::el("subbox stack", kids)
}

fn render_module_card(
    app: AppState,
    m: Value,
    st: ModuleStatus,
    toggling_mod: RwSignal<Option<String>>,
) -> AnyView {
    let id = s_field(&m, &["id", "name"]).to_string();
    let dn = s_field(&m, &["display_name"]);
    let name = if dn.is_empty() {
        id.clone()
    } else {
        dn.to_string()
    };
    let desc = s_field(&m, &["description"]).to_string();
    let last_err = s_field(&m, &["last_error"]).to_string();
    let is_web = canonical_mod_id(&id).eq_ignore_ascii_case("web");
    let is_enabled = m
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(st == ModuleStatus::Running);
    let id_cmp = id.clone();
    let id_t = id.clone();

    let mut left_kids = vec![d::el(
        "flex wrap g-6",
        vec![d::strong_t(name), d::span_t("badge mono", id)],
    )];
    if !desc.is_empty() {
        left_kids.push(d::div_t("field-hint", desc));
    }
    if !last_err.is_empty() {
        left_kids.push(d::div_t("field-hint fg-danger", last_err));
    }

    let right_kids = if is_web {
        vec![d::status_badge("accent", "Core (Always On)".to_string())]
    } else {
        vec![
            d::status_badge(st.badge_tone(), st.label().to_string()),
            d::btn_dis_fn(
                if is_enabled {
                    "btn xs"
                } else {
                    "btn xs primary"
                },
                if is_enabled { "Disable" } else { "Enable" },
                Box::new(move || toggling_mod.get().as_deref() == Some(id_cmp.as_str())),
                "",
                Box::new(move || {
                    let i = id_t.clone();
                    let next = !is_enabled;
                    toggling_mod.set(Some(i.clone()));
                    spawn_req_res(
                        "POST",
                        crate::api::fmt_wrap("/api/v1/modules/", &(url_encode(&i)), "/toggle"),
                        Some(json!({ "enabled": next })),
                        Box::new(move |res| {
                            let _ = toggling_mod.try_set(None);
                            match res {
                                Ok(_) => {
                                    spawn_req_cb(
                                        app,
                                        "GET",
                                        "/api/v1/modules".to_string(),
                                        None,
                                        None,
                                        "",
                                        Box::new(move |v| {
                                            let _ = app
                                                .modules
                                                .try_set(arr_field(&v, &["modules"]).to_vec());
                                        }),
                                    );
                                    spawn_req_cb(
                                        app,
                                        "GET",
                                        "/api/v1/status".to_string(),
                                        None,
                                        None,
                                        "",
                                        Box::new(move |v| {
                                            let _ = app.status.try_set(v);
                                        }),
                                    );
                                    app.toast(
                                        "ok",
                                        crate::api::sbuf!(
                                            i,
                                            " ",
                                            if next { "enabled" } else { "disabled" }
                                        ),
                                    );
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        }),
                    );
                }),
            ),
        ]
    };

    d::el(
        "subbox row",
        vec![d::el("mw-0 f-1", left_kids), d::el("flex wrap", right_kids)],
    )
}

fn app_endpoint_hint(a: &Value) -> String {
    let url = s_field(a, &["url"]);
    if !url.is_empty() {
        return url.to_string();
    }
    let port = i_field(a, &["port"]);
    let ping = s_field(a, &["ping_path"]);
    if port > 0 {
        crate::api::sbuf!("localhost:", port, ping)
    } else if !ping.is_empty() {
        ping.to_string()
    } else {
        "Local probe".to_string()
    }
}

fn render_arr_app_card(a: Value, online: bool) -> AnyView {
    let name = s_field(&a, &["name", "kind"]).to_string();
    let endpoint = app_endpoint_hint(&a);
    let version = s_field(&a, &["version"]).to_string();
    let configured = b_field(&a, &["configured"]);

    let mut top = vec![d::strong_t(name)];
    if online && !version.is_empty() {
        top.push(d::span_t("badge mono", version));
    }
    if configured {
        top.push(d::span_t("badge accent", "Configured".to_string()));
    }
    let right = if online {
        d::status_badge("ok", "Online".to_string())
    } else {
        d::span_t("badge", "Offline".to_string())
    };
    d::el(
        "subbox row",
        vec![
            d::el(
                "mw-0 f-1",
                vec![
                    d::el("flex wrap g-6", top),
                    d::div_t("field-hint mono trunc sensitive-text", endpoint),
                ],
            ),
            right,
        ],
    )
}

fn render_readiness_section(app: AppState, ob: Value) -> AnyView {
    let rd = ob.get("readiness").cloned().unwrap_or(Value::Null);
    let safety = ob.get("safety").cloned().unwrap_or(Value::Null);
    let vault = ob.get("vault").cloned().unwrap_or(Value::Null);
    let indexers = ob.get("indexers").cloned().unwrap_or(Value::Null);
    let metadata = ob.get("metadata").cloned().unwrap_or(Value::Null);
    let plex = ob.get("plex").cloned().unwrap_or(Value::Null);
    let email = ob.get("email").cloned().unwrap_or(Value::Null);
    let irc = ob.get("irc").cloned().unwrap_or(Value::Null);
    let irc_bridge = ob.get("irc_bridge").cloned().unwrap_or(Value::Null);
    let assistant = ob.get("assistant").cloned().unwrap_or(Value::Null);

    let core_done = i_field(&rd, &["core_done_count"]);
    let core_total = i_field(&rd, &["core_total_count"]).max(5);
    let core_pct = pct_of(core_done, core_total);
    let core_ok = b_field(&rd, &["core_ready"]) || (core_done >= core_total && core_total > 0);

    let opt_done = i_field(&rd, &["optional_done_count"]);
    let opt_total = i_field(&rd, &["optional_total_count"]).max(3);
    let opt_pct = pct_of(opt_done, opt_total);

    let lock_mut = b_field(&safety, &["lock_runtime_mutations"]);
    let guardian_dry = b_field(&safety, &["guardian_dry_run"]);
    let qbit_ro = b_field(&safety, &["qbit_read_only"]);
    let qbit_cats = str_list(&safety, "qbit_allowed_write_categories");
    let racer_listen = b_field(&safety, &["racer_listen_only"]);
    let blocked_chans = str_list(&safety, "blocked_outbound_channels");
    let dkim_req = b_field(&safety, &["require_dkim_or_spf_pass"]);

    let v_ready = b_field(&vault, &["ready"]);
    let v_cfg = i_field(&vault, &["configured_count"]);
    let v_known = i_field(&vault, &["total_known"]).max(v_cfg).max(1);
    let v_pct = pct_of(v_cfg, v_known);
    let missing_core = str_list(&vault, "missing_core");

    let idx_ready = b_field(&indexers, &["ready"]);
    let idx_native = i_field(&indexers, &["native_count"]);
    let idx_total = i_field(&indexers, &["total_count"]);
    let btn_native = b_field(&indexers, &["btn_native"]);
    let ptp_native = b_field(&indexers, &["ptp_native"]);
    let dup_prowlarr = b_field(&indexers, &["duplicate_prowlarr_detected"]);

    let meta_ready = b_field(&metadata, &["ready"]);
    let poster_pct = f_field(&metadata, &["poster_coverage_pct"]).clamp(0.0, 100.0);
    let fanart_pct = f_field(&metadata, &["fanart_coverage_pct"]).clamp(0.0, 100.0);
    let meta_total = i_field(&metadata, &["total_items"]);
    let miss_ext = i_field(&metadata, &["missing_external_ids"]);
    let miss_poster = i_field(&metadata, &["missing_poster"]);
    let miss_fanart = i_field(&metadata, &["missing_fanart"]);
    let miss_overview = i_field(&metadata, &["missing_overview"]);
    let sidecar_lbl = human_sidecar_policy(s_field(&metadata, &["sidecar_policy"]));

    let plex_conn = b_field(&plex, &["connected"]);
    let plex_cfg = b_field(&plex, &["configured"]);
    let plex_name = s_field(&plex, &["server_name"]).to_string();
    let plex_sections = i_field(&plex, &["sections_count"]);
    let plex_synced = i_field(&plex, &["items_synced"]);

    let email_ready = b_field(&email, &["ready"]);
    let email_cfg = email.get("config").cloned().unwrap_or(Value::Null);
    let email_addr = s_field(&email_cfg, &["address"]).to_string();
    let email_mode = s_field(&email_cfg, &["mode"]).to_string();

    let irc_mod = b_field(&irc, &["module_enabled"]);
    let irc_conn = b_field(&irc, &["ready"])
        || irc
            .pointer("/snapshot/networks")
            .and_then(Value::as_array)
            .is_some_and(|nets| nets.iter().any(|n| b_field(n, &["connected"])));
    let bridge_ready = b_field(&irc_bridge, &["ready"]);

    let ai_ready = b_field(&assistant, &["ready"]);
    let ai_url = s_field(&assistant, &["url"]).to_string();
    let ai_err = assistant
        .pointer("/health/error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let meters = d::el(
        "two-col",
        vec![
            d::el(
                "subbox stack",
                vec![
                    d::el(
                        "row",
                        vec![
                            d::strong_t("Core Stack Readiness".to_string()),
                            d::status_badge(
                                if core_ok { "ok" } else { "warn" },
                                crate::api::sbuf!(core_done, " / ", core_total, " ready"),
                            ),
                        ],
                    ),
                    d::progress_bar(
                        core_pct,
                        "progress-track",
                        if core_ok { "ok" } else { "accent" },
                        core_done,
                        core_total,
                    ),
                    d::div_t(
                        "field-hint",
                        "Vault, Indexers, Metadata, Plex & Email Alerts".to_string(),
                    ),
                ],
            ),
            d::el(
                "subbox stack",
                vec![
                    d::el(
                        "row",
                        vec![
                            d::strong_t("Optional Capabilities".to_string()),
                            d::status_badge(
                                if opt_done == opt_total { "ok" } else { "info" },
                                crate::api::sbuf!(opt_done, " / ", opt_total, " active"),
                            ),
                        ],
                    ),
                    d::progress_bar(
                        opt_pct,
                        "progress-track",
                        if opt_done == opt_total { "ok" } else { "info" },
                        opt_done,
                        opt_total,
                    ),
                    d::div_t(
                        "field-hint",
                        "IRC Racer, IRC Email Bridge & AI Assistant".to_string(),
                    ),
                ],
            ),
        ],
    );

    let blocked_view = if blocked_chans.is_empty() {
        d::div_t("field-hint", "Blocked Outbound Channels: 0".to_string())
    } else {
        let cnt = blocked_chans.len();
        d::details_box(
            "debug-raw mt-0",
            "",
            d::text_s(crate::api::fmt_wrap(
                "Blocked Outbound Channels (",
                &(cnt),
                ")",
            )),
            vec![d::el(
                "flex wrap mt-6",
                blocked_chans
                    .into_iter()
                    .map(|ch| d::span_t("badge warn mono", ch))
                    .collect(),
            )],
        )
    };

    let safety_box = d::el(
        "subbox stack",
        vec![
            d::el(
                "row",
                vec![
                    d::el(
                        "flex",
                        vec![
                            d::icon(IconKind::Shield, 15),
                            d::strong_cls("fs-13", "Safety Posture".to_string()),
                        ],
                    ),
                    d::el(
                        "flex wrap",
                        vec![
                            d::badge_icon(
                                if lock_mut { "warn" } else { "ok" },
                                if lock_mut {
                                    "Runtime Mutations Locked"
                                } else {
                                    "Runtime Mutations Unlocked"
                                }
                                .to_string(),
                                if lock_mut {
                                    IconKind::Lock
                                } else {
                                    IconKind::Check
                                },
                            ),
                            d::status_badge(
                                if guardian_dry { "info" } else { "warn" },
                                if guardian_dry {
                                    "Guardian Dry-Run"
                                } else {
                                    "Guardian Live"
                                }
                                .to_string(),
                            ),
                            d::status_badge(
                                if qbit_ro { "info" } else { "accent" },
                                if qbit_ro {
                                    "qBit Read-Only".to_string()
                                } else if qbit_cats.is_empty() {
                                    "qBit Live".to_string()
                                } else {
                                    crate::api::fmt_wrap(
                                        "qBit Scoped (",
                                        &(qbit_cats.len()),
                                        " cats)",
                                    )
                                },
                            ),
                            d::status_badge(
                                if racer_listen { "info" } else { "warn" },
                                if racer_listen {
                                    "Racer Listen-Only"
                                } else {
                                    "Racer Live"
                                }
                                .to_string(),
                            ),
                        ],
                    ),
                ],
            ),
            blocked_view,
        ],
    );

    let vault_missing = if missing_core.is_empty() {
        d::div_t(
            "field-hint fg-ok",
            "All core secret keys present".to_string(),
        )
    } else {
        d::el(
            "flex wrap",
            missing_core
                .into_iter()
                .map(|key| {
                    let tip = crate::api::fmt_pre("Open Secrets Vault to seal ", &(key));
                    d::btn_kids(
                        "chip",
                        tip,
                        String::new(),
                        Box::new(move || app.navigate(Route::Settings(SettingsTab::Vault))),
                        vec![d::span_t("mono", key)],
                    )
                })
                .collect(),
        )
    };
    let vault_tile = readiness_tile(
        "Secrets Vault",
        d::status_badge(
            if v_ready { "ok" } else { "warn" },
            if v_ready { "Sealed" } else { "Needs Keys" }.to_string(),
        ),
        vec![
            d::progress_bar(
                v_pct,
                "progress-track",
                if v_ready { "ok" } else { "warn" },
                v_cfg,
                v_known,
            ),
            d::div_t(
                "field-hint mono",
                crate::api::sbuf!(v_cfg, " / ", v_known, " known slots configured"),
            ),
            vault_missing,
        ],
        d::el(
            "mt-a",
            vec![nav_btn(
                "btn xs primary",
                "Open Secrets Vault",
                app,
                Route::Settings(SettingsTab::Vault),
            )],
        ),
    );

    let mut idx_body = vec![d::el(
        "flex wrap",
        vec![
            d::status_badge(
                if btn_native { "ok" } else { "info" },
                if btn_native {
                    "BTN Native"
                } else {
                    "BTN Native: Off"
                }
                .to_string(),
            ),
            d::status_badge(
                if ptp_native { "ok" } else { "info" },
                if ptp_native {
                    "PTP Native"
                } else {
                    "PTP Native: Off"
                }
                .to_string(),
            ),
        ],
    )];
    if dup_prowlarr {
        idx_body.push(d::el(
            "banner warn p-7-10 fs-12",
            vec![d::span_t(
                "",
                "Duplicate Prowlarr indexers detected alongside native sources.".to_string(),
            )],
        ));
    }
    let idx_tile = readiness_tile(
        "Indexers",
        d::status_badge(
            if idx_ready { "ok" } else { "warn" },
            if idx_ready {
                crate::api::sbuf!(idx_native, " native · ", idx_total, " total")
            } else {
                "None Ready".to_string()
            },
        ),
        idx_body,
        d::el(
            "mt-a",
            vec![nav_btn(
                "btn xs",
                "Manage Indexers",
                app,
                Route::Settings(SettingsTab::Indexers),
            )],
        ),
    );

    let meta_tile = readiness_tile(
        "Metadata & Artwork",
        d::status_badge(
            if meta_ready { "ok" } else { "warn" },
            if meta_ready {
                "TMDB Ready"
            } else {
                "TMDB Missing"
            }
            .to_string(),
        ),
        vec![
            d::el(
                "stack g-6",
                vec![
                    d::el(
                        "row fs-12",
                        vec![
                            d::span_t("field-hint", "Posters".to_string()),
                            d::span_t("mono", crate::api::fmt_suf(&(fmt_fixed1(poster_pct)), "%")),
                        ],
                    ),
                    d::progress_bar(
                        poster_pct,
                        "progress-track",
                        "ok",
                        poster_pct.round() as i64,
                        100,
                    ),
                    d::el(
                        "row fs-12",
                        vec![
                            d::span_t("field-hint", "Fanart".to_string()),
                            d::span_t("mono", crate::api::fmt_suf(&(fmt_fixed1(fanart_pct)), "%")),
                        ],
                    ),
                    d::progress_bar(
                        fanart_pct,
                        "progress-track",
                        "info",
                        fanart_pct.round() as i64,
                        100,
                    ),
                ],
            ),
            d::div_t(
                "field-hint",
                crate::api::sbuf!(
                    meta_total,
                    " items · missing ",
                    miss_ext,
                    " IDs, ",
                    miss_poster,
                    " posters, ",
                    miss_fanart,
                    " fanart, ",
                    miss_overview,
                    " overviews"
                ),
            ),
        ],
        d::el(
            "row mt-a",
            vec![
                d::span_t("badge", crate::api::fmt_pre("Sidecar: ", &(sidecar_lbl))),
                nav_btn(
                    "btn xs",
                    "Open Library",
                    app,
                    Route::Library(LibraryTab::All),
                ),
            ],
        ),
    );

    let plex_label = if plex_name.is_empty() {
        d::div_t("field-hint", "No server connected".to_string())
    } else {
        let title_attr = plex_name.clone();
        d::div_t_title(
            "trunc sensitive-text mono fs-125 fw-600",
            title_attr,
            plex_name,
        )
    };
    let plex_tile = readiness_tile(
        "Plex Media Server",
        d::status_badge(
            if plex_conn {
                "ok"
            } else if plex_cfg {
                "warn"
            } else {
                "info"
            },
            if plex_conn {
                "Connected"
            } else if plex_cfg {
                "Offline"
            } else {
                "Not Configured"
            }
            .to_string(),
        ),
        vec![
            d::el("mw-0 maxw-full", vec![plex_label]),
            d::div_t(
                "field-hint mono",
                crate::api::sbuf!(plex_sections, " libraries · ", plex_synced, " items synced"),
            ),
        ],
        d::el(
            "mt-a",
            vec![nav_btn(
                "btn xs",
                "Configure",
                app,
                Route::Settings(SettingsTab::System),
            )],
        ),
    );

    let mut email_badges = vec![d::status_badge(
        if dkim_req { "ok" } else { "warn" },
        if dkim_req {
            "DKIM/SPF Enforced"
        } else {
            "DKIM/SPF Relaxed"
        }
        .to_string(),
    )];
    if !email_mode.is_empty() {
        email_badges.push(d::span_t("badge mono", email_mode));
    }
    let email_addr_v = if email_addr.is_empty() {
        d::div_t(
            "field-hint",
            "No outbound/notification address set".to_string(),
        )
    } else {
        let t = email_addr.clone();
        d::div_t_title("field-hint trunc sensitive-text", t, email_addr)
    };
    let email_tile = readiness_tile(
        "Email & Alerts",
        d::status_badge(
            if email_ready { "ok" } else { "info" },
            if email_ready {
                "Ready"
            } else {
                "Not Configured"
            }
            .to_string(),
        ),
        vec![d::el("flex wrap", email_badges), email_addr_v],
        d::el(
            "mt-a",
            vec![nav_btn(
                "btn xs",
                "Open Operations",
                app,
                Route::Ops(OpsTab::Automation),
            )],
        ),
    );

    let irc_tile = readiness_tile(
        "IRC Racer & Bridge",
        d::status_badge(
            if irc_conn && bridge_ready {
                "ok"
            } else if irc_mod || irc_conn || bridge_ready {
                "accent"
            } else {
                "info"
            },
            if irc_conn && bridge_ready {
                "Ready"
            } else if irc_mod {
                "Module Active"
            } else {
                "Optional"
            }
            .to_string(),
        ),
        vec![d::el(
            "flex wrap",
            vec![
                d::status_badge(
                    if irc_mod { "ok" } else { "info" },
                    if irc_mod { "Module On" } else { "Module Off" }.to_string(),
                ),
                d::status_badge(
                    if irc_conn { "ok" } else { "info" },
                    if irc_conn {
                        "IRC Connected"
                    } else {
                        "IRC Offline"
                    }
                    .to_string(),
                ),
                d::status_badge(
                    if bridge_ready { "ok" } else { "info" },
                    if bridge_ready {
                        "Bridge Ready"
                    } else {
                        "Bridge Off"
                    }
                    .to_string(),
                ),
            ],
        )],
        d::el(
            "mt-a",
            vec![nav_btn(
                "btn xs",
                "Open Racer",
                app,
                Route::Ops(OpsTab::Automation),
            )],
        ),
    );

    let mut ai_body = vec![if ai_url.is_empty() {
        d::div_t("field-hint", "No sidecar URL configured".to_string())
    } else {
        let t = ai_url.clone();
        d::div_t_title("field-hint mono trunc sensitive-text", t, ai_url)
    }];
    if !ai_ready && !ai_err.is_empty() {
        let t = ai_err.clone();
        ai_body.push(d::div_t_title("field-hint trunc", t, ai_err));
    }
    let ai_tile = readiness_tile(
        "AI Assistant",
        d::status_badge(
            if ai_ready { "ok" } else { "info" },
            if ai_ready { "Online" } else { "Offline" }.to_string(),
        ),
        ai_body,
        d::el(
            "mt-a",
            vec![nav_btn(
                "btn xs",
                "Configure",
                app,
                Route::Settings(SettingsTab::System),
            )],
        ),
    );

    d::el(
        "stack",
        vec![
            meters,
            safety_box,
            d::el(
                "auto-grid",
                vec![
                    vault_tile, idx_tile, meta_tile, plex_tile, email_tile, irc_tile, ai_tile,
                ],
            ),
            d::raw_json(ob, "Inspect raw onboarding JSON"),
        ],
    )
}

fn render_port_summary(out: Value) -> AnyView {
    let dry_run = b_field(&out, &["dry_run"]);
    let det = out
        .pointer("/discovery/detected_count")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| i_field(&out, &["detected_count"]));
    let cfg = out
        .pointer("/discovery/configured_count")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| i_field(&out, &["configured_count"]));
    let toggled = str_list(&out, "modules_toggled");
    let skip_reason = s_field(&out, &["module_toggle_skipped_reason"]).to_string();
    let idx_err = out
        .pointer("/indexers_sync/error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let lib_err = out
        .pointer("/library_discover/error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut kids = vec![d::el(
        "row",
        vec![
            d::strong_t("Last Shadow Port Summary".to_string()),
            d::el(
                "flex wrap",
                vec![
                    d::status_badge(
                        if dry_run { "info" } else { "ok" },
                        if dry_run {
                            "Dry-Run Preview"
                        } else {
                            "Read-Only Mirror Complete"
                        }
                        .to_string(),
                    ),
                    d::span_t(
                        "badge mono",
                        crate::api::sbuf!(det, " detected · ", cfg, " configured"),
                    ),
                ],
            ),
        ],
    )];
    if !toggled.is_empty() {
        let mut row_kids = vec![d::span_t("field-hint", "Modules enabled:".to_string())];
        row_kids.extend(
            toggled
                .into_iter()
                .map(|m| d::span_t("badge accent mono", m)),
        );
        kids.push(d::el("flex wrap", row_kids));
    }
    if !skip_reason.is_empty() {
        kids.push(d::div_t("field-hint", skip_reason));
    }
    if !idx_err.is_empty() {
        kids.push(d::div_t(
            "field-hint fg-warn",
            crate::api::fmt_pre("Indexer sync note: ", &(idx_err)),
        ));
    }
    if !lib_err.is_empty() {
        kids.push(d::div_t(
            "field-hint fg-warn",
            crate::api::fmt_pre("Library scan note: ", &(lib_err)),
        ));
    }
    kids.push(d::raw_json(out, "Inspect raw shadow port JSON"));
    d::el("subbox stack", kids)
}

fn collect_cfg_qbit_instances(cfg: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(clients) = cfg.get("clients") else {
        return out;
    };
    if let Some(primary) = clients.get("qbittorrent") {
        if primary.is_object() && !s_field(primary, &["url"]).is_empty() {
            out.push(primary.clone());
        }
    }
    for inst in arr_field(clients, &["qbittorrent_instances"]) {
        if inst.is_object() && !s_field(inst, &["url"]).is_empty() {
            out.push(inst.clone());
        }
    }
    out
}

fn cfg_instance_id(v: &Value, idx: usize) -> String {
    let raw = s_field(v, &["id", "instance_id"]).trim();
    if !raw.is_empty() {
        raw.to_string()
    } else if idx == 0 {
        "primary".to_string()
    } else {
        crate::api::fmt_pre("qbit-", &(idx + 1))
    }
}

fn render_qbit_test_result(res: &Value) -> AnyView {
    if res.is_null() {
        return d::empty();
    }
    let reach = b_field(res, &["reachable"]);
    let authed = b_field(res, &["authenticated"]);
    let lat = i_field(res, &["latency_ms"]).max(0);
    let err = s_field(res, &["error"]).to_string();
    let def_sp = s_field(res, &["default_save_path"]).to_string();
    let caps = res.get("capabilities").unwrap_or(&Value::Null);
    let av = s_field(caps, &["app_version"]).to_string();
    let wv = s_field(caps, &["webapi_version"]).to_string();
    let vpn = res.get("vpn").unwrap_or(&Value::Null);
    let (v_tone, v_lbl) = qbit_vpn_visual(vpn);

    let ok = reach && authed && err.is_empty();
    let mut head_badges = vec![d::badge_icon(
        if ok { "ok" } else { "danger" },
        if ok {
            crate::api::fmt_wrap("Connection OK (", &(lat), " ms)")
        } else if reach {
            "Auth Rejected".to_string()
        } else {
            "Unreachable".to_string()
        },
        if ok { IconKind::Check } else { IconKind::Alert },
    )];
    if !av.is_empty() {
        head_badges.push(d::span_t(
            "badge mono",
            crate::api::sbuf!("qBit ", av, " (API ", wv, ")"),
        ));
        head_badges.extend(render_whitelist_badges(caps));
    }
    if !vpn.is_null() {
        head_badges.push(d::badge_icon(v_tone, v_lbl, IconKind::Shield));
    }
    let mut kids = vec![d::el("flex wrap g-6 ai-c", head_badges)];
    if !def_sp.is_empty() {
        kids.push(d::div_t(
            "field-hint mono sensitive-text",
            crate::api::fmt_pre("Default save path: ", &(def_sp)),
        ));
    }
    if !err.is_empty() {
        kids.push(d::div_t("banner danger fs-12", err));
    }
    d::el("subbox stack g-6", kids)
}

#[inline(never)]
fn render_qbit_fleet_card(app: AppState) -> AnyView {
    let live_cfg = d::sig_null();
    let form_open = d::sig_bool(false);
    let editing_orig_id = d::sig_opt_str();
    let f_id = d::sig_str("primary");
    let f_name = d::sig_str("");
    let f_mode = d::sig_str("external");
    let f_url = d::sig_str("http://127.0.0.1:8080");
    let f_user = d::sig_str("admin");
    let f_pass = d::sig_str("");
    let f_api_key = d::sig_str("");
    let f_def_cat = d::sig_str("");
    let f_profile_dir = d::sig_str("");
    let f_binary_path = d::sig_str("");
    let f_lt_series = d::sig_str("");
    let f_hook_en = d::sig_bool(false);
    let f_tuner_en = d::sig_bool(false);
    let f_tuner_dry = d::sig_bool(true);
    let f_ro = d::sig_bool(false);
    let f_cats = d::sig_str("");
    let f_maps = RwSignal::new(Vec::<(String, String)>::new());
    let map_rem_in = d::sig_str("");
    let map_loc_in = d::sig_str("");

    let armed_del = d::sig_opt_str();
    let busy = d::sig_bool(false);
    let test_out = d::sig_null();
    let diag_out = d::sig_null();
    let verify_out = d::sig_null();
    let diag_inst = d::sig_str("");

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        fetch_qbit_instances(app);
        spawn_req_cb(
            app,
            "GET",
            "/api/v1/config".to_string(),
            None,
            None,
            "",
            Box::new(move |v| {
                let _ = live_cfg.try_set(v);
            }),
        );
    });

    let build_form_obj = move || -> Result<Value, &'static str> {
        let id = f_id.get_untracked().trim().to_string();
        let url = f_url.get_untracked().trim().to_string();
        if id.is_empty() {
            return Err("Enter an Instance ID (e.g. primary)");
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("Base URL must start with http:// or https://");
        }
        if url.contains('@') {
            return Err("Do not embed credentials in URL; use the Write-Only Vault Password field");
        }
        let maps: Vec<Value> = f_maps
            .get_untracked()
            .into_iter()
            .filter(|(r, l)| !r.trim().is_empty() && !l.trim().is_empty())
            .map(|(r, l)| json!({ "remote_prefix": r.trim(), "local_prefix": l.trim() }))
            .collect();
        let allowed_cats: Vec<String> = f_cats
            .get_untracked()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let dn = f_name.get_untracked().trim().to_string();
        let dc = f_def_cat.get_untracked().trim().to_string();
        let md = f_mode.get_untracked();
        let prof = f_profile_dir.get_untracked().trim().to_string();
        let binp = f_binary_path.get_untracked().trim().to_string();
        let lts = f_lt_series.get_untracked();
        if prof.contains("..") || binp.contains("..") {
            return Err("Profile dir and binary path cannot contain '..'");
        }
        let ak = f_api_key.get_untracked().trim().to_string();
        if !ak.is_empty() && !is_valid_qbit_api_key_fmt(&ak) {
            return Err("API key must match qbt_<28 alphanumeric chars> (32 chars total)");
        }
        let mut obj = crate::json_lite::Map::new();
        obj.insert("id".into(), json!(id));
        if !dn.is_empty() {
            obj.insert("display_name".into(), json!(dn));
        }
        obj.insert(
            "mode".into(),
            json!(if md.is_empty() {
                "external"
            } else {
                md.as_str()
            }),
        );
        obj.insert("url".into(), json!(url.trim_end_matches('/')));
        obj.insert("username".into(), json!(f_user.get_untracked().trim()));
        if !dc.is_empty() {
            obj.insert("default_category".into(), json!(dc));
        }
        if !prof.is_empty() {
            obj.insert("profile_dir".into(), json!(prof));
        }
        if !binp.is_empty() {
            obj.insert("binary_path".into(), json!(binp));
        }
        if !lts.is_empty() {
            obj.insert("lt_series".into(), json!(lts));
        }
        obj.insert("hook_enabled".into(), json!(f_hook_en.get_untracked()));
        obj.insert("tuner_enabled".into(), json!(f_tuner_en.get_untracked()));
        obj.insert("tuner_dry_run".into(), json!(f_tuner_dry.get_untracked()));
        obj.insert("read_only".into(), json!(f_ro.get_untracked()));
        obj.insert("allowed_write_categories".into(), json!(allowed_cats));
        obj.insert("path_mappings".into(), json!(maps));
        Ok(Value::Object(obj))
    };

    let patch_fleet_list = move |list: Vec<Value>, ok_msg: &'static str| {
        let mut clients_patch = crate::json_lite::Map::new();
        clients_patch.insert("default_backend".into(), json!("qbittorrent"));
        if let Some(first) = list.first() {
            clients_patch.insert("qbittorrent".into(), first.clone());
            clients_patch.insert(
                "qbittorrent_instances".into(),
                Value::Array(list.into_iter().skip(1).collect()),
            );
        } else {
            clients_patch.insert("qbittorrent".into(), Value::Null);
            clients_patch.insert("qbittorrent_instances".into(), Value::Array(Vec::new()));
        }
        spawn_req_cb(
            app,
            "PATCH",
            "/api/v1/config".to_string(),
            Some(json!({ "clients": Value::Object(clients_patch) })),
            Some(busy),
            "Save qBit fleet failed",
            Box::new(move |_| {
                app.toast("ok", ok_msg);
                let _ = form_open.try_set(false);
                let _ = f_pass.try_set(String::new());
                let _ = f_api_key.try_set(String::new());
                app.trigger_refresh();
            }),
        );
    };

    let open_edit_for = move |id: String| {
        let cfg = live_cfg.get_untracked();
        let cfg_list = collect_cfg_qbit_instances(&cfg);
        let found = cfg_list
            .iter()
            .enumerate()
            .find(|(idx, v)| cfg_instance_id(v, *idx) == id)
            .map(|(_, v)| v.clone())
            .or_else(|| {
                app.qbit_instances.with_untracked(|snaps| {
                    snaps
                        .iter()
                        .find(|s| s_field(s, &["instance_id"]) == id)
                        .cloned()
                })
            });
        if let Some(v) = found {
            editing_orig_id.set(Some(id.clone()));
            f_id.set(id);
            f_name.set(s_field(&v, &["display_name"]).to_string());
            let md = s_field(&v, &["mode"]);
            f_mode.set(if md.is_empty() { "external" } else { md }.to_string());
            f_url.set(s_field(&v, &["url"]).to_string());
            f_user.set(s_field(&v, &["username"]).to_string());
            f_pass.set(String::new());
            f_api_key.set(String::new());
            f_def_cat.set(s_field(&v, &["default_category"]).to_string());
            f_profile_dir.set(s_field(&v, &["profile_dir"]).to_string());
            f_binary_path.set(s_field(&v, &["binary_path"]).to_string());
            f_lt_series.set(s_field(&v, &["lt_series"]).to_string());
            f_hook_en.set(b_field(&v, &["hook_enabled"]));
            f_tuner_en.set(b_field(&v, &["tuner_enabled"]));
            f_tuner_dry.set(
                v.get("tuner_dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            );
            f_ro.set(b_field(&v, &["read_only"]));
            let cats: Vec<String> = arr_field(&v, &["allowed_write_categories"])
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
            f_cats.set(cats.join(", "));
            let maps: Vec<(String, String)> = arr_field(&v, &["path_mappings"])
                .iter()
                .map(|m| {
                    (
                        s_field(m, &["remote_prefix"]).to_string(),
                        s_field(m, &["local_prefix"]).to_string(),
                    )
                })
                .collect();
            f_maps.set(maps);
            form_open.set(true);
        }
    };

    let run_full_diag = move |id: String| {
        diag_inst.set(id.clone());
        let enc = url_encode(&id);
        spawn_req_cb(
            app,
            "GET",
            crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/diagnose"),
            None,
            None,
            "",
            Box::new(move |v| {
                let _ = diag_out.try_set(v);
            }),
        );
        spawn_req_cb(
            app,
            "POST",
            crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/verify-paths"),
            Some(json!({})),
            Some(busy),
            "Path/EXDEV verify failed",
            Box::new(move |v| {
                let _ = verify_out.try_set(v);
            }),
        );
    };

    d::el(
        "card",
        vec![
            d::card_head(
                "qBittorrent Fleet & Path Diagnostics",
                "Manage qBittorrent 4.x/5.x instances, write-only Vault passwords, remote-to-local path mappings & live hardlink/EXDEV verification",
                vec![
                    d::btn_icon(
                        "btn sm primary",
                        IconKind::Plus,
                        14,
                        "Add qBit Instance",
                        move || {
                            editing_orig_id.set(None);
                            let n = app.qbit_instances.with_untracked(Vec::len);
                            f_id.set(if n == 0 {
                                "primary".to_string()
                            } else {
                                crate::api::fmt_pre("qbit-", &(n + 1))
                            });
                            f_name.set(String::new());
                            f_mode.set("external".to_string());
                            f_url.set("http://127.0.0.1:8080".to_string());
                            f_user.set("admin".to_string());
                            f_pass.set(String::new());
                            f_api_key.set(String::new());
                            f_def_cat.set(String::new());
                            f_profile_dir.set(String::new());
                            f_binary_path.set(String::new());
                            f_lt_series.set(String::new());
                            f_hook_en.set(false);
                            f_tuner_en.set(false);
                            f_tuner_dry.set(true);
                            f_ro.set(false);
                            f_cats.set(String::new());
                            f_maps.set(Vec::new());
                            test_out.set(Value::Null);
                            form_open.set(true);
                        },
                    ),
                    d::btn_icon(
                        "btn sm",
                        IconKind::Refresh,
                        14,
                        "Refresh Fleet",
                        move || fetch_qbit_instances(app),
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let snaps = app.qbit_instances.get();
                let fleet_err = app.qbit_fleet_error.get();
                if snaps.is_empty() {
                    if let Some(err) = fleet_err {
                        return d::div_t(
                            "banner warn fs-12",
                            crate::api::fmt_pre("qBittorrent fleet refresh failed: ", &err),
                        );
                    }
                    return d::empty_state(
                        "No qBittorrent instances configured",
                        "Click 'Add qBit Instance' above to connect qBittorrent 4.x or 5.x with Vault credentials and path mappings.",
                    );
                }
                let mut cards: Vec<AnyView> = Vec::with_capacity(snaps.len() + 1);
                if let Some(err) = fleet_err {
                    cards.push(d::div_t(
                        "banner warn fs-12",
                        crate::api::fmt_pre(
                            "qBittorrent fleet poll failed (showing last known state): ",
                            &err,
                        ),
                    ));
                }
                cards.extend(snaps.into_iter().map(|inst| {
                        let id = s_field(&inst, &["instance_id"]).to_string();
                        let dn = s_field(&inst, &["display_name"]);
                        let title = if dn.is_empty() { id.clone() } else { dn.to_string() };
                        let url = s_field(&inst, &["url"]).to_string();
                        let reach = b_field(&inst, &["reachable"]);
                        let ro = b_field(&inst, &["read_only"]);
                        let t_cnt = i_field(&inst, &["torrent_count"]).max(0);
                        let m_cnt = arr_field(&inst, &["path_mappings"]).len();
                        let (ft, fl) = qbit_freshness_visual(
                            inst.get("freshness").unwrap_or(&Value::Null),
                            reach,
                        );
                        let (vt, vl) = qbit_vpn_visual(inst.get("vpn").unwrap_or(&Value::Null));
                        let caps = inst.get("capabilities").unwrap_or(&Value::Null);
                        let av = s_field(caps, &["app_version"]).to_string();
                        let inst_mode = s_field(&inst, &["mode"]);

                        let mut badges = vec![
                            d::span_t("badge mono", id.clone()),
                            d::status_badge(
                                "info",
                                if inst_mode.is_empty() { "external" } else { inst_mode }.to_string(),
                            ),
                            d::status_badge(ft, fl),
                            d::badge_icon(vt, vl, IconKind::Shield),
                        ];
                        if !av.is_empty() {
                            badges.push(d::span_t(
                                "badge mono",
                                crate::api::fmt_pre("qBit ", &av),
                            ));
                            badges.extend(render_whitelist_badges(caps));
                        }
                        if ro {
                            badges.push(d::status_badge("warn", "Read-Only".to_string()));
                        }

                        let id_diag = id.clone();
                        let id_ed = id.clone();
                        let id_pref = id.clone();
                        let id_del = id.clone();
                        let id_del_c = id.clone();
                        d::el(
                            "subbox stack g-8",
                            vec![
                                d::el(
                                    "row",
                                    vec![
                                        d::el(
                                            "stack g-4 mw-0 f-1",
                                            vec![
                                                d::el(
                                                    "flex wrap g-6 ai-c",
                                                    std::iter::once(d::strong_t(title))
                                                        .chain(badges)
                                                        .collect(),
                                                ),
                                                d::div_t(
                                                    "field-hint mono sensitive-text trunc",
                                                    crate::api::sbuf!(url, " · ", t_cnt, " torrent(s) · ", m_cnt, " path map(s)"),
                                                ),
                                            ],
                                        ),
                                        d::el(
                                            "flex wrap g-4",
                                            vec![
                                                d::btn_busy_lbl(
                                                    "btn xs primary",
                                                    "Health & EXDEV",
                                                    "Checking...",
                                                    Box::new(move || busy.get()),
                                                    Box::new(move || run_full_diag(id_diag.clone())),
                                                ),
                                                d::btn("btn xs", "VPN & Prefs", move || {
                                                    app.qbit_active_instance.set(id_pref.clone());
                                                    app.qbit_drawer_open.set(true);
                                                    app.navigate(Route::Pipeline(
                                                        PipelineTab::Transfers,
                                                    ));
                                                }),
                                                d::btn("btn xs", "Edit", move || {
                                                    open_edit_for(id_ed.clone());
                                                }),
                                                d::btn_dyn(
                                                    move || "btn xs danger",
                                                    move || busy.get(),
                                                    move || {
                                                        if armed_del.get().as_deref()
                                                            == Some(id_del_c.as_str())
                                                        {
                                                            "Confirm Remove".to_string()
                                                        } else {
                                                            "Remove".to_string()
                                                        }
                                                    },
                                                    move || {
                                                        if armed_del.get_untracked().as_deref()
                                                            != Some(id_del.as_str())
                                                        {
                                                            armed_del.set(Some(id_del.clone()));
                                                            return;
                                                        }
                                                        armed_del.set(None);
                                                        let cfg = live_cfg.get_untracked();
                                                        let remaining: Vec<Value> =
                                                            collect_cfg_qbit_instances(&cfg)
                                                                .into_iter()
                                                                .enumerate()
                                                                .filter(|(idx, v)| {
                                                                    cfg_instance_id(v, *idx)
                                                                        != id_del
                                                                })
                                                                .map(|(_, v)| v)
                                                                .collect();
                                                        patch_fleet_list(
                                                            remaining,
                                                            "qBittorrent instance removed",
                                                        );
                                                    },
                                                ),
                                            ],
                                        ),
                                    ],
                                ),
                            ],
                        )
                    }));
                d::el("stack g-8", cards)
            })),
            d::dyn_v_boxed(Box::new(move || {
                let audit_err = app.qbit_ip_audit_error.get();
                if app.qbit_instances.with(Vec::is_empty)
                    && app.qbit_ip_audit.with(Value::is_null)
                    && audit_err.is_none()
                {
                    return d::empty();
                }
                let card = render_ip_audit_card(
                    &app.qbit_ip_audit.get(),
                    Box::new(move || fetch_qbit_ip_audit(app)),
                );
                if let Some(err) = audit_err {
                    d::el(
                        "stack g-6",
                        vec![
                            card,
                            d::div_t(
                                "banner warn fs-12",
                                crate::api::fmt_pre(
                                    "IP audit refresh failed (showing last known state): ",
                                    &err,
                                ),
                            ),
                        ],
                    )
                } else {
                    card
                }
            })),
            d::show_if_boxed(
                Box::new(move || form_open.get()),
                Box::new(move || {
                    d::el(
                        "subbox stack g-10",
                        vec![
                            d::el(
                                "row",
                                vec![
                                    d::strong_t(if editing_orig_id.get().is_some() {
                                        "Edit qBittorrent Instance".to_string()
                                    } else {
                                        "Add qBittorrent Instance".to_string()
                                    }),
                                    d::btn("btn xs ghost", "Close Form", move || {
                                        form_open.set(false);
                                    }),
                                ],
                            ),
                            d::el(
                                "two-col",
                                vec![
                                    d::field_input("Instance ID", "primary", f_id),
                                    d::field_input("Display Name (optional)", "Home NAS qBit", f_name),
                                    d::field_select(
                                        "Deployment Mode",
                                        f_mode,
                                        &[
                                            ("external", "External (BYO qBittorrent)"),
                                            ("sidecar", "Sidecar (Docker Compose)"),
                                            ("managed", "Managed (Local Supervisor)"),
                                        ],
                                    ),
                                    d::field_input("Base URL", "http://127.0.0.1:8080", f_url),
                                    d::field_input("Username", "admin", f_user),
                                    d::field_input_ty(
                                        "Password (Write-Only AES-256-GCM Vault)",
                                        "password",
                                        "Leave blank to keep existing secret",
                                        f_pass,
                                    ),
                                    d::field_input_ty(
                                        "WebUI API Key (Write-Only Vault, qBit 5.2+)",
                                        "password",
                                        "qbt_<28 chars> (leave blank to keep)",
                                        f_api_key,
                                    ),
                                    d::field_input("Default Category (optional)", "tv-sonarr", f_def_cat),
                                    d::field_input(
                                        "Profile Dir (same-host DB/managed, optional)",
                                        "/data/qbit-profile",
                                        f_profile_dir,
                                    ),
                                    d::field_input(
                                        "Binary Path (managed mode, optional)",
                                        "/data/bin/qbittorrent-nox",
                                        f_binary_path,
                                    ),
                                    d::field_select(
                                        "libtorrent Series (pinned v5.3.1)",
                                        f_lt_series,
                                        &[
                                            ("", "Auto / Default"),
                                            ("lt21", "libtorrent 2.1.3"),
                                            ("lt20", "libtorrent 2.0.16"),
                                            ("lt12", "libtorrent 1.2.20"),
                                        ],
                                    ),
                                ],
                            ),
                            d::el(
                                "flex wrap g-10",
                                vec![
                                    d::checkbox_row(
                                        "check-row",
                                        "AutoRun HMAC Completion Hook (read-only helper)",
                                        f_hook_en,
                                    ),
                                    d::checkbox_row(
                                        "check-row",
                                        "Adaptive Speed Tuner (Discounted-UCB)",
                                        f_tuner_en,
                                    ),
                                    d::checkbox_row(
                                        "check-row",
                                        "Tuner Dry-Run Advisory Mode",
                                        f_tuner_dry,
                                    ),
                                ],
                            ),
                            d::el(
                                "two-col",
                                vec![
                                    d::checkbox_row(
                                        "check-row",
                                        "Read-Only Mode (block mutations unless allowlisted)",
                                        f_ro,
                                    ),
                                    d::field_input(
                                        "Allowed Write Categories (comma-sep)",
                                        "tv-sonarr, movies-radarr",
                                        f_cats,
                                    ),
                                ],
                            ),
                            d::el(
                                "subbox stack g-6",
                                vec![
                                    d::span_t(
                                        "field-label",
                                        "Remote-to-Local Path Mappings (qBit path → Monarr local path)"
                                            .to_string(),
                                    ),
                                    d::el(
                                        "flex wrap g-6",
                                        vec![
                                            d::input_sig(
                                                "text",
                                                "input-sm sensitive-text f-1",
                                                "Remote prefix (e.g. /downloads)",
                                                map_rem_in,
                                            ),
                                            d::input_sig(
                                                "text",
                                                "input-sm sensitive-text f-1",
                                                "Local prefix (e.g. /mnt/nas/downloads)",
                                                map_loc_in,
                                            ),
                                            d::btn("btn xs", "+ Add Mapping", move || {
                                                let r = map_rem_in.get_untracked().trim().to_string();
                                                let l = map_loc_in.get_untracked().trim().to_string();
                                                if r.is_empty() || l.is_empty() {
                                                    app.toast("warn", "Enter both remote and local prefixes");
                                                    return;
                                                }
                                                if r.contains("..") || l.contains("..") {
                                                    app.toast("danger", "Path mappings cannot contain '..'");
                                                    return;
                                                }
                                                f_maps.update(|v| v.push((r, l)));
                                                map_rem_in.set(String::new());
                                                map_loc_in.set(String::new());
                                            }),
                                        ],
                                    ),
                                    d::dyn_v_boxed(Box::new(move || {
                                        let maps = f_maps.get();
                                        if maps.is_empty() {
                                            return d::div_t(
                                                "field-hint",
                                                "No path mappings (required only when qBit runs in a container/remote host with different mount paths).".to_string(),
                                            );
                                        }
                                        let rows: Vec<AnyView> = maps
                                            .into_iter()
                                            .enumerate()
                                            .map(|(idx, (r, l))| {
                                                d::el(
                                                    "row",
                                                    vec![
                                                        d::span_t(
                                                            "mono sensitive-text fs-12",
                                                            crate::api::sbuf!(r, " → ", l),
                                                        ),
                                                        d::btn("btn xs danger", "×", move || {
                                                            f_maps.update(|v| {
                                                                if idx < v.len() {
                                                                    v.remove(idx);
                                                                }
                                                            });
                                                        }),
                                                    ],
                                                )
                                            })
                                            .collect();
                                        d::el("stack g-4", rows)
                                    })),
                                ],
                            ),
                            d::el(
                                "flex wrap g-6",
                                vec![
                                    d::btn_busy_lbl(
                                        "btn sm",
                                        "Test Connection",
                                        "Testing...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || {
                                            let mut cfg_obj = match build_form_obj() {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let pw = f_pass.get_untracked();
                                            if !pw.is_empty() {
                                                cfg_obj["password"] = json!(pw);
                                            }
                                            let ak = f_api_key.get_untracked().trim().to_string();
                                            if !ak.is_empty() {
                                                cfg_obj["api_key"] = json!(ak);
                                            }
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                "/api/v1/qbit/instances/test".to_string(),
                                                Some(cfg_obj),
                                                Some(busy),
                                                "Connection test failed",
                                                Box::new(move |v| {
                                                    let _ = test_out.try_set(v);
                                                }),
                                            );
                                        }),
                                    ),
                                    d::btn_busy_lbl(
                                        "btn sm primary",
                                        "Save Instance",
                                        "Saving...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || {
                                            let new_obj = match build_form_obj() {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let id = s_field(&new_obj, &["id"]).to_string();
                                            let pw = f_pass.get_untracked();
                                            let ak = f_api_key.get_untracked().trim().to_string();
                                            let orig = editing_orig_id.get_untracked();
                                            let cfg = live_cfg.get_untracked();
                                            let mut list = collect_cfg_qbit_instances(&cfg);
                                            let match_key = orig.unwrap_or_else(|| id.clone());
                                            if let Some(pos) = list
                                                .iter()
                                                .enumerate()
                                                .position(|(i, v)| cfg_instance_id(v, i) == match_key)
                                            {
                                                list[pos] = new_obj;
                                            } else {
                                                list.push(new_obj);
                                            }
                                            let save_api_then_patch = move |list_in: Vec<Value>, id_in: String, ak_in: String| {
                                                if !ak_in.is_empty() {
                                                    let akey = crate::api::fmt_wrap("clients.qbittorrent.", &id_in, ".api_key");
                                                    spawn_req_cb(
                                                        app,
                                                        "POST",
                                                        crate::api::fmt_pre("/api/v1/secrets/", &url_encode(&akey)),
                                                        Some(json!({ "value": ak_in })),
                                                        Some(busy),
                                                        "Save Vault API key failed",
                                                        Box::new(move |_| {
                                                            patch_fleet_list(
                                                                list_in,
                                                                "qBittorrent instance saved & hot-reloaded",
                                                            );
                                                        }),
                                                    );
                                                } else {
                                                    patch_fleet_list(
                                                        list_in,
                                                        "qBittorrent instance saved & hot-reloaded",
                                                    );
                                                }
                                            };
                                            if !pw.is_empty() {
                                                let key = crate::api::fmt_wrap("clients.qbittorrent.", &(id), ".password");
                                                spawn_req_cb(
                                                    app,
                                                    "POST",
                                                    crate::api::fmt_pre("/api/v1/secrets/", &(url_encode(&key))),
                                                    Some(json!({ "value": pw })),
                                                    Some(busy),
                                                    "Save Vault password failed",
                                                    Box::new(move |_| {
                                                        save_api_then_patch(list, id, ak);
                                                    }),
                                                );
                                            } else {
                                                save_api_then_patch(list, id, ak);
                                            }
                                        }),
                                    ),
                                ],
                            ),
                            d::dyn_v_boxed(Box::new(move || render_qbit_test_result(&test_out.get()))),
                        ],
                    )
                }),
            ),
            d::dyn_v_boxed(Box::new(move || {
                let d_val = diag_out.get();
                let v_val = verify_out.get();
                if d_val.is_null() && v_val.is_null() {
                    return d::empty();
                }
                let id_edit = diag_inst.get();
                let id_prefs = id_edit.clone();
                d::el(
                    "stack g-8",
                    vec![
                        d::el(
                            "row",
                            vec![
                                d::strong_t(crate::api::fmt_pre("Diagnostic Results", &(if id_edit.is_empty() {
                                        String::new()
                                    } else {
                                        crate::api::fmt_pre(" · ", &(id_edit))
                                    }))),
                                d::el(
                                    "flex wrap g-4",
                                    vec![
                                        d::btn("btn xs", "Edit Path Mappings", move || {
                                            open_edit_for(id_edit.clone());
                                        }),
                                        d::btn("btn xs", "Open VPN & Prefs", move || {
                                            app.qbit_active_instance.set(id_prefs.clone());
                                            app.qbit_drawer_open.set(true);
                                            app.navigate(Route::Pipeline(PipelineTab::Transfers));
                                        }),
                                        d::btn("btn xs ghost", "Dismiss", move || {
                                            diag_out.set(Value::Null);
                                            verify_out.set(Value::Null);
                                        }),
                                    ],
                                ),
                            ],
                        ),
                        render_instance_diag(&d_val),
                        render_path_verify_report(&v_val),
                    ],
                )
            })),
        ],
    )
}

pub fn setup_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let onboarding = d::sig_null();
    let onboarding_err = d::sig_opt_str();
    let arr_apps = d::sig_vals();
    let port_out = d::sig_null();
    let port_busy = d::sig_bool(false);
    let mod_search = d::sig_str("");
    let toggling_mod = d::sig_opt_str();

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_req_res(
            "GET",
            "/api/v1/onboarding/status".to_string(),
            None,
            Box::new(move |res| match res {
                Ok(v) => {
                    let _ = onboarding.try_set(v);
                    let _ = onboarding_err.try_set(None);
                }
                Err(e) => {
                    let _ = onboarding_err.try_set(Some(e.to_string()));
                }
            }),
        );
        spawn_req_cb(
            app,
            "GET",
            "/api/v1/arr/discover".to_string(),
            None,
            None,
            "",
            Box::new(move |v| {
                let _ = arr_apps.try_set(arr_field(&v, &["apps", "discovered", "items"]).to_vec());
            }),
        );
    });

    let onboarding_card = d::el(
        "card",
        vec![
            d::card_head(
                "Stack Onboarding & Readiness",
                "Actionable readiness across Vault, Indexers, Metadata, Plex, Alerts & Safety Locks",
                vec![d::btn_icon(
                    "btn sm",
                    IconKind::Refresh,
                    14,
                    "Refresh",
                    Box::new(move || app.trigger_refresh()),
                )],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let ob = onboarding.get();
                if ob.is_null() {
                    if let Some(err) = onboarding_err.get() {
                        return d::el(
                            "banner warn",
                            vec![
                                d::span_t("", crate::api::fmt_pre("Could not load onboarding status: ", &(err))),
                                d::btn_boxed(
                                    "btn xs",
                                    "Retry".to_string(),
                                    false,
                                    Box::new(move || app.trigger_refresh()),
                                ),
                            ],
                        );
                    }
                    return d::el(
                        "stack",
                        vec![
                            d::el("skeleton w-60p", vec![]),
                            d::el("skeleton w-full h-72", vec![]),
                        ],
                    );
                }
                render_readiness_section(app, ob)
            })),
        ],
    );

    let modules_card = d::el(
        "card",
        vec![
            d::card_head(
                "Runtime Modules Matrix",
                "Enable or pause compiled capabilities dynamically by domain",
                vec![
                    d::dyn_v_boxed(Box::new(move || {
                        let (run, comp, unhealthy, _) = app.module_counts();
                        d::status_badge(
                            if unhealthy > 0 { "warn" } else { "ok" },
                            crate::api::sbuf!(run, " / ", comp, " running"),
                        )
                    })),
                    d::input_sig("search", "input-sm mw-210", "Filter modules...", mod_search),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let q = mod_search.get().trim().to_ascii_lowercase();
                let mut compiled_mods = Vec::new();
                let mut uncompiled_mods = Vec::new();
                for m in app.modules.get() {
                    if !mod_matches_query(&m, &q) {
                        continue;
                    }
                    let st = parse_module_status(&m);
                    if st == ModuleStatus::NotCompiled {
                        uncompiled_mods.push(m);
                    } else {
                        compiled_mods.push((m, st));
                    }
                }

                let mut domain_sections: Vec<AnyView> = Vec::new();
                for dom in MODULE_DOMAINS {
                    let matching: Vec<(Value, ModuleStatus)> = compiled_mods
                        .iter()
                        .filter(|(m, _)| mod_domain_title(s_field(m, &["id", "name"])) == dom.title)
                        .cloned()
                        .collect();
                    if matching.is_empty() {
                        continue;
                    }
                    let cnt = matching.len();
                    domain_sections.push(d::el(
                        "stack g-8",
                        vec![
                            d::el(
                                "row",
                                vec![
                                    d::span_t("field-label caps", dom.title.to_string()),
                                    d::span_t("badge mono", cnt.to_string()),
                                ],
                            ),
                            d::el(
                                "auto-grid",
                                matching
                                    .into_iter()
                                    .map(|(m, st)| render_module_card(app, m, st, toggling_mod))
                                    .collect(),
                            ),
                        ],
                    ));
                }

                let other: Vec<(Value, ModuleStatus)> = compiled_mods
                    .into_iter()
                    .filter(|(m, _)| {
                        mod_domain_title(s_field(m, &["id", "name"])) == "Other Modules"
                    })
                    .collect();
                if !other.is_empty() {
                    domain_sections.push(d::el(
                        "stack g-8",
                        vec![
                            d::span_t("field-label caps", "Other Modules".to_string()),
                            d::el(
                                "auto-grid",
                                other
                                    .into_iter()
                                    .map(|(m, st)| render_module_card(app, m, st, toggling_mod))
                                    .collect(),
                            ),
                        ],
                    ));
                }

                let mut wrap = vec![if domain_sections.is_empty() {
                    d::empty_state(
                        "No matching runtime modules",
                        "Clear the search filter to view all compiled capabilities.",
                    )
                } else {
                    d::el("stack g-14", domain_sections)
                }];

                if !uncompiled_mods.is_empty() {
                    let cnt = uncompiled_mods.len();
                    let cards: Vec<AnyView> = uncompiled_mods
                        .into_iter()
                        .map(|m| {
                            let id = s_field(&m, &["id", "name"]).to_string();
                            let dn = s_field(&m, &["display_name"]);
                            let name = if dn.is_empty() {
                                id.clone()
                            } else {
                                dn.to_string()
                            };
                            let desc = s_field(&m, &["description"]).to_string();
                            let mut left = vec![d::el(
                                "flex wrap g-6",
                                vec![d::strong_t(name), d::span_t("badge mono", id)],
                            )];
                            if !desc.is_empty() {
                                left.push(d::div_t("field-hint", desc));
                            }
                            d::el(
                                "subbox row",
                                vec![
                                    d::el("mw-0 f-1", left),
                                    d::span_t("badge", "Not Compiled".to_string()),
                                ],
                            )
                        })
                        .collect();
                    wrap.push(d::details_box(
                        "debug-raw",
                        "",
                        d::text_s(crate::api::fmt_wrap(
                            "Not compiled in this build (",
                            &(cnt),
                            ")",
                        )),
                        vec![d::el("auto-grid mt-10", cards)],
                    ));
                }

                d::el("stack", wrap)
            })),
        ],
    );

    let discover_card = d::el(
        "card",
        vec![
            d::card_head(
                "Local *arr Discovery & Read-Only Shadow Port",
                "Probe companion services and mirror catalogs, profiles, CFs & indexers safely",
                vec![
                    d::btn_boxed(
                        "btn sm",
                        "Scan Stack".to_string(),
                        false,
                        Box::new(move || app.trigger_refresh()),
                    ),
                    d::btn_busy_lbl(
                        "btn sm primary",
                        "Shadow Port (Read-Only)",
                        "Porting...",
                        Box::new(move || port_busy.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/arr/port".to_string(),
                                Some(json!({ "read_only": true })),
                                Some(port_busy),
                                "Shadow port failed",
                                Box::new(move |v| {
                                    let _ = port_out.try_set(v);
                                    app.toast("ok", "Shadow *arr port complete");
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                    nav_btn(
                        "btn sm",
                        "Open Transition Studio ->",
                        app,
                        Route::Settings(SettingsTab::Transition),
                    ),
                ],
            ),
            d::el(
                "explainer-banner",
                vec![d::el(
                    "explainer-banner-body",
                    vec![d::span_kids(
                        "explainer-banner-text",
                        vec![
                            d::strong_t("Shadow Port (Read-Only): ".to_string()),
                            d::text(
                                "one-shot catalog & indexer mirror into Monarr with zero writes to legacy apps. ",
                            ),
                            d::strong_t("Open Transition Studio ->: ".to_string()),
                            d::text(
                                "guided 4-step migration with hardlink verification, parity scoring, and rollback.",
                            ),
                        ],
                    )],
                )],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let mut online = Vec::new();
                let mut offline = Vec::new();
                for a in arr_apps.get() {
                    if b_field(&a, &["reachable", "ok"]) {
                        online.push(a);
                    } else {
                        offline.push(a);
                    }
                }
                let mut stack_kids = vec![if online.is_empty() {
                    d::empty_state(
                        "No companion *arr apps detected online",
                        "Start services locally and click Scan Stack, or expand undetected apps below.",
                    )
                } else {
                    d::el(
                        "auto-grid",
                        online
                            .into_iter()
                            .map(|a| render_arr_app_card(a, true))
                            .collect(),
                    )
                }];
                if !offline.is_empty() {
                    let cnt = offline.len();
                    stack_kids.push(d::details_box(
                        "debug-raw",
                        "",
                        d::text_s(crate::api::fmt_wrap("Show ", &(cnt), " undetected companion apps")),
                        vec![d::el(
                            "auto-grid mt-10",
                            offline
                                .into_iter()
                                .map(|a| render_arr_app_card(a, false))
                                .collect(),
                        )],
                    ));
                }
                d::el("stack", stack_kids)
            })),
            d::show_if_boxed(
                Box::new(move || !port_out.get().is_null()),
                Box::new(move || render_port_summary(port_out.get())),
            ),
        ],
    );

    let qbit_fleet_card = render_qbit_fleet_card(app);

    d::el(
        "page-wrap",
        vec![
            onboarding_card,
            qbit_fleet_card,
            modules_card,
            discover_card,
        ],
    )
}
