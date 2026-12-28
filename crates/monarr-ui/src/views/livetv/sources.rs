use super::kit::{self, CreateIntent};
use super::LiveTvCtx;
use crate::api::{arr_field, b_field, copy_to_clipboard, i_field, s_field, url_encode};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
struct EndpointsState {
    sources: RwSignal<Vec<Value>>,
    sources_loaded: RwSignal<bool>,
    epg_sources: RwSignal<Vec<Value>>,
    profiles: RwSignal<Vec<Value>>,
    stream_profiles: RwSignal<Vec<Value>>,
    clients: RwSignal<Vec<Value>>,
    selected_client_id: RwSignal<String>,
    endpoints_preview: RwSignal<Value>,
    revealed_secret: RwSignal<Option<Value>>,
    copied_key: RwSignal<String>,
    show_wizard: RwSignal<bool>,
    wizard_manual: RwSignal<bool>,
    show_add_src: RwSignal<bool>,
    show_add_epg: RwSignal<bool>,
    show_add_prof: RwSignal<bool>,
    show_add_client: RwSignal<bool>,
    syncing_src: RwSignal<Option<String>>,
    syncing_epg: RwSignal<Option<String>>,
    err_msg: RwSignal<String>,
    src_name: RwSignal<String>,
    src_kind: RwSignal<String>,
    src_url: RwSignal<String>,
    src_user: RwSignal<String>,
    src_pass: RwSignal<String>,
    src_conns: RwSignal<String>,
    src_private_ip: RwSignal<bool>,
    epg_name: RwSignal<String>,
    epg_kind: RwSignal<String>,
    epg_source_id: RwSignal<String>,
    epg_url: RwSignal<String>,
    epg_private_ip: RwSignal<bool>,
    epg_matched_only: RwSignal<bool>,
    prof_intent: CreateIntent,
    prof_name: RwSignal<String>,
    prof_desc: RwSignal<String>,
    prof_tuner_cap: RwSignal<String>,
    prof_sp_id: RwSignal<String>,
    prof_hdhr_default: RwSignal<bool>,
    cl_intent: CreateIntent,
    cl_name: RwSignal<String>,
    cl_profile: RwSignal<String>,
    cl_xc_user: RwSignal<String>,
    cl_max_streams: RwSignal<String>,
    cl_cidrs: RwSignal<String>,
    cl_hdhr: RwSignal<bool>,
    cl_m3u: RwSignal<bool>,
    cl_xc: RwSignal<bool>,
    cl_adult: RwSignal<bool>,
}

impl EndpointsState {
    fn new() -> Self {
        Self {
            sources: dom::sig_vals(),
            sources_loaded: dom::sig_bool(false),
            epg_sources: dom::sig_vals(),
            profiles: dom::sig_vals(),
            stream_profiles: dom::sig_vals(),
            clients: dom::sig_vals(),
            selected_client_id: dom::sig_str(""),
            endpoints_preview: dom::sig_null(),
            revealed_secret: RwSignal::new(None),
            copied_key: dom::sig_str(""),
            show_wizard: dom::sig_bool(false),
            wizard_manual: dom::sig_bool(false),
            show_add_src: dom::sig_bool(false),
            show_add_epg: dom::sig_bool(false),
            show_add_prof: dom::sig_bool(false),
            show_add_client: dom::sig_bool(false),
            syncing_src: dom::sig_opt_str(),
            syncing_epg: dom::sig_opt_str(),
            err_msg: dom::sig_str(""),
            src_name: dom::sig_str(""),
            src_kind: dom::sig_str("m3u"),
            src_url: dom::sig_str(""),
            src_user: dom::sig_str(""),
            src_pass: dom::sig_str(""),
            src_conns: dom::sig_str("2"),
            src_private_ip: dom::sig_bool(false),
            epg_name: dom::sig_str(""),
            epg_kind: dom::sig_str("xmltv_url"),
            epg_source_id: dom::sig_str(""),
            epg_url: dom::sig_str(""),
            epg_private_ip: dom::sig_bool(false),
            epg_matched_only: dom::sig_bool(true),
            prof_intent: CreateIntent::new(),
            prof_name: dom::sig_str(""),
            prof_desc: dom::sig_str(""),
            prof_tuner_cap: dom::sig_str("4"),
            prof_sp_id: dom::sig_str(""),
            prof_hdhr_default: dom::sig_bool(false),
            cl_intent: CreateIntent::new(),
            cl_name: dom::sig_str(""),
            cl_profile: dom::sig_str(""),
            cl_xc_user: dom::sig_str(""),
            cl_max_streams: dom::sig_str("2"),
            cl_cidrs: dom::sig_str(""),
            cl_hdhr: dom::sig_bool(true),
            cl_m3u: dom::sig_bool(true),
            cl_xc: dom::sig_bool(true),
            cl_adult: dom::sig_bool(false),
        }
    }
}

