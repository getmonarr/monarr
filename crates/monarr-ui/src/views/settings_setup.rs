use crate::api::{api_get, api_post, arr_field, b_field, f_field, i_field, s_field, url_encode};
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::state::{
    canonical_mod_id, parse_module_status, AppState, LibraryTab, ModuleStatus, OpsTab, Route,
    SettingsTab,
};
use crate::views::schedule::kit as sk;
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

/// Shared non-generic `AnyView` leaf helpers for settings workspaces so each HTML
/// element shape monomorphizes at most once across `settings_setup`, `settings_system`,
/// and `settings_indexers`.
pub(crate) mod set_kit {
    use crate::components::icons::IconKind;
    use crate::components::modals::ui_kit as k;
    use crate::components::primitives::{KpiCard, RawJsonDetails, StatusBadge};
    use crate::views::schedule::kit as sk;
    use leptos::prelude::*;
    use serde_json::Value;
    use std::sync::Arc;

    pub struct InputCfg {
        pub id: &'static str,
        pub cls: &'static str,
        pub style: &'static str,
        pub min: &'static str,
        pub step: &'static str,
        pub ty: Box<dyn Fn() -> &'static str + Send + Sync>,
        pub placeholder: Box<dyn Fn() -> String + Send + Sync>,
        pub value: Box<dyn Fn() -> String + Send + Sync>,
        pub on_input: Box<dyn Fn(String)>,
        pub on_enter: Option<Box<dyn Fn()>>,
    }

    pub fn badge_icon(tone: &'static str, label: String, icon: IconKind) -> AnyView {
        view! { <StatusBadge tone=tone label=label icon=icon /> }.into_any()
    }

    pub fn raw_json(value: Value, label: &'static str) -> AnyView {
        view! { <RawJsonDetails value=value label=label /> }.into_any()
    }

    pub fn kpi_tone(
        label: &'static str,
        value: String,
        detail: String,
        tone: &'static str,
    ) -> AnyView {
        view! { <KpiCard label=label.to_string() value=value detail=detail tone=tone /> }.into_any()
    }

    pub fn div_role(
        cls: &'static str,
        style: &'static str,
        role: &'static str,
        aria_label: &'static str,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let r = (!role.is_empty()).then_some(role);
        let a = (!aria_label.is_empty()).then_some(aria_label);
        view! { <div class=cls style=style role=r aria-label=a>{kids}</div> }.into_any()
    }

