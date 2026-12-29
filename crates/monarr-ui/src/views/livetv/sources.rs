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
    epg_loaded: RwSignal<bool>,
    profiles_loaded: RwSignal<bool>,
    epg_sources: RwSignal<Vec<Value>>,
    profiles: RwSignal<Vec<Value>>,
    stream_profiles: RwSignal<Vec<Value>>,
    clients: RwSignal<Vec<Value>>,
    clients_ready: RwSignal<bool>,
    selected_client_id: RwSignal<String>,
    endpoints_preview: RwSignal<Value>,
    revealed_secret: RwSignal<Option<Value>>,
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
    cl_vod: RwSignal<bool>,
}

impl EndpointsState {
    fn new() -> Self {
        Self {
            sources: dom::sig_vals(),
            sources_loaded: dom::sig_bool(false),
            epg_loaded: dom::sig_bool(false),
            profiles_loaded: dom::sig_bool(false),
            epg_sources: dom::sig_vals(),
            profiles: dom::sig_vals(),
            stream_profiles: dom::sig_vals(),
            clients: dom::sig_vals(),
            clients_ready: dom::sig_bool(false),
            selected_client_id: dom::sig_str(""),
            endpoints_preview: dom::sig_null(),
            revealed_secret: RwSignal::new(None),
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
            cl_vod: dom::sig_bool(false),
        }
    }

    fn clear_source_form(self) {
        for field in [self.src_name, self.src_url, self.src_user, self.src_pass] {
            let _ = field.try_set(String::new());
        }
        let _ = self.src_private_ip.try_set(false);
        let _ = self.src_conns.try_set("2".into());
        let _ = self.show_add_src.try_set(false);
    }

    fn clear_client_form(self) {
        let _ = self.show_add_client.try_set(false);
        let _ = self.cl_intent.retry.try_set(None);
        for field in [
            self.cl_name,
            self.cl_profile,
            self.cl_xc_user,
            self.cl_cidrs,
        ] {
            let _ = field.try_set(String::new());
        }
        let _ = self.cl_max_streams.try_set("2".into());
        for grant in [self.cl_hdhr, self.cl_m3u, self.cl_xc] {
            let _ = grant.try_set(true);
        }
        let _ = self.cl_adult.try_set(false);
        let _ = self.cl_vod.try_set(false);
    }

    fn reveal_client(self, result: Value) {
        let id = s_field(&result["client"], &["id"]);
        if !id.is_empty() {
            let _ = self.selected_client_id.try_set(id.to_string());
        }
        let _ = self.revealed_secret.try_set(Some(result));
    }
}

fn stream_limit(value: &str) -> Option<i64> {
    value.trim().parse().ok().filter(|n| (1..=32).contains(n))
}

fn inactive_reason(client: &Value) -> Option<&'static str> {
    if !s_field(client, &["revoked_at"]).is_empty() {
        return Some("Revoked");
    }
    if !b_field(client, &["enabled"]) {
        return Some("Disabled");
    }
    let expires = s_field(client, &["expires_at"]).trim();
    if !expires.is_empty() {
        let until = js_sys::Date::parse(expires);
        if !until.is_finite() || until <= js_sys::Date::now() {
            return Some("Expired");
        }
    }
    None
}

// The server always issues a stream token. A player with only Xtream
// access can't use it. Rotating a player can also return an old, disabled
// Xtream login. Show only the credentials that work for the chosen player.
fn player_secrets(sec: &Value) -> (&str, &str, &str) {
    let allows = |key| sec.get("client").is_none_or(|c| b_field(c, &[key]));
    let token = if allows("allow_hdhr") || allows("allow_m3u") {
        s_field(sec, &["token", "raw_token", "token_once", "client_token"])
    } else {
        ""
    };
    if !allows("allow_xc") {
        return (token, "", "");
    }
    (
        token,
        s_field(sec, &["xc_username"]),
        s_field(sec, &["xc_password", "raw_xc_password", "xc_password_once"]),
    )
}