#[inline(never)]
pub(crate) fn view(ctx: LiveTvCtx) -> AnyView {
    let app = ctx.app;
    let ep = EndpointsState::new();
    let g_src = crate::components::dom::sig_u64(0);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        ep.err_msg.set(String::new());
        let sg = g_src.get_untracked().wrapping_add(1);
        g_src.set(sg);
        kit::fetch_json_gen(
            g_src,
            sg,
            "/api/v1/livetv/sources".into(),
            Box::new(move |v| {
                let list = arr_field(&v, &["sources", "items"]).to_vec();
                let is_empty = list.is_empty();
                let _ = ep.sources.try_set(list);
                let _ = ep.sources_loaded.try_set(true);
                if is_empty && ep.wizard_manual.try_get_untracked() == Some(false) {
                    let _ = ep.show_wizard.try_set(true);
                }
                ctx.mark_loaded();
            }),
            Box::new(move |st, msg| {
                if st != 503 {
                    let _ = ep.err_msg.try_set(crate::api::sbuf!(
                        "Could not load sources (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );
        kit::fetch_json(
            "/api/v1/livetv/epg/sources".into(),
            Box::new(move |v| {
                let _ = ep
                    .epg_sources
                    .try_set(arr_field(&v, &["epg_sources", "sources", "items"]).to_vec());
            }),
            Some(Box::new(move |st, msg| {
                if st != 503 {
                    let _ = ep.err_msg.try_set(crate::api::sbuf!(
                        "Could not load guide sources (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            })),
        );
        kit::fetch_json(
            "/api/v1/livetv/profiles".into(),
            Box::new(move |v| {
                let _ = ep
                    .profiles
                    .try_set(arr_field(&v, &["profiles", "items"]).to_vec());
            }),
            None,
        );
        kit::fetch_json(
            "/api/v1/livetv/stream-profiles".into(),
            Box::new(move |v| {
                let _ = ep
                    .stream_profiles
                    .try_set(arr_field(&v, &["stream_profiles", "profiles", "items"]).to_vec());
            }),
            None,
        );
        kit::fetch_json(
            "/api/v1/livetv/clients".into(),
            Box::new(move |v| {
                let list = arr_field(&v, &["clients", "items"]).to_vec();
                let Some(selected) = ep.selected_client_id.try_get_untracked() else {
                    return;
                };
                let exists =
                    !selected.is_empty() && list.iter().any(|c| s_field(c, &["id"]) == selected);
                if !exists {
                    let next = list
                        .first()
                        .map(|first| s_field(first, &["id"]).to_string())
                        .unwrap_or_default();
                    ep.selected_client_id.set(next);
                }
                let _ = ep.clients.try_set(list);
            }),
            None,
        );
    }));

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let cid = ep.selected_client_id.get();
        let origin = kit::current_origin();
        let mut url = crate::api::fmt_pre(
            "/api/v1/livetv/endpoints/preview?base_url=",
            &url_encode(&origin),
        );
        if !cid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&client_id=", &url_encode(&cid)));
        }
        kit::fetch_json(
            url,
            Box::new(move |v| {
                let _ = ep.endpoints_preview.try_set(v);
            }),
            None,
        );
    }));

    let headline = k::dyn_v(Box::new(move || {
        let s_n = ep.sources.with(|l| l.len());
        let e_n = ep.epg_sources.with(|l| l.len());
        let p_n = ep.profiles.with(|l| l.len());
        let c_n = ep.clients.with(|l| l.len());
        if !ep.sources_loaded.get() && s_n == 0 {
            return dom::empty();
        }
        if s_n == 0 {
            return dom::h2_cls(
                "workspace-title headline",
                vec![dom::text("Connect your first TV provider.")],
            );
        }
        dom::h2_cls(
            "workspace-title headline",
            vec![
                dom::text_s(crate::api::sbuf!(
                    s_n,
                    " provider",
                    if s_n == 1 { "" } else { "s" },
                    "."
                )),
                dom::span_t(
                    "quiet",
                    crate::api::sbuf!(
                        " ",
                        e_n,
                        " guide sources · ",
                        p_n,
                        " profiles · ",
                        c_n,
                        " client tokens."
                    ),
                ),
            ],
        )
    }));

    let heading_bar = kit::view_head(
        headline,
        vec![dom::btn_dyn(
            move || {
                if ep.show_wizard.get() {
                    "btn sm primary"
                } else {
                    "btn sm"
                }
            },
            move || false,
            move || {
                if ep.show_wizard.get() {
                    "Close setup"
                } else {
                    "Set up a provider"
                }
                .to_string()
            },
            move || {
                ep.wizard_manual.set(true);
                ep.show_wizard.update(|v| *v = !*v);
            },
        )],
    );

    let err_view = k::show_if(
        Box::new(move || !ep.err_msg.get().is_empty()),
        Box::new(move || {
            kit::error_banner(
                ep.err_msg.get(),
                Box::new(move || {
                    ep.err_msg.set(String::new());
                    app.trigger_refresh();
                }),
            )
        }),
    );

    let secret_modal = k::show_if(
        Box::new(move || ep.revealed_secret.get().is_some()),
        Box::new(move || {
            let sec = ep.revealed_secret.get().unwrap_or(Value::Null);
            let raw_tok = s_field(&sec, &["token", "raw_token", "client_token"]).to_string();
            let xc_u = s_field(&sec, &["xc_username"]).to_string();
            let xc_p = s_field(&sec, &["xc_password", "raw_xc_password"]).to_string();
            let mut body = vec![crate::components::dom::div_s(
                "banner warn",
                "This secret will never be shown again after closing this dialog.",
            )];
            if !raw_tok.is_empty() {
                let tok_c = raw_tok.clone();
                body.push(crate::components::dom::el2(
                    "lt-form-block stack g-6",
                    crate::components::dom::el2(
                        "lt-detail-head",
                        crate::components::dom::span_s(
                            "field-label",
                            "Stream Token (HDHR / M3U / Guide)",
                        ),
                        k::btn(
                            "btn xs primary",
                            "Copy token",
                            Box::new(move || copy_to_clipboard(app, &tok_c, "Token copied")),
                        ),
                    ),
                    dom::div_t("endpoint-url mono sensitive-text", raw_tok),
                ));
            }
            if !xc_p.is_empty() {
                let p_c = xc_p.clone();
                body.push(crate::components::dom::el2(
                    "lt-form-block stack g-6",
                    crate::components::dom::el2(
                        "lt-detail-head",
                        dom::span_t(
                            "field-label",
                            crate::api::fmt_wrap("Xtream Password (", &xc_u, ")"),
                        ),
                        k::btn(
                            "btn xs primary",
                            "Copy password",
                            Box::new(move || copy_to_clipboard(app, &p_c, "Password copied")),
                        ),
                    ),
                    dom::div_t("endpoint-url mono sensitive-text", xc_p),
                ));
            }
            kit::reveal_modal(ep.revealed_secret, body)
        }),
    );

    dom::el(
        "stack lt-view-stack",
        vec![
            heading_bar,
            err_view,
            onboarding_wizard(app, ep),
            dom::details_box_open(
                "card stack g-12",
                "card-title",
                false,
                dom::text("Client links for Plex, Jellyfin and TV apps"),
                vec![endpoints_card(app, ep)],
            ),
            dom::details_box_open(
                "card stack g-12",
                "card-title",
                false,
                dom::text("Manage providers, guide sources, channel profiles and client access"),
                vec![crate::components::dom::el4(
                    "lt-sources-grid",
                    providers_card(app, ep),
                    epg_sources_card(app, ep),
                    profiles_card(app, ep),
                    clients_card(app, ep),
                )],
            ),
            secret_modal,
        ],
    )
}

fn endpoints_card(app: AppState, ep: EndpointsState) -> AnyView {
    kit::card(vec![
        kit::section_head(
            "Client link templates",
            "Replace <CLIENT_TOKEN> or the shortened token (ending in …) with your full client token before connecting. Create a token under Client access.".into(),
            vec![kit::select_aria(
                "input-sm",
                "Select client credential",
                ep.selected_client_id,
                None,
                Box::new(move || {
                    let mut opts = vec![(String::new(), "Show token placeholder".to_string())];
                    for c in ep.clients.get() {
                        opts.push((
                            s_field(&c, &["id"]).to_string(),
                            crate::api::sbuf!(
                                s_field(&c, &["name"]),
                                " (",
                                s_field(&c, &["token_prefix"]),
                                "…)"
                            ),
                        ));
                    }
                    opts
                }),
            )],
        ),
        k::dyn_v(Box::new(move || {
            let prev = ep.endpoints_preview.get();
            let origin = kit::current_origin();
            let pick = |keys: &[&str], fallback: String| {
                let s = s_field(&prev, keys);
                if s.is_empty() {
                    fallback
                } else {
                    s.to_string()
                }
            };
            let hdhr = pick(
                &["hdhr_url", "hdhr_base_url", "hdhr"],
                crate::api::fmt_suf(&origin, "/hdhr/<CLIENT_TOKEN>"),
            );
            let m3u = pick(
                &["m3u_url", "playlist_url", "m3u"],
                crate::api::fmt_suf(&origin, "/livetv/m3u/<CLIENT_TOKEN>"),
            );
            let xmltv = pick(
                &["epg_url", "xmltv_url", "epg"],
                crate::api::fmt_suf(&origin, "/livetv/epg/<CLIENT_TOKEN>.xml"),
            );
            let xc = pick(
                &["xc_url", "xtream_url", "xc_server_url", "xc"],
                crate::api::fmt_suf(&origin, "/xc"),
            );
            let dev_id = s_field(&prev, &["hdhr_device_id", "device_id"]).to_string();

            let cards: Vec<AnyView> = [
                (
                    "hdhr",
                    "Plex / Jellyfin Tuner",
                    "Add as HDHomeRun network tuner",
                    hdhr,
                ),
                ("m3u", "M3U Playlist", "Standard channel playlist feed", m3u),
                (
                    "xmltv",
                    "XMLTV Guide",
                    "Program guide (.xml / .xml.gz)",
                    xmltv,
                ),
                (
                    "xc",
                    "Xtream Codes Server",
                    "TiviMate, Sparkle TV, Kodi",
                    xc,
                ),
            ]
            .into_iter()
            .map(|(k_id, title, sub, url)| {
                let url_copy = url.clone();
                let k_chk = k_id;
                let k_set = k_id;
                crate::components::dom::el2(
                    "lt-endpoint-card",
                    crate::components::dom::el2(
                        "lt-detail-head",
                        crate::components::dom::el2(
                            "mw-0",
                            dom::strong_t(title.into()),
                            dom::div_t("field-hint", sub.into()),
                        ),
                        dom::btn_dyn(
                            move || {
                                if ep.copied_key.get() == k_chk {
                                    "btn xs primary"
                                } else {
                                    "btn xs"
                                }
                            },
                            move || false,
                            move || {
                                if ep.copied_key.get() == k_chk {
                                    "Copied"
                                } else {
                                    if k_chk == "xc" { "Copy server URL" } else { "Copy template" }
                                }
                                .to_string()
                            },
                            move || {
                                copy_to_clipboard(
                                    app,
                                    &url_copy,
                                    crate::api::fmt_wrap("Copied ", title, if k_chk == "xc" { " URL" } else { " template. Insert your full token." }),
                                );
                                ep.copied_key.set(k_set.into());
                            },
                        ),
                    ),
                    crate::components::dom::el1("endpoint-url mono", kit::sens(url)),
                )
            })
            .collect();

            let mut kids = Vec::new();
            if !dev_id.is_empty() {
                kids.push(dom::span_t(
                    "badge mono",
                    crate::api::fmt_pre("Device ID: ", &dev_id),
                ));
            }
            kids.push(dom::el("lt-endpoints-grid", cards));
            dom::el("stack g-10", kids)
        })),
    ])
}

fn providers_card(app: AppState, ep: EndpointsState) -> AnyView {
    kit::card(vec![
        k::dyn_v(Box::new(move || {
            let cnt = ep.sources.with(|l| l.len());
            kit::section_head(
                "IPTV Sources",
                if cnt == 0 {
                    String::new()
                } else {
                    cnt.to_string()
                },
                vec![k::btn(
                    "btn xs",
                    "+ Add",
                    Box::new(move || ep.show_add_src.update(|v| *v = !*v)),
                )],
            )
        })),
        k::show_if(
            Box::new(move || ep.show_add_src.get()),
            Box::new(move || {
                crate::components::dom::el4(
                    "lt-form-block stack g-10",
                    kit::two_col(
                        kit::field("Name", kit::text_inp("", "e.g. Main IPTV", ep.src_name)),
                        k::select(
                            "Type",
                            ep.src_kind,
                            &[
                                ("m3u", "M3U / M3U8"),
                                ("xtream", "Xtream Codes"),
                                ("custom", "Custom"),
                            ],
                        ),
                    ),
                    kit::field(
                        "Provider URL (sealed in vault)",
                        kit::input_ac(kit::Inp {
                            ty: "url",
                            cls: "",
                            ph: "https://provider.example/get.php?…",
                            ac: "off",
                            min: "",
                            max: "",
                            step: "",
                            sig: ep.src_url,
                            on_extra: None,
                        }),
                    ),
                    k::show_if(
                        Box::new(move || ep.src_kind.get() == "xtream"),
                        Box::new(move || {
                            kit::two_col(
                                kit::field(
                                    "Username",
                                    kit::input_ac(kit::Inp {
                                        ty: "text",
                                        cls: "",
                                        ph: "",
                                        ac: "off",
                                        min: "",
                                        max: "",
                                        step: "",
                                        sig: ep.src_user,
                                        on_extra: None,
                                    }),
                                ),
                                kit::field(
                                    "Password",
                                    kit::input_ac(kit::Inp {
                                        ty: "password",
                                        cls: "",
                                        ph: "Write-only",
                                        ac: "new-password",
                                        min: "",
                                        max: "",
                                        step: "",
                                        sig: ep.src_pass,
                                        on_extra: None,
                                    }),
                                ),
                            )
                        }),
                    ),
                    crate::components::dom::el2(
                        "lt-composer-foot",
                        crate::components::dom::el3(
                            "flex wrap g-10",
                            kit::field(
                                "Max connections",
                                kit::num_inp("input-sm", "2", "1", "64", "1", ep.src_conns),
                            ),
                            k::check(
                                "Allow connections to private network addresses",
                                ep.src_private_ip,
                            ),
                            k::show_if(
                                Box::new(move || ep.src_private_ip.get()),
                                Box::new(|| {
                                    crate::components::dom::badge_s(
                                        "warn",
                                        "Use only with sources on a network you trust.",
                                    )
                                }),
                            ),
                        ),
                        crate::components::dom::el2(
                            "flex g-6",
                            k::btn(
                                "btn sm ghost",
                                "Cancel",
                                Box::new(move || ep.show_add_src.set(false)),
                            ),
                            k::btn(
                                "btn sm primary",
                                "Save Source",
                                Box::new(move || {
                                    let name = ep.src_name.get_untracked().trim().to_string();
                                    let url = ep.src_url.get_untracked().trim().to_string();
                                    if name.is_empty() || url.is_empty() {
                                        app.toast("warn", "Enter both a name and URL.");
                                        return;
                                    }
                                    let user = ep.src_user.get_untracked();
                                    let pass = ep.src_pass.get_untracked();
                                    let conns = ep
                                        .src_conns
                                        .get_untracked()
                                        .parse::<i64>()
                                        .unwrap_or(1)
                                        .max(1);
                                    kit::run_api(
                                        app,
                                        "POST",
                                        "/api/v1/livetv/sources".into(),
                                        json!({
                                            "name": name,
                                            "kind": ep.src_kind.get_untracked(),
                                            "url": url,
                                            "username": if user.is_empty() { Value::Null } else { json!(user) },
                                            "password": if pass.is_empty() { Value::Null } else { json!(pass) },
                                            "max_connections": conns,
                                            "allow_private_ip": ep.src_private_ip.get_untracked(),
                                            "enabled": true,
                                        }),
                                        "Source saved to vault",
                                        "Could not save source",
                                        true,
                                        Some(Box::new(move |_| {
                                            let _ = ep.src_name.try_set(String::new());
                                            let _ = ep.src_url.try_set(String::new());
                                            let _ = ep.src_user.try_set(String::new());
                                            let _ = ep.src_pass.try_set(String::new());
                                            let _ = ep.src_private_ip.try_set(false);
                                            let _ = ep.show_add_src.try_set(false);
                                        })),
                                        None,
                                    );
                                }),
                            ),
                        ),
                    ),
                )
            }),
        ),
        k::dyn_v(Box::new(move || {
            let list = ep.sources.get();
            if list.is_empty() {
                return crate::components::dom::div_s(
                    "field-hint",
                    "No IPTV sources configured yet.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|s| {
                    let id = s_field(&s, &["id"]).to_string();
                    let id_sync = id.clone();
                    let id_cmp = id.clone();
                    let id_del = id;
                    let name = s_field(&s, &["name"]).to_string();
                    let name_del = name.clone();
                    let kind = s_field(&s, &["kind"]).to_ascii_uppercase();
                    let host = s_field(&s, &["host_hint"]).to_string();
                    let priv_ip = b_field(&s, &["allow_private_ip"]);
                    let mut badges = vec![
                        kit::strong_sens(name),
                        dom::span_t("badge mono", kind),
                        crate::components::dom::badge_s("info", "Vault Sealed"),
                    ];
                    if priv_ip {
                        badges.push(crate::components::dom::badge_s("warn", "LAN IP Caution"));
                    }
                    crate::components::dom::el2(
                        "lt-list-row",
                        crate::components::dom::el2(
                            "lt-list-main",
                            dom::el("flex wrap g-6", badges),
                            dom::span_t("sensitive-text field-hint mono trunc", host),
                        ),
                        crate::components::dom::el2(
                            "lt-list-actions",
                            kit::btn_d(
                                "btn xs",
                                "Sync".to_string(),
                                Box::new(move || {
                                    ep.syncing_src.get().as_deref() == Some(id_cmp.as_str())
                                }),
                                Box::new(move || {
                                    let sid = id_sync.clone();
                                    ep.syncing_src.set(Some(sid.clone()));
                                    kit::run_api(
                                        app,
                                        "POST",
                                        crate::api::fmt_wrap(
                                            "/api/v1/livetv/sources/",
                                            &url_encode(&sid),
                                            "/sync",
                                        ),
                                        json!({}),
                                        "Source synced",
                                        "Sync failed",
                                        true,
                                        None,
                                        Some(Box::new(move || {
                                            let _ = ep.syncing_src.try_set(None);
                                        })),
                                    );
                                }),
                            ),
                            k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    kit::ask_danger(
                                        app,
                                        "Delete IPTV source?",
                                        name_del.clone(),
                                        "Removes this source and its vaulted credentials.".into(),
                                        "Delete source",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/sources/",
                                            &url_encode(&id_del),
                                        ),
                                        "DELETE",
                                        json!({}),
                                        "Source deleted",
                                    );
                                }),
                            ),
                        ),
                    )
                })
                .collect();
            dom::el("lt-list", rows)
        })),
    ])
}

fn epg_sources_card(app: AppState, ep: EndpointsState) -> AnyView {
    kit::card(vec![
        k::dyn_v(Box::new(move || {
            let cnt = ep.epg_sources.with(|l| l.len());
            kit::section_head(
                "Guide Sources (EPG)",
                if cnt == 0 {
                    String::new()
                } else {
                    cnt.to_string()
                },
                vec![k::btn(
                    "btn xs",
                    "+ Add",
                    Box::new(move || ep.show_add_epg.update(|v| *v = !*v)),
                )],
            )
        })),
        k::show_if(
            Box::new(move || ep.show_add_epg.get()),
            Box::new(move || {
                crate::components::dom::el4(
                    "lt-form-block stack g-10",
                    kit::two_col(
                        kit::field("Name", kit::text_inp("", "e.g. US XMLTV", ep.epg_name)),
                        k::select(
                            "Type",
                            ep.epg_kind,
                            &[
                                ("xmltv_url", "XMLTV URL (.xml / .gz)"),
                                ("xtream_epg", "Xtream EPG"),
                                ("schedules_direct", "Schedules Direct"),
                            ],
                        ),
                    ),
                    k::show_if(
                        Box::new(move || ep.epg_kind.get() == "xtream_epg"),
                        Box::new(move || {
                            kit::field(
                                "Parent IPTV Provider",
                                kit::select_aria(
                                    "",
                                    "Parent provider",
                                    ep.epg_source_id,
                                    None,
                                    kit::named_options(ep.sources, "Select provider…", usize::MAX),
                                ),
                            )
                        }),
                    ),
                    kit::field(
                        "Guide URL (sealed in vault)",
                        kit::input_ac(kit::Inp {
                            ty: "url",
                            cls: "",
                            ph: "https://epg.example/guide.xml.gz",
                            ac: "off",
                            min: "",
                            max: "",
                            step: "",
                            sig: ep.epg_url,
                            on_extra: None,
                        }),
                    ),
                    crate::components::dom::el2(
                        "lt-composer-foot",
                        crate::components::dom::el3(
                            "flex wrap g-10",
                            k::check("Matched channels only", ep.epg_matched_only),
                            k::check(
                                "Allow connections to private network addresses",
                                ep.epg_private_ip,
                            ),
                            k::show_if(
                                Box::new(move || ep.epg_private_ip.get()),
                                Box::new(|| {
                                    crate::components::dom::badge_s("warn", "SSRF Caution")
                                }),
                            ),
                        ),
                        crate::components::dom::el2(
                            "flex g-6",
                            k::btn(
                                "btn sm ghost",
                                "Cancel",
                                Box::new(move || ep.show_add_epg.set(false)),
                            ),
                            k::btn(
                                "btn sm primary",
                                "Save Guide Source",
                                Box::new(move || {
                                    let n = ep.epg_name.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter a guide source name.");
                                        return;
                                    }
                                    let ek = ep.epg_kind.get_untracked();
                                    let sid = ep.epg_source_id.get_untracked();
                                    let url_in = ep.epg_url.get_untracked().trim().to_string();
                                    if ek == "xmltv_url"
                                        && !(url_in.starts_with("http://")
                                            || url_in.starts_with("https://"))
                                    {
                                        app.toast(
                                            "warn",
                                            "Enter a valid http:// or https:// XMLTV URL.",
                                        );
                                        return;
                                    }
                                    if ek == "xtream_epg" && sid.is_empty() {
                                        app.toast("warn", "Select a parent Xtream source.");
                                        return;
                                    }
                                    kit::run_api(
                                        app,
                                        "POST",
                                        "/api/v1/livetv/epg/sources".into(),
                                        json!({
                                            "name": n,
                                            "kind": ek,
                                            "source_id": if sid.is_empty() { Value::Null } else { json!(sid) },
                                            "url": url_in,
                                            "ingest_matched_only": ep.epg_matched_only.get_untracked(),
                                            "allow_private_ip": ep.epg_private_ip.get_untracked(),
                                            "enabled": true,
                                        }),
                                        "Guide source saved",
                                        "Save failed",
                                        true,
                                        Some(Box::new(move |_| {
                                            let _ = ep.epg_name.try_set(String::new());
                                            let _ = ep.epg_url.try_set(String::new());
                                            let _ = ep.epg_private_ip.try_set(false);
                                            let _ = ep.show_add_epg.try_set(false);
                                        })),
                                        None,
                                    );
                                }),
                            ),
                        ),
                    ),
                )
            }),
        ),
        k::dyn_v(Box::new(move || {
            let list = ep.epg_sources.get();
            if list.is_empty() {
                return crate::components::dom::div_s(
                    "field-hint",
                    "No guide sources configured yet.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|es| {
                    let id = s_field(&es, &["id"]).to_string();
                    let id_sync = id.clone();
                    let id_cmp = id.clone();
                    let id_del = id;
                    let name = s_field(&es, &["name"]).to_string();
                    let name_del = name.clone();
                    let hint = s_field(&es, &["url_hint"]).to_string();
                    let progs = i_field(&es, &["last_programme_count"]);
                    let chs = i_field(&es, &["last_channel_count"]);
                    let priv_ip = b_field(&es, &["allow_private_ip"]);
                    let mut badges = vec![
                        kit::strong_sens(name),
                        dom::span_t(
                            "badge mono",
                            crate::api::sbuf!(chs, " ch · ", progs, " shows"),
                        ),
                    ];
                    if priv_ip {
                        badges.push(crate::components::dom::badge_s("warn", "LAN IP"));
                    }
                    crate::components::dom::el2("lt-list-row", crate::components::dom::el2("lt-list-main", dom::el("flex wrap g-6", badges), dom::span_t("sensitive-text field-hint mono trunc", hint)), crate::components::dom::el2("lt-list-actions", kit::btn_d(
                                        "btn xs",
                                        "Sync".to_string(),
                                        Box::new(move || ep.syncing_epg.get().as_deref() == Some(id_cmp.as_str())),
                                        Box::new(move || {
                                            let eid = id_sync.clone();
                                            ep.syncing_epg.set(Some(eid.clone()));
                                            kit::run_api(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap("/api/v1/livetv/epg/sources/", &url_encode(&eid), "/sync"),
                                                json!({}),
                                                "Guide synced",
                                                "Sync failed",
                                                true,
                                                None,
                                                Some(Box::new(move || {
                                                    let _ = ep.syncing_epg.try_set(None);
                                                })),
                                            );
                                        }),
                                    ), k::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            app.confirm_delete(
                                                "Delete guide source?",
                                                name_del.clone(),
                                                "Removes this guide source and clears its imported listings.".into(),
                                                "Delete guide source",
                                                crate::api::fmt_pre("/api/v1/livetv/epg/sources/", &url_encode(&id_del)),
                                                "Guide source deleted",
                                            );
                                        }),
                                    )))
                })
                .collect();
            dom::el("lt-list", rows)
        })),
    ])
}