    pub fn div_t_ex(
        cls: &'static str,
        style: &'static str,
        title: String,
        text: String,
    ) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        view! { <div class=cls style=style title=t>{text}</div> }.into_any()
    }

    pub fn span_ex(cls: &'static str, style: &'static str, title: String, text: String) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        view! { <span class=cls style=style title=t>{text}</span> }.into_any()
    }

    pub fn progress_bar(
        pct: f64,
        track_cls: &'static str,
        tone: &'static str,
        now: i64,
        max: i64,
    ) -> AnyView {
        let fill_cls = if tone.is_empty() {
            "progress-fill".to_string()
        } else {
            format!("progress-fill {tone}")
        };
        view! {
            <div
                class=track_cls
                role="progressbar"
                aria-valuemin="0"
                aria-valuenow=now.max(0).to_string()
                aria-valuemax=max.max(1).to_string()
            >
                <div class=fill_cls style=format!("width:{pct:.1}%;")></div>
            </div>
        }
        .into_any()
    }

    pub fn details_box(
        cls: &'static str,
        style: &'static str,
        sum_cls: &'static str,
        sum_style: &'static str,
        summary: String,
        body: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <details class=cls style=style>
                <summary class=sum_cls style=sum_style>{summary}</summary>
                {body}
            </details>
        }
        .into_any()
    }

    pub fn pre_dyn(
        cls: &'static str,
        style: &'static str,
        text: Box<dyn Fn() -> String + Send + Sync>,
    ) -> AnyView {
        view! { <pre class=cls style=style>{move || text()}</pre> }.into_any()
    }

    pub fn label_for(for_id: &'static str, text: String) -> AnyView {
        let f = (!for_id.is_empty()).then_some(for_id);
        view! { <label class="field-label" for=f>{text}</label> }.into_any()
    }

    pub fn input_ex(cfg: InputCfg) -> AnyView {
        let InputCfg {
            id,
            cls,
            style,
            min,
            step,
            ty,
            placeholder,
            value,
            on_input,
            on_enter,
        } = cfg;
        let id_opt = (!id.is_empty()).then_some(id);
        let min_opt = (!min.is_empty()).then_some(min);
        let step_opt = (!step.is_empty()).then_some(step);
        view! {
            <input
                id=id_opt
                class=cls
                style=style
                min=min_opt
                step=step_opt
                type=ty
                placeholder=placeholder
                prop:value=value
                on:input=move |ev| on_input(event_target_value(&ev))
                on:keydown=move |ev| {
                    if let Some(cb) = on_enter.as_ref() {
                        if ev.key() == "Enter" {
                            cb();
                        }
                    }
                }
            />
        }
        .into_any()
    }

    pub fn num_field(
        label: &'static str,
        min: &'static str,
        step: &'static str,
        ph: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        k::div(
            "field",
            vec![
                label_for("", label.to_string()),
                input_ex(InputCfg {
                    id: "",
                    cls: "",
                    style: "",
                    min,
                    step,
                    ty: Box::new(|| "number"),
                    placeholder: Box::new(move || ph.to_string()),
                    value: Box::new(move || sig.get()),
                    on_input: Box::new(move |v| sig.set(v)),
                    on_enter: None,
                }),
            ],
        )
    }

    pub fn check_ex(
        label: &'static str,
        checked: Box<dyn Fn() -> bool + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_change: Box<dyn Fn(bool)>,
    ) -> AnyView {
        view! {
            <label class="check-row">
                <input
                    type="checkbox"
                    disabled=disabled
                    prop:checked=checked
                    on:change=move |ev| on_change(event_target_checked(&ev))
                />
                <span>{label}</span>
            </label>
        }
        .into_any()
    }

    pub fn select_ex(
        id: &'static str,
        cls: &'static str,
        style: &'static str,
        val: Box<dyn Fn() -> String + Send + Sync>,
        on_change: Box<dyn Fn(String)>,
        opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    ) -> AnyView {
        let id_opt = (!id.is_empty()).then_some(id);
        view! {
            <select
                id=id_opt
                class=cls
                style=style
                prop:value=val
                on:change=move |ev| on_change(event_target_value(&ev))
            >
                {move || {
                    opts()
                        .into_iter()
                        .map(|(v, l)| view! { <option value=v>{l}</option> }.into_any())
                        .collect::<Vec<AnyView>>()
                }}
            </select>
        }
        .into_any()
    }

    pub fn tab_btn(
        active: RwSignal<&'static str>,
        key: &'static str,
        label: &'static str,
    ) -> AnyView {
        view! {
            <button
                type="button"
                role="tab"
                aria-selected=move || if active.get() == key { "true" } else { "false" }
                class=move || if active.get() == key { "seg-btn active" } else { "seg-btn" }
                on:click=move |_| active.set(key)
            >{label}</button>
        }
        .into_any()
    }

    pub fn btn_kids(
        cls: &'static str,
        style: &'static str,
        title: String,
        aria: String,
        on_click: Box<dyn Fn()>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        let a = (!aria.is_empty()).then_some(aria);
        view! {
            <button
                class=cls
                style=style
                type="button"
                title=t
                aria-label=a
                on:click=move |_| on_click()
            >{kids}</button>
        }
        .into_any()
    }

    pub fn btn_busy_lbl(
        cls: &'static str,
        idle: &'static str,
        busy_lbl: &'static str,
        busy: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        let b = Arc::new(busy);
        let b1 = b.clone();
        sk::btn_dyn(
            move || cls,
            move || b1(),
            move || if b() { busy_lbl } else { idle }.to_string(),
            on_click,
        )
    }

    pub fn btn_busy_dis(
        cls: &'static str,
        idle: &'static str,
        busy_lbl: &'static str,
        busy: Box<dyn Fn() -> bool + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        sk::btn_dyn(
            move || cls,
            disabled,
            move || if busy() { busy_lbl } else { idle }.to_string(),
            on_click,
        )
    }

    pub fn chip_btn_dyn(
        active: Box<dyn Fn() -> bool + Send + Sync>,
        label: Box<dyn Fn() -> String + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        sk::btn_dyn(
            move || if active() { "chip active" } else { "chip" },
            || false,
            label,
            on_click,
        )
    }

    pub fn seg_btn(active: RwSignal<String>, val: &'static str, label: &'static str) -> AnyView {
        sk::btn_dyn(
            move || {
                if active.get() == val {
                    "seg-btn active"
                } else {
                    "seg-btn"
                }
            },
            || false,
            move || label.to_string(),
            move || active.set(val.to_string()),
        )
    }

    pub fn td_ex(
        cls: &'static str,
        style: &'static str,
        title: String,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        view! { <td class=cls style=style title=t>{kids}</td> }.into_any()
    }

    pub fn td_t_ex(cls: &'static str, style: &'static str, title: String, text: String) -> AnyView {
        td_ex(cls, style, title, vec![text.into_any()])
    }

    pub fn tr_s(style: &'static str, cells: Vec<AnyView>) -> AnyView {
        view! { <tr style=style>{cells}</tr> }.into_any()
    }

    pub fn table_raw(
        headers: &'static [&'static str],
        max_h: &'static str,
        rows: Vec<AnyView>,
    ) -> AnyView {
        let ths: Vec<AnyView> = headers
            .iter()
            .map(|&h| view! { <th>{h}</th> }.into_any())
            .collect();
        view! {
            <div class="table-wrap" style=max_h>
                <table>
                    <thead><tr>{ths}</tr></thead>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    }

    pub fn h3_dyn(text: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
        view! { <h3>{move || text()}</h3> }.into_any()
    }

    pub fn modal_wide(
        open: RwSignal<bool>,
        aria_label: &'static str,
        head_left: Box<dyn Fn() -> Vec<AnyView> + Send + Sync>,
        body: Box<dyn Fn() -> Vec<AnyView> + Send + Sync>,
        foot: Box<dyn Fn() -> Vec<AnyView> + Send + Sync>,
    ) -> AnyView {
        k::show_if(
            Box::new(move || open.get()),
            Box::new(move || {
                let hl = head_left();
                let bd = body();
                let ft = foot();
                view! {
                    <div class="backdrop" on:click=move |_| open.set(false)>
                        <div
                            class="modal-card wide"
                            role="dialog"
                            aria-modal="true"
                            aria-label=aria_label
                            on:click=move |ev| ev.stop_propagation()
                        >
                            <div class="modal-head">
                                <div style="min-width:0;">{hl}</div>
                                {k::btn("btn sm", "Close", Box::new(move || open.set(false)))}
                            </div>
                            <div class="modal-body">{bd}</div>
                            <div class="modal-foot">{ft}</div>
                        </div>
                    </div>
                }
                .into_any()
            }),
        )
    }
    #[inline(never)]
    pub(crate) fn sig_str(s: &str) -> RwSignal<String> {
        RwSignal::new(s.to_string())
    }

    #[inline(never)]
    pub(crate) fn sig_bool(v: bool) -> RwSignal<bool> {
        RwSignal::new(v)
    }

    #[inline(never)]
    pub(crate) fn sig_vals() -> RwSignal<Vec<Value>> {
        RwSignal::new(Vec::new())
    }

    #[inline(never)]
    pub(crate) fn sig_null() -> RwSignal<Value> {
        RwSignal::new(Value::Null)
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
        ids: &[
            "bt-native",
            "bt-external",
            "usenet",
            "cross-seed",
            "guardian",
        ],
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
    k::btn(cls, label, Box::new(move || app.navigate(route.clone())))
}

fn readiness_tile(
    title: &'static str,
    badge: AnyView,
    mut body: Vec<AnyView>,
    footer: AnyView,
) -> AnyView {
    let mut kids = Vec::with_capacity(body.len() + 2);
    kids.push(k::div("row", vec![k::strong(title.to_string()), badge]));
    kids.append(&mut body);
    kids.push(footer);
    k::div("subbox stack", kids)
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

    let mut left_kids = vec![sk::el_s(
        "flex wrap",
        "gap:6px;",
        vec![k::strong(name), k::span("badge mono", id)],
    )];
    if !desc.is_empty() {
        left_kids.push(k::div_text("field-hint", desc));
    }
    if !last_err.is_empty() {
        left_kids.push(sk::div_ts(
            "field-hint",
            "color:var(--danger-fg);",
            last_err,
        ));
    }

    let right_kids = if is_web {
        vec![sk::status_badge("accent", "Core (Always On)".to_string())]
    } else {
        vec![
            sk::status_badge(st.badge_tone(), st.label().to_string()),
            k::btn_dis(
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
                    spawn_local(async move {
                        match api_post(
                            &format!("/api/v1/modules/{}/toggle", url_encode(&i)),
                            json!({ "enabled": next }),
                        )
                        .await
                        {
                            Ok(_) => {
                                if let Ok(v) = api_get("/api/v1/modules").await {
                                    app.modules.set(arr_field(&v, &["modules"]).to_vec());
                                }
                                if let Ok(v) = api_get("/api/v1/status").await {
                                    app.status.set(v);
                                }
                                app.toast(
                                    "ok",
                                    format!("{i} {}", if next { "enabled" } else { "disabled" }),
                                );
                            }
                            Err(e) => app.toast("danger", e.to_string()),
                        }
                        toggling_mod.set(None);
                    });
                }),
            ),
        ]
    };

    k::div(
        "subbox row",
        vec![
            sk::el_s("", "min-width:0;flex:1;", left_kids),
            k::div("flex wrap", right_kids),
        ],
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
        format!("localhost:{port}{ping}")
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

    let mut top = vec![k::strong(name)];
    if online && !version.is_empty() {
        top.push(k::span("badge mono", version));
    }
    if configured {
        top.push(k::span("badge accent", "Configured".to_string()));
    }
    let right = if online {
        sk::status_badge("ok", "Online".to_string())
    } else {
        k::span("badge", "Offline".to_string())
    };
    k::div(
        "subbox row",
        vec![
            sk::el_s(
                "",
                "min-width:0;flex:1;",
                vec![
                    sk::el_s("flex wrap", "gap:6px;", top),
                    k::div_text("field-hint mono trunc sensitive-text", endpoint),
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

    let meters = k::div(
        "two-col",
        vec![
            k::div(
                "subbox stack",
                vec![
                    k::div(
                        "row",
                        vec![
                            k::strong("Core Stack Readiness".to_string()),
                            sk::status_badge(
                                if core_ok { "ok" } else { "warn" },
                                format!("{core_done} / {core_total} ready"),
                            ),
                        ],
                    ),
                    set_kit::progress_bar(
                        core_pct,
                        "progress-track",
                        if core_ok { "ok" } else { "accent" },
                        core_done,
                        core_total,
                    ),
                    k::div_text(
                        "field-hint",
                        "Vault, Indexers, Metadata, Plex & Email Alerts".to_string(),
                    ),
                ],
            ),
            k::div(
                "subbox stack",
                vec![
                    k::div(
                        "row",
                        vec![
                            k::strong("Optional Capabilities".to_string()),
                            sk::status_badge(
                                if opt_done == opt_total { "ok" } else { "info" },
                                format!("{opt_done} / {opt_total} active"),
                            ),
                        ],
                    ),
                    set_kit::progress_bar(
                        opt_pct,
                        "progress-track",
                        if opt_done == opt_total { "ok" } else { "info" },
                        opt_done,
                        opt_total,
                    ),
                    k::div_text(
                        "field-hint",
                        "IRC Racer, IRC Email Bridge & AI Assistant".to_string(),
                    ),
                ],
            ),
        ],
    );

    let blocked_view = if blocked_chans.is_empty() {
        k::div_text("field-hint", "Blocked Outbound Channels: 0".to_string())
    } else {
        let cnt = blocked_chans.len();
        set_kit::details_box(
            "debug-raw",
            "margin-top:0;",
            "",
            "",
            format!("Blocked Outbound Channels ({cnt})"),
            vec![sk::el_s(
                "flex wrap",
                "margin-top:6px;",
                blocked_chans
                    .into_iter()
                    .map(|ch| k::span("badge warn mono", ch))
                    .collect(),
            )],
        )
    };

    let safety_box = k::div(
        "subbox stack",
        vec![
            k::div(
                "row",
                vec![
                    k::div(
                        "flex",
                        vec![
                            sk::icon(IconKind::Shield, 15),
                            sk::strong_s("font-size:13px;", "Safety Posture".to_string()),
                        ],
                    ),
                    k::div(
                        "flex wrap",
                        vec![
                            set_kit::badge_icon(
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
                            sk::status_badge(
                                if guardian_dry { "info" } else { "warn" },
                                if guardian_dry {
                                    "Guardian Dry-Run"
                                } else {
                                    "Guardian Live"
                                }
                                .to_string(),
                            ),
                            sk::status_badge(
                                if qbit_ro { "info" } else { "accent" },
                                if qbit_ro {
                                    "qBit Read-Only".to_string()
                                } else if qbit_cats.is_empty() {
                                    "qBit Live".to_string()
                                } else {
                                    format!("qBit Scoped ({} cats)", qbit_cats.len())
                                },
                            ),
                            sk::status_badge(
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
        sk::div_ts(
            "field-hint",
            "color:var(--ok-fg);",
            "All core secret keys present".to_string(),
        )
    } else {
        k::div(
            "flex wrap",
            missing_core
                .into_iter()
                .map(|key| {
                    let tip = format!("Open Secrets Vault to seal {key}");
                    set_kit::btn_kids(
                        "chip",
                        "",
                        tip,
                        String::new(),
                        Box::new(move || app.navigate(Route::Settings(SettingsTab::Vault))),
                        vec![k::span("mono", key)],
                    )
                })
                .collect(),
        )
    };
    let vault_tile = readiness_tile(
        "Secrets Vault",
        sk::status_badge(
            if v_ready { "ok" } else { "warn" },
            if v_ready { "Sealed" } else { "Needs Keys" }.to_string(),
        ),
        vec![
            set_kit::progress_bar(
                v_pct,
                "progress-track",
                if v_ready { "ok" } else { "warn" },
                v_cfg,
                v_known,
            ),
            k::div_text(
                "field-hint mono",
                format!("{v_cfg} / {v_known} known slots configured"),
            ),
            vault_missing,
        ],
        sk::el_s(
            "",
            "margin-top:auto;",
            vec![nav_btn(
                "btn xs primary",
                "Open Secrets Vault",
                app,
                Route::Settings(SettingsTab::Vault),
            )],
        ),
    );

    let mut idx_body = vec![k::div(
        "flex wrap",
        vec![
            sk::status_badge(
                if btn_native { "ok" } else { "info" },
                if btn_native {
                    "BTN Native"
                } else {
                    "BTN Native: Off"
                }
                .to_string(),
            ),
            sk::status_badge(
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
        idx_body.push(sk::el_s(
            "banner warn",
            "padding:7px 10px;font-size:12px;",
            vec![k::span(
                "",
                "Duplicate Prowlarr indexers detected alongside native sources.".to_string(),
            )],
        ));
    }
    let idx_tile = readiness_tile(
        "Indexers",
        sk::status_badge(
            if idx_ready { "ok" } else { "warn" },
            if idx_ready {
                format!("{idx_native} native · {idx_total} total")
            } else {
                "None Ready".to_string()
            },
        ),
        idx_body,
        sk::el_s(
            "",
            "margin-top:auto;",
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
        sk::status_badge(
            if meta_ready { "ok" } else { "warn" },
            if meta_ready {
                "TMDB Ready"
            } else {
                "TMDB Missing"
            }
            .to_string(),
        ),
        vec![
            sk::el_s(
                "stack",
                "gap:6px;",
                vec![
                    sk::el_s(
                        "row",
                        "font-size:12px;",
                        vec![
                            k::span("field-hint", "Posters".to_string()),
                            k::span("mono", format!("{poster_pct:.1}%")),
                        ],
                    ),
                    set_kit::progress_bar(
                        poster_pct,
                        "progress-track",
                        "ok",
                        poster_pct.round() as i64,
                        100,
                    ),
                    sk::el_s(
                        "row",
                        "font-size:12px;",
                        vec![
                            k::span("field-hint", "Fanart".to_string()),
                            k::span("mono", format!("{fanart_pct:.1}%")),
                        ],
                    ),
                    set_kit::progress_bar(
                        fanart_pct,
                        "progress-track",
                        "info",
                        fanart_pct.round() as i64,
                        100,
                    ),
                ],
            ),
            k::div_text(
                "field-hint",
                format!("{meta_total} items · missing {miss_ext} IDs, {miss_poster} posters, {miss_fanart} fanart, {miss_overview} overviews"),
            ),
        ],
        sk::el_s(
            "row",
            "margin-top:auto;",
            vec![
                k::span("badge", format!("Sidecar: {sidecar_lbl}")),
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
        k::div_text("field-hint", "No server connected".to_string())
    } else {
        let title_attr = plex_name.clone();
        set_kit::div_t_ex(
            "trunc sensitive-text mono",
            "font-size:12.5px;font-weight:600;",
            title_attr,
            plex_name,
        )
    };
    let plex_tile = readiness_tile(
        "Plex Media Server",
        sk::status_badge(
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
            sk::el_s("", "min-width:0;max-width:100%;", vec![plex_label]),
            k::div_text(
                "field-hint mono",
                format!("{plex_sections} libraries · {plex_synced} items synced"),
            ),
        ],
        sk::el_s(
            "",
            "margin-top:auto;",
            vec![nav_btn(
                "btn xs",
                "Configure",
                app,
                Route::Settings(SettingsTab::System),
            )],
        ),
    );

    let mut email_badges = vec![sk::status_badge(
        if dkim_req { "ok" } else { "warn" },
        if dkim_req {
            "DKIM/SPF Enforced"
        } else {
            "DKIM/SPF Relaxed"
        }
        .to_string(),
    )];
    if !email_mode.is_empty() {
        email_badges.push(k::span("badge mono", email_mode));
    }
    let email_addr_v = if email_addr.is_empty() {
        k::div_text(
            "field-hint",
            "No outbound/notification address set".to_string(),
        )
    } else {
        let t = email_addr.clone();
        set_kit::div_t_ex("field-hint trunc sensitive-text", "", t, email_addr)
    };
    let email_tile = readiness_tile(
        "Email & Alerts",
        sk::status_badge(
            if email_ready { "ok" } else { "info" },
            if email_ready {
                "Ready"
            } else {
                "Not Configured"
            }
            .to_string(),
        ),
        vec![k::div("flex wrap", email_badges), email_addr_v],
        sk::el_s(
            "",
            "margin-top:auto;",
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
        sk::status_badge(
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
        vec![k::div(
            "flex wrap",
            vec![
                sk::status_badge(
                    if irc_mod { "ok" } else { "info" },
                    if irc_mod { "Module On" } else { "Module Off" }.to_string(),
                ),
                sk::status_badge(
                    if irc_conn { "ok" } else { "info" },
                    if irc_conn {
                        "IRC Connected"
                    } else {
                        "IRC Offline"
                    }
                    .to_string(),
                ),
                sk::status_badge(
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
        sk::el_s(
            "",
            "margin-top:auto;",
            vec![nav_btn(
                "btn xs",
                "Open Racer",
                app,
                Route::Ops(OpsTab::Automation),
            )],
        ),
    );

    let mut ai_body = vec![if ai_url.is_empty() {
        k::div_text("field-hint", "No sidecar URL configured".to_string())
    } else {
        let t = ai_url.clone();
        set_kit::div_t_ex("field-hint mono trunc sensitive-text", "", t, ai_url)
    }];
    if !ai_ready && !ai_err.is_empty() {
        let t = ai_err.clone();
        ai_body.push(set_kit::div_t_ex("field-hint trunc", "", t, ai_err));
    }
    let ai_tile = readiness_tile(
        "AI Assistant",
        sk::status_badge(
            if ai_ready { "ok" } else { "info" },
            if ai_ready { "Online" } else { "Offline" }.to_string(),
        ),
        ai_body,
        sk::el_s(
            "",
            "margin-top:auto;",
            vec![nav_btn(
                "btn xs",
                "Configure",
                app,
                Route::Settings(SettingsTab::System),
            )],
        ),
    );

    k::div(
        "stack",
        vec![
            meters,
            safety_box,
            k::div(
                "auto-grid",
                vec![
                    vault_tile, idx_tile, meta_tile, plex_tile, email_tile, irc_tile, ai_tile,
                ],
            ),
            set_kit::raw_json(ob, "Inspect raw onboarding JSON"),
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

    let mut kids = vec![k::div(
        "row",
        vec![
            k::strong("Last Shadow Port Summary".to_string()),
            k::div(
                "flex wrap",
                vec![
                    sk::status_badge(
                        if dry_run { "info" } else { "ok" },
                        if dry_run {
                            "Dry-Run Preview"
                        } else {
                            "Read-Only Mirror Complete"
                        }
                        .to_string(),
                    ),
                    k::span("badge mono", format!("{det} detected · {cfg} configured")),
                ],
            ),
        ],
    )];
    if !toggled.is_empty() {
        let mut row_kids = vec![k::span("field-hint", "Modules enabled:".to_string())];
        row_kids.extend(toggled.into_iter().map(|m| k::span("badge accent mono", m)));
        kids.push(k::div("flex wrap", row_kids));
    }
    if !skip_reason.is_empty() {
        kids.push(k::div_text("field-hint", skip_reason));
    }
    if !idx_err.is_empty() {
        kids.push(sk::div_ts(
            "field-hint",
            "color:var(--warn-fg);",
            format!("Indexer sync note: {idx_err}"),
        ));
    }
    if !lib_err.is_empty() {
        kids.push(sk::div_ts(
            "field-hint",
            "color:var(--warn-fg);",
            format!("Library scan note: {lib_err}"),
        ));
    }
    kids.push(set_kit::raw_json(out, "Inspect raw shadow port JSON"));
    k::div("subbox stack", kids)
}

#[component]
pub fn SetupWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let onboarding = set_kit::sig_null();
    let onboarding_err = RwSignal::new(Option::<String>::None);
    let arr_apps = set_kit::sig_vals();
    let port_out = set_kit::sig_null();
    let port_busy = set_kit::sig_bool(false);
    let mod_search = set_kit::sig_str("");
    let toggling_mod = RwSignal::new(Option::<String>::None);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            match api_get("/api/v1/onboarding/status").await {
                Ok(v) => {
                    onboarding.set(v);
                    onboarding_err.set(None);
                }
                Err(e) => onboarding_err.set(Some(e.to_string())),
            }
            if let Ok(v) = api_get("/api/v1/arr/discover").await {
                arr_apps.set(arr_field(&v, &["apps", "discovered", "items"]).to_vec());
            }
        });
    });

    let onboarding_card = k::div(
        "card",
        vec![
            sk::card_head(
                "Stack Onboarding & Readiness",
                "Actionable readiness across Vault, Indexers, Metadata, Plex, Alerts & Safety Locks",
                vec![sk::btn_icon(
                    "btn sm",
                    IconKind::Refresh,
                    14,
                    "Refresh",
                    move || app.trigger_refresh(),
                )],
            ),
            k::dyn_v(Box::new(move || {
                let ob = onboarding.get();
                if ob.is_null() {
                    if let Some(err) = onboarding_err.get() {
                        return k::div(
                            "banner warn",
                            vec![
                                k::span("", format!("Could not load onboarding status: {err}")),
                                k::btn("btn xs", "Retry", Box::new(move || app.trigger_refresh())),
                            ],
                        );
                    }
                    return k::div(
                        "stack",
                        vec![
                            sk::el_s("skeleton", "width:60%;", vec![]),
                            sk::el_s("skeleton", "width:100%;height:72px;", vec![]),
                        ],
                    );
                }
                render_readiness_section(app, ob)
            })),
        ],
    );

    let modules_card = k::div(
        "card",
        vec![
            sk::card_head(
                "Runtime Modules Matrix",
                "Enable or pause compiled capabilities dynamically by domain",
                vec![
                    k::dyn_v(Box::new(move || {
                        let (run, comp, unhealthy, _) = app.module_counts();
                        sk::status_badge(
                            if unhealthy > 0 { "warn" } else { "ok" },
                            format!("{run} / {comp} running"),
                        )
                    })),
                    sk::input_sig(
                        "search",
                        "input-sm",
                        "min-width:210px;",
                        "Filter modules...",
                        mod_search,
                    ),
                ],
            ),
            k::dyn_v(Box::new(move || {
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
                    domain_sections.push(sk::el_s(
                        "stack",
                        "gap:8px;",
                        vec![
                            k::div(
                                "row",
                                vec![
                                    set_kit::span_ex(
                                        "field-label",
                                        "text-transform:uppercase;letter-spacing:0.04em;",
                                        String::new(),
                                        dom.title.to_string(),
                                    ),
                                    k::span("badge mono", cnt.to_string()),
                                ],
                            ),
                            k::div(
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
                    domain_sections.push(sk::el_s(
                        "stack",
                        "gap:8px;",
                        vec![
                            set_kit::span_ex(
                                "field-label",
                                "text-transform:uppercase;letter-spacing:0.04em;",
                                String::new(),
                                "Other Modules".to_string(),
                            ),
                            k::div(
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
                    sk::empty_state(
                        "No matching runtime modules",
                        "Clear the search filter to view all compiled capabilities.",
                    )
                } else {
                    sk::el_s("stack", "gap:14px;", domain_sections)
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
                            let mut left = vec![sk::el_s(
                                "flex wrap",
                                "gap:6px;",
                                vec![k::strong(name), k::span("badge mono", id)],
                            )];
                            if !desc.is_empty() {
                                left.push(k::div_text("field-hint", desc));
                            }
                            k::div(
                                "subbox row",
                                vec![
                                    sk::el_s("", "min-width:0;flex:1;", left),
                                    k::span("badge", "Not Compiled".to_string()),
                                ],
                            )
                        })
                        .collect();
                    wrap.push(set_kit::details_box(
                        "debug-raw",
                        "",
                        "",
                        "",
                        format!("Not compiled in this build ({cnt})"),
                        vec![sk::el_s("auto-grid", "margin-top:10px;", cards)],
                    ));
                }

                k::div("stack", wrap)
            })),
        ],
    );

    let discover_card = k::div(
        "card",
        vec![
            sk::card_head(
                "Local *arr Discovery & Read-Only Shadow Port",
                "Probe companion services and mirror catalogs, profiles, CFs & indexers safely",
                vec![
                    k::btn("btn sm", "Scan Stack", Box::new(move || app.trigger_refresh())),
                    set_kit::btn_busy_lbl(
                        "btn sm primary",
                        "Shadow Port (Read-Only)",
                        "Porting...",
                        Box::new(move || port_busy.get()),
                        Box::new(move || {
                            port_busy.set(true);
                            spawn_local(async move {
                                match api_post("/api/v1/arr/port", json!({ "read_only": true }))
                                    .await
                                {
                                    Ok(v) => {
                                        port_out.set(v);
                                        app.toast("ok", "Shadow *arr port complete");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                                port_busy.set(false);
                            });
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
            k::div(
                "explainer-banner",
                vec![k::div(
                    "explainer-banner-body",
                    vec![sk::span_kids(
                        "explainer-banner-text",
                        vec![
                            k::strong("Shadow Port (Read-Only): ".to_string()),
                            sk::text(
                                "one-shot catalog & indexer mirror into Monarr with zero writes to legacy apps. ",
                            ),
                            k::strong("Open Transition Studio ->: ".to_string()),
                            sk::text(
                                "guided 4-step migration with hardlink verification, parity scoring, and rollback.",
                            ),
                        ],
                    )],
                )],
            ),
            k::dyn_v(Box::new(move || {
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
                    sk::empty_state(
                        "No companion *arr apps detected online",
                        "Start services locally and click Scan Stack, or expand undetected apps below.",
                    )
                } else {
                    k::div(
                        "auto-grid",
                        online
                            .into_iter()
                            .map(|a| render_arr_app_card(a, true))
                            .collect(),
                    )
                }];
                if !offline.is_empty() {
                    let cnt = offline.len();
                    stack_kids.push(set_kit::details_box(
                        "debug-raw",
                        "",
                        "",
                        "",
                        format!("Show {cnt} undetected companion apps"),
                        vec![sk::el_s(
                            "auto-grid",
                            "margin-top:10px;",
                            offline
                                .into_iter()
                                .map(|a| render_arr_app_card(a, false))
                                .collect(),
                        )],
                    ));
                }
                k::div("stack", stack_kids)
            })),
            k::show_if(
                Box::new(move || !port_out.get().is_null()),
                Box::new(move || render_port_summary(port_out.get())),
            ),
        ],
    );

    k::div(
        "page-wrap",
        vec![onboarding_card, modules_card, discover_card],
    )
}