fn player_url(origin: &str, kind: &str, token: &str) -> String {
    match kind {
        "hdhr" => crate::api::sbuf!(origin, "/hdhr/", token),
        "m3u" => crate::api::sbuf!(origin, "/livetv/m3u/", token),
        "xmltv" => crate::api::sbuf!(origin, "/livetv/epg/", token, ".xml"),
        _ => crate::api::fmt_suf(origin, "/xc"),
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
        kit::fetch_rows_gen(
            g_src,
            sg,
            "/api/v1/livetv/sources".into(),
            &["sources", "items"],
            Box::new(move |_, list| {
                let is_empty = list.is_empty();
                ep.sources.set(list);
                ep.sources_loaded.set(true);
                if is_empty && !ep.wizard_manual.get_untracked() {
                    ep.show_wizard.set(true);
                }
                ctx.mark_loaded();
            }),
            Box::new(move |_, _| {
                ep.sources_loaded.set(false);
                ep.err_msg
                    .set("Could not load providers. Try again.".into());
            }),
        );
        kit::fetch_rows_gen(
            g_src,
            sg,
            "/api/v1/livetv/epg/sources".into(),
            &["epg_sources", "sources", "items"],
            Box::new(move |_, rows| {
                ep.epg_sources.set(rows);
                ep.epg_loaded.set(true);
            }),
            Box::new(move |_, _| {
                ep.epg_loaded.set(false);
                ep.err_msg
                    .set("Could not load guide sources. Try again.".into());
            }),
        );
        kit::fetch_rows_gen(
            g_src,
            sg,
            "/api/v1/livetv/profiles".into(),
            &["profiles", "items"],
            Box::new(move |_, rows| {
                ep.profiles.set(rows);
                ep.profiles_loaded.set(true);
            }),
            Box::new(move |_, _| {
                ep.profiles_loaded.set(false);
                ep.err_msg
                    .set("Could not load channel profiles. Try again.".into());
            }),
        );
        kit::fetch_rows_gen(
            g_src,
            sg,
            "/api/v1/livetv/stream-profiles".into(),
            &["stream_profiles", "profiles", "items"],
            Box::new(move |_, rows| ep.stream_profiles.set(rows)),
            Box::new(move |_, _| {
                ep.err_msg
                    .set("Could not load stream profiles. Try again.".into())
            }),
        );
        kit::fetch_rows_gen(
            g_src,
            sg,
            "/api/v1/livetv/clients".into(),
            &["clients", "items"],
            Box::new(move |_, list| {
                let Some(selected) = ep.selected_client_id.try_get_untracked() else {
                    return;
                };
                if !selected.is_empty()
                    && !list
                        .iter()
                        .any(|c| s_field(c, &["id"]) == selected && inactive_reason(c).is_none())
                {
                    ep.selected_client_id.set(String::new());
                }
                ep.clients.set(list);
                ep.clients_ready.set(true);
            }),
            Box::new(move |_, _| {
                ep.clients_ready.set(false);
                ep.clients.set(Vec::new());
                ep.selected_client_id.set(String::new());
                ep.err_msg.set(
                    "Could not refresh client credentials. Retry before changing access.".into(),
                );
            }),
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
        if !ep.sources_loaded.get() {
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
                if ep.epg_loaded.get() && ep.profiles_loaded.get() && ep.clients_ready.get() {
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
                    )
                } else {
                    dom::empty()
                },
            ],
        )
    }));

    let heading_bar = kit::view_head(
        headline,
        vec![dom::btn_dyn(
            move || {
                if ep.show_wizard.get() {
                    "btn sm"
                } else {
                    "btn sm primary"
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
            let (token, user, password) = player_secrets(&sec);
            let mut body = vec![dom::div_s(
                "banner warn",
                if token.is_empty() {
                    "Enter the server URL, username and password in a trusted Xtream Codes player."
                } else {
                    "Use these links only on a trusted player that can reach this server. The tuner, playlist and guide links include your private token."
                },
            )];

            // Construct complete URLs only on explicit copy.
            let mut links = Vec::new();
            for (kind, grant, label) in [
                ("hdhr", "allow_hdhr", "Copy tuner link"),
                ("m3u", "allow_m3u", "Copy M3U playlist"),
                ("xmltv", "allow_m3u", "Copy XMLTV guide"),
                ("xc", "allow_xc", "Copy Xtream server URL"),
            ] {
                if (kind == "xc" && password.is_empty())
                    || (kind != "xc" && token.is_empty())
                    || sec.get("client").is_some_and(|c| !b_field(c, &[grant]))
                {
                    continue;
                }
                links.push(dom::btn("btn sm", label, move || {
                    ep.revealed_secret.with_untracked(|secret| {
                        if let Some(secret) = secret {
                            let (token, _, _) = player_secrets(secret);
                            copy_to_clipboard(
                                app,
                                player_url(&kit::current_origin(), kind, token),
                                if kind == "xc" {
                                    "Server URL copied. Use the Xtream username and password."
                                } else {
                                    "Private player link copied"
                                },
                            );
                        }
                    });
                }));
            }
            body.push(dom::el("flex wrap g-6", links));
            for (name, value, label) in [
                ("Stream token", token, "Copy token"),
                ("Xtream username", user, "Copy username"),
                ("Xtream password", password, "Copy password"),
            ] {
                if value.is_empty() {
                    continue;
                }
                let copy = value.to_string();
                body.push(dom::el2(
                    "lt-form-block stack g-6",
                    dom::el2(
                        "lt-detail-head",
                        dom::span_s("field-label", name),
                        dom::btn("btn xs", label, move || {
                            copy_to_clipboard(app, &copy, crate::api::fmt_suf(name, " copied"))
                        }),
                    ),
                    dom::div_t("endpoint-url mono sensitive-text", value.to_string()),
                ));
            }
            kit::reveal_modal(ep.revealed_secret, body)
        }),
    );

    dom::el(
        "stack lt-view-stack",
        vec![
            dom::show_if(
                move || {
                    !ep.sources_loaded.get()
                        && !ep.show_wizard.get()
                        && ep.err_msg.with(String::is_empty)
                },
                || kit::loading_box("Checking TV providers…"),
            ),
            dom::hide_when(
                Box::new(move || !ep.sources_loaded.get() && !ep.show_wizard.get()),
                heading_bar,
            ),
            err_view,
            onboarding_wizard(app, ep),
            dom::details_box_open(
                "card stack g-12",
                "card-title",
                false,
                dom::text("Client links for Plex, Jellyfin and TV apps"),
                vec![clients_card(app, ep), endpoints_card(app, ep)],
            ),
            dom::details_box_open(
                "card stack g-12",
                "card-title",
                false,
                dom::text("Manage providers, guide sources and channel profiles"),
                vec![crate::components::dom::el3(
                    "lt-sources-grid",
                    providers_card(app, ep),
                    epg_sources_card(app, ep),
                    profiles_card(app, ep),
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
            "For saved tokens, replace <CLIENT_TOKEN> or the shortened token ending in … with the full token. Xtream uses a separate username and password.".into(),
            vec![kit::select_aria(
                "input-sm sensitive-text",
                "Select client credential",
                ep.selected_client_id,
                None,
                Box::new(move || {
                    let mut opts = vec![(String::new(), "All link templates".to_string())];
                    for c in ep.clients.get().iter().filter(|c| inactive_reason(c).is_none()) {
                        opts.push((
                            s_field(c, &["id"]).to_string(),
                            crate::api::sbuf!(s_field(c, &["name"]), " (", s_field(c, &["token_prefix"]), "…)"),
                        ));
                    }
                    opts
                }),
            )],
        ),
        k::dyn_v(Box::new(move || {
            let prev = ep.endpoints_preview.get();
            let selected = ep.selected_client_id.get();
            let clients = ep.clients.get();
            let client = clients.iter().find(|c| s_field(c, &["id"]) == selected && inactive_reason(c).is_none());
            let origin = kit::current_origin();
            // The server chooses the first client if none was specified. Show
            // only the selected prefix, even if a previous preview arrives late.
            let prefix = client.map(|c| s_field(c, &["token_prefix"])).unwrap_or_default();
            let token = if prefix.is_empty() { "<CLIENT_TOKEN>".to_string() } else { crate::api::fmt_suf(prefix, "…") };
            let allows = |grant| client.is_none_or(|c| b_field(c, &[grant]));
            let cards: Vec<AnyView> = [
                ("hdhr", "allow_hdhr", "Plex / Jellyfin tuner", "Add as an HDHomeRun network tuner.", "hdhr_url"),
                ("m3u", "allow_m3u", "M3U playlist", "Paste into your player’s playlist field.", "m3u_url"),
                ("xmltv", "allow_m3u", "XMLTV guide", "Use with the M3U playlist for program listings.", "xmltv_url"),
                ("xc", "allow_xc", "Xtream Codes server", "Enter the server URL, Xtream username and password.", "xc_url"),
            ]
            .into_iter()
            .filter(|(_, grant, ..)| allows(*grant))
            .map(|(kind, _, title, sub, field)| {
                let preview_url = s_field(&prev, &[field]);
                let url = if !prefix.is_empty() && !preview_url.is_empty()
                    && s_field(&prev["client"], &["id"]) == selected
                    && s_field(&prev["client"], &["token_prefix"]) == prefix
                {
                    preview_url.to_string()
                } else {
                    player_url(&origin, kind, &token)
                };
                let url_copy = url.clone();
                dom::el2(
                    "lt-endpoint-card",
                    dom::el2(
                        "lt-detail-head",
                        dom::el2("mw-0", dom::strong_s(title), dom::div_s("field-hint", sub)),
                        dom::btn("btn xs", if kind == "xc" { "Copy server URL" } else { "Copy template" }, move || {
                            copy_to_clipboard(app, &url_copy, if kind == "xc" { "Server URL copied" } else { "Template copied. Insert your full token." });
                        }),
                    ),
                    dom::el1("endpoint-url mono", kit::sens(url)),
                )
            })
            .collect();

            let mut kids = Vec::new();
            let dev_id = s_field(&prev, &["hdhr_device_id", "device_id"]);
            if allows("allow_hdhr") && !dev_id.is_empty() {
                kids.push(dom::span_t("badge mono", crate::api::fmt_pre("Device ID: ", dev_id)));
            }
            if cards.is_empty() {
                return dom::div_s("field-hint", "This client has no player links enabled.");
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
                if ep.show_add_src.get() {
                    vec![]
                } else {
                    vec![dom::btn("btn xs", "+ Add provider", move || {
                        ep.show_add_src.set(true)
                    })]
                },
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
                            cls: "sensitive-text",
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
                                Box::new(move || ep.clear_source_form()),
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
                                    let xtream = ep.src_kind.get_untracked() == "xtream";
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
                                            "username": if !xtream || user.is_empty() { Value::Null } else { json!(user) },
                                            "password": if !xtream || pass.is_empty() { Value::Null } else { json!(pass) },
                                            "max_connections": conns,
                                            "allow_private_ip": ep.src_private_ip.get_untracked(),
                                            "enabled": true,
                                        }),
                                        "Source saved to vault",
                                        "Could not save source",
                                        true,
                                        Some(Box::new(move |_| ep.clear_source_form())),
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
                if !ep.sources_loaded.get() {
                    return dom::empty();
                }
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
                if !ep.epg_loaded.get() {
                    return dom::empty();
                }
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
                if !ep.profiles_loaded.get() {
                    return dom::empty();
                }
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

fn issue_client(app: AppState, ep: EndpointsState) {
    if ep.cl_intent.busy.get_untracked() {
        return;
    }
    if !ep.clients_ready.get_untracked() || !ep.profiles_loaded.get_untracked() {
        app.toast(
            "warn",
            "Refresh client credentials and channel profiles before issuing a token.",
        );
        return;
    }
    if app.incognito.get_untracked() {
        app.toast(
            "warn",
            "Turn off Private mode before issuing a token so you can save it.",
        );
        return;
    }
    let name = ep.cl_name.get_untracked().trim().to_string();
    if name.is_empty() {
        app.toast("warn", "Enter a name for this player.");
        return;
    }
    let Some(max_streams) = stream_limit(&ep.cl_max_streams.get_untracked()) else {
        app.toast(
            "warn",
            "Enter a whole number from 1 to 32 for simultaneous streams.",
        );
        return;
    };
    let hdhr = ep.cl_hdhr.get_untracked();
    let m3u = ep.cl_m3u.get_untracked();
    let xc = ep.cl_xc.get_untracked();
    if !(hdhr || m3u || xc) {
        app.toast("warn", "Choose at least one way for the player to connect.");
        return;
    }
    let networks = ep.cl_cidrs.get_untracked();
    let cidrs: Vec<String> = networks
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if (!networks.trim().is_empty() && cidrs.is_empty())
        || cidrs.iter().any(|net| !kit::valid_client_network(net))
    {
        app.toast(
            "warn",
            "Check the allowed IP addresses or networks. Separate entries with commas.",
        );
        return;
    }
    let prof = ep.cl_profile.get_untracked();
    let xcu = ep.cl_xc_user.get_untracked();
    ep.cl_intent.busy.set(true);
    kit::run_api(
        app,
        "POST",
        "/api/v1/livetv/clients".into(),
        json!({
            "name": name,
            "profile_id": if prof.is_empty() { Value::Null } else { json!(prof) },
            "xc_username": if !xc || xcu.trim().is_empty() { Value::Null } else { json!(xcu.trim()) },
            "max_concurrent_streams": max_streams,
            "allowed_cidrs": cidrs,
            "allow_hdhr": hdhr,
            "allow_m3u": m3u,
            "allow_xc": xc,
            "allow_vod": xc && ep.cl_vod.get_untracked(),
            "allow_adult_groups": ep.cl_adult.get_untracked(),
            "enabled": true,
        }),
        "Client token issued",
        "Could not issue token",
        true,
        Some(Box::new(move |v| {
            ep.clear_client_form();
            ep.reveal_client(v);
        })),
        Some(Box::new(move || {
            let _ = ep.cl_intent.busy.try_set(false);
        })),
    );
}

fn clients_card(app: AppState, ep: EndpointsState) -> AnyView {
    let rotate_target = dom::sig_opt_val();
    let rotate_busy = dom::sig_bool(false);

    let card = kit::card(vec![
        k::dyn_v(Box::new(move || {
            let cnt = ep.clients.with(|l| l.len());
            kit::section_head(
                "Client Credentials",
                if cnt == 0 { String::new() } else { cnt.to_string() },
                if ep.show_add_client.get() || !ep.clients_ready.get() || !ep.profiles_loaded.get() { vec![] } else { vec![dom::btn(
                    "btn xs",
                    "+ Issue Token",
                    move || ep.show_add_client.set(true),
                )] },
            )
        })),
        dom::div_s("field-hint", "Issue a separate token for each player. Save its private links and password when they appear. You’ll only see them once."),
        k::show_if(
            Box::new(move || ep.show_add_client.get()),
            Box::new(move || {
                dom::el("lt-form-block stack g-10", vec![
                    kit::two_col(
                        kit::field(
                            "Player name",
                            kit::text_inp("", "e.g. Living Room Apple TV", ep.cl_name),
                        ),
                        kit::field(
                            "Simultaneous streams (1–32)",
                            kit::num_inp("", "", "1", "32", "1", ep.cl_max_streams),
                        ),
                    ),
                    dom::strong_s("How will this player connect?"),
                    dom::el3(
                        "flex wrap g-10",
                        k::check("HDHomeRun tuner for Plex or Jellyfin", ep.cl_hdhr),
                        k::check("M3U playlist and XMLTV guide", ep.cl_m3u),
                        k::check("Xtream Codes login", ep.cl_xc),
                    ),
                    k::show_if(
                        Box::new(move || ep.cl_xc.get()),
                        Box::new(move || k::check("Allow on-demand movies and series in Xtream", ep.cl_vod)),
                    ),
                    dom::details_box("stack g-6", "field-label", dom::text("Optional channel profile, IP limits and username"), vec![
                        kit::two_col(
                            kit::field(
                                "Channel profile",
                                kit::select_aria(
                                    "",
                                    "Client channel profile",
                                    ep.cl_profile,
                                    None,
                                    kit::named_options(ep.profiles, "All channels", usize::MAX),
                                ),
                            ),
                            kit::field("Allowed IP addresses or networks", kit::text_inp("mono", "192.168.1.0/24, 10.0.0.2", ep.cl_cidrs)),
                        ),
                        dom::div_s("field-hint", "Separate IP addresses or networks with commas. Leave blank to allow any IP address."),
                        k::show_if(
                            Box::new(move || ep.cl_xc.get()),
                            Box::new(move || kit::field("Xtream username", kit::text_inp("sensitive-text", "Generated if left blank", ep.cl_xc_user))),
                        ),
                    ]),
                    dom::el2(
                        "lt-composer-foot",
                        k::check("Allow adult channel groups", ep.cl_adult),
                        dom::el2(
                            "flex g-6",
                            kit::btn_d(
                                "btn sm ghost",
                                "Cancel".into(),
                                Box::new(move || ep.cl_intent.busy.get()),
                                Box::new(move || ep.clear_client_form()),
                            ),
                            dom::btn_busy("btn sm primary", "Issue Token", ep.cl_intent.busy,
                                move || issue_client(app, ep)),
                        ),
                    ),
                ])
            }),
        ),
        k::dyn_v(Box::new(move || {
            if !ep.clients_ready.get() {
                return dom::div_s("field-hint", if ep.err_msg.get().is_empty() {
                    "Loading client credentials…"
                } else {
                    "Client credentials unavailable. Choose Retry above."
                });
            }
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
                    let inactive = inactive_reason(&c);
                    let revoked = inactive == Some("Revoked");
                    let mut badges = vec![
                        kit::strong_sens(name),
                        dom::span_kids(
                            "badge mono",
                            vec![kit::sens(crate::api::fmt_suf(&prefix, "…"))],
                        ),
                        dom::span_t("badge", crate::api::fmt_pre("Stream limit ", &max_s)),
                    ];
                    if let Some(reason) = inactive {
                        badges.push(dom::badge_s(if revoked { "danger" } else { "warn" }, reason));
                    }
                    if b_field(&c, &["allow_adult_groups"]) {
                        badges.push(dom::badge_s("warn", "Adult groups allowed"));
                    }
                    if b_field(&c, &["allow_xc"]) && b_field(&c, &["allow_vod"]) {
                        badges.push(dom::badge_s("info", "On-demand access"));
                    }
                    if !xcu.is_empty() && b_field(&c, &["allow_xc"]) {
                        badges.push(dom::span_kids(
                            "badge",
                            vec![kit::sens(crate::api::fmt_pre("Xtream user ", &xcu))],
                        ));
                    }
                    let mut main = vec![dom::el("flex wrap g-6", badges)];
                    if !last_ip.is_empty() {
                        main.push(crate::components::dom::el2(
                            "field-hint mono",
                            dom::text("Last IP: "),
                            kit::sens(last_ip),
                        ));
                    }
                    let mut actions = vec![];
                    // Rotation also enables a disabled client and clears revocation.
                    // Don't offer it as a shortcut around choosing new grants.
                    if inactive.is_none() {
                        actions.push(dom::btn("btn xs warning", "Replace token", move || {
                            rotate_target.set(Some(json!({ "id": id_rot, "name": name_rot })));
                        }));
                    }
                    actions.push(dom::btn("btn xs danger", if revoked { "Delete record" } else { "Revoke" }, move || {
                        let url = crate::api::fmt_pre("/api/v1/livetv/clients/", &url_encode(&id_del));
                        if revoked {
                            kit::ask_danger(
                                app, "Delete revoked client record?", name_del.clone(),
                                "Permanently removes this client and its saved access settings.".into(),
                                "Delete record", url, "DELETE", json!({}), "Client record deleted",
                            );
                        } else {
                            kit::ask_danger(
                                app, "Revoke player access?", name_del.clone(),
                                crate::api::fmt_wrap("Players can no longer connect with token ", &prefix_del,
                                    "… or its Xtream login. The client record stays here."),
                                "Revoke access", crate::api::fmt_suf(&url, "/revoke"),
                                "POST", json!({}), "Client access revoked",
                            );
                        }
                    }));
                    dom::el2("lt-list-row", dom::el("lt-list-main", main), dom::el("lt-list-actions", actions))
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
                "Replace this player’s token?".to_string(),
                vec![dom::el2("stack g-8", kit::strong_sens(nm), dom::p_s("field-hint", "The current token and any Xtream password will stop working. Access settings stay the same. Save the new credentials when they appear and update your player."))],
                vec![
                    k::btn("btn sm ghost", "Cancel", Box::new(move || rotate_target.set(None))),
                    dom::btn_busy("btn sm danger", "Replace token", rotate_busy, move || {
                        if rotate_busy.get_untracked() || id.is_empty() {
                            return;
                        }
                        if app.incognito.get_untracked() {
                            app.toast("warn", "Turn off Private mode before replacing a token so you can save it.");
                            return;
                        }
                        if !ep.clients.with_untracked(|clients| clients.iter().any(|c| s_field(c, &["id"]) == id && inactive_reason(c).is_none())) {
                            app.toast("warn", "This player is no longer active. Issue a new token instead.");
                            rotate_target.set(None);
                            return;
                        }
                        rotate_busy.set(true);
                        kit::run_api(
                            app,
                            "POST",
                            crate::api::fmt_wrap("/api/v1/livetv/clients/", &url_encode(&id), "/rotate"),
                            json!({}),
                            "Client token replaced",
                            "Could not replace token",
                            true,
                            Some(Box::new(move |v| {
                                let _ = rotate_target.try_set(None);
                                ep.reveal_client(v);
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

fn channel_cap(plex: bool) -> i64 {
    // Match the server's onboarding limits for Plex and regular players.
    if plex {
        480
    } else {
        5_000
    }
}

fn channel_import(mut payload: Value, plex: bool) -> Value {
    // Server defaults also create or update a player named "Plex DVR".
    // Player permissions belong in Client links, even for a Plex lineup.
    payload["create_client_token"] = json!(false);
    payload["create_plex_profile"] = json!(plex);
    payload["max_channels_cap"] = json!(channel_cap(plex));
    payload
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
    let ob_plex = dom::sig_bool(false);
    let ob_done = dom::sig_null();
    let ob_generation = dom::sig_u64(0);
    let ob_all_ungrouped = dom::sig_bool(false);
    k::effect(Box::new(move || {
        if !ob_url.with(|u| u.trim().is_empty()) {
            ob_done.set(Value::Null);
        }
        ob_kind.track();
        ob_user.track();
        ob_pass.track();
        ob_priv.track();
        ob_generation.update(|n| *n = n.wrapping_add(1));
        ob_selected.set(BTreeSet::new());
        ob_filter.set(String::new());
        ob_all_ungrouped.set(false);
        ob_plex.set(false);
        ob_probe.set(Value::Null);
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
                        cls: "sensitive-text",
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
                            kit::field("Username", kit::text_inp("sensitive-text", "XC username", ob_user)),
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
                    k::show_if(
                        Box::new(move || ob_kind.get() == "xtream"),
                        Box::new(move || k::check("Sync Movies & Series", ob_sync_vod)),
                    ),
                    k::show_if(
                        Box::new(move || ob_priv.get()),
                        Box::new(|| {
                            crate::components::dom::badge_s("warn", "Use only with sources on a network you trust.")
                        }),
                    ),
                ),
                probe_btn,
                // Keep these controls mounted while their changes update the results.
                k::show_if(
                    Box::new(move || !ob_probe.with(Value::is_null)),
                    Box::new(move || dom::el2("stack g-8",
                        k::check("Set this as the default Plex tuner lineup and replace any existing default lineup", ob_plex),
                        if ob_probe.with(|p| arr_field(p, &["live_categories"]).iter().any(|c| !s_field(c, &["name"]).trim().is_empty())) {
                            kit::field("Filter categories", kit::text_inp("input-sm", "Up to 100 shown", ob_filter))
                        } else { dom::empty() },
                    )),
                ),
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
                    let cap = channel_cap(ob_plex.get());
                    let pct = ((est_ch as f64 / cap as f64) * 100.0).clamp(0.0, 100.0);
                    let tone = if est_ch == 0 {
                        "info"
                    } else if est_ch <= cap {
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
                        cat_checks.push(k::check("Import all channels up to the limit. This provider supplied no category names.", ob_all_ungrouped));
                    } else if cat_checks.is_empty() {
                        cat_checks.push(dom::div_t("field-hint", "No visible categories match. Check your filter and the option to hide adult groups.".into()));
                    }
                    crate::components::dom::el3(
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
                                    crate::api::sbuf!(est_ch, " selected · ", cap, " limit"),
                                ),
                            ),
                            crate::components::dom::el3(
                                "flex wrap g-6",
                                if safe_names.is_empty() { dom::empty() } else {
                                    dom::btn("btn xs", "Select visible categories", move || {
                                        ob_selected.update(|s| s.extend(safe_names.iter().cloned()));
                                    })
                                },
                                if selected.is_empty() { dom::empty() } else {
                                    dom::btn("btn xs ghost", "Clear all", move || ob_selected.set(BTreeSet::new()))
                                },
                                kit::btn_d(
                                    "btn sm primary",
                                    if has_groups && sel.is_empty() { "Select a category to import" }
                                    else if !has_groups && !ob_all_ungrouped.get() { "Confirm all channels below" }
                                    else { "Import channels" }.into(),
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
                                        let xtream = k == "xtream";
                                        let svod = xtream && ob_sync_vod.get_untracked();
                                        let inc_adult = !ob_hide_adult.get_untracked();
                                        kit::run_api(
                                            app,
                                            "POST",
                                            "/api/v1/livetv/sources/onboard".into(),
                                            channel_import(json!({
                                                "name": if nm.is_empty() { "IPTV Provider".into() } else { nm },
                                                "kind": k,
                                                "url": u,
                                                "server_url": if xtream { json!(u) } else { Value::Null },
                                                "username": if xtream { json!(ob_user.get_untracked().trim().to_string()) } else { Value::Null },
                                                "password": if xtream { json!(ob_pass.get_untracked().trim().to_string()) } else { Value::Null },
                                                "allow_private_ip": ob_priv.get_untracked(),
                                                "selected_live_categories": sel_vec,
                                                "include_adult": inc_adult,
                                                "auto_create_epg": true,
                                                "sync_epg_now": true,
                                                "sync_vod": svod,
                                                "sync_series": svod,
                                            }), ob_plex.get_untracked()),
                                            "Provider imported",
                                            "Could not import provider",
                                            true,
                                            Some(Box::new(move |v| {
                                                let _ = ob_pass.try_set(String::new());
                                                let _ = ob_user.try_set(String::new());
                                                let _ = ob_url.try_set(String::new());
                                                let _ = ob_priv.try_set(false);
                                                let _ = ob_hide_adult.try_set(true);
                                                let _ = ob_done.try_set(json!({
                                                    "channels_curated": i_field(&v, &["channels_curated"]),
                                                    "channels_skipped_by_cap": i_field(&v, &["channels_skipped_by_cap"]),
                                                }));
                                            })),
                                            Some(Box::new(move || {
                                                let _ = ob_busy.try_set(false);
                                            })),
                                        );
                                    }),
                                ),
                            ),
                        ),
                        dom::el2("stack g-6",
                            kit::progress_meter(pct, if est_ch > cap { "warn" } else { "accent" }, "Channel import limit"),
                            if est_ch > cap {
                                dom::div_t("banner warn", crate::api::sbuf!("Only the first ", cap, " channels will be imported. Choose fewer categories to keep the full selection."))
                            } else {
                                dom::div_s("field-hint", "Players with access to all channels can see new channels. Connect a new player separately in Client links.")
                            },
                        ),
                        dom::el("lt-cat-grid", cat_checks),
                    )
                })),
                k::dyn_v(Box::new(move || {
                    let done = ob_done.get();
                    if done.is_null() {
                        return dom::empty();
                    }
                    let cur = i_field(&done, &["channels_curated"]);
                    let skipped = i_field(&done, &["channels_skipped_by_cap"]);
                    let mut kids = vec![dom::strong_t(crate::api::fmt_wrap("Imported ", &cur, " channels"))];
                    if skipped > 0 {
                        kids.push(dom::div_t("banner warn", crate::api::fmt_wrap("Skipped ", &skipped, " channels over the import limit.")));
                    }
                    kids.push(dom::div_s("field-hint", "To connect a new player, open Client links below and choose Issue Token."));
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
mod client_access {
    use super::*;

    #[test]
    fn cancel_and_success_clear_access_for_the_next_player() {
        Owner::new().with(|| {
            let ep = EndpointsState::new();
            ep.show_add_client.set(true);
            for field in [ep.cl_name, ep.cl_profile, ep.cl_xc_user, ep.cl_cidrs] {
                field.set("previous".into());
            }
            ep.cl_adult.set(true);
            ep.cl_vod.set(true);
            ep.cl_max_streams.set("12".into());
            for grant in [ep.cl_hdhr, ep.cl_m3u, ep.cl_xc] {
                grant.set(false);
            }
            ep.clear_client_form();
            assert!(!ep.show_add_client.get_untracked() && !ep.cl_adult.get_untracked());
            assert!(!ep.cl_vod.get_untracked());
            assert_eq!(ep.cl_max_streams.get_untracked(), "2");
            for field in [ep.cl_name, ep.cl_profile, ep.cl_xc_user, ep.cl_cidrs] {
                assert!(field.get_untracked().is_empty());
            }
            for grant in [ep.cl_hdhr, ep.cl_m3u, ep.cl_xc] {
                assert!(grant.get_untracked());
            }
        });
    }

    #[test]
    fn show_secrets_only_for_granted_methods() {
        let mut reply = json!({
            "client": {"allow_xc":true, "allow_m3u":false, "allow_hdhr":false},
            "token_once":"token", "xc_username":"user", "xc_password_once":"pass"
        });
        assert_eq!(player_secrets(&reply), ("", "user", "pass"));
        reply["client"] = json!({"allow_xc":false, "allow_m3u":true});
        assert_eq!(player_secrets(&reply), ("token", "", ""));
    }

    #[test]
    fn limits_and_inactive_credentials_are_explicit() {
        for invalid in ["", " ", "-1", "0", "1.5", "33", "many"] {
            assert_eq!(stream_limit(invalid), None);
        }
        assert_eq!(stream_limit("1"), Some(1));
        assert_eq!(stream_limit("32"), Some(32));
        assert_eq!(inactive_reason(&json!({"enabled":true})), None);
        assert_eq!(inactive_reason(&json!({"enabled":false})), Some("Disabled"));
        assert_eq!(
            inactive_reason(&json!({"enabled":false, "revoked_at":"2026-04-01T00:00:00Z"})),
            Some("Revoked")
        );
    }
}

#[cfg(test)]
mod category_review {
    use super::*;

    #[test]
    fn importing_channels_never_changes_player_grants_and_plex_is_optional() {
        for plex in [false, true] {
            let payload = channel_import(json!({"kind":"m3u"}), plex);
            assert_eq!(payload["create_client_token"].as_bool(), Some(false));
            assert_eq!(payload["create_plex_profile"].as_bool(), Some(plex));
            assert_eq!(
                payload["max_channels_cap"].as_i64(),
                Some(if plex { 480 } else { 5_000 })
            );
        }
    }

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