fn profiles_card(app: AppState, ep: EndpointsState) -> AnyView {
    kit::card(vec![
        k::dyn_v(Box::new(move || {
            let cnt = ep.profiles.with(|l| l.len());
            kit::section_head(
                "Channel Profiles",
                if cnt == 0 {
                    String::new()
                } else {
                    cnt.to_string()
                },
                vec![k::btn(
                    "btn xs",
                    "+ Add",
                    Box::new(move || ep.show_add_prof.update(|v| *v = !*v)),
                )],
            )
        })),
        k::show_if(
            Box::new(move || {
                ep.profiles.get().iter().any(|p| {
                    i_field(p, &["channel_count", "channels_count"]) > 480
                        || b_field(p, &["plex_channel_limit_warning", "exceeds_plex_limit"])
                })
            }),
            Box::new(|| {
                crate::components::dom::el2(
                    "banner warn",
                    crate::components::dom::badge_s("warn", "Plex 480-channel limit"),
                    crate::components::dom::span_s(
                        "",
                        "One or more profiles exceed Plex DVR's 480-channel lineup cap.",
                    ),
                )
            }),
        ),
        k::show_if(
            Box::new(move || ep.show_add_prof.get()),
            Box::new(move || {
                crate::components::dom::el3(
                    "lt-form-block stack g-10",
                    kit::two_col(
                        kit::field(
                            "Profile Name",
                            kit::text_inp("", "e.g. Plex Living Room", ep.prof_name),
                        ),
                        kit::field(
                            "Tuner Cap",
                            kit::num_inp("", "4", "1", "64", "1", ep.prof_tuner_cap),
                        ),
                    ),
                    kit::two_col(
                        kit::field(
                            "Default Stream Profile",
                            kit::select_aria(
                                "",
                                "Default stream profile",
                                ep.prof_sp_id,
                                None,
                                Box::new(move || {
                                    let mut opts =
                                        vec![(String::new(), "Global default".to_string())];
                                    for sp in ep.stream_profiles.get() {
                                        opts.push((
                                            s_field(&sp, &["id"]).to_string(),
                                            crate::api::sbuf!(
                                                s_field(&sp, &["name"]),
                                                " (",
                                                s_field(&sp, &["kind"]),
                                                ")"
                                            ),
                                        ));
                                    }
                                    opts
                                }),
                            ),
                        ),
                        kit::field("Notes", kit::text_inp("", "Optional", ep.prof_desc)),
                    ),
                    crate::components::dom::el2(
                        "lt-composer-foot",
                        k::check("Default HDHomeRun profile", ep.prof_hdhr_default),
                        crate::components::dom::el2(
                            "flex g-6",
                            k::btn(
                                "btn sm ghost",
                                "Cancel",
                                Box::new(move || ep.show_add_prof.set(false)),
                            ),
                            dom::btn_busy(
                                "btn sm primary",
                                "Create Profile",
                                ep.prof_intent.busy,
                                move || {
                                    if ep.prof_intent.busy.get_untracked() {
                                        return;
                                    }
                                    let n = ep.prof_name.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter a profile name.");
                                        return;
                                    }
                                    let desc = ep.prof_desc.get_untracked();
                                    let sp = ep.prof_sp_id.get_untracked();
                                    ep.prof_intent.busy.set(true);
                                    kit::run_api(
                                                app,
                                                "POST",
                                                "/api/v1/livetv/profiles".into(),
                                                ep.prof_intent.identify(
                                                    "cp-",
                                                    json!({
                                                        "name": n,
                                                        "description": if desc.is_empty() { Value::Null } else { json!(desc) },
                                                        "default_stream_profile_id": if sp.is_empty() { Value::Null } else { json!(sp) },
                                                        "hdhr_tuner_cap": ep.prof_tuner_cap.get_untracked().parse::<i64>().ok(),
                                                        "is_hdhr_default": ep.prof_hdhr_default.get_untracked(),
                                                    }),
                                                ),
                                                "Profile created",
                                                "Could not create profile",
                                                true,
                                                Some(Box::new(move |_| {
                                                    let _ = ep.prof_intent.retry.try_set(None);
                                                    let _ = ep.prof_name.try_set(String::new());
                                                    let _ = ep.prof_desc.try_set(String::new());
                                                    let _ = ep.show_add_prof.try_set(false);
                                                })),
                                                Some(Box::new(move || {
                                                    let _ = ep.prof_intent.busy.try_set(false);
                                                })),
                                            );
                                },
                            ),
                        ),
                    ),
                )
            }),
        ),
        k::dyn_v(Box::new(move || {
            let list = ep.profiles.get();
            if list.is_empty() {
                return crate::components::dom::div_s("field-hint", "No channel profiles yet.");
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|p| {
                    let id = s_field(&p, &["id"]).to_string();
                    let name = s_field(&p, &["name"]).to_string();
                    let name_del = name.clone();
                    let cnt = i_field(&p, &["channel_count", "channels_count"]);
                    let cap = i_field(&p, &["hdhr_tuner_cap"]);
                    let is_def = b_field(&p, &["is_hdhr_default"]);
                    let warn_480 = cnt > 480
                        || b_field(&p, &["plex_channel_limit_warning", "exceeds_plex_limit"]);
                    let mut badges = vec![
                        kit::strong_sens(name),
                        dom::span_t("badge mono", crate::api::fmt_suf(&cnt, " ch")),
                    ];
                    if cap > 0 {
                        badges.push(dom::span_t(
                            "badge mono",
                            crate::api::fmt_suf(&cap, " tuners"),
                        ));
                    }
                    if is_def {
                        badges.push(crate::components::dom::badge_s("accent", "Default tuner"));
                    }
                    if warn_480 {
                        badges.push(crate::components::dom::badge_s("warn", ">480 Plex cap"));
                    }
                    crate::components::dom::el2(
                        "lt-list-row",
                        crate::components::dom::el1(
                            "lt-list-main",
                            dom::el("flex wrap g-6", badges),
                        ),
                        crate::components::dom::el1(
                            "lt-list-actions",
                            k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete channel profile?",
                                        name_del.clone(),
                                        "Deletes this lineup profile and its tuner endpoint."
                                            .into(),
                                        "Delete profile",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/profiles/",
                                            &url_encode(&id),
                                        ),
                                        "Profile deleted",
                                    );
                                }),
                            ),
                        ),
                    )
                })
                .collect();
            dom::el("lt-list", rows)
        })),
        k::dyn_v(Box::new(move || {
            let sps = ep.stream_profiles.get();
            if sps.is_empty() {
                return dom::empty();
            }
            let mut kids = vec![crate::components::dom::span_s(
                "field-hint",
                "Stream profiles:",
            )];
            for sp in sps {
                kids.push(dom::span_t(
                    "badge mono",
                    crate::api::sbuf!(
                        s_field(&sp, &["name"]),
                        " · ",
                        s_field(&sp, &["kind"]),
                        "/",
                        s_field(&sp, &["output_format"])
                    ),
                ));
            }
            dom::el("flex wrap g-6", kids)
        })),
    ])
}

fn clients_card(app: AppState, ep: EndpointsState) -> AnyView {
    let rotate_target = crate::components::dom::sig_opt_val();
    let rotate_busy = dom::sig_bool(false);

    let card = kit::card(vec![
        k::dyn_v(Box::new(move || {
            let cnt = ep.clients.with(|l| l.len());
            kit::section_head(
                "Client Credentials",
                if cnt == 0 {
                    String::new()
                } else {
                    cnt.to_string()
                },
                vec![k::btn(
                    "btn xs",
                    "+ Issue Token",
                    Box::new(move || ep.show_add_client.update(|v| *v = !*v)),
                )],
            )
        })),
        k::show_if(
            Box::new(move || ep.show_add_client.get()),
            Box::new(move || {
                crate::components::dom::el3(
                    "lt-form-block stack g-10",
                    kit::two_col(
                        kit::field(
                            "Client Label",
                            kit::text_inp("", "e.g. Living Room Apple TV", ep.cl_name),
                        ),
                        kit::field(
                            "Channel Profile",
                            kit::select_aria(
                                "",
                                "Client channel profile",
                                ep.cl_profile,
                                None,
                                kit::named_options(ep.profiles, "All channels", usize::MAX),
                            ),
                        ),
                    ),
                    crate::components::dom::el3(
                        "lt-form-grid three",
                        kit::field("XC Username", kit::text_inp("", "optional", ep.cl_xc_user)),
                        kit::field(
                            "Max Streams",
                            kit::num_inp("", "2", "1", "32", "1", ep.cl_max_streams),
                        ),
                        kit::field(
                            "Allowed IPs / CIDR",
                            kit::text_inp("mono", "192.168.1.0/24", ep.cl_cidrs),
                        ),
                    ),
                    crate::components::dom::el2(
                        "lt-composer-foot",
                        crate::components::dom::el4(
                            "flex wrap g-10",
                            k::check("HDHR", ep.cl_hdhr),
                            k::check("M3U", ep.cl_m3u),
                            k::check("XC", ep.cl_xc),
                            k::check("Adult", ep.cl_adult),
                        ),
                        crate::components::dom::el2(
                            "flex g-6",
                            k::btn(
                                "btn sm ghost",
                                "Cancel",
                                Box::new(move || ep.show_add_client.set(false)),
                            ),
                            dom::btn_busy(
                                "btn sm primary",
                                "Issue Token",
                                ep.cl_intent.busy,
                                move || {
                                    if ep.cl_intent.busy.get_untracked() {
                                        return;
                                    }
                                    let n = ep.cl_name.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter a client label.");
                                        return;
                                    }
                                    let cidrs: Vec<String> = ep
                                        .cl_cidrs
                                        .get_untracked()
                                        .split(',')
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    if cidrs.iter().any(|net| !kit::valid_client_network(net)) {
                                        app.toast(
                                            "warn",
                                            "Enter valid IP addresses or CIDR networks.",
                                        );
                                        return;
                                    }
                                    let prof = ep.cl_profile.get_untracked();
                                    let xcu = ep.cl_xc_user.get_untracked();
                                    let max_s = ep
                                        .cl_max_streams
                                        .get_untracked()
                                        .parse::<i64>()
                                        .unwrap_or(2)
                                        .max(1);
                                    ep.cl_intent.busy.set(true);
                                    kit::run_api(
                                        app,
                                        "POST",
                                        "/api/v1/livetv/clients".into(),
                                        json!({
                                            "name": n,
                                            "profile_id": if prof.is_empty() { Value::Null } else { json!(prof) },
                                            "xc_username": if xcu.trim().is_empty() { Value::Null } else { json!(xcu.trim()) },
                                            "max_concurrent_streams": max_s,
                                            "allowed_cidrs": cidrs,
                                            "allow_hdhr": ep.cl_hdhr.get_untracked(),
                                            "allow_m3u": ep.cl_m3u.get_untracked(),
                                            "allow_xc": ep.cl_xc.get_untracked(),
                                            "allow_adult_groups": ep.cl_adult.get_untracked(),
                                            "enabled": true,
                                        }),
                                        "Client token issued",
                                        "Could not issue token",
                                        true,
                                        Some(Box::new(move |v| {
                                            let _ = ep.cl_intent.retry.try_set(None);
                                            let _ = ep.cl_name.try_set(String::new());
                                            let _ = ep.cl_xc_user.try_set(String::new());
                                            let _ = ep.cl_cidrs.try_set(String::new());
                                            let _ = ep.show_add_client.try_set(false);
                                            let _ = ep.revealed_secret.try_set(Some(v));
                                        })),
                                        Some(Box::new(move || {
                                            let _ = ep.cl_intent.busy.try_set(false);
                                        })),
                                    );
                                },
                            ),
                        ),
                    ),
                )
            }),
        ),
        k::dyn_v(Box::new(move || {
            let list = ep.clients.get();
            if list.is_empty() {
                return crate::components::dom::div_s("field-hint", "No client tokens issued yet.");
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|c| {
                    let id = s_field(&c, &["id"]).to_string();
                    let id_rot = id.clone();
                    let id_del = id;
                    let name = s_field(&c, &["name"]).to_string();
                    let name_del = name.clone();
                    let name_rot = name.clone();
                    let prefix = s_field(&c, &["token_prefix"]).to_string();
                    let prefix_del = prefix.clone();
                    let xcu = s_field(&c, &["xc_username"]).to_string();
                    let last_ip = s_field(&c, &["last_ip"]).to_string();
                    let max_s = i_field(&c, &["max_concurrent_streams"]);
                    let revoked = !s_field(&c, &["revoked_at"]).is_empty();
                    let mut badges = vec![
                        kit::strong_sens(name),
                        dom::span_kids(
                            "badge mono",
                            vec![kit::sens(crate::api::fmt_suf(&prefix, "…"))],
                        ),
                        dom::span_t("badge mono", crate::api::fmt_pre("max ", &max_s)),
                    ];
                    if !xcu.is_empty() {
                        badges.push(dom::span_kids(
                            "badge",
                            vec![kit::sens(crate::api::fmt_pre("xc:", &xcu))],
                        ));
                    }
                    if revoked {
                        badges.push(crate::components::dom::badge_s("danger", "Revoked"));
                    }
                    let mut main = vec![dom::el("flex wrap g-6", badges)];
                    if !last_ip.is_empty() {
                        main.push(crate::components::dom::el2(
                            "field-hint mono",
                            dom::text("Last IP: "),
                            kit::sens(last_ip),
                        ));
                    }
                    crate::components::dom::el2(
                        "lt-list-row",
                        dom::el("lt-list-main", main),
                        crate::components::dom::el2(
                            "lt-list-actions",
                            k::btn(
                                "btn xs warning",
                                "Rotate",
                                Box::new(move || {
                                    rotate_target
                                        .set(Some(json!({ "id": id_rot, "name": name_rot })));
                                }),
                            ),
                            k::btn(
                                "btn xs danger",
                                "Revoke",
                                Box::new(move || {
                                    kit::ask_danger(
                                        app,
                                        "Revoke client credential?",
                                        name_del.clone(),
                                        crate::api::fmt_wrap(
                                            "Immediately invalidates token ",
                                            &prefix_del,
                                            "… and disconnects players using it.",
                                        ),
                                        "Revoke client",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/clients/",
                                            &url_encode(&id_del),
                                        ),
                                        "DELETE",
                                        json!({}),
                                        "Client revoked",
                                    );
                                }),
                            ),
                        ),
                    )
                })
                .collect();
            dom::el("lt-list", rows)
        })),
    ]);

    let rotate_modal = k::show_if(
        Box::new(move || rotate_target.get().is_some()),
        Box::new(move || {
            let Some(tgt) = rotate_target.get() else {
                return dom::empty();
            };
            let id = s_field(&tgt, &["id"]).to_string();
            let nm = s_field(&tgt, &["name"]).to_string();
            kit::dialog_modal(
                rotate_target,
                "modal-card narrow",
                "Rotate client credentials?".to_string(),
                vec![crate::components::dom::el2("stack g-8", kit::strong_sens(nm), crate::components::dom::p_s("field-hint", "Immediately invalidates the current token and Xtream password. Players must be updated with the new credentials shown once after rotation."))],
                vec![
                    k::btn("btn sm ghost", "Cancel", Box::new(move || rotate_target.set(None))),
                    dom::btn_busy("btn sm danger", "Rotate credentials", rotate_busy, move || {
                        if rotate_busy.get_untracked() || id.is_empty() {
                            return;
                        }
                        rotate_busy.set(true);
                        kit::run_api(
                            app,
                            "POST",
                            crate::api::fmt_wrap("/api/v1/livetv/clients/", &url_encode(&id), "/rotate"),
                            json!({}),
                            "Credentials rotated",
                            "Rotate failed",
                            true,
                            Some(Box::new(move |v| {
                                let _ = rotate_target.try_set(None);
                                let _ = ep.revealed_secret.try_set(Some(v));
                            })),
                            Some(Box::new(move || {
                                let _ = rotate_busy.try_set(false);
                            })),
                        );
                    }),
                ],
            )
        }),
    );

    crate::components::dom::el2("stack g-0", card, rotate_modal)
}

// The importer interprets an empty allowlist as "all groups". Never send
// one for a cleared selection or a selection containing only hidden groups.
fn selected_groups(
    groups: &[Value],
    selected: &BTreeSet<String>,
    hide_adult: bool,
) -> BTreeSet<String> {
    groups
        .iter()
        .filter(|g| !hide_adult || !b_field(g, &["is_adult"]))
        .map(|g| s_field(g, &["name"]))
        .filter(|name| !name.trim().is_empty() && selected.contains(*name))
        .map(str::to_owned)
        .collect()
}

fn can_import_groups(groups: &[Value], allowed: &BTreeSet<String>, allow_ungrouped: bool) -> bool {
    if groups
        .iter()
        .any(|g| !s_field(g, &["name"]).trim().is_empty())
    {
        !allowed.is_empty()
    } else {
        allow_ungrouped
    }
}

fn onboarding_wizard(app: AppState, ep: EndpointsState) -> AnyView {
    let ob_kind = dom::sig_str("xtream");
    let ob_name = dom::sig_str("Main IPTV");
    let ob_url = dom::sig_str("");
    let ob_user = dom::sig_str("");
    let ob_pass = dom::sig_str("");
    let ob_priv = dom::sig_bool(false);
    let ob_busy = dom::sig_bool(false);
    let ob_probe = dom::sig_null();
    let ob_filter = dom::sig_str("");
    let ob_selected = crate::components::dom::sig_set_str();
    let ob_hide_adult = dom::sig_bool(true);
    let ob_sync_vod = dom::sig_bool(true);
    let ob_done = dom::sig_null();
    let ob_generation = dom::sig_u64(0);
    let ob_all_ungrouped = dom::sig_bool(false);
    k::effect(Box::new(move || {
        ob_url.track();
        ob_kind.track();
        ob_user.track();
        ob_pass.track();
        ob_priv.track();
        ob_generation.update(|n| *n = n.wrapping_add(1));
        ob_selected.set(BTreeSet::new());
        ob_filter.set(String::new());
        ob_all_ungrouped.set(false);
        ob_probe.set(Value::Null);
    }));

    // Scrub any leftover one-time credentials immediately when reveal modal closes.
    k::effect(Box::new(move || {
        if ep.revealed_secret.get().is_none() {
            let _ = ob_done.try_update(|v| {
                if let Some(cl) = v.get_mut("client").and_then(Value::as_object_mut) {
                    cl.remove("token_once");
                    cl.remove("xc_password_once");
                }
            });
        }
    }));

    k::show_if(
        Box::new(move || ep.show_wizard.get()),
        Box::new(move || {
            let step_bar = k::dyn_v(Box::new(move || {
                let s = if !ob_done.get().is_null() {
                    3
                } else if !ob_probe.get().is_null() {
                    2
                } else {
                    1
                };
                let c1 = if s == 1 { "active" } else { "done" };
                let c2 = if s == 2 {
                    "active"
                } else if s > 2 {
                    "done"
                } else {
                    ""
                };
                let c3 = if s == 3 { "active" } else { "" };
                view! {
                    <ol class="lt-wizard-steps" aria-label="Setup steps">
                        <li class=c1>"1 · Connect provider"</li>
                        <li class=c2>"2 · Pick categories"</li>
                        <li class=c3>"3 · Ready"</li>
                    </ol>
                }
                .into_any()
            }));

            let probe_btn = kit::btn_d(
                "btn sm primary",
                "Check Provider".to_string(),
                Box::new(move || ob_busy.get()),
                Box::new(move || {
                    let kind = ob_kind.get_untracked();
                    let u = ob_url.get_untracked().trim().to_string();
                    if u.is_empty() {
                        app.toast("warn", "Enter the provider URL first.");
                        return;
                    }
                    if kind == "xtream"
                        && (ob_user.get_untracked().trim().is_empty()
                            || ob_pass.get_untracked().is_empty())
                    {
                        app.toast(
                            "warn",
                            "Enter the username and password from your Xtream Codes provider.",
                        );
                        return;
                    }
                    let generation = ob_generation.get_untracked();
                    ob_busy.set(true);
                    ob_selected.set(BTreeSet::new());
                    ob_all_ungrouped.set(false);
                    ob_probe.set(Value::Null);
                    ob_done.set(Value::Null);
                    let mut payload = json!({
                        "kind": kind,
                        "url": u,
                        "allow_private_ip": ob_priv.get_untracked(),
                    });
                    if kind == "xtream" {
                        payload["server_url"] = json!(u);
                        payload["username"] = json!(ob_user.get_untracked().trim().to_string());
                        payload["password"] = json!(ob_pass.get_untracked().trim().to_string());
                    }
                    kit::run_api(
                        app,
                        "POST",
                        "/api/v1/livetv/sources/probe".into(),
                        payload,
                        "Provider verified",
                        "Could not reach provider",
                        false,
                        Some(Box::new(move |v| {
                            if ob_generation.try_get_untracked() != Some(generation) {
                                return;
                            }
                            let tot = i_field(&v, &["total_live_streams"]);
                            let mut initial = BTreeSet::new();
                            if tot > 0 && tot <= 480 {
                                for c in arr_field(&v, &["live_categories"]) {
                                    if !b_field(c, &["is_adult"]) {
                                        let nm = s_field(c, &["name"]).to_string();
                                        if !nm.is_empty() {
                                            initial.insert(nm);
                                        }
                                    }
                                }
                            }
                            let _ = ob_selected.try_set(initial);
                            let _ = ob_probe.try_set(v);
                        })),
                        Some(Box::new(move || {
                            let _ = ob_busy.try_set(false);
                        })),
                    );
                }),
            );

            kit::card(vec![
                kit::section_head(
                    "Provider setup",
                    "Use Xtream Codes for a server with a username and password, or M3U for a playlist link. Check the connection before importing.".into(),
                    vec![],
                ),
                step_bar,
                kit::two_col(
                    k::select(
                        "Provider Type",
                        ob_kind,
                        &[("xtream", "Xtream Codes"), ("m3u", "M3U / M3U8 URL")],
                    ),
                    kit::field("Display Name", kit::text_inp("", "e.g. Main IPTV", ob_name)),
                ),
                kit::field(
                    "Server or Playlist URL",
                    kit::input_ac(kit::Inp {
                        ty: "url",
                        cls: "",
                        ph: "https://provider.example/",
                        ac: "off",
                        min: "",
                        max: "",
                        step: "",
                        sig: ob_url,
                        on_extra: None,
                    }),
                ),
                k::show_if(
                    Box::new(move || ob_kind.get() == "xtream"),
                    Box::new(move || {
                        kit::two_col(
                            kit::field("Username", kit::text_inp("", "XC username", ob_user)),
                            kit::field(
                                "Password",
                                kit::input_ac(kit::Inp {
                                    ty: "password",
                                    cls: "",
                                    ph: "Stored write-only in vault",
                                    ac: "new-password",
                                    min: "",
                                    max: "",
                                    step: "",
                                    sig: ob_pass,
                                    on_extra: None,
                                }),
                            ),
                        )
                    }),
                ),
                crate::components::dom::el4(
                    "flex wrap g-14 lt-check-row",
                    k::check("Allow connections to private network addresses", ob_priv),
                    k::check("Hide adult groups", ob_hide_adult),
                    k::check("Sync Movies & Series", ob_sync_vod),
                    k::show_if(
                        Box::new(move || ob_priv.get()),
                        Box::new(|| {
                            crate::components::dom::badge_s("warn", "Use only with sources on a network you trust.")
                        }),
                    ),
                ),
                probe_btn,
                k::dyn_v(Box::new(move || {
                    let p = ob_probe.get();
                    if p.is_null() {
                        return dom::empty();
                    }
                    let cats = arr_field(&p, &["live_categories"]).to_vec();
                    let tot_live = i_field(&p, &["total_live_streams"]);
                    let max_conns = p
                        .get("account")
                        .map(|a| i_field(a, &["upstream_max_conns"]))
                        .unwrap_or(0);
                    let exp = p
                        .get("account")
                        .map(|a| i_field(a, &["expires_at"]))
                        .unwrap_or(0);
                    let hide_a = ob_hide_adult.get();
                    let has_groups = cats.iter().any(|c| !s_field(c, &["name"]).trim().is_empty());
                    let selected = ob_selected.get();
                    let sel = selected_groups(&cats, &selected, hide_a);
                    let q = ob_filter.get().trim().to_ascii_lowercase();

                    let est_ch: i64 = cats
                        .iter()
                        .filter(|c| sel.contains(s_field(c, &["name"])))
                        .map(|c| i_field(c, &["count"]))
                        .sum();
                    let est_ch = if !has_groups && ob_all_ungrouped.get() { tot_live } else { est_ch };
                    let pct = ((est_ch as f64 / 480.0) * 100.0).clamp(0.0, 100.0);
                    let tone = if est_ch == 0 {
                        "info"
                    } else if est_ch <= 480 {
                        "ok"
                    } else {
                        "warn"
                    };
                    let mut safe_names = Vec::new();
                    let mut cat_checks = Vec::new();
                    for c in cats {
                        if hide_a && b_field(&c, &["is_adult"]) {
                            continue;
                        }
                        let cname = s_field(&c, &["name"]).to_string();
                        if !q.is_empty() && !cname.to_ascii_lowercase().contains(&q) {
                            continue;
                        }
                        if cat_checks.len() >= 100 {
                            break;
                        }
                        if cname.trim().is_empty() { continue; }
                        safe_names.push(cname.clone());
                        let cnt = i_field(&c, &["count"]);
                        let cname_chk = cname.clone();
                        let cname_set = cname.clone();
                        let lbl = crate::api::sbuf!(cname, " (", cnt, ")");
                        cat_checks.push(view! {
                            <label class="lt-cat-item">
                                <input type="checkbox"
                                    aria-label=move || app.incognito.get().then_some("Select category")
                                    prop:checked=move || ob_selected.with(|s| s.contains(&cname_chk))
                                    on:change=move |ev| ob_selected.update(|s| {
                                        if event_target_checked(&ev) { s.insert(cname_set.clone()); }
                                        else { s.remove(&cname_set); }
                                    }) />
                                <span class="trunc sensitive-text">{lbl}</span>
                            </label>
                        }.into_any());
                    }

                    if !has_groups {
                        cat_checks.push(k::check("Import all channels from this provider. It did not supply category names.", ob_all_ungrouped));
                    } else if cat_checks.is_empty() {
                        cat_checks.push(dom::div_t("field-hint", "No visible categories match. Check your filter and the option to hide adult groups.".into()));
                    }
                    crate::components::dom::el4(
                        "lt-form-block stack g-10",
                        crate::components::dom::el2(
                            "lt-detail-head",
                            crate::components::dom::el3(
                                "flex wrap g-6",
                                dom::status_badge(
                                    "info",
                                    crate::api::sbuf!(
                                        tot_live,
                                        " channels · ",
                                        max_conns.max(1),
                                        " connections"
                                    ),
                                ),
                                if exp > 0 {
                                    dom::span_t(
                                        "badge",
                                        crate::api::fmt_pre("Exp ", &kit::fmt_epoch_date(exp)),
                                    )
                                } else {
                                    dom::empty()
                                },
                                dom::status_badge(
                                    tone,
                                    crate::api::fmt_wrap("Lineup: ", &est_ch, " / 480"),
                                ),
                            ),
                            crate::components::dom::el3(
                                "flex wrap g-6",
                                k::btn(
                                    "btn xs",
                                    "Select visible categories",
                                    Box::new(move || {
                                        ob_selected.update(|s| s.extend(safe_names.iter().cloned()));
                                    }),
                                ),
                                k::btn(
                                    "btn xs ghost",
                                    "Clear all",
                                    Box::new(move || ob_selected.set(BTreeSet::new())),
                                ),
                                kit::btn_d(
                                    "btn sm primary",
                                    if has_groups && sel.is_empty() { "Select a category to import" } else { "Import channels" }.into(),
                                    Box::new(move || ob_busy.get() || if has_groups { sel.is_empty() } else { !ob_all_ungrouped.get() }),
                                    Box::new(move || {
                                        let checked = ob_probe.get_untracked();
                                        if checked.is_null() || ob_busy.get_untracked() { return; }
                                        let categories = arr_field(&checked, &["live_categories"]);
                                        let allowed = selected_groups(categories, &ob_selected.get_untracked(), ob_hide_adult.get_untracked());
                                        if !can_import_groups(categories, &allowed, ob_all_ungrouped.get_untracked()) { return; }
                                        ob_busy.set(true);
                                        let k = ob_kind.get_untracked();
                                        let u = ob_url.get_untracked().trim().to_string();
                                        let nm = ob_name.get_untracked().trim().to_string();
                                        let sel_vec: Vec<_> = allowed.into_iter().map(Value::String).collect();
                                        let svod = ob_sync_vod.get_untracked();
                                        let inc_adult = !ob_hide_adult.get_untracked();
                                        kit::run_api(
                                            app,
                                            "POST",
                                            "/api/v1/livetv/sources/onboard".into(),
                                            json!({
                                                "name": if nm.is_empty() { "IPTV Provider".into() } else { nm },
                                                "kind": k,
                                                "url": u,
                                                "server_url": u,
                                                "username": ob_user.get_untracked().trim().to_string(),
                                                "password": ob_pass.get_untracked().trim().to_string(),
                                                "allow_private_ip": ob_priv.get_untracked(),
                                                "selected_live_categories": sel_vec,
                                                "create_plex_profile": true,
                                                "max_channels_cap": 480,
                                                "include_adult": inc_adult,
                                                "auto_create_epg": true,
                                                "sync_epg_now": true,
                                                "sync_vod": svod,
                                                "sync_series": svod,
                                            }),
                                            "Provider imported and ready",
                                            "Onboarding failed",
                                            true,
                                            Some(Box::new(move |mut v| {
                                                let mut token_issued = false;
                                                if let Some(cl) = v
                                                    .get_mut("client")
                                                    .and_then(Value::as_object_mut)
                                                {
                                                    let tok = cl
                                                        .remove("token_once")
                                                        .and_then(|x| {
                                                            x.as_str().map(ToString::to_string)
                                                        })
                                                        .unwrap_or_default();
                                                    let xcp = cl
                                                        .remove("xc_password_once")
                                                        .and_then(|x| {
                                                            x.as_str().map(ToString::to_string)
                                                        })
                                                        .unwrap_or_default();
                                                    let xcu = cl
                                                        .get("xc_username")
                                                        .and_then(Value::as_str)
                                                        .unwrap_or("")
                                                        .to_string();
                                                    if !tok.is_empty() {
                                                        token_issued = true;
                                                        let _ = ep.revealed_secret.try_set(Some(
                                                            json!({
                                                                "token": tok,
                                                                "xc_username": xcu,
                                                                "xc_password": xcp,
                                                            }),
                                                        ));
                                                    }
                                                    cl.insert(
                                                        "token_issued".into(),
                                                        json!(token_issued),
                                                    );
                                                }
                                                let _ = ob_pass.try_set(String::new());
                                                let _ = ob_url.try_set(String::new());
                                                let _ = ob_done.try_set(v);
                                            })),
                                            Some(Box::new(move || {
                                                let _ = ob_busy.try_set(false);
                                            })),
                                        );
                                    }),
                                ),
                            ),
                        ),
                        kit::progress_meter(
                            pct,
                            if est_ch > 480 { "warn" } else { "accent" },
                            "Plex 480-channel lineup capacity",
                        ),
                        kit::field("Filter categories", kit::text_inp(
                            "input-sm",
                            "Up to 100 shown",
                            ob_filter,
                        )),
                        dom::el("lt-cat-grid", cat_checks),
                    )
                })),
                k::dyn_v(Box::new(move || {
                    let done = ob_done.get();
                    if done.is_null() {
                        return dom::empty();
                    }
                    let cur = i_field(&done, &["channels_curated"]);
                    let token_issued = done
                        .get("client")
                        .is_some_and(|c| b_field(c, &["token_issued"]));
                    let mut kids = vec![dom::strong_t(crate::api::fmt_wrap("Imported ", &cur, " channels"))];
                    if token_issued {
                        kids.push(dom::div_t("field-hint", "Use the client token you saved with the link templates below.".into()));
                    }
                    kids.push(dom::btn("btn sm primary", "Open Guide", move || {
                        app.navigate(crate::state::Route::Ops(crate::state::OpsTab::LiveTv(crate::state::LiveTvSubTab::Guide)))
                    }));
                    dom::el("banner ok stack g-6", kids)
                })),
            ])
        }),
    )
}

#[cfg(test)]
mod category_review {
    use super::*;

    #[test]
    fn empty_or_hidden_selections_cannot_import_every_group() {
        let groups = [
            json!({"name":"News"}),
            json!({"name":"Hidden", "is_adult":true}),
        ];
        let empty = BTreeSet::new();
        assert!(!can_import_groups(&groups, &empty, true));
        let selected = BTreeSet::from(["Hidden".to_owned(), "Old provider".to_owned()]);
        let visible = selected_groups(&groups, &selected, true);
        assert!(!can_import_groups(&groups, &visible, false));
        assert_eq!(
            selected_groups(&groups, &selected, false),
            BTreeSet::from(["Hidden".into()])
        );
        assert!(!can_import_groups(&[], &empty, false));
        assert!(can_import_groups(&[], &empty, true));
    }
}
