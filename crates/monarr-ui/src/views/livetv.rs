use crate::api::{
    arr_field, b_field, copy_to_clipboard, f_field, fmt_bytes, fmt_fixed0, fmt_fixed2,
    fmt_trimmed2, format_event_summary, get_token, i_field, s_field, short_iso_time, spawn_req_res,
    url_encode, window,
};
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{calc_virtual_window, on_virtual_scroll};
use crate::components::{dom, seasons};
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, LiveTvSubTab, OpsTab, Route, SettingsTab};
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

// ---------------------------------------------------------------------------
// Local Non-Generic AnyView & Async Helpers (Zero Generic Monomorphization)
// ---------------------------------------------------------------------------

mod lt {
    use super::*;

    pub fn card(kids: Vec<AnyView>) -> AnyView {
        dom::section("card", kids)
    }

    /// Height, left and width. The page's security policy blocks a `style`
    /// attribute, so each is set on its own.
    fn place(style: &str) -> [Option<String>; 3] {
        let mut h = None::<String>;
        let mut l = None::<String>;
        let mut w = None::<String>;
        for part in style.split(';') {
            if let Some((k, v)) = part.split_once(':') {
                let val = v.trim().to_string();
                match k.trim() {
                    "height" => h = Some(val),
                    "left" => l = Some(val),
                    "width" => w = Some(val),
                    _ => {}
                }
            }
        }
        [h, l, w]
    }

    pub fn div_ds(cls: &'static str, style: String, kids: Vec<AnyView>) -> AnyView {
        let [h, l, w] = place(&style);
        view! { <div class=cls style:height=h style:left=l style:width=w>{kids}</div> }.into_any()
    }

    pub fn sens(text: String) -> AnyView {
        k::span("sensitive-text", text)
    }

    pub fn strong_sens(text: String) -> AnyView {
        dom::strong_cls("sensitive-text", text)
    }

    pub fn field(label: &'static str, ctrl: AnyView) -> AnyView {
        dom::label_field("", label, ctrl)
    }

    pub fn field_s(_style: &'static str, label: &'static str, ctrl: AnyView) -> AnyView {
        dom::el("field", vec![hk::label_for("", label.to_string()), ctrl])
    }

    pub fn two_col(a: AnyView, b: AnyView) -> AnyView {
        dom::el("two-col g-8", vec![a, b])
    }

    pub fn seg_tab(
        active: Box<dyn Fn() -> bool + Send + Sync>,
        label: &'static str,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        dom::tab_btn_dyn(active, Box::new(move || label.to_string()), on_click)
    }

    pub fn btn_d(
        cls: &'static str,
        label: String,
        dis: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_dyn_boxed(
            Box::new(move || cls),
            dis,
            Box::new(move || label.clone()),
            on_click,
        )
    }

    pub fn btn_kids_ds(
        cls: &'static str,
        style: String,
        title: String,
        on_click: Box<dyn Fn()>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let ti = (!title.is_empty()).then_some(title);
        let [_, l, w] = place(&style);
        view! {
            <button class=cls type="button" style:left=l style:width=w title=ti
                on:click=move |_| on_click()>
                {kids}
            </button>
        }
        .into_any()
    }

    pub struct Inp {
        pub ty: &'static str,
        pub cls: &'static str,
        pub style: &'static str,
        pub ph: &'static str,
        pub ac: &'static str,
        pub min: &'static str,
        pub step: &'static str,
        pub sig: RwSignal<String>,
        pub on_extra: Option<Box<dyn Fn()>>,
    }

    pub fn input_ac(c: Inp) -> AnyView {
        let ac = (!c.ac.is_empty()).then_some(c.ac);
        let min = (!c.min.is_empty()).then_some(c.min);
        let step = (!c.step.is_empty()).then_some(c.step);
        let sig = c.sig;
        let extra = c.on_extra;
        let w = if c.style.contains("92px") {
            Some("92px")
        } else {
            None
        };
        let aria = if c.ph.is_empty() { None } else { Some(c.ph) };
        view! {
            <input
                type=c.ty
                class=c.cls
                style:width=w
                aria-label=aria
                placeholder=c.ph
                autocomplete=ac
                min=min
                step=step
                prop:value=move || sig.get()
                on:input=move |ev| {
                    sig.set(event_target_value(&ev));
                    if let Some(f) = extra.as_ref() {
                        f();
                    }
                }
            />
        }
        .into_any()
    }

    pub fn text_inp(cls: &'static str, ph: &'static str, sig: RwSignal<String>) -> AnyView {
        dom::input_sig("text", cls, ph, sig)
    }

    pub fn num_inp(
        cls: &'static str,
        style: &'static str,
        ph: &'static str,
        min: &'static str,
        step: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        input_ac(Inp {
            ty: "number",
            cls,
            style,
            ph,
            ac: "",
            min,
            step,
            sig,
            on_extra: None,
        })
    }

    pub fn select_aria(
        cls: &'static str,
        style: &'static str,
        aria: &'static str,
        sig: RwSignal<String>,
        on_extra: Option<Box<dyn Fn()>>,
        opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    ) -> AnyView {
        let sel = dom::select_ex(
            "",
            cls,
            aria,
            Box::new(move || sig.get()),
            Box::new(move |val| {
                sig.set(val);
                if let Some(f) = on_extra.as_ref() {
                    f();
                }
            }),
            opts,
        );
        if style.is_empty() {
            sel
        } else {
            sk::el_s("", style, vec![sel])
        }
    }

    pub fn check_s(style: &'static str, label: &'static str, sig: RwSignal<bool>) -> AnyView {
        let row = dom::checkbox_row("check-row", label, sig);
        if style.is_empty() {
            row
        } else {
            sk::el_s("", style, vec![row])
        }
    }

    pub fn checkbox_only_aria(
        aria_label: String,
        checked: Box<dyn Fn() -> bool + Send + Sync>,
        on_change: Box<dyn Fn(bool)>,
    ) -> AnyView {
        dom::checkbox_aria(aria_label, checked, on_change)
    }

    pub fn estimate_vlist_height(is_epg: bool) -> f64 {
        let w = window();
        let win_h = w
            .inner_height()
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|h| *h > 0.0)
            .unwrap_or(800.0);
        let win_w = w
            .inner_width()
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|w| *w > 0.0)
            .unwrap_or(1280.0);
        if win_w <= 900.0 {
            (win_h * 0.52).clamp(280.0, 520.0)
        } else if is_epg {
            (win_h - 340.0).min(win_h * 0.76).max(360.0)
        } else {
            (win_h - 320.0).min(win_h * 0.78).max(360.0)
        }
    }

    fn sync_vlist_height(
        vp_ref: NodeRef<leptos::html::Div>,
        vp_h: RwSignal<f64>,
        fallback_h: Option<f64>,
    ) {
        let ch = vp_ref
            .try_get_untracked()
            .flatten()
            .map(|el| el.client_height() as f64)
            .filter(|h| *h > 0.0);
        if let Some(h) = ch.or(fallback_h) {
            if vp_h
                .try_get_untracked()
                .is_some_and(|cur| (cur - h).abs() > 0.5)
            {
                let _ = vp_h.try_set(h);
            }
        }
    }

    pub fn vlist_viewport(
        extra_cls: &'static str,
        role: &'static str,
        aria: &'static str,
        scroll_top: RwSignal<f64>,
        vp_h: RwSignal<f64>,
        body: AnyView,
    ) -> AnyView {
        let cls = if extra_cls.is_empty() {
            "vlist-viewport".to_string()
        } else {
            crate::api::fmt_pre("vlist-viewport ", &(extra_cls))
        };
        let r = (!role.is_empty()).then_some(role);
        let a = (!aria.is_empty()).then_some(aria);
        let vp_ref = NodeRef::<leptos::html::Div>::new();
        let is_epg = extra_cls.split_whitespace().any(|c| c == "epg-viewport");

        k::effect(Box::new(move || {
            if vp_ref.get().is_some() {
                sync_vlist_height(vp_ref, vp_h, None);
            }
        }));

        let raf_cb = Closure::<dyn FnMut(f64)>::new(move |_ts: f64| {
            sync_vlist_height(vp_ref, vp_h, None);
        });
        let raf_stored = StoredValue::new_local(raf_cb);
        let raf_id = raf_stored
            .with_value(|c| window().request_animation_frame(c.as_ref().unchecked_ref()))
            .ok();

        let on_resize = Closure::<dyn FnMut()>::new(move || {
            sync_vlist_height(vp_ref, vp_h, Some(estimate_vlist_height(is_epg)));
        });
        let resize_stored = StoredValue::new_local(on_resize);
        let _ = resize_stored.with_value(|c| {
            window().add_event_listener_with_callback("resize", c.as_ref().unchecked_ref())
        });

        on_cleanup(move || {
            let _ = resize_stored.with_value(|c| {
                window().remove_event_listener_with_callback("resize", c.as_ref().unchecked_ref())
            });
            resize_stored.dispose();
            if let Some(id) = raf_id {
                let _ = window().cancel_animation_frame(id);
            }
            raf_stored.dispose();
        });

        let scroll_handler = on_virtual_scroll(scroll_top);

        view! {
            <div
                node_ref=vp_ref
                class=cls
                role=r
                aria-label=a
                on:scroll=move |ev| {
                    scroll_handler(ev);
                    sync_vlist_height(vp_ref, vp_h, None);
                }
            >{body}</div>
        }
        .into_any()
    }

    pub fn vlist_option(
        active: bool,
        row_h: f64,
        on_click: Box<dyn Fn()>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let cls = if active {
            "vlist-row active clickable"
        } else {
            "vlist-row clickable"
        };
        let click_rc = std::rc::Rc::new(on_click);
        let key_rc = click_rc.clone();
        let h = crate::api::fmt_suf(&(fmt_fixed0(row_h)), "px");
        view! {
            <div
                class=cls
                style:height=h
                role="option"
                tabindex="0"
                aria-selected=if active { "true" } else { "false" }
                on:click=move |_| click_rc()
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    let key = ev.key();
                    if key == "Enter" || key == " " {
                        ev.prevent_default();
                        key_rc();
                    }
                }
            >{kids}</div>
        }
        .into_any()
    }

    pub fn priority_row(
        idx: usize,
        len: usize,
        aria_lbl: String,
        bound_streams: RwSignal<Vec<Value>>,
        drag_from: RwSignal<Option<usize>>,
        drag_over: RwSignal<Option<usize>>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <div
                class=move || if drag_over.get() == Some(idx) { "priority-row drag-over" } else { "priority-row" }
                role="listitem"
                tabindex="0"
                draggable="true"
                aria-label=aria_lbl
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if ev.alt_key() && ev.key() == "ArrowUp" && idx > 0 {
                        ev.prevent_default();
                        bound_streams.update(|l| reorder_vec(l, idx, idx - 1));
                    } else if ev.alt_key() && ev.key() == "ArrowDown" && idx + 1 < len {
                        ev.prevent_default();
                        bound_streams.update(|l| reorder_vec(l, idx, idx + 1));
                    }
                }
                on:dragstart=move |ev: web_sys::DragEvent| {
                    drag_from.set(Some(idx));
                    if let Some(dt) = ev.data_transfer() {
                        let _ = dt.set_data("text/plain", &idx.to_string());
                    }
                }
                on:dragover=move |ev: web_sys::DragEvent| {
                    ev.prevent_default();
                    drag_over.set(Some(idx));
                }
                on:drop=move |ev: web_sys::DragEvent| {
                    ev.prevent_default();
                    if let Some(from) = drag_from.get_untracked() {
                        bound_streams.update(|l| reorder_vec(l, from, idx));
                    }
                    drag_from.set(None);
                    drag_over.set(None);
                }
                on:dragend=move |_| {
                    drag_from.set(None);
                    drag_over.set(None);
                }
            >{kids}</div>
        }
        .into_any()
    }

    fn modal_shell(
        open_sig: RwSignal<Option<Value>>,
        card_cls: &'static str,
        aria_label: String,
        head: Vec<AnyView>,
        body: Vec<AnyView>,
        foot: Vec<AnyView>,
    ) -> AnyView {
        k::modal_shell(
            "backdrop confirm-layer",
            card_cls,
            aria_label,
            Box::new(move || open_sig.set(None)),
            head,
            body,
            Some(foot),
        )
    }

    pub fn reveal_modal(revealed_secret: RwSignal<Option<Value>>, body: Vec<AnyView>) -> AnyView {
        modal_shell(
            revealed_secret,
            "modal-card narrow",
            "One-Time Client Secret".to_string(),
            vec![
                dom::el(
                    "",
                    vec![
                        dom::el(
                            "flex",
                            vec![
                                sk::icon(IconKind::Lock, 17),
                                dom::h3_t("", "One-Time Secret Reveal".to_string()),
                            ],
                        ),
                        dom::div_t(
                            "card-sub",
                            "Copy these credentials now — Monarr only stores salted cryptographic hashes."
                                .to_string(),
                        ),
                    ],
                ),
                dom::btn_kids(
                    "btn sm ghost",
                    "Close".to_string(),
                    "Close".to_string(),
                    Box::new(move || revealed_secret.set(None)),
                    vec![sk::icon(IconKind::Close, 15)],
                ),
            ],
            body,
            vec![k::btn(
                "btn primary",
                "I Saved These Credentials",
                Box::new(move || revealed_secret.set(None)),
            )],
        )
    }

    pub fn video_el(
        src: RwSignal<String>,
        on_err: Box<dyn Fn()>,
        on_playing: Box<dyn Fn()>,
    ) -> AnyView {
        let on_err = StoredValue::new_local(on_err);
        let on_playing = StoredValue::new_local(on_playing);
        dom::show_if_boxed(
            Box::new(move || !src.get().is_empty()),
            Box::new(move || {
                view! {
                    <video
                        controls=true
                        autoplay=true
                        playsinline=true
                        class="w-full"
                        style:max-height="68vh"
                        style:background="#000"
                        style:border-radius="6px"
                        prop:src=move || src.get()
                        on:playing=move |_| on_playing.with_value(|f| f())
                        on:error=move |_| {
                            if !src.get_untracked().is_empty() {
                                on_err.with_value(|f| f());
                            }
                        }
                    />
                }
                .into_any()
            }),
        )
    }

    pub fn dialog_modal(
        open_sig: RwSignal<Option<Value>>,
        title: String,
        body: Vec<AnyView>,
        foot: Vec<AnyView>,
    ) -> AnyView {
        let aria_title = title.clone();
        modal_shell(
            open_sig,
            "modal-card wide",
            aria_title,
            vec![
                dom::h3_t("", title),
                dom::btn_kids(
                    "btn sm ghost",
                    "Close".to_string(),
                    String::new(),
                    Box::new(move || open_sig.set(None)),
                    vec![sk::icon(IconKind::Close, 15)],
                ),
            ],
            body,
            foot,
        )
    }
}

fn navigate_vod_download(vod_id: &str, episode_id: &str, wt: &str) {
    let mut qs = String::new();
    if !wt.is_empty() {
        qs.push_str(&crate::api::fmt_pre("?wt=", &(url_encode(wt))));
    }
    if !episode_id.is_empty() {
        qs.push_str(if qs.is_empty() { "?" } else { "&" });
        qs.push_str(&crate::api::fmt_pre(
            "episode_id=",
            &(url_encode(episode_id)),
        ));
    }
    let path = crate::api::sbuf!("/api/v1/livetv/vod/", url_encode(vod_id), "/download", qs);
    let _ = window().location().set_href(&path);
}

fn trigger_vod_download(app: AppState, vod_id: String, episode_id: String) {
    if get_token().is_some() {
        let body = json!({ "scope": "vod_download", "id": vod_id });
        spawn_req_res(
            "POST",
            "/api/v1/livetv/watch-ticket".into(),
            Some(body),
            Box::new(move |res| match res {
                Ok(v) => navigate_vod_download(&vod_id, &episode_id, s_field(&v, &["wt"])),
                Err(e) => app.toast(
                    "danger",
                    crate::api::fmt_pre("Download ticket failed: ", &e),
                ),
            }),
        );
    } else {
        navigate_vod_download(&vod_id, &episode_id, "");
    }
}

fn render_watch_modal(watch_target: RwSignal<Option<Value>>) -> AnyView {
    let mode = hk::sig_str("remux");
    let src_url = hk::sig_str("");
    let err_msg = hk::sig_str("");
    let req_gen = RwSignal::new(0u64);

    k::effect(Box::new(move || {
        let target = watch_target.get();
        let m = mode.get();
        let my_gen = req_gen.get_untracked().wrapping_add(1);
        req_gen.set(my_gen);
        err_msg.set(String::new());
        src_url.set(String::new());
        let Some(t) = target else {
            return;
        };
        let scope = s_field(&t, &["scope"]).to_string();
        let id = s_field(&t, &["id"]).to_string();
        let ep_id = s_field(&t, &["episode_id"]).to_string();
        if id.is_empty() {
            return;
        }
        let base = if scope == "vod" {
            let mut u =
                crate::api::sbuf!("/api/v1/livetv/vod/", url_encode(&id), "/watch?mode=", m);
            if !ep_id.is_empty() {
                u.push_str(&crate::api::fmt_pre("&episode_id=", &(url_encode(&ep_id))));
            }
            u
        } else {
            crate::api::sbuf!(
                "/api/v1/livetv/channels/",
                url_encode(&id),
                "/watch?mode=",
                m
            )
        };
        if get_token().is_some() {
            let body = json!({ "scope": scope, "id": id });
            spawn_req_res(
                "POST",
                "/api/v1/livetv/watch-ticket".into(),
                Some(body),
                Box::new(move |res| {
                    if req_gen.try_get_untracked() != Some(my_gen) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let wt = s_field(&v, &["wt"]);
                            if wt.is_empty() {
                                err_msg.set("Missing watch ticket".into());
                            } else {
                                err_msg.set(String::new());
                                src_url.set(crate::api::sbuf!(base, "&wt=", url_encode(wt)));
                            }
                        }
                        Err(e) => {
                            let (_, msg) = classify_watch_error(&e.to_string());
                            err_msg.set(msg);
                        }
                    }
                }),
            );
        } else {
            err_msg.set(String::new());
            src_url.set(base);
        }
    }));

    k::show_if(
        Box::new(move || watch_target.get().is_some()),
        Box::new(move || {
            let title = watch_target
                .get()
                .map(|v| s_field(&v, &["title"]).to_string())
                .unwrap_or_else(|| "Live Player".into());
            let controls = k::div(
                "row",
                vec![
                    k::div(
                        "segmented",
                        vec![
                            lt::seg_tab(
                                Box::new(move || mode.get() == "remux"),
                                "Remux (Fast)",
                                Box::new(move || mode.set("remux".into())),
                            ),
                            lt::seg_tab(
                                Box::new(move || mode.get() == "transcode"),
                                "Transcode (H.264)",
                                Box::new(move || mode.set("transcode".into())),
                            ),
                        ],
                    ),
                    k::dyn_v(Box::new(move || {
                        let m = mode.get();
                        k::span("badge mono", m)
                    })),
                ],
            );
            let err_banner = k::show_if(
                Box::new(move || !err_msg.get().is_empty()),
                Box::new(move || {
                    k::div(
                        "banner warn",
                        vec![
                            k::span("", err_msg.get()),
                            k::btn(
                                "btn sm primary",
                                "Retry Transcode",
                                Box::new(move || mode.set("transcode".into())),
                            ),
                        ],
                    )
                }),
            );
            let player = lt::video_el(
                src_url,
                Box::new(move || {
                    let (_, msg) = classify_watch_error(
                        "stream_load_failed: channel held / off air (503) or tuner unavailable",
                    );
                    err_msg.set(msg);
                }),
                Box::new(move || {
                    let _ = err_msg.try_set(String::new());
                }),
            );
            lt::dialog_modal(
                watch_target,
                if expect_context::<AppState>().incognito.get() {
                    "Live Player".to_string()
                } else {
                    title
                },
                vec![controls, err_banner, player],
                vec![k::btn(
                    "btn sm ghost",
                    "Close",
                    Box::new(move || watch_target.set(None)),
                )],
            )
        }),
    )
}

fn fetch_json(url: String, on_ok: Box<dyn FnOnce(Value)>, on_err: Option<Box<dyn FnOnce(u16)>>) {
    spawn_req_res(
        "GET",
        url,
        None,
        Box::new(move |res| match res {
            Ok(v) => on_ok(v),
            Err(e) => {
                if let Some(cb) = on_err {
                    cb(e.status);
                }
            }
        }),
    );
}

fn fetch_list(url: String, keys: &'static [&'static str], target: RwSignal<Vec<Value>>) {
    fetch_json(
        url,
        Box::new(move |v| target.set(arr_field(&v, keys).to_vec())),
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_api(
    app: AppState,
    method: &'static str,
    ep: String,
    body: Value,
    ok_msg: &'static str,
    err_prefix: &'static str,
    refresh: bool,
    on_ok: Option<Box<dyn FnOnce(Value)>>,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    let (http_method, req_body) = match method {
        "PUT" => ("PUT", Some(body)),
        "DELETE" => ("DELETE", None),
        _ => ("POST", Some(body)),
    };
    spawn_req_res(
        http_method,
        ep,
        req_body,
        Box::new(move |res| {
            match res {
                Ok(v) => {
                    if let Some(cb) = on_ok {
                        cb(v);
                    }
                    if !ok_msg.is_empty() {
                        app.toast("ok", ok_msg);
                    }
                    if refresh {
                        app.trigger_refresh();
                    }
                }
                Err(e) => app.toast("danger", crate::api::sbuf!(err_prefix, ": ", e)),
            }
            if let Some(fin) = on_finally {
                fin();
            }
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn ask_danger(
    app: AppState,
    title: &'static str,
    subtitle: String,
    blast_summary: String,
    confirm_label: &'static str,
    endpoint: String,
    method: &'static str,
    payload: Value,
    on_done_msg: &'static str,
) {
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: title.to_string(),
        subtitle,
        blast_summary,
        confirm_label: confirm_label.to_string(),
        ack_label: None,
        endpoint,
        method: method.to_string(),
        payload,
        on_done_msg: on_done_msg.to_string(),
    }));
}

fn group_options(
    app: AppState,
    groups: RwSignal<Vec<Value>>,
    empty_lbl: &'static str,
) -> Box<dyn Fn() -> Vec<(String, String)> + Send + Sync> {
    Box::new(move || {
        let incog = app.incognito.get();
        let mut opts = vec![(String::new(), empty_lbl.to_string())];
        for g in groups.get() {
            if !(incog && b_field(&g, &["is_adult", "adult"])) {
                opts.push((
                    s_field(&g, &["id"]).to_string(),
                    s_field(&g, &["name"]).to_string(),
                ));
            }
        }
        opts
    })
}

fn named_options(
    sig: RwSignal<Vec<Value>>,
    empty_lbl: &'static str,
    limit: usize,
) -> Box<dyn Fn() -> Vec<(String, String)> + Send + Sync> {
    Box::new(move || {
        let mut opts = vec![(String::new(), empty_lbl.to_string())];
        for item in sig.get().into_iter().take(limit) {
            opts.push((
                s_field(&item, &["id"]).to_string(),
                s_field(&item, &["name"]).to_string(),
            ));
        }
        opts
    })
}

// ---------------------------------------------------------------------------
// Helpers: Bitrate, Timestamps, Adult Filtering & Priority Moves
// ---------------------------------------------------------------------------

fn fmt_bitrate(bps: u64) -> String {
    if bps == 0 {
        return "0 kbps".to_string();
    }
    if bps >= 1_000_000 {
        crate::api::fmt_suf(&(fmt_fixed2((bps as f64) / 1_000_000.0)), " Mbps")
    } else if bps >= 1_000 {
        crate::api::fmt_suf(&(fmt_fixed0((bps as f64) / 1_000.0)), " kbps")
    } else {
        crate::api::fmt_suf(&(bps), " bps")
    }
}

fn now_epoch_secs() -> i64 {
    (js_sys::Date::now() / 1000.0).floor() as i64
}

fn fmt_epoch_hm(epoch: i64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    crate::api::sbuf!(
        crate::api::PadVal(&(d.get_hours()), 2),
        ":",
        crate::api::PadVal(&(d.get_minutes()), 2)
    )
}

fn fmt_epoch_date(epoch: i64) -> String {
    if epoch <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    crate::api::sbuf!(
        crate::api::PadVal(&(d.get_full_year()), 4),
        "-",
        crate::api::PadVal(&(d.get_month() + 1), 2),
        "-",
        crate::api::PadVal(&(d.get_date()), 2)
    )
}

fn expiry_badge(exp_epoch: i64) -> (&'static str, String) {
    if exp_epoch <= 0 {
        return ("info", "No expiry".to_string());
    }
    let diff = exp_epoch - now_epoch_secs();
    if diff <= 0 {
        (
            "danger",
            crate::api::fmt_pre("Expired ", &(fmt_epoch_date(exp_epoch))),
        )
    } else if diff <= 7 * 86400 {
        let days = (diff / 86400).max(1);
        ("warn", crate::api::fmt_wrap("Expires in ", &(days), "d"))
    } else {
        (
            "ok",
            crate::api::fmt_pre("Exp ", &(fmt_epoch_date(exp_epoch))),
        )
    }
}

fn adult_group_ids(groups: &[Value]) -> BTreeSet<String> {
    groups
        .iter()
        .filter(|g| b_field(g, &["is_adult", "adult"]))
        .map(|g| s_field(g, &["id"]).to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

fn is_channel_adult(ch: &Value, adult_groups: &BTreeSet<String>) -> bool {
    if b_field(ch, &["is_adult", "adult"]) {
        return true;
    }
    let gid = s_field(ch, &["group_id"]);
    !gid.is_empty() && adult_groups.contains(gid)
}

fn reorder_vec(items: &mut Vec<Value>, from: usize, to: usize) {
    if from < items.len() && to < items.len() && from != to {
        let item = items.remove(from);
        items.insert(to, item);
    }
}

fn current_origin() -> String {
    window()
        .location()
        .origin()
        .unwrap_or_else(|_| "http://localhost:8787".to_string())
}

// ---------------------------------------------------------------------------
// Root Workspace: 4 Segmented Sub-Views inside Operations -> Live TV
// ---------------------------------------------------------------------------

#[component]
pub fn LiveTvWorkspace(sub: Signal<LiveTvSubTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let module_unavail = hk::sig_bool(false);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        if !app.is_module_compiled("live-tv") {
            module_unavail.set(true);
            return;
        }
        fetch_json(
            "/api/v1/livetv/telemetry".to_string(),
            Box::new(move |_| module_unavail.set(false)),
            Some(Box::new(move |status| {
                if status == 503 {
                    module_unavail.set(true);
                }
            })),
        );
    }));

    let watch_target = RwSignal::new(Option::<Value>::None);

    let tabs = [
        (LiveTvSubTab::Dashboard, "Dashboard"),
        (LiveTvSubTab::Studio, "Channel & Stream Studio"),
        (LiveTvSubTab::Guide, "EPG Guide & Matcher"),
        (LiveTvSubTab::Dvr, "DVR"),
        (LiveTvSubTab::Vod, "VOD & Series"),
        (LiveTvSubTab::Endpoints, "Sources & Endpoints"),
    ]
    .into_iter()
    .map(|(t, lbl)| {
        lt::seg_tab(
            Box::new(move || sub.get() == t),
            lbl,
            Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(t)))),
        )
    })
    .collect();

    k::div(
        "page-wrap",
        vec![
            k::div(
                "toolbar",
                vec![
                    k::div(
                        "toolbar-group",
                        vec![hk::div_role(
                            "segmented",
                            "",
                            "tablist",
                            "Live TV Views",
                            tabs,
                        )],
                    ),
                    k::div(
                        "toolbar-group",
                        vec![
                            k::dyn_v(Box::new(move || {
                                let live = app.livetv_telemetry.get();
                                let active = i_field(&live, &["active_channels"]);
                                let viewers = i_field(&live, &["active_clients"]);
                                let tone = if active > 0 { "ok" } else { "info" };
                                sk::status_badge(
                                    tone,
                                    crate::api::sbuf!(active, " live · ", viewers, " viewers"),
                                )
                            })),
                            sk::btn_icon("btn sm", IconKind::Refresh, 14, "Refresh", move || {
                                app.trigger_refresh();
                            }),
                        ],
                    ),
                ],
            ),
            k::show_if(
                Box::new(move || module_unavail.get()),
                Box::new(move || {
                    hk::div_role(
                        "banner warn",
                        "",
                        "alert",
                        "",
                        vec![
                            k::div(
                                "flex wrap",
                                vec![
                                    sk::status_badge(
                                        "warn",
                                        "Live TV Module Unavailable".to_string(),
                                    ),
                                    k::span(
                                        "field-hint",
                                        "Enable [live_tv] in configuration or start the live-tv module to manage IPTV streams, EPG, and HDHomeRun/XC endpoints.".to_string(),
                                    ),
                                ],
                            ),
                            k::btn(
                                "btn sm primary",
                                "Open Setup & Modules",
                                Box::new(move || app.navigate(Route::Settings(SettingsTab::Setup))),
                            ),
                        ],
                    )
                }),
            ),
            k::dyn_v(Box::new(move || match sub.get() {
                LiveTvSubTab::Dashboard => live_tv_dashboard(app),
                LiveTvSubTab::Studio => live_tv_studio(app, watch_target),
                LiveTvSubTab::Guide => live_tv_guide(app, watch_target),
                LiveTvSubTab::Dvr => live_tv_dvr(app),
                LiveTvSubTab::Vod => live_tv_vod(app, watch_target),
                LiveTvSubTab::Endpoints => live_tv_endpoints(app),
            })),
            render_watch_modal(watch_target),
        ],
    )
}

// ---------------------------------------------------------------------------
// Sub-View 1: Live Dashboard (KPIs, Provider Health & Slots, Live Sessions)
// ---------------------------------------------------------------------------

fn live_tv_dashboard(app: AppState) -> AnyView {
    let telemetry = hk::sig_null();
    let sessions = hk::sig_vals();
    let sources = hk::sig_vals();
    let dash_err = hk::sig_str("");
    let dash_gen = RwSignal::new(0u64);
    let syncing_id = dom::sig_opt_str();
    let kick_target = RwSignal::new(Option::<Value>::None);
    let kick_busy = hk::sig_bool(false);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let _ev = app.livetv_event_tick.get();
        let my_gen = dash_gen.get_untracked().wrapping_add(1);
        dash_gen.set(my_gen);
        dash_err.set(String::new());
        fetch_json(
            "/api/v1/livetv/telemetry".to_string(),
            Box::new(move |v| {
                if dash_gen.try_get_untracked() == Some(my_gen) {
                    let _ = telemetry.try_set(v);
                }
            }),
            Some(Box::new(move |st| {
                if dash_gen.try_get_untracked() == Some(my_gen) && st != 503 {
                    let _ = dash_err.try_set(format!("Telemetry load failed (HTTP {st})"));
                }
            })),
        );
        fetch_json(
            "/api/v1/livetv/sessions".to_string(),
            Box::new(move |v| {
                if dash_gen.try_get_untracked() == Some(my_gen) {
                    let _ = sessions.try_set(arr_field(&v, &["sessions", "items"]).to_vec());
                }
            }),
            Some(Box::new(move |st| {
                if dash_gen.try_get_untracked() == Some(my_gen) && st != 503 {
                    let _ = dash_err.try_set(format!("Sessions load failed (HTTP {st})"));
                }
            })),
        );
        fetch_json(
            "/api/v1/livetv/sources".to_string(),
            Box::new(move |v| {
                if dash_gen.try_get_untracked() == Some(my_gen) {
                    let _ = sources.try_set(arr_field(&v, &["sources", "items"]).to_vec());
                }
            }),
            Some(Box::new(move |st| {
                if dash_gen.try_get_untracked() == Some(my_gen) && st != 503 {
                    let _ = dash_err.try_set(format!("Sources load failed (HTTP {st})"));
                }
            })),
        );
    }));

    let kpi_section = k::dyn_v(Box::new(move || {
        let snap = telemetry.get();
        let live = app.livetv_telemetry.get();
        let srcs = sources.get();

        let ach = if !live.is_null() {
            i_field(&live, &["active_channels"])
        } else {
            i_field(&snap, &["active_channels"])
        };
        let mch = i_field(&snap, &["max_active_channels"]).max(4);
        let acl = if !live.is_null() {
            i_field(&live, &["active_clients"])
        } else {
            i_field(&snap, &["active_clients", "connected_clients"])
        };
        let mcl = i_field(&snap, &["max_total_clients"]).max(16);
        let bps = if !live.is_null() {
            i_field(&live, &["total_bitrate_bps"]).max(0) as u64
        } else {
            i_field(&snap, &["total_bitrate_bps"]).max(0) as u64
        };
        let tslots: i64 = {
            let from_snap = i_field(&snap, &["total_provider_slots", "provider_slots_total"]);
            if from_snap > 0 {
                from_snap
            } else {
                srcs.iter()
                    .filter(|s| b_field(s, &["enabled"]))
                    .map(|s| i_field(s, &["max_connections"]).max(0))
                    .sum()
            }
        };
        let uslots = i_field(&snap, &["used_provider_slots", "provider_slots_used"]).max(ach);

        let ch_tone = if ach >= mch { "warn" } else { "" };
        let slot_tone = if tslots > 0 && uslots >= tslots {
            "danger"
        } else {
            ""
        };
        k::div(
            "kpi-grid",
            vec![
                hk::kpi_tone(
                    "Active Channels",
                    crate::api::fmt_one(&(ach)),
                    crate::api::fmt_wrap("Cap: ", &(mch), " concurrent channels"),
                    ch_tone,
                ),
                sk::kpi_card(
                    "Connected Viewers",
                    crate::api::fmt_one(&(acl)),
                    crate::api::fmt_wrap("Cap: ", &(mcl), " total client sessions"),
                ),
                sk::kpi_card(
                    "Aggregate Bitrate",
                    fmt_bitrate(bps),
                    "Live 1-to-N proxy fan-out".to_string(),
                ),
                hk::kpi_tone(
                    "Provider Slots",
                    crate::api::sbuf!(uslots, " / ", tslots),
                    "Shared upstream provider semaphore".to_string(),
                    slot_tone,
                ),
            ],
        )
    }));

    let providers_card = lt::card(vec![
        sk::card_head(
            "Provider Account Health & Slot Utilization",
            "Upstream IPTV sources, expiration status, and connection semaphore headroom",
            vec![k::btn(
                "btn sm",
                "Manage Sources",
                Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))),
            )],
        ),
        k::dyn_v(Box::new(move || {
            let list = sources.get();
            if list.is_empty() {
                return sk::empty_state(
                    "No Live TV sources configured",
                    "Add an M3U or Xtream Codes provider under Sources & Endpoints to ingest channels.",
                );
            }
            let snap = telemetry.get();
            let slot_map = arr_field(&snap, &["provider_slots", "sources"]);
            let cards = list
                .into_iter()
                .map(|src| render_provider_health_card(app, src, slot_map, syncing_id))
                .collect();
            k::div("auto-grid", cards)
        })),
    ]);

    let sessions_card = lt::card(vec![
        sk::card_head(
            "Active Streaming Sessions",
            "Real-time 1-to-N proxy channels driven by /ws/events with instant Failover, Reconnect, and 2-phase Kick/Kill",
            vec![],
        ),
        k::dyn_v(Box::new(move || {
            let incog = app.incognito.get();
            let list: Vec<Value> = sessions
                .get()
                .into_iter()
                .filter(|s| !(incog && b_field(s, &["is_adult", "adult"])))
                .collect();
            if list.is_empty() {
                return sk::empty_state(
                    "No active Live TV streams",
                    "Active channels, bitrates, buffer fill, and connected clients appear here automatically when viewers tune in.",
                );
            }
            let rows = list
                .into_iter()
                .map(|sess| render_session_row(app, sess, kick_target))
                .collect();
            sk::table_view(
                &[
                    "Channel",
                    "Upstream / State",
                    "Viewers",
                    "Bitrate",
                    "Buffer",
                    "Failovers",
                    "Controls",
                ],
                rows,
            )
        })),
    ]);

    let events_card = lt::card(vec![
        k::card_head(
            "Live TV Event Feed".to_string(),
            k::span(
                "field-hint",
                "Failovers, source expiry alerts, EPG syncs, and session changes".to_string(),
            ),
        ),
        k::dyn_v(Box::new(move || {
            let evs: Vec<Value> = app
                .events
                .get()
                .into_iter()
                .filter(|e| s_field(e, &["type", "event_type", "kind"]).starts_with("live_tv_"))
                .take(25)
                .collect();
            if evs.is_empty() {
                return k::div_text(
                    "field-hint",
                    "No Live TV events recorded yet in this session.".to_string(),
                );
            }
            let rows = evs
                .into_iter()
                .map(|e| {
                    let (kind, ts, msg) = format_event_summary(&e);
                    let tone = if kind.contains("unavailable") || kind.contains("alert") {
                        "warn"
                    } else if kind.contains("failover") {
                        "accent"
                    } else {
                        "info"
                    };
                    k::div(
                        "event-row",
                        vec![
                            sk::el_s(
                                "flex",
                                "min-width:0;",
                                vec![
                                    sk::status_badge(tone, kind.replace("live_tv_", "")),
                                    k::span("sensitive-text trunc", msg),
                                ],
                            ),
                            k::span("mono field-hint", ts),
                        ],
                    )
                })
                .collect();
            k::div("event-feed", rows)
        })),
    ]);

    let err_banner = k::show_if(
        Box::new(move || !dash_err.get().is_empty()),
        Box::new(move || {
            k::div(
                "banner warn",
                vec![
                    k::span("f-1", dash_err.get()),
                    dom::btn("btn sm", "Retry", move || app.trigger_refresh()),
                ],
            )
        }),
    );

    let kick_modal = k::show_if(
        Box::new(move || kick_target.get().is_some()),
        Box::new(move || {
            let kt = kick_target.get().unwrap_or(Value::Null);
            let ch_id = s_field(&kt, &["channel_id"]).to_string();
            let ch_name = s_field(&kt, &["channel_name"]).to_string();
            let cid_run = ch_id.clone();
            lt::dialog_modal(
                kick_target,
                "Kick / Kill Channel Viewers".to_string(),
                vec![
                    lt::strong_sens(ch_name),
                    dom::p_t(
                        "field-hint",
                        format!("Disconnects all active viewers on channel {ch_id}."),
                    ),
                ],
                vec![
                    k::btn(
                        "btn sm ghost",
                        "Cancel",
                        Box::new(move || kick_target.set(None)),
                    ),
                    lt::btn_d(
                        "btn sm danger",
                        "Kill Channel Viewers".to_string(),
                        Box::new(move || kick_busy.get()),
                        Box::new(move || {
                            if kick_busy.get_untracked() || cid_run.is_empty() {
                                return;
                            }
                            kick_busy.set(true);
                            spawn_req_res(
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/livetv/channels/",
                                    &(url_encode(&cid_run)),
                                    "/kick",
                                ),
                                Some(json!({})),
                                Box::new(move |res| {
                                    let _ = kick_busy.try_set(false);
                                    let _ = kick_target.try_set(None);
                                    match res {
                                        Ok(v) => {
                                            let kicked_cnt = i_field(&v, &["kicked_count"]);
                                            let kicked_ok = v
                                                .get("kicked")
                                                .and_then(Value::as_bool)
                                                .unwrap_or(kicked_cnt > 0);
                                            if !kicked_ok || kicked_cnt == 0 {
                                                app.toast(
                                                    "warn",
                                                    "No active viewers were disconnected on that channel.",
                                                );
                                            } else {
                                                app.toast(
                                                    "ok",
                                                    format!("Disconnected {kicked_cnt} active viewer(s)"),
                                                );
                                            }
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast("danger", format!("Kick failed: {e}")),
                                    }
                                }),
                            );
                        }),
                    ),
                ],
            )
        }),
    );

    k::div(
        "stack",
        vec![
            err_banner,
            kpi_section,
            providers_card,
            sessions_card,
            events_card,
            kick_modal,
        ],
    )
}

fn render_provider_health_card(
    app: AppState,
    src: Value,
    slot_map: &[Value],
    syncing_id: RwSignal<Option<String>>,
) -> AnyView {
    let id = s_field(&src, &["id"]).to_string();
    let id_sync = id.clone();
    let id_cmp = id.clone();
    let name = s_field(&src, &["name"]).to_string();
    let kind = s_field(&src, &["kind"]).to_ascii_uppercase();
    let host = s_field(&src, &["host_hint"]).to_string();
    let enabled = b_field(&src, &["enabled"]);
    let max_conn = i_field(&src, &["max_connections"]).max(1);
    let up_max = i_field(&src, &["upstream_max_conns"]);
    let streams = i_field(&src, &["last_sync_streams"]);
    let exp_at = i_field(&src, &["account_expires_at"]);
    let acc_status = s_field(&src, &["account_status"]).to_string();
    let last_err = s_field(&src, &["last_error"]).to_string();
    let last_sync = short_iso_time(s_field(&src, &["last_sync_at"]));

    let used = slot_map
        .iter()
        .find(|s| s_field(s, &["source_id", "id"]) == id)
        .map(|s| i_field(s, &["active", "used", "in_use"]).max(0))
        .unwrap_or(0);
    let pct = ((used as f64 / max_conn as f64) * 100.0).clamp(0.0, 100.0);
    let bar_tone = if pct >= 95.0 {
        "danger"
    } else if pct >= 75.0 {
        "warn"
    } else {
        "ok"
    };
    let (exp_tone, exp_lbl) = expiry_badge(exp_at);
    let health_tone = if !enabled {
        "info"
    } else if !last_err.is_empty()
        || acc_status.eq_ignore_ascii_case("expired")
        || acc_status.eq_ignore_ascii_case("banned")
    {
        "danger"
    } else {
        "ok"
    };
    let health_lbl = if !enabled {
        "Disabled".to_string()
    } else if !last_err.is_empty() {
        "Error".to_string()
    } else if !acc_status.is_empty() {
        acc_status
    } else {
        "Healthy".to_string()
    };

    let slot_txt = if up_max > 0 {
        crate::api::sbuf!(used, " / ", max_conn, " (upstream ", up_max, ")")
    } else {
        crate::api::sbuf!(used, " / ", max_conn)
    };
    let sync_txt = crate::api::sbuf!(
        streams,
        " streams · synced ",
        if last_sync.is_empty() {
            "never"
        } else {
            &last_sync
        }
    );

    let mut kids = vec![
        k::div(
            "row",
            vec![
                sk::el_s(
                    "flex",
                    "min-width:0;",
                    vec![
                        sk::strong_cls("trunc sensitive-text", name),
                        k::span("badge mono", kind),
                    ],
                ),
                sk::status_badge(health_tone, health_lbl),
            ],
        ),
        k::div(
            "row field-hint",
            vec![
                k::span(
                    "sensitive-text trunc mono",
                    if host.is_empty() {
                        "Vault-sealed URL".to_string()
                    } else {
                        host
                    },
                ),
                sk::status_badge(exp_tone, exp_lbl),
            ],
        ),
        sk::el_s(
            "stack",
            "gap:4px;",
            vec![
                sk::el_s(
                    "row",
                    "font-size:12px;",
                    vec![
                        k::span("field-hint", "Provider Slots".to_string()),
                        k::span("mono", slot_txt),
                    ],
                ),
                hk::progress_bar(pct, "progress-track", bar_tone, used, max_conn),
            ],
        ),
        sk::el_s(
            "row",
            "font-size:12px;",
            vec![
                k::span("field-hint", sync_txt),
                lt::btn_d(
                    "btn xs",
                    "Sync".to_string(),
                    Box::new(move || syncing_id.get().as_deref() == Some(id_cmp.as_str())),
                    Box::new(move || {
                        let sid = id_sync.clone();
                        syncing_id.set(Some(sid.clone()));
                        run_api(
                            app,
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/livetv/sources/",
                                &(url_encode(&sid)),
                                "/sync",
                            ),
                            json!({}),
                            "Source sync complete",
                            "Sync failed",
                            true,
                            None,
                            Some(Box::new(move || syncing_id.set(None))),
                        );
                    }),
                ),
            ],
        ),
    ];
    if !last_err.is_empty() {
        kids.push(dom::div_t("field-hint fg-danger sensitive-text", last_err));
    }
    k::div("subbox stack", kids)
}

fn render_session_row(app: AppState, sess: Value, kick_target: RwSignal<Option<Value>>) -> AnyView {
    let ch_id = s_field(&sess, &["channel_id", "id"]).to_string();
    let ch_name = s_field(&sess, &["channel_name", "name"]).to_string();
    let stream_lbl = s_field(&sess, &["stream_name", "active_stream_id", "stream_id"]).to_string();
    let state_lbl = s_field(&sess, &["state", "status"]).to_string();
    let viewers = i_field(&sess, &["client_count", "viewers"]);
    let bps = i_field(&sess, &["bitrate_bps"]).max(0) as u64;
    let buf_pct = f_field(&sess, &["buffer_fill_pct", "buffer_pct"]).clamp(0.0, 100.0);
    let failovers = i_field(&sess, &["failover_count", "failovers"]);
    let clients = arr_field(&sess, &["clients"]).to_vec();

    let ch_failover = ch_id.clone();
    let ch_reconnect = ch_id.clone();
    let kick_target_id = ch_id.clone();
    let kick_name = ch_name.clone();

    let state_tone = match state_lbl.to_ascii_lowercase().as_str() {
        "streaming" | "active" => "ok",
        "failing_over" | "connecting" | "draining" => "warn",
        "exhausted" | "error" => "danger",
        _ => "accent",
    };

    let mut ch_cell = vec![sk::el_s(
        "",
        "font-weight:600;",
        vec![lt::sens(if ch_name.is_empty() { ch_id } else { ch_name })],
    )];
    if !clients.is_empty() {
        let chips = clients
            .into_iter()
            .map(|cl| {
                let cid = s_field(&cl, &["session_id", "client_session_id", "id"]).to_string();
                let cip = s_field(&cl, &["client_ip", "ip", "remote_ip"]).to_string();
                let cname = s_field(&cl, &["client_name", "username", "token_prefix"]).to_string();
                let lbl = if !cname.is_empty() && !cip.is_empty() {
                    crate::api::sbuf!(cname, " (", cip, ")")
                } else if !cname.is_empty() {
                    cname
                } else if !cip.is_empty() {
                    cip
                } else {
                    cid.clone()
                };
                let cid_kick = cid.clone();
                let lbl_kick = lbl.clone();
                lt::btn_kids_ds(
                    "chip",
                    String::new(),
                    "Kick this client session".to_string(),
                    Box::new(move || {
                        ask_danger(
                            app,
                            "Kick Live TV Client",
                            lbl_kick.clone(),
                            crate::api::fmt_wrap(
                                "Immediately disconnects client session ",
                                &(cid_kick),
                                " without stopping other viewers.",
                            ),
                            "Kick Client",
                            crate::api::fmt_wrap(
                                "/api/v1/livetv/sessions/",
                                &(url_encode(&cid_kick)),
                                "/kick",
                            ),
                            "POST",
                            json!({}),
                            "Client session kicked",
                        );
                    }),
                    vec![lt::sens(lbl), k::span("", "×".to_string())],
                )
            })
            .collect();
        ch_cell.push(sk::el_s("flex wrap", "margin-top:4px;gap:4px;", chips));
    }

    sk::tr_cells(vec![
        hk::td_ex("", "", String::new(), ch_cell),
        sk::td_v(
            "",
            k::div(
                "flex wrap",
                vec![
                    sk::status_badge(
                        state_tone,
                        if state_lbl.is_empty() {
                            "streaming".to_string()
                        } else {
                            state_lbl
                        },
                    ),
                    k::span("sensitive-text field-hint mono trunc", stream_lbl),
                ],
            ),
        ),
        sk::td_t("mono", viewers.to_string()),
        sk::td_t("mono", fmt_bitrate(bps)),
        sk::td_t("mono", crate::api::fmt_suf(&(fmt_fixed0(buf_pct)), "%")),
        sk::td_t("mono", failovers.to_string()),
        sk::td_v(
            "",
            k::div(
                "flex wrap",
                vec![
                    k::btn(
                        "btn xs",
                        "Failover",
                        Box::new(move || {
                            run_api(
                                app,
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/livetv/channels/",
                                    &(url_encode(&ch_failover)),
                                    "/failover",
                                ),
                                json!({}),
                                "Triggered upstream stream failover",
                                "Failover failed",
                                true,
                                None,
                                None,
                            );
                        }),
                    ),
                    k::btn(
                        "btn xs",
                        "Reconnect",
                        Box::new(move || {
                            run_api(
                                app,
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/livetv/channels/",
                                    &(url_encode(&ch_reconnect)),
                                    "/reconnect",
                                ),
                                json!({}),
                                "Upstream reconnect initiated",
                                "Reconnect failed",
                                true,
                                None,
                                None,
                            );
                        }),
                    ),
                    k::btn(
                        "btn xs danger",
                        "Kick / Kill",
                        Box::new(move || {
                            kick_target.set(Some(json!({
                                "channel_id": kick_target_id,
                                "channel_name": kick_name,
                            })));
                        }),
                    ),
                ],
            ),
        ),
    ])
}

// ---------------------------------------------------------------------------
// Sub-View 2: Channel & Stream Studio (Virtualized 10k+, Priority DnD/Kbd, Rules)
// ---------------------------------------------------------------------------

// The existing ID-based upserts use the database primary key for atomic retries.
// Reuse the same ID for an unchanged submission until the response is received.
#[derive(Clone, Copy)]
struct CreateIntent {
    busy: RwSignal<bool>,
    retry: RwSignal<Option<(Value, String)>>,
}

impl CreateIntent {
    fn new() -> Self {
        Self {
            busy: RwSignal::new(false),
            retry: RwSignal::new(None),
        }
    }

    fn identify(self, prefix: &str, mut body: Value) -> Value {
        let id = self
            .retry
            .get_untracked()
            .filter(|(last, _)| *last == body)
            .map(|(_, id)| id)
            .unwrap_or_else(|| {
                crate::api::sbuf!(
                    prefix,
                    js_sys::Date::now() as u64,
                    "-",
                    (js_sys::Math::random() * 9007199254740992.0) as u64
                )
            });
        self.retry.set(Some((body.clone(), id.clone())));
        if let Some(obj) = body.as_object_mut() {
            obj.set_val("id", Value::from(id));
        }
        body
    }
}

fn valid_client_network(input: &str) -> bool {
    let (address, mask) = input
        .split_once('/')
        .map_or((input, None), |(net, bits)| (net, Some(bits.trim())));
    let Ok(ip) = address.trim().parse::<std::net::IpAddr>() else {
        return false;
    };
    mask.is_none_or(|bits| {
        bits.parse::<u8>()
            .is_ok_and(|n| n <= if ip.to_canonical().is_ipv4() { 32 } else { 128 })
    })
}

#[derive(Clone, Copy)]
struct StudioState {
    groups: RwSignal<Vec<Value>>,
    stream_profiles: RwSignal<Vec<Value>>,
    sources: RwSignal<Vec<Value>>,
    catalog_mode: RwSignal<String>,
    search: RwSignal<String>,
    filter_group: RwSignal<String>,
    filter_source: RwSignal<String>,
    channels: RwSignal<Vec<Value>>,
    channels_total: RwSignal<usize>,
    ch_offset: RwSignal<usize>,
    streams: RwSignal<Vec<Value>>,
    streams_total: RwSignal<usize>,
    st_offset: RwSignal<usize>,
    scroll_top: RwSignal<f64>,
    selected_channel: RwSignal<Option<Value>>,
    bound_streams: RwSignal<Vec<Value>>,
    drag_from: RwSignal<Option<usize>>,
    drag_over: RwSignal<Option<usize>>,
    add_stream_id: RwSignal<String>,
    ed_name: RwSignal<String>,
    ed_number: RwSignal<String>,
    ed_group: RwSignal<String>,
    ed_profile: RwSignal<String>,
    ed_enabled: RwSignal<bool>,
    ed_hd: RwSignal<bool>,
    new_ch_name_intent: CreateIntent,
    new_ch_name: RwSignal<String>,
    new_ch_num: RwSignal<String>,
    new_grp_name_intent: CreateIntent,
    new_grp_name: RwSignal<String>,
    new_grp_adult: RwSignal<bool>,
    rules: RwSignal<Vec<Value>>,
    rule_name: RwSignal<String>,
    rule_src: RwSignal<String>,
    rule_grp_re: RwSignal<String>,
    rule_name_re: RwSignal<String>,
    rule_action: RwSignal<String>,
    rule_params: RwSignal<String>,
    rules_preview: RwSignal<Value>,
    playout_state: RwSignal<Value>,
    playout_resolve: RwSignal<Value>,
    playout_guide: RwSignal<Value>,
    pl_source_id: RwSignal<String>,
    pl_tz: RwSignal<String>,
    pl_expected_rev: RwSignal<String>,
    pl_items_spec: RwSignal<String>,
    pl_error: RwSignal<String>,
    pl_busy: RwSignal<bool>,
    ch_gen: RwSignal<u64>,
    st_gen: RwSignal<u64>,
    sel_gen: RwSignal<u64>,
    studio_err: RwSignal<String>,
    rules_preview_busy: RwSignal<bool>,
}

impl StudioState {
    fn new() -> Self {
        Self {
            groups: RwSignal::new(Vec::new()),
            stream_profiles: RwSignal::new(Vec::new()),
            sources: RwSignal::new(Vec::new()),
            catalog_mode: hk::sig_str("channels"),
            search: hk::sig_str(""),
            filter_group: hk::sig_str(""),
            filter_source: hk::sig_str(""),
            channels: RwSignal::new(Vec::new()),
            channels_total: RwSignal::new(0),
            ch_offset: RwSignal::new(0),
            streams: RwSignal::new(Vec::new()),
            streams_total: RwSignal::new(0),
            st_offset: RwSignal::new(0),
            scroll_top: RwSignal::new(0.0),
            selected_channel: RwSignal::new(None),
            bound_streams: RwSignal::new(Vec::new()),
            drag_from: RwSignal::new(None),
            drag_over: RwSignal::new(None),
            add_stream_id: hk::sig_str(""),
            ed_name: hk::sig_str(""),
            ed_number: hk::sig_str(""),
            ed_group: hk::sig_str(""),
            ed_profile: hk::sig_str(""),
            ed_enabled: hk::sig_bool(true),
            ed_hd: hk::sig_bool(true),
            new_ch_name_intent: CreateIntent::new(),
            new_ch_name: hk::sig_str(""),
            new_ch_num: hk::sig_str(""),
            new_grp_name_intent: CreateIntent::new(),
            new_grp_name: hk::sig_str(""),
            new_grp_adult: hk::sig_bool(false),
            rules: RwSignal::new(Vec::new()),
            rule_name: hk::sig_str(""),
            rule_src: hk::sig_str(""),
            rule_grp_re: hk::sig_str(""),
            rule_name_re: hk::sig_str(""),
            rule_action: hk::sig_str("create_channel"),
            rule_params: hk::sig_str("{}"),
            rules_preview: hk::sig_null(),
            playout_state: hk::sig_null(),
            playout_resolve: hk::sig_null(),
            playout_guide: hk::sig_null(),
            pl_source_id: hk::sig_str("virtual-studio"),
            pl_tz: hk::sig_str("UTC"),
            pl_expected_rev: hk::sig_str(""),
            pl_items_spec: hk::sig_str(""),
            pl_error: hk::sig_str(""),
            pl_busy: hk::sig_bool(false),
            ch_gen: RwSignal::new(0u64),
            st_gen: RwSignal::new(0u64),
            sel_gen: RwSignal::new(0u64),
            studio_err: hk::sig_str(""),
            rules_preview_busy: hk::sig_bool(false),
        }
    }

    fn load_playout(&self, ch_id: String) {
        let (p_state, p_res, p_guide, p_rev, p_err, selected, sel_gen) = (
            self.playout_state,
            self.playout_resolve,
            self.playout_guide,
            self.pl_expected_rev,
            self.pl_error,
            self.selected_channel,
            self.sel_gen,
        );
        let my_gen = sel_gen.get_untracked();
        p_err.set(String::new());
        p_state.set(Value::Null);
        p_res.set(Value::Null);
        p_guide.set(Value::Null);
        let base =
            crate::api::fmt_wrap("/api/v1/livetv/channels/", &url_encode(&ch_id), "/playout");
        let ch1 = ch_id.clone();
        fetch_json(
            base.clone(),
            Box::new(move |v| {
                if sel_gen.try_get_untracked() != Some(my_gen)
                    || selected
                        .try_get_untracked()
                        .flatten()
                        .as_ref()
                        .map(|c| s_field(c, &["id"]))
                        != Some(ch1.as_str())
                {
                    return;
                }
                let rev = v
                    .get("playout")
                    .and_then(|p| p.get("active"))
                    .map(|a| i_field(a, &["revision"]))
                    .unwrap_or(0);
                p_rev.set(if rev > 0 {
                    crate::api::fmt_one(&rev)
                } else {
                    String::new()
                });
                p_state.set(v);
            }),
            Some(Box::new(move |st| {
                if sel_gen.try_get_untracked() == Some(my_gen) && st != 404 && st != 503 {
                    let _ = p_err.try_set(format!("Playout load failed (HTTP {st})"));
                }
            })),
        );
        let ch2 = ch_id.clone();
        fetch_json(
            crate::api::fmt_suf(&base, "/resolve"),
            Box::new(move |v| {
                if sel_gen.try_get_untracked() == Some(my_gen)
                    && selected
                        .try_get_untracked()
                        .flatten()
                        .as_ref()
                        .map(|c| s_field(c, &["id"]))
                        == Some(ch2.as_str())
                {
                    p_res.set(v);
                }
            }),
            None,
        );
        fetch_json(
            crate::api::fmt_suf(&base, "/guide?hours=6"),
            Box::new(move |v| {
                if sel_gen.try_get_untracked() == Some(my_gen)
                    && selected
                        .try_get_untracked()
                        .flatten()
                        .as_ref()
                        .map(|c| s_field(c, &["id"]))
                        == Some(ch_id.as_str())
                {
                    p_guide.set(v);
                }
            }),
            None,
        );
    }

    fn load_channel_streams(&self, ch_id: String) {
        let bound = self.bound_streams;
        let selected = self.selected_channel;
        let sel_gen = self.sel_gen;
        let studio_err = self.studio_err;
        let my_gen = sel_gen.get_untracked().wrapping_add(1);
        sel_gen.set(my_gen);
        let ch_chk = ch_id.clone();
        fetch_json(
            crate::api::fmt_wrap(
                "/api/v1/livetv/channels/",
                &(url_encode(&ch_id)),
                "/streams",
            ),
            Box::new(move |v| {
                if sel_gen.try_get_untracked() != Some(my_gen)
                    || selected
                        .try_get_untracked()
                        .flatten()
                        .as_ref()
                        .map(|c| s_field(c, &["id"]))
                        != Some(ch_chk.as_str())
                {
                    return;
                }
                bound.set(arr_field(&v, &["streams", "items"]).to_vec());
            }),
            Some(Box::new(move |st| {
                if sel_gen.try_get_untracked() == Some(my_gen) {
                    bound.set(Vec::new());
                    let _ = studio_err.try_set(format!("Channel streams load failed (HTTP {st})"));
                }
            })),
        );
    }

    fn select_channel(&self, ch: Value) {
        let id = s_field(&ch, &["id"]).to_string();
        self.ed_name.set(s_field(&ch, &["name"]).to_string());
        let num = f_field(&ch, &["channel_number"]);
        self.ed_number.set(if num > 0.0 {
            crate::api::fmt_one(&(num))
        } else {
            String::new()
        });
        self.ed_group.set(s_field(&ch, &["group_id"]).to_string());
        self.ed_profile
            .set(s_field(&ch, &["stream_profile_id"]).to_string());
        self.ed_enabled.set(b_field(&ch, &["enabled"]));
        self.ed_hd.set(b_field(&ch, &["is_hd"]));
        self.selected_channel.set(Some(ch));
        if !id.is_empty() {
            self.load_channel_streams(id.clone());
            self.load_playout(id);
        }
    }

    fn save_bound_streams(&self, app: AppState) {
        let Some(ch) = self.selected_channel.get_untracked() else {
            return;
        };
        let ch_id = s_field(&ch, &["id"]).to_string();
        if ch_id.is_empty() {
            return;
        }
        let current = self.bound_streams.get_untracked();
        let mut stream_ids = Vec::with_capacity(current.len());
        let mut items = Vec::with_capacity(current.len());
        for (idx, row) in current.iter().enumerate() {
            let sid = row
                .get("binding")
                .map(|b| s_field(b, &["stream_id"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| s_field(row, &["stream_id", "id"]))
                .to_string();
            if sid.is_empty() {
                continue;
            }
            let enabled = row
                .get("binding")
                .map(|b| b.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true))
                .unwrap_or(true);
            let prof_ov = row
                .get("binding")
                .and_then(|b| b.get("profile_override_id"))
                .and_then(|x| x.as_str())
                .map(ToString::to_string);
            stream_ids.push(sid.clone());
            items.push(json!({
                "stream_id": sid,
                "priority": idx as i32,
                "enabled": enabled,
                "profile_override_id": prof_ov,
            }));
        }
        let st = *self;
        let reload_id = ch_id.clone();
        run_api(
            app,
            "PUT",
            crate::api::fmt_wrap(
                "/api/v1/livetv/channels/",
                &(url_encode(&ch_id)),
                "/streams",
            ),
            json!({ "streams": items, "stream_ids": stream_ids }),
            "Saved stream failover priority",
            "Failed to save stream priority",
            false,
            Some(Box::new(move |_| st.load_channel_streams(reload_id))),
            None,
        );
    }
}

fn live_tv_studio(app: AppState, watch_target: RwSignal<Option<Value>>) -> AnyView {
    let st = StudioState::new();

    // Load metadata (groups, stream profiles, sources, rules)
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        fetch_list(
            crate::api::fmt_wrap(
                "/api/v1/livetv/groups?include_adult=",
                &(inc_adult),
                "&include_hidden=true",
            ),
            &["groups", "items"],
            st.groups,
        );
        fetch_list(
            "/api/v1/livetv/stream-profiles".to_string(),
            &["stream_profiles", "profiles", "items"],
            st.stream_profiles,
        );
        fetch_list(
            "/api/v1/livetv/sources".to_string(),
            &["sources", "items"],
            st.sources,
        );
        fetch_json(
            "/api/v1/livetv/rules".to_string(),
            Box::new(move |v| {
                let next = arr_field(&v, &["rules", "items"]).to_vec();
                if st.rules.try_get_untracked().as_ref() != Some(&next) {
                    let _ = st.rules.try_set(next);
                    let _ = st.rules_preview.try_set(Value::Null);
                }
            }),
            None,
        );
    }));

    // Server-paginated channels fetch
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let q = st.search.get();
        let gid = st.filter_group.get();
        let off = st.ch_offset.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        let mut url = crate::api::sbuf!(
            "/api/v1/livetv/channels/page?limit=250&offset=",
            off,
            "&include_adult=",
            inc_adult
        );
        if !q.trim().is_empty() {
            url.push_str(&crate::api::fmt_pre("&q=", &(url_encode(q.trim()))));
        }
        if !gid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&group_id=", &(url_encode(&gid))));
        }
        let my_gen = st.ch_gen.get_untracked().wrapping_add(1);
        st.ch_gen.set(my_gen);
        st.studio_err.set(String::new());
        fetch_json(
            url,
            Box::new(move |v| {
                if st.ch_gen.try_get_untracked() != Some(my_gen) {
                    return;
                }
                let items = arr_field(&v, &["items", "channels"]).to_vec();
                let total = i_field(&v, &["total"]).max(items.len() as i64) as usize;
                if st.channels.is_disposed() {
                    return;
                }
                st.channels.set(items.clone());
                st.channels_total.set(total);
                if let Some(sel) = st.selected_channel.get_untracked() {
                    let sid = s_field(&sel, &["id"]);
                    if !sid.is_empty()
                        && q.trim().is_empty()
                        && gid.is_empty()
                        && off == 0
                        && total <= items.len()
                    {
                        if let Some(updated) = items.iter().find(|c| s_field(c, &["id"]) == sid) {
                            st.selected_channel.set(Some(updated.clone()));
                        } else {
                            st.selected_channel.set(None);
                            st.bound_streams.set(Vec::new());
                        }
                    }
                }
                if let Some(focus_id) = app.livetv_focus_channel.get_untracked() {
                    app.livetv_focus_channel.set(None);
                    if let Some(found) = items.into_iter().find(|c| s_field(c, &["id"]) == focus_id)
                    {
                        st.select_channel(found);
                    }
                }
            }),
            Some(Box::new(move |code| {
                if st.ch_gen.try_get_untracked() == Some(my_gen) && code != 503 {
                    let _ = st
                        .studio_err
                        .try_set(format!("Channels load failed (HTTP {code})"));
                }
            })),
        );
    }));

    // Server-paginated raw streams fetch
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        if st.catalog_mode.get() == "rules" {
            return;
        }
        let q = st.search.get();
        let sid = st.filter_source.get();
        let off = st.st_offset.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        let mut url = crate::api::sbuf!(
            "/api/v1/livetv/streams?limit=250&offset=",
            off,
            "&include_adult=",
            inc_adult
        );
        if !q.trim().is_empty() {
            url.push_str(&crate::api::fmt_pre("&q=", &(url_encode(q.trim()))));
        }
        if !sid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&source_id=", &(url_encode(&sid))));
        }
        let my_gen = st.st_gen.get_untracked().wrapping_add(1);
        st.st_gen.set(my_gen);
        fetch_json(
            url,
            Box::new(move |v| {
                if st.st_gen.try_get_untracked() != Some(my_gen) {
                    return;
                }
                let items = arr_field(&v, &["items", "streams"]).to_vec();
                let total = i_field(&v, &["total"]).max(items.len() as i64) as usize;
                st.streams.set(items);
                st.streams_total.set(total);
            }),
            Some(Box::new(move |code| {
                if st.st_gen.try_get_untracked() == Some(my_gen) && code != 503 {
                    let _ = st
                        .studio_err
                        .try_set(format!("Streams load failed (HTTP {code})"));
                }
            })),
        );
    }));

    // Clear selected adult channel immediately when entering Incognito mode
    k::effect(Box::new(move || {
        if app.incognito.get() {
            let adult_ids = adult_group_ids(&st.groups.get());
            if let Some(sel) = st.selected_channel.get_untracked() {
                if is_channel_adult(&sel, &adult_ids) {
                    st.selected_channel.set(None);
                    st.bound_streams.set(Vec::new());
                }
            }
        }
    }));

    let studio_err_banner = k::show_if(
        Box::new(move || !st.studio_err.get().is_empty()),
        Box::new(move || {
            k::div(
                "banner danger row",
                vec![
                    k::span("f-1", st.studio_err.get()),
                    k::btn(
                        "btn xs",
                        "Retry",
                        Box::new(move || {
                            st.studio_err.set(String::new());
                            app.trigger_refresh();
                        }),
                    ),
                ],
            )
        }),
    );

    k::div(
        "stack",
        vec![
            studio_err_banner,
            k::div(
                "toolbar",
                vec![
                    k::div(
                        "toolbar-group",
                        vec![
                            sk::segmented_cb(
                                vec![
                                    ("channels", "Curated Channels"),
                                    ("streams", "Raw Streams (10k+)"),
                                    ("rules", "Regex Curation Rules"),
                                ],
                                st.catalog_mode,
                                move |m| {
                                    st.catalog_mode.set(m.to_string());
                                    st.scroll_top.set(0.0);
                                },
                            ),
                            lt::input_ac(lt::Inp {
                                ty: "search",
                                cls: "input-sm",
                                style: "",
                                ph: "Filter channels or streams...",
                                ac: "",
                                min: "",
                                step: "",
                                sig: st.search,
                                on_extra: Some(Box::new(move || {
                                    st.ch_offset.set(0);
                                    st.st_offset.set(0);
                                    st.scroll_top.set(0.0);
                                })),
                            }),
                            lt::select_aria(
                                "input-sm",
                                "",
                                "Filter by channel group",
                                st.filter_group,
                                Some(Box::new(move || {
                                    st.ch_offset.set(0);
                                    st.scroll_top.set(0.0);
                                })),
                                group_options(app, st.groups, "All Groups"),
                            ),
                        ],
                    ),
                    k::div(
                        "toolbar-group",
                        vec![k::dyn_v(Box::new(move || {
                            k::span(
                                "badge mono",
                                crate::api::sbuf!(
                                    st.channels_total.get(),
                                    " ch · ",
                                    st.streams_total.get(),
                                    " raw streams"
                                ),
                            )
                        }))],
                    ),
                ],
            ),
            k::dyn_v(Box::new(move || match st.catalog_mode.get().as_str() {
                "rules" => studio_rules_view(app, st),
                mode => studio_catalog_view(app, st, mode == "streams", watch_target),
            })),
        ],
    )
}

fn studio_rules_view(app: AppState, st: StudioState) -> AnyView {
    let rule_intent = CreateIntent::new();
    let left_card = lt::card(vec![
        sk::card_head(
            "Declarative Regex Curation Rules",
            "Auto-create, group, or hide streams via regex — always dry-run preview before applying",
            vec![],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field(
                        "Rule Name",
                        lt::text_inp("", "e.g. Sports HD Auto-Sync", st.rule_name),
                    ),
                    k::select(
                        "Action",
                        st.rule_action,
                        &[
                            ("create_channel", "create_channel"),
                            ("assign_group", "assign_group"),
                            ("hide", "hide"),
                            ("prune_stale", "prune_stale"),
                        ],
                    ),
                ),
                lt::two_col(
                    lt::field(
                        "Match Group Regex",
                        lt::text_inp("mono", "^US\\|SPORTS.*", st.rule_grp_re),
                    ),
                    lt::field(
                        "Match Name Regex",
                        lt::text_inp("mono", "(ESPN|NFL|NBA).*(HD|4K)", st.rule_name_re),
                    ),
                ),
                lt::two_col(
                    lt::field(
                        "Source Scope (optional)",
                        lt::select_aria(
                            "",
                            "",
                            "Source scope",
                            st.rule_src,
                            None,
                            named_options(st.sources, "Any source", usize::MAX),
                        ),
                    ),
                    lt::field("Action Params (JSON)", lt::text_inp("mono", "", st.rule_params)),
                ),
                k::div(
                    "flex wrap",
                    vec![dom::btn_busy(
                        "btn sm primary",
                        "Save Rule", rule_intent.busy,
                        Box::new(move || {
                                if rule_intent.busy.get_untracked() {return;}
                            let n = st.rule_name.get_untracked().trim().to_string();
                            if n.is_empty() {
                                app.toast("warn", "Enter a rule name");
                                return;
                            }
                            let src = st.rule_src.get_untracked();
                            let gre = st.rule_grp_re.get_untracked();
                            let nre = st.rule_name_re.get_untracked();
                            let act = st.rule_action.get_untracked();
                            let params_raw = st.rule_params.get_untracked();
                            let payload = rule_intent.identify("rule-", json!({
                                "name": n,
                                "priority": 100,
                                "enabled": true,
                                "match_source_id": if src.is_empty() { Value::Null } else { json!(src) },
                                "match_group_regex": if gre.trim().is_empty() { Value::Null } else { json!(gre.trim()) },
                                "match_name_regex": if nre.trim().is_empty() { Value::Null } else { json!(nre.trim()) },
                                "action_kind": act,
                                "action_params_json": if params_raw.trim().is_empty() { "{}" } else { params_raw.trim() },
                            }));
                            rule_intent.busy.set(true);
                                run_api(
                                app,
                                "POST",
                                "/api/v1/livetv/rules".to_string(),
                                payload,
                                "Curation rule saved",
                                "Failed to save rule",
                                true,
                                Some(Box::new(move |_| {
                                    rule_intent.retry.set(None);
                                    st.rule_name.set(String::new());
                                    st.rule_grp_re.set(String::new());
                                    st.rule_name_re.set(String::new());
                                    st.rules_preview.set(Value::Null);
                                })),
                                Some(Box::new(move || rule_intent.busy.set(false))),
                            );
                        }),
                    )],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let list = st.rules.get();
            if list.is_empty() {
                return sk::empty_state("No curation rules yet", "");
            }
            let rows = list
                .into_iter()
                .map(|r| {
                    let rid = s_field(&r, &["id"]).to_string();
                    let rname = s_field(&r, &["name"]).to_string();
                    let rname_del = rname.clone();
                    let ract = s_field(&r, &["action_kind"]).to_string();
                    let gre = s_field(&r, &["match_group_regex"]).to_string();
                    let nre = s_field(&r, &["match_name_regex"]).to_string();
                    let en = b_field(&r, &["enabled"]);
                    k::div(
                        "subbox row",
                        vec![
                            sk::el_s(
                                "",
                                "min-width:0;",
                                vec![
                                    k::div(
                                        "flex wrap",
                                        vec![
                                            lt::strong_sens(rname),
                                            sk::status_badge(if en { "ok" } else { "info" }, ract),
                                        ],
                                    ),
                                    k::div_text(
                                        "field-hint mono trunc sensitive-text",
                                        crate::api::sbuf!("group: ", if gre.is_empty() { "*" } else { &gre }, " · name: ", if nre.is_empty() { "*" } else { &nre }),
                                    ),
                                ],
                            ),
                            k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete Curation Rule?",
                                        rname_del.clone(),
                                        "Deletes this channel curation rule and invalidates any unapplied dry-run preview.".to_string(),
                                        "Delete Rule",
                                        crate::api::fmt_pre("/api/v1/livetv/rules/", &(url_encode(&rid))),
                                        "Rule deleted",
                                    );
                                }),
                            ),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ]);

    let right_card = lt::card(vec![
        sk::card_head(
            "Mandatory Dry-Run Preview & Apply",
            "Compute deterministic plan_hash diff before committing bulk mutations",
            vec![
                lt::btn_d(
                    "btn sm",
                    "Dry-Run Preview".to_string(),
                    Box::new(move || st.rules_preview_busy.get()),
                    Box::new(move || {
                        if st.rules_preview_busy.get_untracked() {
                            return;
                        }
                        st.rules_preview_busy.set(true);
                        run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/rules/preview".to_string(),
                            json!({ "dry_run": true }),
                            "Dry-run preview generated",
                            "Preview failed",
                            false,
                            Some(Box::new(move |v| st.rules_preview.set(v))),
                            Some(Box::new(move || st.rules_preview_busy.set(false))),
                        );
                    }),
                ),
                k::dyn_v(Box::new(move || {
                    let prev = st.rules_preview.get();
                    let hash = s_field(&prev, &["plan_hash"]).to_string();
                    let sum = prev.get("summary").unwrap_or(&prev);
                    let create_n = i_field(sum, &["channels_to_create"]);
                    let upd_n = i_field(sum, &["channels_to_update"]);
                    let dis_n = i_field(sum, &["channels_to_disable"]);
                    let grp_n = i_field(sum, &["groups_to_create"]);
                    let bind_n = i_field(sum, &["bindings_to_add"]);
                    let prune_n = i_field(sum, &["stale_to_prune"]);
                    let disabled = hash.is_empty();
                    lt::btn_d(
                        "btn sm danger",
                        "Apply Plan".to_string(),
                        Box::new(move || disabled),
                        Box::new(move || {
                            let h = hash.clone();
                            ask_danger(
                                app,
                                "Apply Bulk Curation Rules",
                                crate::api::fmt_pre("Plan hash: ", &(h)),
                                format!(
                                    "Will apply +{create_n} channel create(s), ~{upd_n} update(s), -{dis_n} disable(s), -{prune_n} stale prune(s), +{grp_n} group(s), +{bind_n} binding(s)."
                                ),
                                "Apply Curation Plan",
                                "/api/v1/livetv/rules/apply".to_string(),
                                "POST",
                                json!({ "plan_hash": h, "dry_run": false }),
                                "Curation rules applied",
                            );
                            st.rules_preview.set(Value::Null);
                        }),
                    )
                })),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let prev = st.rules_preview.get();
            if prev.is_null() {
                return sk::empty_state(
                    "Run Dry-Run Preview first",
                    "Apply stays locked until a fresh plan_hash diff has been verified.",
                );
            }
            let hash = s_field(&prev, &["plan_hash"]).to_string();
            let mut kids = Vec::new();
            if !hash.is_empty() {
                kids.push(k::div(
                    "banner info",
                    vec![
                        k::span("mono", crate::api::fmt_pre("plan_hash: ", &(hash))),
                        sk::status_badge("ok", "Ready for 2-phase apply".to_string()),
                    ],
                ));
            }
            kids.push(k::div(
                "sensitive-text",
                vec![sk::structured(prev, "", true)],
            ));
            k::div("stack", kids)
        })),
    ]);

    k::div("two-col", vec![left_card, right_card])
}

fn studio_catalog_view(
    app: AppState,
    st: StudioState,
    is_streams: bool,
    watch_target: RwSignal<Option<Value>>,
) -> AnyView {
    let mut head_right = Vec::new();
    if is_streams {
        head_right.push(lt::select_aria(
            "input-sm",
            "",
            "Filter streams by source",
            st.filter_source,
            Some(Box::new(move || st.st_offset.set(0))),
            named_options(st.sources, "All Sources", usize::MAX),
        ));
    }
    head_right.push(lt::btn_d(
        "btn xs",
        "Prev Page".to_string(),
        Box::new(move || {
            if is_streams {
                st.st_offset.get() == 0
            } else {
                st.ch_offset.get() == 0
            }
        }),
        Box::new(move || {
            if is_streams {
                st.st_offset.update(|o| *o = o.saturating_sub(250));
            } else {
                st.ch_offset.update(|o| *o = o.saturating_sub(250));
            }
            st.scroll_top.set(0.0);
        }),
    ));
    head_right.push(lt::btn_d(
        "btn xs",
        "Next Page".to_string(),
        Box::new(move || {
            if is_streams {
                st.st_offset.get() + 250 >= st.streams_total.get()
            } else {
                st.ch_offset.get() + 250 >= st.channels_total.get()
            }
        }),
        Box::new(move || {
            if is_streams {
                st.st_offset.update(|o| *o += 250);
            } else {
                st.ch_offset.update(|o| *o += 250);
            }
            st.scroll_top.set(0.0);
        }),
    ));

    let mut left_kids = vec![sk::card_head(
        if is_streams {
            "Virtualized Raw Streams Catalog"
        } else {
            "Virtualized Curated Channels"
        },
        "Windowed viewport renders ~25 DOM rows for 10,000+ streams with server pagination",
        head_right,
    )];

    if !is_streams {
        left_kids.push(k::div(
            "flex wrap",
            vec![
                lt::text_inp("input-sm", "New channel name...", st.new_ch_name),
                lt::num_inp("input-sm", "width:92px;", "Ch #", "", "", st.new_ch_num),
                dom::btn_busy(
                    "btn sm primary",
                    "+ Channel", st.new_ch_name_intent.busy,
                    Box::new(move || {
                                if st.new_ch_name_intent.busy.get_untracked() {return;}
                        let n = st.new_ch_name.get_untracked().trim().to_string();
                        if n.is_empty() {
                            app.toast("warn", "Enter a channel name");
                            return;
                        }
                        let num = st.new_ch_num.get_untracked().parse::<f64>().ok();
                        let gid = st.filter_group.get_untracked();
                        st.new_ch_name_intent.busy.set(true);
                                run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/channels".to_string(),
                            st.new_ch_name_intent.identify("ch-", json!({
                                "name": n,
                                "channel_number": num,
                                "group_id": if gid.is_empty() { Value::Null } else { json!(gid) },
                                "enabled": true,
                                "is_hd": true,
                            })),
                            "Channel created",
                            "Create channel failed",
                            true,
                            Some(Box::new(move |_| {
                                st.new_ch_name_intent.retry.set(None);
                                        st.new_ch_name.set(String::new());
                                st.new_ch_num.set(String::new());
                            })),
                            Some(Box::new(move || st.new_ch_name_intent.busy.set(false))),
                        );
                    }),
                ),
                lt::text_inp("input-sm", "New group name...", st.new_grp_name),
                lt::check_s("font-size:12px;", "Adult", st.new_grp_adult),
                dom::btn_busy(
                    "btn sm",
                    "+ Group", st.new_grp_name_intent.busy,
                    Box::new(move || {
                                if st.new_grp_name_intent.busy.get_untracked() {return;}
                        let gn = st.new_grp_name.get_untracked().trim().to_string();
                        if gn.is_empty() {
                            app.toast("warn", "Enter a group name");
                            return;
                        }
                        let adult = st.new_grp_adult.get_untracked();
                        st.new_grp_name_intent.busy.set(true);
                                run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/groups".to_string(),
                            st.new_grp_name_intent.identify("grp-", json!({ "name": gn, "is_adult": adult, "hidden": false, "sort_order": 0 })),
                            "Group created",
                            "Create group failed",
                            true,
                            Some(Box::new(move |_| {
                                st.new_grp_name_intent.retry.set(None);
                                        st.new_grp_name.set(String::new());
                                st.new_grp_adult.set(false);
                            })),
                            Some(Box::new(move || st.new_grp_name_intent.busy.set(false))),
                        );
                    }),
                ),
            ],
        ));
    }

    let vp_h = RwSignal::new(lt::estimate_vlist_height(false));
    left_kids.push(lt::vlist_viewport(
        "",
        "listbox",
        if is_streams {
            "Raw Streams List"
        } else {
            "Channels List"
        },
        st.scroll_top,
        vp_h,
        k::dyn_v(Box::new(move || {
            let row_h = if app.density.get() == "compact" {
                34.0
            } else {
                42.0
            };
            let incog = app.incognito.get();
            let adult_ids = adult_group_ids(&st.groups.get());
            let rows: Vec<Value> = if is_streams {
                st.streams.get()
            } else {
                st.channels
                    .get()
                    .into_iter()
                    .filter(|c| !(incog && is_channel_adult(c, &adult_ids)))
                    .collect()
            };
            if rows.is_empty() {
                return sk::empty_state(
                    if is_streams {
                        "No raw streams in this page"
                    } else {
                        "No channels match filter"
                    },
                    "Sync an M3U/Xtream provider or adjust search filters.",
                );
            }
            let win = calc_virtual_window(rows.len(), st.scroll_top.get(), vp_h.get(), row_h, 6);
            let sel_id = st
                .selected_channel
                .get()
                .map(|c| s_field(&c, &["id"]).to_string())
                .unwrap_or_default();

            let mut list_kids = Vec::with_capacity(win.end - win.start + 2);
            list_kids.push(lt::div_ds(
                "",
                crate::api::fmt_wrap("height:", &(fmt_fixed0(win.top_pad_px)), "px;"),
                vec![],
            ));
            for item in rows[win.start..win.end].iter().cloned() {
                if is_streams {
                    list_kids.push(render_raw_stream_row(app, st, item, win.row_h));
                } else {
                    list_kids.push(render_channel_row(st, item, &sel_id, win.row_h));
                }
            }
            list_kids.push(lt::div_ds(
                "",
                crate::api::fmt_wrap("height:", &(fmt_fixed0(win.bottom_pad_px)), "px;"),
                vec![],
            ));
            k::div("", list_kids)
        })),
    ));

    let inspector_card = lt::card(vec![
        sk::card_head(
            "Failover Priority Inspector",
            "Drag rows or press Alt+↑ / Alt+↓ (or touch buttons) to order failover backups",
            vec![],
        ),
        k::dyn_v(Box::new(move || {
            render_channel_inspector(app, st, watch_target)
        })),
    ]);

    k::div(
        "livetv-studio-grid",
        vec![lt::card(left_kids), inspector_card],
    )
}

fn render_raw_stream_row(app: AppState, st: StudioState, item: Value, row_h: f64) -> AnyView {
    let sid = s_field(&item, &["id"]).to_string();
    let sname = s_field(&item, &["name"]).to_string();
    let grp = s_field(&item, &["group_title"]).to_string();
    let hint = s_field(&item, &["url_display_hint"]).to_string();
    let stale = b_field(&item, &["stale"]);
    let fails = i_field(&item, &["consecutive_failures"]);

    let mut left = vec![k::span("sensitive-text trunc", sname)];
    if !grp.is_empty() {
        left.push(k::span("badge sensitive-text", grp));
    }
    if stale {
        left.push(sk::status_badge("warn", "Stale".to_string()));
    }
    if fails > 0 {
        left.push(sk::status_badge(
            "danger",
            crate::api::fmt_suf(&(fails), " fail"),
        ));
    }

    lt::div_ds(
        "vlist-row",
        crate::api::fmt_wrap("height:", &(fmt_fixed0(row_h)), "px;"),
        vec![
            sk::el_s("flex", "min-width:0;flex:1;", left),
            k::div(
                "flex",
                vec![
                    k::span("sensitive-text field-hint mono trunc desktop-only", hint),
                    sk::btn_title(
                        "btn xs",
                        "+ Bind",
                        "Bind stream to selected channel",
                        move || {
                            if st.selected_channel.get_untracked().is_none() {
                                app.toast("info", "Select a channel in the inspector first");
                                return;
                            }
                            let sid_b = sid.clone();
                            let item_b = item.clone();
                            st.bound_streams.update(|list| {
                                let exists = list.iter().any(|r| {
                                    r.get("binding")
                                        .map(|b| s_field(b, &["stream_id"]))
                                        .unwrap_or_else(|| s_field(r, &["stream_id", "id"]))
                                        == sid_b
                                });
                                if !exists {
                                    list.push(json!({
                                        "binding": { "stream_id": sid_b, "priority": list.len(), "enabled": true },
                                        "stream": item_b,
                                    }));
                                }
                            });
                            app.toast(
                                "ok",
                                "Stream queued in priority inspector (click Save Order)",
                            );
                        },
                    ),
                ],
            ),
        ],
    )
}

fn render_channel_row(st: StudioState, item: Value, sel_id: &str, row_h: f64) -> AnyView {
    let cid = s_field(&item, &["id"]).to_string();
    let cname = s_field(&item, &["name"]).to_string();
    let cnum = f_field(&item, &["channel_number"]);
    let en = b_field(&item, &["enabled"]);
    let hd = b_field(&item, &["is_hd"]);
    let epg_mode = s_field(&item, &["epg_match_mode"]).to_string();
    let active = cid == sel_id;

    let mut right = Vec::new();
    if hd {
        right.push(k::span("badge accent", "HD".to_string()));
    }
    if !epg_mode.is_empty() {
        right.push(k::span("badge", epg_mode));
    }
    right.push(sk::status_badge(
        if en { "ok" } else { "info" },
        if en {
            "On".to_string()
        } else {
            "Off".to_string()
        },
    ));

    lt::vlist_option(
        active,
        row_h,
        Box::new(move || st.select_channel(item.clone())),
        vec![
            sk::el_s(
                "flex",
                "min-width:0;flex:1;",
                vec![
                    k::span(
                        "mono badge",
                        if cnum > 0.0 {
                            fmt_trimmed2(cnum)
                        } else {
                            "—".to_string()
                        },
                    ),
                    k::span("sensitive-text trunc", cname),
                ],
            ),
            k::div("flex", right),
        ],
    )
}

fn render_channel_inspector(
    app: AppState,
    st: StudioState,
    watch_target: RwSignal<Option<Value>>,
) -> AnyView {
    let Some(ch) = st.selected_channel.get() else {
        return sk::empty_state(
            "Select a channel to inspect",
            "Click any channel in the virtualized list to edit metadata and reorder multi-stream failover priority.",
        );
    };
    let ch_id = s_field(&ch, &["id"]).to_string();
    let ch_id_save = ch_id.clone();
    let ch_id_del = ch_id.clone();
    let ch_id_watch = ch_id.clone();
    let ch_title_del = s_field(&ch, &["name"]).to_string();
    let ch_title_watch = ch_title_del.clone();
    let ch_title_playout = ch_title_del.clone();

    k::div(
        "stack",
        vec![
            lt::two_col(
                lt::field("Channel Name", lt::text_inp("", "", st.ed_name)),
                lt::field(
                    "Channel Number",
                    lt::num_inp("", "", "", "", "0.1", st.ed_number),
                ),
            ),
            lt::two_col(
                lt::field(
                    "Group",
                    lt::select_aria(
                        "",
                        "",
                        "Channel group",
                        st.ed_group,
                        None,
                        group_options(app, st.groups, "Ungrouped"),
                    ),
                ),
                lt::field(
                    "Stream Profile",
                    lt::select_aria(
                        "",
                        "",
                        "Channel stream profile",
                        st.ed_profile,
                        None,
                        named_options(st.stream_profiles, "Default profile", usize::MAX),
                    ),
                ),
            ),
            k::div(
                "row",
                vec![
                    k::div(
                        "flex wrap",
                        vec![k::check("Enabled", st.ed_enabled), k::check("HD", st.ed_hd)],
                    ),
                    k::div(
                        "flex wrap",
                        vec![
                            k::btn(
                                "btn sm",
                                "Watch Live",
                                Box::new(move || {
                                    watch_target.set(Some(json!({
                                        "scope": "channel",
                                        "id": ch_id_watch,
                                        "title": ch_title_watch,
                                    })));
                                }),
                            ),
                            k::btn(
                                "btn sm primary",
                                "Save Channel",
                                Box::new(move || {
                                    let id = ch_id_save.clone();
                                    let grp = st.ed_group.get_untracked();
                                    let prof = st.ed_profile.get_untracked();
                                    run_api(
                                        app,
                                        "PUT",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/channels/",
                                            &(url_encode(&id)),
                                        ),
                                        json!({
                                            "id": id,
                                            "name": st.ed_name.get_untracked(),
                                            "channel_number": st.ed_number.get_untracked().parse::<f64>().ok(),
                                            "group_id": if grp.is_empty() { Value::Null } else { json!(grp) },
                                            "stream_profile_id": if prof.is_empty() { Value::Null } else { json!(prof) },
                                            "enabled": st.ed_enabled.get_untracked(),
                                            "is_hd": st.ed_hd.get_untracked(),
                                        }),
                                        "Channel updated",
                                        "Update failed",
                                        true,
                                        None,
                                        None,
                                    );
                                }),
                            ),
                            k::btn(
                                "btn sm danger",
                                "Delete",
                                Box::new(move || {
                                    ask_danger(
                                        app,
                                        "Delete Live TV Channel",
                                        ch_title_del.clone(),
                                        crate::api::fmt_wrap(
                                            "Removes curated channel ",
                                            &(ch_id_del),
                                            " and its stream priority bindings.",
                                        ),
                                        "Delete Channel",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/channels/",
                                            &(url_encode(&ch_id_del)),
                                        ),
                                        "DELETE",
                                        json!({}),
                                        "Channel deleted",
                                    );
                                }),
                            ),
                        ],
                    ),
                ],
            ),
            k::div(
                "subbox stack",
                vec![
                    k::div(
                        "row",
                        vec![
                            k::strong("Bound Streams (Failover Priority Order)".to_string()),
                            k::btn(
                                "btn sm primary",
                                "Save Order",
                                Box::new(move || st.save_bound_streams(app)),
                            ),
                        ],
                    ),
                    k::div(
                        "flex wrap",
                        vec![
                            lt::select_aria(
                                "input-sm",
                                "flex:1;min-width:160px;",
                                "Stream to add to failover chain",
                                st.add_stream_id,
                                None,
                                named_options(
                                    st.streams,
                                    "Add raw stream to failover chain...",
                                    120,
                                ),
                            ),
                            k::btn(
                                "btn sm",
                                "+ Add",
                                Box::new(move || {
                                    let sid = st.add_stream_id.get_untracked();
                                    if sid.is_empty() {
                                        return;
                                    }
                                    if st.bound_streams.with_untracked(|list| {
                                        list.iter().any(|row| {
                                            s_field(
                                                row.get("binding").unwrap_or(row),
                                                &["stream_id"],
                                            ) == sid
                                        })
                                    }) {
                                        app.toast("info", "Stream is already in failover chain");
                                        st.add_stream_id.set(String::new());
                                        return;
                                    }
                                    let found = st
                                        .streams
                                        .get_untracked()
                                        .into_iter()
                                        .find(|s| s_field(s, &["id"]) == sid)
                                        .unwrap_or_else(|| json!({ "id": sid, "name": sid }));
                                    st.bound_streams.update(|list| {
                                        list.push(json!({
                                            "binding": { "stream_id": sid, "priority": list.len(), "enabled": true },
                                            "stream": found,
                                        }));
                                    });
                                    st.add_stream_id.set(String::new());
                                }),
                            ),
                        ],
                    ),
                    k::dyn_v(Box::new(move || {
                        let list = st.bound_streams.get();
                        let len = list.len();
                        if list.is_empty() {
                            return k::div_text(
                                "field-hint",
                                "No streams bound yet. Add one above or switch to Raw Streams to bind.".to_string(),
                            );
                        }
                        let rows = list
                            .into_iter()
                            .enumerate()
                            .map(|(idx, row)| {
                                let sr = row.get("stream").unwrap_or(&row);
                                let sname = s_field(sr, &["name", "stream_id", "id"]).to_string();
                                let aria_lbl = if app.incognito.get() {
                                    crate::api::sbuf!(
                                        "Priority ",
                                        idx + 1,
                                        " stream. Press Alt+Up or Alt+Down to reorder."
                                    )
                                } else {
                                    crate::api::sbuf!(
                                        "Priority ",
                                        idx + 1,
                                        " stream ",
                                        sname,
                                        ". Press Alt+Up or Alt+Down to reorder."
                                    )
                                };
                                let hint = s_field(sr, &["url_display_hint"]).to_string();
                                let fails = i_field(sr, &["consecutive_failures"]);
                                let mut name_col = vec![k::span("sensitive-text trunc", sname)];
                                if !hint.is_empty() {
                                    name_col.push(k::div(
                                        "field-hint mono trunc",
                                        vec![lt::sens(hint)],
                                    ));
                                }
                                let mut left = vec![
                                    k::span("badge mono", crate::api::fmt_pre("#", &(idx + 1))),
                                    sk::el_s("", "min-width:0;", name_col),
                                ];
                                if fails > 0 {
                                    left.push(sk::status_badge(
                                        "warn",
                                        crate::api::fmt_suf(&(fails), " err"),
                                    ));
                                }
                                lt::priority_row(
                                    idx,
                                    len,
                                    aria_lbl,
                                    st.bound_streams,
                                    st.drag_from,
                                    st.drag_over,
                                    vec![
                                        sk::el_s("flex", "min-width:0;flex:1;", left),
                                        k::div(
                                            "flex",
                                            vec![
                                                sk::btn_aria(
                                                    "btn xs touch-target",
                                                    "↑".to_string(),
                                                    "Move stream up".to_string(),
                                                    String::new(),
                                                    idx == 0,
                                                    move || {
                                                        st.bound_streams.update(|l| {
                                                            reorder_vec(
                                                                l,
                                                                idx,
                                                                idx.saturating_sub(1),
                                                            );
                                                        });
                                                    },
                                                ),
                                                sk::btn_aria(
                                                    "btn xs touch-target",
                                                    "↓".to_string(),
                                                    "Move stream down".to_string(),
                                                    String::new(),
                                                    idx + 1 >= len,
                                                    move || {
                                                        st.bound_streams.update(|l| {
                                                            let to = (idx + 1)
                                                                .min(l.len().saturating_sub(1));
                                                            reorder_vec(l, idx, to);
                                                        });
                                                    },
                                                ),
                                                sk::btn_aria(
                                                    "btn xs danger touch-target",
                                                    "×".to_string(),
                                                    "Unbind stream".to_string(),
                                                    String::new(),
                                                    false,
                                                    move || {
                                                        st.bound_streams.update(|l| {
                                                            if idx < l.len() {
                                                                l.remove(idx);
                                                            }
                                                        });
                                                    },
                                                ),
                                            ],
                                        ),
                                    ],
                                )
                            })
                            .collect();
                        hk::div_role("priority-list", "", "list", "", rows)
                    })),
                ],
            ),
            render_playout_panel(app, st, watch_target, ch_id, ch_title_playout),
        ],
    )
}

// ---------------------------------------------------------------------------
// Sub-View 3: EPG Guide & Confidence-Tiered Auto-Matcher
// ---------------------------------------------------------------------------

fn live_tv_guide(app: AppState, watch_target: RwSignal<Option<Value>>) -> AnyView {
    let window_hours = RwSignal::new(6i64);
    let start_utc = RwSignal::new({
        let now = now_epoch_secs();
        now - (now % 1800)
    });
    let groups = hk::sig_vals();
    let filter_group = hk::sig_str("");
    let guide_rows = hk::sig_vals();
    let scroll_top = RwSignal::new(0.0f64);
    let selected_prog = RwSignal::new(Option::<Value>::None);
    let prog_ch_id = hk::sig_str("");
    let prog_ch_name = hk::sig_str("");

    let edit_ch_id = hk::sig_str("");
    let edit_ch_name = hk::sig_str("");
    let edit_epg_mode = hk::sig_str("auto");
    let edit_epg_ch_id = hk::sig_str("");
    let edit_timeshift = hk::sig_str("0");
    let edit_dummy_mins = hk::sig_str("240");

    let automatch_val = hk::sig_null();
    let approved_ids = RwSignal::new(BTreeSet::<String>::new());

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        fetch_list(
            crate::api::fmt_wrap(
                "/api/v1/livetv/groups?include_adult=",
                &(inc_adult),
                "&include_hidden=true",
            ),
            &["groups", "items"],
            groups,
        );
    }));

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let s = start_utc.get();
        let hrs = window_hours.get();
        let gid = filter_group.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        let mut url = crate::api::sbuf!(
            "/api/v1/livetv/epg/guide?start=",
            s,
            "&hours=",
            hrs,
            "&limit=250&include_adult=",
            inc_adult
        );
        if !gid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&group_id=", &(url_encode(&gid))));
        }
        fetch_list(url, &["channels", "items", "guide"], guide_rows);
    }));

    let hour_btns: Vec<AnyView> = [3i64, 6, 12]
        .into_iter()
        .map(|h| {
            sk::btn_dyn(
                move || {
                    if window_hours.get() == h {
                        "seg-btn active"
                    } else {
                        "seg-btn"
                    }
                },
                || false,
                move || crate::api::fmt_suf(&(h), "h"),
                move || window_hours.set(h),
            )
        })
        .collect();

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div(
                "toolbar-group",
                vec![
                    hk::div_role("segmented", "", "group", "EPG Time Window", hour_btns),
                    k::btn(
                        "btn sm",
                        "◀ Earlier",
                        Box::new(move || {
                            start_utc.update(|s| *s -= window_hours.get_untracked() * 1800);
                        }),
                    ),
                    k::btn(
                        "btn sm",
                        "Now",
                        Box::new(move || {
                            let now = now_epoch_secs();
                            start_utc.set(now - (now % 1800));
                        }),
                    ),
                    k::btn(
                        "btn sm",
                        "Later ▶",
                        Box::new(move || {
                            start_utc.update(|s| *s += window_hours.get_untracked() * 1800);
                        }),
                    ),
                    lt::select_aria(
                        "input-sm",
                        "",
                        "Filter EPG by group",
                        filter_group,
                        Some(Box::new(move || scroll_top.set(0.0))),
                        group_options(app, groups, "All Groups"),
                    ),
                ],
            ),
            k::div(
                "toolbar-group",
                vec![k::btn(
                    "btn sm primary",
                    "Preview Auto-Match",
                    Box::new(move || {
                        run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/epg/auto-match/preview".to_string(),
                            json!({}),
                            "EPG auto-match diff ready for review",
                            "Auto-match preview failed",
                            false,
                            Some(Box::new(move |v| {
                                let mut pre = BTreeSet::new();
                                for p in arr_field(&v, &["proposals", "matches", "items"])
                                    .iter()
                                    .take(100)
                                {
                                    let tier_i = i_field(p, &["tier"]);
                                    let tier_s = s_field(p, &["tier", "match_tier", "kind"])
                                        .to_ascii_lowercase();
                                    let conf = f_field(p, &["confidence", "score"]);
                                    if matches!(tier_i, 1 | 2)
                                        || tier_s.contains("exact")
                                        || tier_s.contains("normal")
                                        || conf >= 0.90
                                    {
                                        let cid = s_field(p, &["channel_id"]).to_string();
                                        if !cid.is_empty() {
                                            pre.insert(cid);
                                        }
                                    }
                                }
                                approved_ids.set(pre);
                                automatch_val.set(v);
                            })),
                            None,
                        );
                    }),
                )],
            ),
        ],
    );

    let vp_h = RwSignal::new(lt::estimate_vlist_height(true));
    let filtered_rows = Memo::new(move |_| {
        let incog = app.incognito.get();
        let adult_ids = adult_group_ids(&groups.get());
        guide_rows
            .get()
            .into_iter()
            .filter(|r| {
                let ch = r.get("channel").unwrap_or(r);
                !(incog && is_channel_adult(ch, &adult_ids))
            })
            .collect::<Vec<Value>>()
    });
    let has_rows = Memo::new(move |_| filtered_rows.with(|r| !r.is_empty()));

    let grid_card = lt::card(vec![
        k::div(
            "card-head",
            vec![
                k::div(
                    "",
                    vec![
                        k::div_text("card-title", "Virtualized EPG Time Grid".to_string()),
                        k::div_text(
                            "card-sub",
                            "Click any channel to edit timeshift/pin/Dummy EPG, or click a programme for details".to_string(),
                        ),
                    ],
                ),
                k::dyn_v(Box::new(move || {
                    let s = start_utc.get();
                    let e = s + window_hours.get() * 3600;
                    k::span(
                        "mono field-hint",
                        crate::api::sbuf!(fmt_epoch_hm(s), " – ", fmt_epoch_hm(e)),
                    )
                })),
            ],
        ),
        k::dyn_v(Box::new(move || {
            if !has_rows.get() {
                return sk::empty_state(
                    "No EPG guide rows in this window",
                    "Sync an XMLTV/Xtream EPG source under Sources & Endpoints and run Auto-Match.",
                );
            }

            let ticks_view = k::dyn_v(Box::new(move || {
                let s = start_utc.get();
                let hrs = window_hours.get();
                let ticks: Vec<AnyView> = (0..=hrs)
                    .map(|i| k::span("mono field-hint", fmt_epoch_hm(s + i * 3600)))
                    .collect();
                k::div("epg-track-head", ticks)
            }));

            k::div(
                "epg-shell",
                vec![
                    k::div(
                        "epg-axis",
                        vec![
                            k::div_text("epg-ch-col field-hint", "Channel".to_string()),
                            ticks_view,
                        ],
                    ),
                    lt::vlist_viewport(
                        "epg-viewport",
                        "",
                        "",
                        scroll_top,
                        vp_h,
                        k::dyn_v(Box::new(move || {
                            let s = start_utc.get();
                            let hrs = window_hours.get();
                            let span_secs = (hrs * 3600) as f64;
                            let end = s + hrs * 3600;
                            let now = now_epoch_secs();
                            let now_pct = (now >= s && now <= end)
                                .then(|| ((now - s) as f64 / span_secs) * 100.0);

                            let rows = filtered_rows.get();
                            let row_h = if app.density.get() == "compact" {
                                44.0
                            } else {
                                52.0
                            };
                            let win = calc_virtual_window(
                                rows.len(),
                                scroll_top.get(),
                                vp_h.get(),
                                row_h,
                                5,
                            );
                            let mut vp_kids = Vec::with_capacity(win.end - win.start + 2);
                            vp_kids.push(lt::div_ds(
                                "",
                                crate::api::fmt_wrap("height:", &(fmt_fixed0(win.top_pad_px)), "px;"),
                                vec![],
                            ));
                            for row in rows[win.start..win.end].iter() {
                                let ch = row.get("channel").unwrap_or(row);
                                let cid = s_field(ch, &["id", "channel_id"]).to_string();
                                let cname = s_field(ch, &["name", "channel_name"]).to_string();
                                let cnum = f_field(ch, &["channel_number"]);
                                let mode = s_field(ch, &["epg_match_mode"]).to_string();
                                let epg_cid = s_field(ch, &["epg_channel_id"]).to_string();
                                let tshift = i_field(ch, &["timeshift_mins"]);
                                let dmins = i_field(ch, &["dummy_epg_block_mins"]).max(60);
                                let playout_rev = i_field(row, &["playout_revision"]);
                                let progs =
                                    arr_field(row, &["programmes", "programs", "items"]).to_vec();

                                let mode_ed = if mode.is_empty() {
                                    "auto".to_string()
                                } else {
                                    mode
                                };
                                let cname_ed = cname.clone();
                                let cid_p = cid.clone();
                                let cname_p = cname.clone();
                                let ch_btn = lt::btn_kids_ds(
                                    "epg-ch-col epg-ch-btn",
                                    String::new(),
                                    String::new(),
                                    Box::new(move || {
                                        edit_ch_id.set(cid.clone());
                                        edit_ch_name.set(cname_ed.clone());
                                        edit_epg_mode.set(mode_ed.clone());
                                        edit_epg_ch_id.set(epg_cid.clone());
                                        edit_timeshift.set(tshift.to_string());
                                        edit_dummy_mins.set(dmins.to_string());
                                    }),
                                    vec![
                                        k::span(
                                            "mono field-hint",
                                            if cnum > 0.0 {
                                                fmt_trimmed2(cnum)
                                            } else {
                                                "·".to_string()
                                            },
                                        ),
                                        k::span("sensitive-text trunc", cname),
                                        if playout_rev > 0 {
                                            k::span("badge accent mono", crate::api::fmt_pre("r", &(playout_rev)))
                                        } else {
                                            sk::empty()
                                        },
                                    ],
                                );

                                let mut track_kids = Vec::new();
                                if let Some(np) = now_pct {
                                    track_kids.push(lt::div_ds(
                                        "epg-now-line",
                                        crate::api::fmt_wrap("left:", &(fmt_fixed2(np)), "%;"),
                                        vec![],
                                    ));
                                }
                                for p in progs {
                                    let pstart = i_field(&p, &["start_utc"]).max(s);
                                    let pstop = i_field(&p, &["stop_utc"]).min(end);
                                    if pstop <= pstart {
                                        continue;
                                    }
                                    let left_pct = ((pstart - s) as f64 / span_secs) * 100.0;
                                    let width_pct =
                                        (((pstop - pstart) as f64 / span_secs) * 100.0).max(2.0);
                                    let title = s_field(&p, &["title"]).to_string();
                                    let title_attr = if app.incognito.get() {
                                        String::new()
                                    } else {
                                        title.clone()
                                    };
                                    let cp = cid_p.clone();
                                    let cnp = cname_p.clone();
                                    track_kids.push(lt::btn_kids_ds(
                                        "epg-prog",
                                        crate::api::sbuf!("left:", fmt_fixed2(left_pct), "%;width:", fmt_fixed2(width_pct), "%;"),
                                        title_attr,
                                        Box::new(move || {
                                            prog_ch_id.set(cp.clone());
                                            prog_ch_name.set(cnp.clone());
                                            selected_prog.set(Some(p.clone()));
                                        }),
                                        vec![k::span("sensitive-text trunc", title)],
                                    ));
                                }

                                vp_kids.push(lt::div_ds(
                                    "epg-row",
                                    crate::api::fmt_wrap("height:", &(fmt_fixed0(win.row_h)), "px;"),
                                    vec![ch_btn, k::div("epg-track", track_kids)],
                                ));
                            }
                            vp_kids.push(lt::div_ds(
                                "",
                                crate::api::fmt_wrap("height:", &(fmt_fixed0(win.bottom_pad_px)), "px;"),
                                vec![],
                            ));
                            k::div("", vp_kids)
                        })),
                    ),
                ],
            )
        })),
        k::dyn_v(Box::new(move || {
            let Some(p) = selected_prog.get() else {
                return sk::empty();
            };
            let title = s_field(&p, &["title"]).to_string();
            let sub = s_field(&p, &["subtitle"]).to_string();
            let cat = s_field(&p, &["category"]).to_string();
            let desc = s_field(&p, &["description"]).to_string();
            let pid = i_field(&p, &["id"]);
            let ch_id_w = prog_ch_id.get();
            let ch_id_r = ch_id_w.clone();
            let ch_name_w = prog_ch_name.get();
            let t0 = fmt_epoch_hm(i_field(&p, &["start_utc"]));
            let t1 = fmt_epoch_hm(i_field(&p, &["stop_utc"]));

            let mut head_left = vec![
                lt::strong_sens(title),
                k::span("badge mono", crate::api::sbuf!(t0, " – ", t1)),
            ];
            if !cat.is_empty() {
                head_left.push(k::span("badge info", cat));
            }
            let mut kids = vec![k::div(
                "row",
                vec![
                    k::div("flex wrap", head_left),
                    k::div(
                        "flex wrap",
                        vec![
                            k::btn(
                                "btn sm",
                                "Watch",
                                Box::new(move || {
                                    if !ch_id_w.is_empty() {
                                        watch_target.set(Some(json!({
                                            "scope": "channel",
                                            "id": ch_id_w,
                                            "title": ch_name_w,
                                        })));
                                    }
                                }),
                            ),
                            k::btn(
                                "btn sm primary",
                                "Record",
                                Box::new(move || {
                                    if ch_id_r.is_empty() {
                                        return;
                                    }
                                    run_api(
                                        app,
                                        "POST",
                                        "/api/v1/livetv/dvr/recordings".into(),
                                        if pid > 0 {
                                            json!({ "channel_id": ch_id_r, "programme_id": pid })
                                        } else {
                                            json!({ "channel_id": ch_id_r, "record_now": true })
                                        },
                                        "DVR scheduled",
                                        "Schedule failed",
                                        true,
                                        None,
                                        None,
                                    );
                                }),
                            ),
                            k::btn(
                                "btn xs ghost",
                                "Close",
                                Box::new(move || selected_prog.set(None)),
                            ),
                        ],
                    ),
                ],
            )];
            if !sub.is_empty() {
                kids.push(k::div_text("field-hint sensitive-text", sub));
            }
            if !desc.is_empty() {
                kids.push(dom::p_t("fs-13 sensitive-text", desc));
            }
            k::div("subbox stack", kids)
        })),
    ]);

    let pin_card = lt::card(vec![
        sk::card_head(
            "Channel EPG Pin, Timeshift & Dummy EPG",
            "Override auto-matching per channel without DB bloat",
            vec![],
        ),
        k::dyn_v(Box::new(move || {
            let cid = edit_ch_id.get();
            if cid.is_empty() {
                return k::div_text(
                    "field-hint",
                    "Click a channel name on the left side of the EPG grid to edit its pin, timeshift_mins, or Dummy EPG block duration.".to_string(),
                );
            }
            let cid_save = cid.clone();
            let cid_w = cid.clone();
            let cid_r = cid.clone();
            let cname_w = edit_ch_name.get();
            k::div(
                "stack",
                vec![
                    k::div(
                        "row",
                        vec![
                            lt::strong_sens(edit_ch_name.get()),
                            k::div(
                                "flex wrap",
                                vec![
                                    k::btn(
                                        "btn sm",
                                        "Watch",
                                        Box::new(move || {
                                            watch_target.set(Some(json!({
                                                "scope": "channel",
                                                "id": cid_w,
                                                "title": cname_w,
                                            })));
                                        }),
                                    ),
                                    k::btn(
                                        "btn sm primary",
                                        "Record 1h",
                                        Box::new(move || {
                                            run_api(
                                                app,
                                                "POST",
                                                "/api/v1/livetv/dvr/recordings".into(),
                                                json!({ "channel_id": cid_r, "record_now": true, "duration_mins": 60 }),
                                                "DVR recording started",
                                                "Record failed",
                                                true,
                                                None,
                                                None,
                                            );
                                        }),
                                    ),
                                    k::span("badge mono", cid),
                                ],
                            ),
                        ],
                    ),
                    lt::two_col(
                        k::select(
                            "Match Mode",
                            edit_epg_mode,
                            &[
                                ("auto", "auto"),
                                ("manual", "manual (pinned)"),
                                ("dummy", "dummy (synthetic blocks)"),
                                ("none", "none"),
                            ],
                        ),
                        lt::field(
                            "Manual EPG Channel ID",
                            lt::text_inp("mono", "xmltv / epg_channel_id", edit_epg_ch_id),
                        ),
                    ),
                    lt::two_col(
                        lt::field(
                            "Timeshift (minutes, UTC offset)",
                            lt::num_inp("", "", "", "", "15", edit_timeshift),
                        ),
                        lt::field(
                            "Dummy EPG Block (minutes)",
                            lt::num_inp("", "", "", "30", "30", edit_dummy_mins),
                        ),
                    ),
                    k::div(
                        "",
                        vec![k::btn(
                            "btn sm primary",
                            "Save EPG Pin & Timeshift",
                            Box::new(move || {
                                let id = cid_save.clone();
                                let epg_id = edit_epg_ch_id.get_untracked();
                                let ts = edit_timeshift.get_untracked().parse::<i64>().unwrap_or(0);
                                let dm = edit_dummy_mins
                                    .get_untracked()
                                    .parse::<i64>()
                                    .unwrap_or(240)
                                    .max(30);
                                run_api(
                                    app,
                                    "PUT",
                                    crate::api::fmt_pre(
                                        "/api/v1/livetv/channels/",
                                        &(url_encode(&id)),
                                    ),
                                    json!({
                                        "id": id,
                                        "epg_match_mode": edit_epg_mode.get_untracked(),
                                        "epg_channel_id": if epg_id.trim().is_empty() { Value::Null } else { json!(epg_id.trim()) },
                                        "timeshift_mins": ts,
                                        "dummy_epg_block_mins": dm,
                                    }),
                                    "Channel EPG settings saved",
                                    "Save failed",
                                    true,
                                    None,
                                    None,
                                );
                            }),
                        )],
                    ),
                ],
            )
        })),
    ]);

    let automatch_card = lt::card(vec![
        sk::card_head(
            "Confidence-Tiered Auto-Match Review",
            "Exact tvg-id (1.00), Normalized (0.92), Fuzzy (0.86–0.91), Unmatched",
            vec![k::dyn_v(Box::new(move || {
                let val = automatch_val.get();
                if val.is_null() {
                    return sk::empty();
                }
                let count = approved_ids.get().len();
                lt::btn_d(
                    "btn sm primary",
                    crate::api::fmt_wrap("Apply Approved (", &(count), ")"),
                    Box::new(move || count == 0),
                    Box::new(move || {
                        let ids: Vec<String> = approved_ids.get_untracked().into_iter().collect();
                        let proposals: Vec<Value> = arr_field(
                            &automatch_val.get_untracked(),
                            &["proposals", "matches", "items"],
                        )
                        .iter()
                        .filter(|p| ids.contains(&s_field(p, &["channel_id"]).to_string()))
                        .cloned()
                        .collect();
                        run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/epg/auto-match/apply".to_string(),
                            json!({
                                "channel_ids": ids,
                                "matches": proposals,
                                "dry_run": false,
                            }),
                            "Approved EPG matches applied",
                            "Apply failed",
                            true,
                            Some(Box::new(move |_| automatch_val.set(Value::Null))),
                            None,
                        );
                    }),
                )
            }))],
        ),
        k::dyn_v(Box::new(move || {
            let val = automatch_val.get();
            if val.is_null() {
                return k::div_text(
                    "field-hint",
                    "Click Preview Auto-Match above to inspect proposed EPG channel matches before applying.".to_string(),
                );
            }
            let exact = i_field(&val, &["exact", "exact_tvg_id", "tier1_count"]);
            let norm = i_field(&val, &["normalized", "tier2_count"]);
            let fuzzy = i_field(&val, &["fuzzy", "tier3_count"]);
            let unm = i_field(&val, &["unmatched", "unmatched_count"]);
            let props = arr_field(&val, &["proposals", "matches", "items"]).to_vec();

            let total_props = props.len();
            let visible_props: Vec<Value> = props.into_iter().take(100).collect();
            let visible_ids: Vec<String> = visible_props
                .iter()
                .map(|p| s_field(p, &["channel_id"]).to_string())
                .filter(|id| !id.is_empty())
                .collect();
            let shown_n = visible_props.len();
            let mut kids = vec![k::div(
                "flex wrap",
                vec![
                    sk::status_badge("ok", crate::api::fmt_pre("Exact: ", &(exact))),
                    sk::status_badge("accent", crate::api::fmt_pre("Normalized: ", &(norm))),
                    sk::status_badge("warn", crate::api::fmt_pre("Fuzzy: ", &(fuzzy))),
                    sk::status_badge("info", crate::api::fmt_pre("Unmatched: ", &(unm))),
                ],
            )];
            if total_props > 0 {
                let vis_sel = visible_ids.clone();
                kids.push(k::div(
                    "row flex wrap",
                    vec![
                        k::span(
                            "field-hint",
                            if total_props > shown_n {
                                format!("Showing {shown_n} of {total_props} proposals (pre-selection capped to visible rows)")
                            } else {
                                format!("Showing {shown_n} of {total_props} proposals")
                            },
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                k::btn(
                                    "btn xs",
                                    "Select Visible",
                                    Box::new(move || {
                                        let mut next = BTreeSet::new();
                                        for id in &vis_sel {
                                            next.insert(id.clone());
                                        }
                                        approved_ids.set(next);
                                    }),
                                ),
                                k::btn(
                                    "btn xs ghost",
                                    "Deselect All",
                                    Box::new(move || approved_ids.set(BTreeSet::new())),
                                ),
                            ],
                        ),
                    ],
                ));
            }
            if !visible_props.is_empty() {
                let rows = visible_props
                    .into_iter()
                    .map(|p| {
                        let cid = s_field(&p, &["channel_id"]).to_string();
                        let cid_chk = cid.clone();
                        let cid_chg = cid;
                        let cname = s_field(&p, &["channel_name", "channel_id"]).to_string();
                        let ename = s_field(
                            &p,
                            &[
                                "proposed_display_name",
                                "proposed_xmltv_id",
                                "proposed_epg_channel_id",
                                "epg_display_name",
                                "xmltv_id",
                                "epg_channel_id",
                            ],
                        )
                        .to_string();
                        let tier_num = i_field(&p, &["tier"]);
                        let tier = match tier_num {
                            1 => "Exact".to_string(),
                            2 => "Normalized".to_string(),
                            3 => "Fuzzy".to_string(),
                            _ => s_field(&p, &["tier", "match_tier", "kind"]).to_string(),
                        };
                        let conf = f_field(&p, &["confidence", "score"]);
                        let tone = if tier_num == 1
                            || tier.to_ascii_lowercase().contains("exact")
                            || conf >= 0.99
                        {
                            "ok"
                        } else if tier_num == 2
                            || tier.to_ascii_lowercase().contains("norm")
                            || conf >= 0.91
                        {
                            "accent"
                        } else if tier_num == 3 || conf > 0.0 {
                            "warn"
                        } else {
                            "info"
                        };
                        let chk_lbl = if app.incognito.get() {
                            "Approve proposed EPG match".to_string()
                        } else {
                            format!("Approve match for {cname}")
                        };
                        sk::tr_cells(vec![
                            sk::td_v(
                                "",
                                lt::checkbox_only_aria(
                                    chk_lbl,
                                    Box::new(move || approved_ids.get().contains(&cid_chk)),
                                    Box::new(move |checked| {
                                        let key = cid_chg.clone();
                                        approved_ids.update(|set| {
                                            if checked {
                                                set.insert(key);
                                            } else {
                                                set.remove(&key);
                                            }
                                        });
                                    }),
                                ),
                            ),
                            sk::td_v("", lt::sens(cname)),
                            sk::td_v("mono", lt::sens(ename)),
                            sk::td_v(
                                "",
                                sk::status_badge(
                                    tone,
                                    crate::api::sbuf!(
                                        if tier.is_empty() { "match" } else { &tier },
                                        " (",
                                        fmt_fixed2(conf),
                                        ")"
                                    ),
                                ),
                            ),
                        ])
                    })
                    .collect();
                kids.push(hk::table_raw(
                    &["Use", "Channel", "EPG Match", "Tier"],
                    "max-height:var(--scroll-sm);",
                    rows,
                ));
            }
            k::div("stack", kids)
        })),
    ]);

    k::div(
        "stack",
        vec![
            toolbar,
            grid_card,
            k::div("two-col", vec![pin_card, automatch_card]),
        ],
    )
}

// ---------------------------------------------------------------------------
// Sub-View 4: Sources (Vault Write-Only), Profiles (Plex >480), Clients & Copy Cards
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct EndpointsState {
    sources: RwSignal<Vec<Value>>,
    epg_sources: RwSignal<Vec<Value>>,
    profiles: RwSignal<Vec<Value>>,
    stream_profiles: RwSignal<Vec<Value>>,
    clients: RwSignal<Vec<Value>>,
    selected_client_id: RwSignal<String>,
    endpoints_preview: RwSignal<Value>,
    revealed_secret: RwSignal<Option<Value>>,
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
    prof_name_intent: CreateIntent,
    prof_name: RwSignal<String>,
    prof_desc: RwSignal<String>,
    prof_tuner_cap: RwSignal<String>,
    prof_sp_id: RwSignal<String>,
    prof_hdhr_default: RwSignal<bool>,
    cl_name_intent: CreateIntent,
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
            sources: RwSignal::new(Vec::new()),
            epg_sources: RwSignal::new(Vec::new()),
            profiles: RwSignal::new(Vec::new()),
            stream_profiles: RwSignal::new(Vec::new()),
            clients: RwSignal::new(Vec::new()),
            selected_client_id: hk::sig_str(""),
            endpoints_preview: hk::sig_null(),
            revealed_secret: RwSignal::new(None),
            src_name: hk::sig_str(""),
            src_kind: hk::sig_str("m3u"),
            src_url: hk::sig_str(""),
            src_user: hk::sig_str(""),
            src_pass: hk::sig_str(""),
            src_conns: hk::sig_str("2"),
            src_private_ip: hk::sig_bool(false),
            epg_name: hk::sig_str(""),
            epg_kind: hk::sig_str("xmltv_url"),
            epg_source_id: hk::sig_str(""),
            epg_url: hk::sig_str(""),
            epg_private_ip: hk::sig_bool(false),
            epg_matched_only: hk::sig_bool(true),
            prof_name_intent: CreateIntent::new(),
            prof_name: hk::sig_str(""),
            prof_desc: hk::sig_str(""),
            prof_tuner_cap: hk::sig_str("4"),
            prof_sp_id: hk::sig_str(""),
            prof_hdhr_default: hk::sig_bool(false),
            cl_name_intent: CreateIntent::new(),
            cl_name: hk::sig_str(""),
            cl_profile: hk::sig_str(""),
            cl_xc_user: hk::sig_str(""),
            cl_max_streams: hk::sig_str("2"),
            cl_cidrs: hk::sig_str(""),
            cl_hdhr: hk::sig_bool(true),
            cl_m3u: hk::sig_bool(true),
            cl_xc: hk::sig_bool(true),
            cl_adult: hk::sig_bool(false),
        }
    }
}

fn live_tv_endpoints(app: AppState) -> AnyView {
    let ep = EndpointsState::new();

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        fetch_list(
            "/api/v1/livetv/sources".to_string(),
            &["sources", "items"],
            ep.sources,
        );
        fetch_list(
            "/api/v1/livetv/epg/sources".to_string(),
            &["epg_sources", "sources", "items"],
            ep.epg_sources,
        );
        fetch_list(
            "/api/v1/livetv/profiles".to_string(),
            &["profiles", "items"],
            ep.profiles,
        );
        fetch_list(
            "/api/v1/livetv/stream-profiles".to_string(),
            &["stream_profiles", "profiles", "items"],
            ep.stream_profiles,
        );
        fetch_json(
            "/api/v1/livetv/clients".to_string(),
            Box::new(move |v| {
                let list = arr_field(&v, &["clients", "items"]).to_vec();
                // Switching tabs disposes the selection before a slow client list arrives.
                let Some(selected) = ep.selected_client_id.try_get_untracked() else {
                    return;
                };
                let still_exists =
                    !selected.is_empty() && list.iter().any(|c| s_field(c, &["id"]) == selected);
                if !still_exists {
                    let next = list
                        .first()
                        .map(|first| s_field(first, &["id"]).to_string())
                        .unwrap_or_default();
                    ep.selected_client_id.set(next);
                }
                ep.clients.set(list);
            }),
            None,
        );
    }));

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let cid = ep.selected_client_id.get();
        let origin = current_origin();
        let mut url = crate::api::fmt_pre(
            "/api/v1/livetv/endpoints/preview?base_url=",
            &(url_encode(&origin)),
        );
        if !cid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&client_id=", &(url_encode(&cid))));
        }
        fetch_json(url, Box::new(move |v| ep.endpoints_preview.set(v)), None);
    }));

    let copy_cards_section = endpoints_preview_card(app, ep);
    let providers_card = endpoints_providers_card(app, ep);
    let epg_sources_card = endpoints_epg_sources_card(app, ep);
    let profiles_card = endpoints_profiles_card(app, ep);
    let clients_card = endpoints_clients_card(app, ep);
    let secret_modal = k::show_if(
        Box::new(move || ep.revealed_secret.get().is_some()),
        Box::new(move || {
            let sec = ep.revealed_secret.get().unwrap_or(Value::Null);
            let raw_tok = s_field(&sec, &["token", "raw_token", "client_token"]).to_string();
            let xc_u = s_field(&sec, &["xc_username"]).to_string();
            let xc_p = s_field(&sec, &["xc_password", "raw_xc_password"]).to_string();
            let mut body = vec![k::div(
                "banner warn",
                vec![k::span(
                    "",
                    "This secret will never be shown again once you close this dialog.".to_string(),
                )],
            )];
            if !raw_tok.is_empty() {
                let tok_copy = raw_tok.clone();
                body.push(k::div(
                    "subbox stack",
                    vec![
                        k::div(
                            "row",
                            vec![
                                k::span(
                                    "field-label",
                                    "Scoped Stream Token (HDHR / M3U / XMLTV)".to_string(),
                                ),
                                k::btn(
                                    "btn xs primary",
                                    "Copy Token",
                                    Box::new(move || {
                                        copy_to_clipboard(app, &tok_copy, "Stream token copied");
                                    }),
                                ),
                            ],
                        ),
                        k::div_text("endpoint-url mono sensitive-text", raw_tok),
                    ],
                ));
            }
            if !xc_p.is_empty() {
                let xcp_copy = xc_p.clone();
                body.push(k::div(
                    "subbox stack",
                    vec![
                        k::div(
                            "row",
                            vec![
                                k::span(
                                    "field-label",
                                    crate::api::fmt_wrap("Xtream Codes Password (", &(xc_u), ")"),
                                ),
                                k::btn(
                                    "btn xs primary",
                                    "Copy XC Password",
                                    Box::new(move || {
                                        copy_to_clipboard(app, &xcp_copy, "XC password copied");
                                    }),
                                ),
                            ],
                        ),
                        k::div_text("endpoint-url mono sensitive-text", xc_p),
                    ],
                ));
            }
            lt::reveal_modal(ep.revealed_secret, body)
        }),
    );

    let onboard_card = endpoints_onboarding_card(app, ep);
    k::div(
        "stack",
        vec![
            onboard_card,
            copy_cards_section,
            k::div("two-col", vec![providers_card, epg_sources_card]),
            k::div("two-col", vec![profiles_card, clients_card]),
            secret_modal,
        ],
    )
}

fn endpoints_preview_card(app: AppState, ep: EndpointsState) -> AnyView {
    lt::card(vec![
        k::div(
            "card-head",
            vec![
                k::div(
                    "",
                    vec![
                        k::div_text("card-title", "One-Click Client Endpoint Cards".to_string()),
                        k::div_text(
                            "card-sub",
                            "Scoped credentials decoupled from Monarr admin auth — ready for Plex DVR, Jellyfin, TiviMate, and Kodi".to_string(),
                        ),
                    ],
                ),
                lt::select_aria(
                    "input-sm",
                    "",
                    "Preview endpoints for client credential",
                    ep.selected_client_id,
                    None,
                    Box::new(move || {
                        let mut opts =
                            vec![(String::new(), "Default / Placeholder Token".to_string())];
                        for c in ep.clients.get() {
                            opts.push((
                                s_field(&c, &["id"]).to_string(),
                                crate::api::sbuf!(s_field(&c, &["name"]), " (", s_field(&c, &["token_prefix"]), "...)"),
                            ));
                        }
                        opts
                    }),
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let prev = ep.endpoints_preview.get();
            let origin = current_origin();
            let pick = |keys: &[&str], fallback: String| {
                let s = s_field(&prev, keys);
                if s.is_empty() {
                    fallback
                } else {
                    s.to_string()
                }
            };
            let hdhr_url = pick(
                &["hdhr_url", "hdhr_base_url", "hdhr"],
                crate::api::fmt_suf(&(origin), "/hdhr/<CLIENT_TOKEN>"),
            );
            let m3u_url = pick(
                &["m3u_url", "playlist_url", "m3u"],
                crate::api::fmt_suf(&(origin), "/livetv/m3u/<CLIENT_TOKEN>"),
            );
            let xmltv_url = pick(
                &["epg_url", "xmltv_url", "epg"],
                crate::api::fmt_suf(&(origin), "/livetv/epg/<CLIENT_TOKEN>.xml"),
            );
            let xc_url = pick(
                &["xc_url", "xtream_url", "xc_server_url", "xc"],
                crate::api::fmt_suf(&(origin), "/xc"),
            );
            let dev_id = s_field(&prev, &["hdhr_device_id", "device_id"]).to_string();

            let cards = [
                ("Plex / Jellyfin HDHomeRun", "Add as Network Tuner (DVR)", hdhr_url),
                ("M3U Playlist", "Direct / Proxy #EXTM3U feed", m3u_url),
                ("XMLTV EPG Guide", "Streaming guide (.xml / .xml.gz)", xmltv_url),
                ("Xtream Codes Server", "TiviMate, Sparkle TV, Kodi XC", xc_url),
            ]
            .into_iter()
            .map(|(title, sub, url)| {
                let url_copy = url.clone();
                k::div(
                    "subbox stack",
                    vec![
                        k::div(
                            "row",
                            vec![
                                sk::el_s(
                                    "",
                                    "min-width:0;",
                                    vec![
                                        sk::div_ts("", "font-weight:600;font-size:13.5px;", title.to_string()),
                                        k::div_text("field-hint", sub.to_string()),
                                    ],
                                ),
                                k::btn(
                                    "btn sm",
                                    "Copy",
                                    Box::new(move || {
                                        copy_to_clipboard(
                                            app,
                                            &url_copy,
                                            crate::api::fmt_wrap("Copied ", &(title), " URL"),
                                        );
                                    }),
                                ),
                            ],
                        ),
                        k::div("endpoint-url mono", vec![lt::sens(url)]),
                    ],
                )
            })
            .collect();

            let mut kids = Vec::new();
            if !dev_id.is_empty() {
                kids.push(k::div(
                    "flex wrap",
                    vec![k::span("badge mono", crate::api::fmt_pre("HDHR DeviceID: ", &(dev_id)))],
                ));
            }
            kids.push(k::div("auto-grid", cards));
            k::div("stack", kids)
        })),
    ])
}

fn endpoints_providers_card(app: AppState, ep: EndpointsState) -> AnyView {
    lt::card(vec![
        sk::card_head(
            "IPTV Providers (Vault Write-Only)",
            "URLs & Xtream passwords are sealed with AES-256-GCM and never returned by the API",
            vec![],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field(
                        "Provider Name",
                        lt::text_inp("", "e.g. Primary M3U or XC", ep.src_name),
                    ),
                    k::select(
                        "Kind",
                        ep.src_kind,
                        &[
                            ("m3u", "M3U / M3U8 URL"),
                            ("xtream", "Xtream Codes API"),
                            ("custom", "Custom / Virtual"),
                        ],
                    ),
                ),
                lt::field(
                    "Provider URL (Write-Only Vault Secret)",
                    lt::input_ac(lt::Inp {
                        ty: "url",
                        cls: "",
                        style: "",
                        ph: "https://provider.example/get.php?...",
                        ac: "off",
                        min: "",
                        step: "",
                        sig: ep.src_url,
                        on_extra: None,
                    }),
                ),
                k::show_if(
                    Box::new(move || ep.src_kind.get() == "xtream"),
                    Box::new(move || {
                        lt::two_col(
                            lt::field(
                                "XC Username (Write-Only)",
                                lt::input_ac(lt::Inp {
                                    ty: "text",
                                    cls: "",
                                    style: "",
                                    ph: "",
                                    ac: "off",
                                    min: "",
                                    step: "",
                                    sig: ep.src_user,
                                    on_extra: None,
                                }),
                            ),
                            lt::field(
                                "XC Password (Write-Only)",
                                lt::input_ac(lt::Inp {
                                    ty: "password",
                                    cls: "",
                                    style: "",
                                    ph: "",
                                    ac: "new-password",
                                    min: "",
                                    step: "",
                                    sig: ep.src_pass,
                                    on_extra: None,
                                }),
                            ),
                        )
                    }),
                ),
                k::div(
                    "row",
                    vec![
                        k::div(
                            "flex wrap",
                            vec![
                                lt::field_s(
                                    "width:110px;",
                                    "Max Conns",
                                    lt::num_inp("", "", "", "1", "", ep.src_conns),
                                ),
                                lt::check_s(
                                    "margin-top:16px;",
                                    "Allow Private / LAN IP",
                                    ep.src_private_ip,
                                ),
                                k::show_if(
                                    Box::new(move || ep.src_private_ip.get()),
                                    Box::new(|| {
                                        sk::status_badge(
                                            "warn",
                                            "SSRF Caution: LAN IP enabled".to_string(),
                                        )
                                    }),
                                ),
                            ],
                        ),
                        k::btn(
                            "btn sm primary",
                            "Add Source",
                            Box::new(move || {
                                let name = ep.src_name.get_untracked().trim().to_string();
                                let url = ep.src_url.get_untracked().trim().to_string();
                                if name.is_empty() || url.is_empty() {
                                    app.toast("warn", "Provide both provider name and URL");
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
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/sources".to_string(),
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
                                    "Source saved (credentials sealed in Vault)",
                                    "Failed to save source",
                                    true,
                                    Some(Box::new(move |_| {
                                        ep.src_name.set(String::new());
                                        ep.src_url.set(String::new());
                                        ep.src_user.set(String::new());
                                        ep.src_pass.set(String::new());
                                        ep.src_private_ip.set(false);
                                    })),
                                    None,
                                );
                            }),
                        ),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let rows = ep
                .sources
                .get()
                .into_iter()
                .map(|s| {
                    let id = s_field(&s, &["id"]).to_string();
                    let id_sync = id.clone();
                    let id_del = id;
                    let name = s_field(&s, &["name"]).to_string();
                    let name_del = name.clone();
                    let kind = s_field(&s, &["kind"]).to_ascii_uppercase();
                    let host = s_field(&s, &["host_hint"]).to_string();
                    let priv_ip = b_field(&s, &["allow_private_ip"]);
                    let mut badges = vec![
                        k::strong(name),
                        k::span("badge mono", kind),
                        sk::status_badge("violet", "Vault Sealed".to_string()),
                    ];
                    if priv_ip {
                        badges.push(sk::status_badge("warn", "LAN IP Caution".to_string()));
                    }
                    k::div(
                        "subbox row",
                        vec![
                            sk::el_s(
                                "stack",
                                "gap:3px;min-width:0;flex:1;",
                                vec![
                                    k::div("flex wrap", badges),
                                    k::span("sensitive-text field-hint mono trunc", host),
                                ],
                            ),
                            k::div(
                                "flex wrap",
                                vec![
                                    k::btn(
                                        "btn xs",
                                        "Sync",
                                        Box::new(move || {
                                            run_api(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/livetv/sources/",
                                                    &(url_encode(&id_sync)),
                                                    "/sync",
                                                ),
                                                json!({}),
                                                "Source sync complete",
                                                "Sync failed",
                                                true,
                                                None,
                                                None,
                                            );
                                        }),
                                    ),
                                    k::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            ask_danger(
                                                app,
                                                "Delete IPTV Source",
                                                name_del.clone(),
                                                crate::api::fmt_wrap(
                                                    "Deletes source ",
                                                    &(id_del),
                                                    " and its vaulted credentials.",
                                                ),
                                                "Delete Source",
                                                crate::api::fmt_pre(
                                                    "/api/v1/livetv/sources/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                "DELETE",
                                                json!({}),
                                                "Source deleted",
                                            );
                                        }),
                                    ),
                                ],
                            ),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ])
}

fn endpoints_epg_sources_card(app: AppState, ep: EndpointsState) -> AnyView {
    lt::card(vec![
        sk::card_head(
            "EPG Sources (Streaming XMLTV / XC / SD)",
            "O(1) RAM chunked ingestion; Vault write-only URLs",
            vec![],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field(
                        "EPG Name",
                        lt::text_inp("", "e.g. US XMLTV.gz", ep.epg_name),
                    ),
                    k::select(
                        "Kind",
                        ep.epg_kind,
                        &[
                            ("xmltv_url", "XMLTV URL (.xml / .xml.gz)"),
                            ("xtream_epg", "Xtream EPG"),
                            ("schedules_direct", "Schedules Direct"),
                        ],
                    ),
                ),
                k::show_if(
                    Box::new(move || ep.epg_kind.get() == "xtream_epg"),
                    Box::new(move || {
                        lt::field(
                            "Parent IPTV Provider",
                            lt::select_aria(
                                "",
                                "",
                                "Parent Provider",
                                ep.epg_source_id,
                                None,
                                named_options(ep.sources, "Select Xtream provider...", usize::MAX),
                            ),
                        )
                    }),
                ),
                lt::field(
                    "EPG URL (Write-Only)",
                    lt::input_ac(lt::Inp {
                        ty: "url",
                        cls: "",
                        style: "",
                        ph: "https://epg.example/guide.xml.gz",
                        ac: "off",
                        min: "",
                        step: "",
                        sig: ep.epg_url,
                        on_extra: None,
                    }),
                ),
                k::div(
                    "row",
                    vec![
                        k::div(
                            "flex wrap",
                            vec![
                                k::check("Ingest Matched Only", ep.epg_matched_only),
                                k::check("Allow LAN IP", ep.epg_private_ip),
                                k::show_if(
                                    Box::new(move || ep.epg_private_ip.get()),
                                    Box::new(|| {
                                        sk::status_badge("warn", "SSRF Caution".to_string())
                                    }),
                                ),
                            ],
                        ),
                        k::btn(
                            "btn sm primary",
                            "Add EPG Source",
                            Box::new(move || {
                                let n = ep.epg_name.get_untracked().trim().to_string();
                                if n.is_empty() {
                                    app.toast("warn", "Enter an EPG source name");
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
                                        "Enter a valid http:// or https:// XMLTV URL",
                                    );
                                    return;
                                }
                                if ek == "xtream_epg" && sid.is_empty() {
                                    app.toast("warn", "Select a parent Xtream source");
                                    return;
                                }
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/epg/sources".to_string(),
                                    json!({
                                        "name": n,
                                        "kind": ek,
                                        "source_id": if sid.is_empty() { Value::Null } else { json!(sid) },
                                        "url": url_in,
                                        "ingest_matched_only": ep.epg_matched_only.get_untracked(),
                                        "allow_private_ip": ep.epg_private_ip.get_untracked(),
                                        "enabled": true,
                                    }),
                                    "EPG source saved",
                                    "Save EPG source failed",
                                    true,
                                    Some(Box::new(move |_| {
                                        ep.epg_name.set(String::new());
                                        ep.epg_url.set(String::new());
                                        ep.epg_private_ip.set(false);
                                    })),
                                    None,
                                );
                            }),
                        ),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let rows = ep
                .epg_sources
                .get()
                .into_iter()
                .map(|es| {
                    let id = s_field(&es, &["id"]).to_string();
                    let id_sync = id.clone();
                    let id_del = id;
                    let name = s_field(&es, &["name"]).to_string();
                    let name_del = name.clone();
                    let hint = s_field(&es, &["url_hint"]).to_string();
                    let progs = i_field(&es, &["last_programme_count"]);
                    let chs = i_field(&es, &["last_channel_count"]);
                    let priv_ip = b_field(&es, &["allow_private_ip"]);
                    let mut badges = vec![
                        k::strong(name),
                        k::span(
                            "badge mono",
                            crate::api::sbuf!(chs, " ch · ", progs, " progs"),
                        ),
                    ];
                    if priv_ip {
                        badges.push(sk::status_badge("warn", "LAN IP".to_string()));
                    }
                    k::div(
                        "subbox row",
                        vec![
                            sk::el_s(
                                "stack",
                                "gap:3px;min-width:0;flex:1;",
                                vec![
                                    k::div("flex wrap", badges),
                                    k::span("sensitive-text field-hint mono trunc", hint),
                                ],
                            ),
                            k::div(
                                "flex wrap",
                                vec![
                                    k::btn(
                                        "btn xs",
                                        "Sync",
                                        Box::new(move || {
                                            run_api(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/livetv/epg/sources/",
                                                    &(url_encode(&id_sync)),
                                                    "/sync",
                                                ),
                                                json!({}),
                                                "EPG sync complete",
                                                "EPG sync failed",
                                                true,
                                                None,
                                                None,
                                            );
                                        }),
                                    ),
                                    k::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            app.confirm_delete(
                                                "Delete EPG Source?",
                                                name_del.clone(),
                                                "Deletes this XMLTV/EPG source and clears its imported program guide data.".to_string(),
                                                "Delete EPG Source",
                                                crate::api::fmt_pre(
                                                    "/api/v1/livetv/epg/sources/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                "EPG source deleted",
                                            );
                                        }),
                                    ),
                                ],
                            ),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ])
}

fn endpoints_profiles_card(app: AppState, ep: EndpointsState) -> AnyView {
    lt::card(vec![
        sk::card_head(
            "Channel Profiles & Stream Profiles",
            "Plex DVR enforces a hard 480-channel cap per HDHomeRun lineup",
            vec![],
        ),
        k::show_if(
            Box::new(move || {
                ep.profiles.get().iter().any(|p| {
                    i_field(p, &["channel_count", "channels_count"]) > 480
                        || b_field(p, &["plex_channel_limit_warning", "exceeds_plex_limit"])
                })
            }),
            Box::new(|| {
                hk::div_role(
                    "banner warn",
                    "",
                    "alert",
                    "",
                    vec![
                        sk::status_badge("warn", "Plex >480 Channel Warning".to_string()),
                        k::span(
                            "",
                            "One or more HDHomeRun profiles exceed Plex DVR's 480-channel lineup limit. Trim channels or split profiles for Plex.".to_string(),
                        ),
                    ],
                )
            }),
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field(
                        "Channel Profile Name",
                        lt::text_inp("", "e.g. Plex Living Room", ep.prof_name),
                    ),
                    lt::field(
                        "HDHR Tuner Cap",
                        lt::num_inp("", "", "", "1", "", ep.prof_tuner_cap),
                    ),
                ),
                lt::two_col(
                    lt::field(
                        "Default Stream Profile",
                        lt::select_aria(
                            "",
                            "",
                            "Default stream profile",
                            ep.prof_sp_id,
                            None,
                            Box::new(move || {
                                let mut opts =
                                    vec![(String::new(), "Use global default".to_string())];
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
                    lt::field(
                        "Description",
                        lt::text_inp("", "Optional notes", ep.prof_desc),
                    ),
                ),
                k::div(
                    "row",
                    vec![
                        k::check("Default HDHomeRun Profile", ep.prof_hdhr_default),
                        dom::btn_busy(
                            "btn sm primary",
                            "Create Profile",
                            ep.prof_name_intent.busy,
                            Box::new(move || {
                                if ep.prof_name_intent.busy.get_untracked() {
                                    return;
                                }
                                let n = ep.prof_name.get_untracked().trim().to_string();
                                if n.is_empty() {
                                    app.toast("warn", "Enter a profile name");
                                    return;
                                }
                                let desc = ep.prof_desc.get_untracked();
                                let sp = ep.prof_sp_id.get_untracked();
                                ep.prof_name_intent.busy.set(true);
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/profiles".to_string(),
                                    ep.prof_name_intent.identify("cp-", json!({
                                        "name": n,
                                        "description": if desc.is_empty() { Value::Null } else { json!(desc) },
                                        "default_stream_profile_id": if sp.is_empty() { Value::Null } else { json!(sp) },
                                        "hdhr_tuner_cap": ep.prof_tuner_cap.get_untracked().parse::<i64>().ok(),
                                        "is_hdhr_default": ep.prof_hdhr_default.get_untracked(),
                                    })),
                                    "Channel profile created",
                                    "Create profile failed",
                                    true,
                                    Some(Box::new(move |_| {
                                        ep.prof_name_intent.retry.set(None);
                                        ep.prof_name.set(String::new());
                                        ep.prof_desc.set(String::new());
                                    })),
                                    Some(Box::new(move || ep.prof_name_intent.busy.set(false))),
                                );
                            }),
                        ),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let rows = ep
                .profiles
                .get()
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
                        k::strong(name),
                        k::span("badge mono", crate::api::fmt_suf(&(cnt), " ch")),
                    ];
                    if cap > 0 {
                        badges.push(k::span(
                            "badge mono",
                            crate::api::fmt_suf(&(cap), " tuners"),
                        ));
                    }
                    if is_def {
                        badges.push(sk::status_badge("accent", "HDHR Default".to_string()));
                    }
                    if warn_480 {
                        badges.push(sk::status_badge("warn", ">480 Plex Cap".to_string()));
                    }
                    k::div(
                        "subbox row",
                        vec![
                            k::div("flex wrap", badges),
                            k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete Channel Profile?",
                                        name_del.clone(),
                                        "Deletes this Live TV channel profile and its HDHomeRun lineup endpoint.".to_string(),
                                        "Delete Profile",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/profiles/",
                                            &(url_encode(&id)),
                                        ),
                                        "Profile deleted",
                                    );
                                }),
                            ),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
        k::dyn_v(Box::new(move || {
            let mut kids = vec![k::span("field-hint", "Stream Profiles:".to_string())];
            for sp in ep.stream_profiles.get() {
                kids.push(k::span(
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
            sk::el_s("flex wrap", "padding-top:4px;min-width:0;", kids)
        })),
    ])
}

fn endpoints_clients_card(app: AppState, ep: EndpointsState) -> AnyView {
    let rotate_target = RwSignal::new(Option::<Value>::None);
    let rotate_busy = hk::sig_bool(false);
    let card = lt::card(vec![
        sk::card_head(
            "Scoped Client Tokens & Xtream Credentials",
            "Generated tokens & XC passwords are shown exactly once on creation or rotation",
            vec![],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field(
                        "Client Label",
                        lt::text_inp("", "e.g. Apple TV TiviMate", ep.cl_name),
                    ),
                    lt::field(
                        "Channel Profile",
                        lt::select_aria(
                            "",
                            "",
                            "Client channel profile",
                            ep.cl_profile,
                            None,
                            named_options(ep.profiles, "All Channels", usize::MAX),
                        ),
                    ),
                ),
                sk::el_s(
                    "three-col",
                    "gap:8px;",
                    vec![
                        lt::field("XC Username", lt::text_inp("", "optional", ep.cl_xc_user)),
                        lt::field(
                            "Max Streams",
                            lt::num_inp("", "", "", "1", "", ep.cl_max_streams),
                        ),
                        lt::field(
                            "CIDR Allowlist",
                            lt::text_inp("mono", "192.168.1.0/24", ep.cl_cidrs),
                        ),
                    ],
                ),
                k::div(
                    "row",
                    vec![
                        k::div(
                            "flex wrap",
                            vec![
                                k::check("HDHR", ep.cl_hdhr),
                                k::check("M3U", ep.cl_m3u),
                                k::check("XC", ep.cl_xc),
                                k::check("Adult", ep.cl_adult),
                            ],
                        ),
                        dom::btn_busy(
                            "btn sm primary",
                            "Issue Token",
                            ep.cl_name_intent.busy,
                            Box::new(move || {
                                if ep.cl_name_intent.busy.get_untracked() {
                                    return;
                                }
                                let n = ep.cl_name.get_untracked().trim().to_string();
                                if n.is_empty() {
                                    app.toast("warn", "Enter a client label");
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
                                let cidrs: Vec<String> = ep
                                    .cl_cidrs
                                    .get_untracked()
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                if cidrs.iter().any(|net| !valid_client_network(net)) {
                                    app.toast("warn", "Enter valid IP addresses or CIDR networks");
                                    return;
                                }
                                ep.cl_name_intent.busy.set(true);
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/clients".to_string(),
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
                                    "Client credential created",
                                    "Create client failed",
                                    true,
                                    Some(Box::new(move |v| {
                                        ep.cl_name_intent.retry.set(None);
                                        ep.cl_name.set(String::new());
                                        ep.cl_xc_user.set(String::new());
                                        ep.cl_cidrs.set(String::new());
                                        ep.revealed_secret.set(Some(v));
                                    })),
                                    Some(Box::new(move || ep.cl_name_intent.busy.set(false))),
                                );
                            }),
                        ),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let rows = ep
                .clients
                .get()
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
                        k::strong(name),
                        sk::span_kids(
                            "badge mono",
                            vec![lt::sens(crate::api::fmt_suf(&(prefix), "..."))],
                        ),
                    ];
                    if !xcu.is_empty() {
                        badges.push(sk::span_kids(
                            "badge",
                            vec![lt::sens(crate::api::fmt_pre("xc:", &(xcu)))],
                        ));
                    }
                    badges.push(k::span("badge mono", crate::api::fmt_pre("max ", &(max_s))));
                    if revoked {
                        badges.push(sk::status_badge("danger", "Revoked".to_string()));
                    }
                    let mut left = vec![k::div("flex wrap", badges)];
                    if !last_ip.is_empty() {
                        left.push(k::div(
                            "field-hint mono",
                            vec![sk::text("Last IP: "), lt::sens(last_ip)],
                        ));
                    }
                    k::div(
                        "subbox row",
                        vec![
                            sk::el_s("stack", "gap:3px;min-width:0;flex:1;", left),
                            k::div(
                                "flex wrap",
                                vec![
                                    k::btn(
                                        "btn xs warning",
                                        "Rotate",
                                        Box::new(move || {
                                            rotate_target.set(Some(json!({
                                                "id": id_rot,
                                                "name": name_rot,
                                            })));
                                        }),
                                    ),
                                    k::btn(
                                        "btn xs danger",
                                        "Revoke",
                                        Box::new(move || {
                                            ask_danger(
                                                app,
                                                "Revoke & Delete Client Credential",
                                                name_del.clone(),
                                                crate::api::fmt_wrap(
                                                    "Immediately invalidates token ",
                                                    &(prefix_del),
                                                    "... and disconnects players using it.",
                                                ),
                                                "Revoke Client",
                                                crate::api::fmt_pre(
                                                    "/api/v1/livetv/clients/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                "DELETE",
                                                json!({}),
                                                "Client credential revoked",
                                            );
                                        }),
                                    ),
                                ],
                            ),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ]);
    let rotate_modal = k::show_if(
        Box::new(move || rotate_target.get().is_some()),
        Box::new(move || {
            let Some(tgt) = rotate_target.get() else {
                return sk::empty();
            };
            let id = s_field(&tgt, &["id"]).to_string();
            let nm = s_field(&tgt, &["name"]).to_string();
            lt::dialog_modal(
                rotate_target,
                "Rotate Client Token & XC Password?".to_string(),
                vec![
                    k::div("stack", vec![
                        lt::strong_sens(nm),
                        k::div_text(
                            "field-hint",
                            "Immediately invalidates the active HDHR/M3U/XMLTV token and Xtream password. Configured players will disconnect until updated. The new credentials will be shown once right after rotation.".into(),
                        ),
                    ]),
                ],
                vec![
                    k::btn(
                        "btn sm ghost",
                        "Cancel",
                        Box::new(move || rotate_target.set(None)),
                    ),
                    dom::btn_busy(
                        "btn sm danger",
                        "Rotate Credentials",
                        rotate_busy,
                        move || {
                            if rotate_busy.get_untracked() || id.is_empty() {
                                return;
                            }
                            rotate_busy.set(true);
                            run_api(
                                app,
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/livetv/clients/",
                                    &(url_encode(&id)),
                                    "/rotate",
                                ),
                                json!({}),
                                "Client credentials rotated",
                                "Rotate failed",
                                true,
                                Some(Box::new(move |v| {
                                    rotate_target.set(None);
                                    ep.revealed_secret.set(Some(v));
                                })),
                                Some(Box::new(move || rotate_busy.set(false))),
                            );
                        },
                    ),
                ],
            )
        }),
    );
    k::div("stack", vec![card, rotate_modal])
}

// ---------------------------------------------------------------------------
// Guided Provider Onboarding Wizard (Probe -> Category Picker -> 1-Click)
// ---------------------------------------------------------------------------

fn endpoints_onboarding_card(app: AppState, ep: EndpointsState) -> AnyView {
    let ob_kind = hk::sig_str("xtream");
    let ob_name = hk::sig_str("IPTV Provider");
    let ob_url = hk::sig_str("");
    let ob_user = hk::sig_str("");
    let ob_pass = hk::sig_str("");
    let ob_priv = hk::sig_bool(false);
    let ob_busy = hk::sig_bool(false);
    let ob_probe = hk::sig_null();
    let ob_filter = hk::sig_str("");
    let ob_selected = RwSignal::new(BTreeSet::<String>::new());
    let ob_hide_adult = hk::sig_bool(true);
    let ob_sync_vod = hk::sig_bool(true);
    let ob_done = hk::sig_null();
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

    let probe_btn = lt::btn_d(
        "btn sm",
        "Probe Provider".to_string(),
        Box::new(move || ob_busy.get()),
        Box::new(move || {
            let k = ob_kind.get_untracked();
            let u = ob_url.get_untracked().trim().to_string();
            if u.is_empty() {
                app.toast("warn", "Enter provider URL first");
                return;
            }
            ob_busy.set(true);
            ob_done.set(Value::Null);
            let mut payload = json!({
                "kind": k,
                "url": u,
                "allow_private_ip": ob_priv.get_untracked(),
            });
            if k == "xtream" {
                payload["server_url"] = json!(u);
                payload["username"] = json!(ob_user.get_untracked().trim().to_string());
                payload["password"] = json!(ob_pass.get_untracked().trim().to_string());
            }
            run_api(
                app,
                "POST",
                "/api/v1/livetv/sources/probe".into(),
                payload,
                "Provider probed",
                "Probe failed",
                false,
                Some(Box::new(move |v| {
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
                    ob_selected.set(initial);
                    ob_probe.set(v);
                })),
                Some(Box::new(move || ob_busy.set(false))),
            );
        }),
    );

    lt::card(vec![
        sk::card_head(
            "Provider Setup Wizard (Plex <= 480 & IPTV VOD)",
            "Probe any Xtream Codes or M3U/M3U8 source, curate categories for Plex Live TV, and stream VOD",
            vec![probe_btn],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    k::select(
                        "Kind",
                        ob_kind,
                        &[("xtream", "Xtream Codes"), ("m3u", "M3U / M3U8 URL")],
                    ),
                    lt::field("Display Name", lt::text_inp("", "e.g. Main IPTV", ob_name)),
                ),
                lt::field(
                    "Server / Playlist URL",
                    lt::input_ac(lt::Inp {
                        ty: "url",
                        cls: "",
                        style: "",
                        ph: "https://provider.example/",
                        ac: "off",
                        min: "",
                        step: "",
                        sig: ob_url,
                        on_extra: None,
                    }),
                ),
                k::show_if(
                    Box::new(move || ob_kind.get() == "xtream"),
                    Box::new(move || {
                        lt::two_col(
                            lt::field("Username", lt::text_inp("", "XC username", ob_user)),
                            lt::field(
                                "Password",
                                lt::input_ac(lt::Inp {
                                    ty: "password",
                                    cls: "",
                                    style: "",
                                    ph: "Write-only to Vault",
                                    ac: "new-password",
                                    min: "",
                                    step: "",
                                    sig: ob_pass,
                                    on_extra: None,
                                }),
                            ),
                        )
                    }),
                ),
                k::div(
                    "row",
                    vec![
                        k::check("Allow LAN IP", ob_priv),
                        k::check("Hide Adult Groups", ob_hide_adult),
                        k::check("Background VOD/Series Sync", ob_sync_vod),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let p = ob_probe.get();
            if p.is_null() {
                return sk::empty();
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
            let sel = ob_selected.get();
            let hide_a = ob_hide_adult.get();
            let q = ob_filter.get().trim().to_ascii_lowercase();

            let mut est_ch = 0i64;
            for c in &cats {
                if sel.contains(s_field(c, &["name"])) {
                    est_ch += i_field(c, &["count"]);
                }
            }
            let tone = if est_ch == 0 {
                "info"
            } else if est_ch <= 480 {
                "ok"
            } else {
                "warn"
            };

            let mut cat_checks = Vec::new();
            for c in cats.into_iter() {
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
                let cnt = i_field(&c, &["count"]);
                let cname_chk = cname.clone();
                let cname_set = cname.clone();
                let lbl = crate::api::sbuf!(cname, " (", cnt, ")");
                cat_checks.push(view! {
                    <label class="check-row">
                        <input
                            type="checkbox"
                            aria-label=if app.incognito.get() { "Select category".to_string() } else { cname.clone() }
                            prop:checked=move || ob_selected.get().contains(&cname_chk)
                            on:change=move |ev| {
                                let on = event_target_checked(&ev);
                                ob_selected.update(|s| {
                                    if on {
                                        s.insert(cname_set.clone());
                                    } else {
                                        s.remove(&cname_set);
                                    }
                                });
                            }
                        />
                        <span class="trunc sensitive-text">{lbl}</span>
                    </label>
                }.into_any());
            }

            let meta_row = k::div(
                "row",
                vec![
                    k::div(
                        "flex wrap",
                        vec![
                            sk::status_badge(
                                "info",
                                crate::api::sbuf!(tot_live, " total ch · max ", max_conns.max(1), " conns"),
                            ),
                            if exp > 0 {
                                k::span("badge", crate::api::fmt_pre("Exp ", &(fmt_epoch_date(exp))))
                            } else {
                                sk::empty()
                            },
                            sk::status_badge(
                                tone,
                                crate::api::sbuf!("Plex Lineup: ", est_ch, " / 480"),
                            ),
                        ],
                    ),
                    k::div(
                        "flex wrap",
                        vec![
                            k::btn(
                                "btn xs",
                                "Clear",
                                Box::new(move || ob_selected.set(BTreeSet::new())),
                            ),
                            lt::btn_d(
                                "btn sm primary",
                                "Import & Configure".to_string(),
                                Box::new(move || ob_busy.get()),
                                Box::new(move || {
                                    ob_busy.set(true);
                                    let k = ob_kind.get_untracked();
                                    let u = ob_url.get_untracked().trim().to_string();
                                    let nm = ob_name.get_untracked().trim().to_string();
                                    let sel_vec: Vec<Value> = ob_selected
                                        .get_untracked()
                                        .into_iter()
                                        .map(Value::String)
                                        .collect();
                                    let svod = ob_sync_vod.get_untracked();
                                    let inc_adult = !ob_hide_adult.get_untracked();
                                    run_api(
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
                                        "Provider imported & Plex lineup ready",
                                        "Onboarding failed",
                                        true,
                                        Some(Box::new(move |mut v| {
                                            let mut token_issued = false;
                                            if let Some(cl) = v.get_mut("client").and_then(Value::as_object_mut) {
                                                let tok = cl.remove("token_once").and_then(|x| x.as_str().map(ToString::to_string)).unwrap_or_default();
                                                let xcp = cl.remove("xc_password_once").and_then(|x| x.as_str().map(ToString::to_string)).unwrap_or_default();
                                                let xcu = cl.get("xc_username").and_then(Value::as_str).unwrap_or("").to_string();
                                                if !tok.is_empty() {
                                                    token_issued = true;
                                                    ep.revealed_secret.set(Some(json!({
                                                        "token": tok,
                                                        "xc_username": xcu,
                                                        "xc_password": xcp,
                                                    })));
                                                }
                                                cl.insert("token_issued".into(), json!(token_issued));
                                            }
                                            let _ = ob_pass.try_set(String::new());
                                            let _ = ob_url.try_set(String::new());
                                            ob_done.set(v);
                                        })),
                                        Some(Box::new(move || ob_busy.set(false))),
                                    );
                                }),
                            ),
                        ],
                    ),
                ],
            );

            k::div(
                "subbox stack",
                vec![
                    meta_row,
                    lt::text_inp("input-sm", "Filter categories (shows top 100 matches)...", ob_filter),
                    k::div("stack", cat_checks),
                ],
            )
        })),
        k::dyn_v(Box::new(move || {
            let done = ob_done.get();
            if done.is_null() {
                return sk::empty();
            }
            let cur = i_field(&done, &["channels_curated"]);
            let token_issued = done
                .get("client")
                .is_some_and(|c| b_field(c, &["token_issued"]));
            let base = current_origin();
            let hdhr_u = crate::api::fmt_pre(&base, "/hdhr");
            let xmltv_u = crate::api::fmt_pre(&base, "/api/v1/livetv/epg.xml");
            let h_copy = hdhr_u.clone();
            let x_copy = xmltv_u.clone();
            let mut kids = vec![k::strong(crate::api::sbuf!("Ready for Plex: ", cur, " curated channels"))];
            if token_issued {
                kids.push(k::span(
                    "field-hint",
                    "A scoped stream token was shown in the One-Time Secret Reveal dialog. Copy it before closing; it is never persisted on this page.".to_string(),
                ));
            }
            kids.push(k::div(
                "row",
                vec![
                    k::span("mono trunc sensitive-text", crate::api::fmt_pre("HDHR Base: ", &hdhr_u)),
                    k::btn(
                        "btn xs primary",
                        "Copy HDHR",
                        Box::new(move || copy_to_clipboard(app, &h_copy, "HDHR base URL copied")),
                    ),
                ],
            ));
            kids.push(k::div(
                "row",
                vec![
                    k::span("mono trunc sensitive-text", crate::api::fmt_pre("XMLTV: ", &xmltv_u)),
                    k::btn(
                        "btn xs primary",
                        "Copy XMLTV",
                        Box::new(move || copy_to_clipboard(app, &x_copy, "XMLTV URL copied")),
                    ),
                ],
            ));
            k::div("banner ok stack", kids)
        })),
    ])
}

// ---------------------------------------------------------------------------
// Sub-View 5: Native Monarr DVR (Recordings & Recurring EPG Rules)
// ---------------------------------------------------------------------------

fn live_tv_dvr(app: AppState) -> AnyView {
    let recordings = hk::sig_vals();
    let rules = hk::sig_vals();
    let channels = hk::sig_vals();

    let rec_ch = hk::sig_str("");
    let rec_title = hk::sig_str("");
    let rec_mins = hk::sig_str("60");

    let r_name_intent = CreateIntent::new();
    let r_name = hk::sig_str("");
    let r_regex = hk::sig_str("");
    let r_ch = hk::sig_str("");
    let r_cat = hk::sig_str("");
    let r_kind = hk::sig_str("tv");

    let dvr_del_target = RwSignal::new(Option::<Value>::None);
    let dvr_rec_busy = hk::sig_bool(false);
    let dvr_err = hk::sig_str("");

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        dvr_err.set(String::new());
        fetch_json(
            "/api/v1/livetv/dvr/recordings".into(),
            Box::new(move |v| recordings.set(arr_field(&v, &["items"]).to_vec())),
            Some(Box::new(move |st| {
                if st != 503 {
                    let _ = dvr_err.try_set(format!("DVR recordings load failed (HTTP {st})"));
                }
            })),
        );
        fetch_list("/api/v1/livetv/dvr/rules".into(), &["items"], rules);
        fetch_list(
            format!("/api/v1/livetv/channels/page?limit=250&offset=0&enabled_only=true&include_adult={inc_adult}"),
            &["channels", "items"],
            channels,
        );
    }));

    let rec_card = lt::card(vec![
        sk::card_head(
            "Native DVR Recordings",
            "Captures MPEG-TS from StreamHub, preempts non-DVR live slots if full, and remuxes into your Plex library",
            vec![],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field(
                        "Channel",
                        lt::select_aria(
                            "",
                            "",
                            "Select channel",
                            rec_ch,
                            None,
                            named_options(channels, "Select channel...", usize::MAX),
                        ),
                    ),
                    lt::field("Title (Optional)", lt::text_inp("", "e.g. Evening News", rec_title)),
                ),
                k::div(
                    "row",
                    vec![
                        lt::field(
                            "Duration (mins)",
                            lt::num_inp("", "", "60", "1", "1", rec_mins),
                        ),
                        dom::btn_busy(
                            "btn sm primary",
                            "Record Now",
                            dvr_rec_busy,
                            move || {
                                if dvr_rec_busy.get_untracked() {
                                    return;
                                }
                                let cid = rec_ch.get_untracked();
                                if cid.is_empty() {
                                    app.toast("warn", "Select a channel first");
                                    return;
                                }
                                let t = rec_title.get_untracked().trim().to_string();
                                let mins = rec_mins.get_untracked().parse::<i64>().unwrap_or(60).clamp(1, 720);
                                dvr_rec_busy.set(true);
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/dvr/recordings".into(),
                                    json!({
                                        "channel_id": cid,
                                        "title": if t.is_empty() { Value::Null } else { json!(t) },
                                        "record_now": true,
                                        "duration_mins": mins,
                                    }),
                                    "DVR capture started",
                                    "Record failed",
                                    true,
                                    Some(Box::new(move |_| rec_title.set(String::new()))),
                                    Some(Box::new(move || dvr_rec_busy.set(false))),
                                );
                            },
                        ),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let list = recordings.get();
            if list.is_empty() {
                return sk::empty_state(
                    "No DVR recordings",
                    "Start an instant recording above or click Record on any show in the EPG Guide.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|r| {
                    let id = s_field(&r, &["id"]).to_string();
                    let id_stop = id.clone();
                    let id_del = id;
                    let title = s_field(&r, &["title"]).to_string();
                    let t_del = title.clone();
                    let ch_name = s_field(&r, &["channel_name"]).to_string();
                    let st = s_field(&r, &["status"]).to_string();
                    let bytes = i_field(&r, &["bytes_written"]).max(0) as u64;
                    let start = i_field(&r, &["start_utc"]);
                    let outp = s_field(&r, &["output_path", "temp_ts_path"]).to_string();
                    let note = s_field(&r, &["error_msg"]).to_string();
                    let tone = match st.as_str() {
                        "completed" => "ok",
                        "recording" | "remuxing" => "accent",
                        "failed" | "cancelled" => "danger",
                        _ => "info",
                    };
                    let has_temp_ts = !s_field(&r, &["temp_ts_path"]).is_empty();
                    let mut btns = Vec::new();
                    if matches!(st.as_str(), "scheduled" | "recording") {
                        btns.push(k::btn(
                            "btn xs",
                            "Stop",
                            Box::new(move || {
                                ask_danger(
                                    app,
                                    "Stop Active Recording?",
                                    t_del.clone(),
                                    "Aborts the in-progress DVR capture immediately.".to_string(),
                                    "Stop Recording",
                                    crate::api::sbuf!("/api/v1/livetv/dvr/recordings/", url_encode(&id_stop), "/stop"),
                                    "POST",
                                    json!({}),
                                    "Recording stopped",
                                );
                            }),
                        ));
                    }
                    let t_del2 = title.clone();
                    btns.push(k::btn(
                        "btn xs danger",
                        "Delete",
                        Box::new(move || {
                            dvr_del_target.set(Some(json!({
                                "id": id_del,
                                "title": t_del2,
                                "has_temp_ts": has_temp_ts,
                            })));
                        }),
                    ));
                    k::div(
                        "row subbox",
                        vec![
                            sk::el_s(
                                "",
                                "min-width:0;",
                                vec![
                                    k::div(
                                        "flex wrap",
                                        vec![
                                            lt::strong_sens(title),
                                            sk::status_badge(tone, st),
                                            k::span("badge sensitive-text", ch_name),
                                            k::span("badge mono", fmt_bytes(bytes)),
                                        ],
                                    ),
                                    k::div_text(
                                        "field-hint mono trunc sensitive-text",
                                        if outp.is_empty() {
                                            crate::api::sbuf!(fmt_epoch_date(start), " ", fmt_epoch_hm(start))
                                        } else {
                                            outp
                                        },
                                    ),
                                    (!note.is_empty())
                                        .then(|| k::div_text("field-hint sensitive-text", note))
                                        .into_any(),
                                ],
                            ),
                            k::div("flex wrap", btns),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ]);

    let rules_card = lt::card(vec![
        sk::card_head(
            "Recurring EPG Recording Rules",
            "Auto-schedules upcoming EPG programmes matching regex rules",
            vec![],
        ),
        k::div(
            "subbox stack",
            vec![
                lt::two_col(
                    lt::field("Rule Name", lt::text_inp("", "e.g. Formula 1", r_name)),
                    lt::field(
                        "Title Regex",
                        lt::text_inp("mono", "(Formula 1|F1).*Race", r_regex),
                    ),
                ),
                lt::two_col(
                    lt::field(
                        "Channel (Optional)",
                        lt::select_aria(
                            "",
                            "",
                            "Filter channel",
                            r_ch,
                            None,
                            named_options(channels, "Any channel", usize::MAX),
                        ),
                    ),
                    k::select(
                        "Library Target",
                        r_kind,
                        &[
                            ("tv", "TV Library"),
                            ("movie", "Movies"),
                            ("other", "Other"),
                        ],
                    ),
                ),
                k::div(
                    "row",
                    vec![
                        lt::field("Category (Optional)", lt::text_inp("", "Sports", r_cat)),
                        dom::btn_busy(
                            "btn sm primary",
                            "Save Rule",
                            r_name_intent.busy,
                            Box::new(move || {
                                if r_name_intent.busy.get_untracked() {
                                    return;
                                }
                                let nm = r_name.get_untracked().trim().to_string();
                                let rx = r_regex.get_untracked().trim().to_string();
                                if nm.is_empty() || rx.is_empty() {
                                    app.toast("warn", "Enter rule name and title regex");
                                    return;
                                }
                                let ch = r_ch.get_untracked();
                                let cat = r_cat.get_untracked().trim().to_string();
                                r_name_intent.busy.set(true);
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/dvr/rules".into(),
                                    r_name_intent.identify("dvrr-", json!({
                                        "name": nm,
                                        "title_regex": rx,
                                        "channel_id": if ch.is_empty() { Value::Null } else { json!(ch) },
                                        "category_filter": if cat.is_empty() { Value::Null } else { json!(cat) },
                                        "target_kind": r_kind.get_untracked(),
                                        "enabled": true,
                                    })),
                                    "DVR rule saved",
                                    "Save failed",
                                    true,
                                    Some(Box::new(move |_| {
                                        r_name_intent.retry.set(None);
                                        r_name.set(String::new());
                                        r_regex.set(String::new());
                                    })),
                                    Some(Box::new(move || r_name_intent.busy.set(false))),
                                );
                            }),
                        ),
                    ],
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let rows: Vec<AnyView> = rules
                .get()
                .into_iter()
                .map(|rl| {
                    let id = s_field(&rl, &["id"]).to_string();
                    let nm = s_field(&rl, &["name"]).to_string();
                    let nm_del = nm.clone();
                    let rx = s_field(&rl, &["title_regex"]).to_string();
                    k::div(
                        "row subbox",
                        vec![
                            k::div("flex wrap", vec![k::strong(nm), k::span("badge mono", rx)]),
                            k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete DVR Rule?",
                                        nm_del.clone(),
                                        "Deletes this automatic DVR recording rule. Existing recordings stay in your library.".to_string(),
                                        "Delete Rule",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/dvr/rules/",
                                            &(url_encode(&id)),
                                        ),
                                        "Rule deleted",
                                    );
                                }),
                            ),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ]);

    let dvr_err_banner = k::show_if(
        Box::new(move || !dvr_err.get().is_empty()),
        Box::new(move || {
            k::div(
                "banner danger row",
                vec![
                    k::span("f-1", dvr_err.get()),
                    k::btn(
                        "btn xs",
                        "Retry",
                        Box::new(move || {
                            dvr_err.set(String::new());
                            app.trigger_refresh();
                        }),
                    ),
                ],
            )
        }),
    );

    let dvr_del_busy = hk::sig_bool(false);
    let dvr_del_modal = k::show_if(
        Box::new(move || dvr_del_target.get().is_some()),
        Box::new(move || {
            let Some(tgt) = dvr_del_target.get() else {
                return sk::empty();
            };
            let id_rec = s_field(&tgt, &["id"]).to_string();
            let id_both = id_rec.clone();
            let title = s_field(&tgt, &["title"]).to_string();
            let has_temp_ts = b_field(&tgt, &["has_temp_ts"]);
            let mut body = vec![
                lt::strong_sens(if title.is_empty() {
                    "Untitled Recording".to_string()
                } else {
                    title
                }),
                k::div_text(
                    "field-hint",
                    if has_temp_ts {
                        "This capture retains a temporary .ts file for recovery. Deleting the file on disk is disabled while recovery retention is active; you may remove the database record only.".into()
                    } else {
                        "Choose whether to remove only the DVR record or also delete the recorded file from disk.".into()
                    },
                ),
            ];
            if has_temp_ts {
                body.push(k::div(
                    "banner warn",
                    vec![sk::text(
                        "File deletion unavailable: DVR capture retained for recovery.",
                    )],
                ));
            }
            let mut foot = vec![
                k::btn(
                    "btn sm ghost",
                    "Cancel",
                    Box::new(move || dvr_del_target.set(None)),
                ),
                dom::btn_busy(
                    "btn sm warning",
                    "Delete Record Only",
                    dvr_del_busy,
                    move || {
                        if dvr_del_busy.get_untracked() || id_rec.is_empty() {
                            return;
                        }
                        dvr_del_busy.set(true);
                        run_api(
                            app,
                            "DELETE",
                            crate::api::sbuf!(
                                "/api/v1/livetv/dvr/recordings/",
                                url_encode(&id_rec),
                                "?delete_file=false"
                            ),
                            json!({}),
                            "DVR record deleted",
                            "Delete failed",
                            true,
                            Some(Box::new(move |_| dvr_del_target.set(None))),
                            Some(Box::new(move || dvr_del_busy.set(false))),
                        );
                    },
                ),
            ];
            if !has_temp_ts {
                foot.push(dom::btn_busy(
                    "btn sm danger",
                    "Delete Record & File",
                    dvr_del_busy,
                    move || {
                        if dvr_del_busy.get_untracked() || id_both.is_empty() {
                            return;
                        }
                        dvr_del_busy.set(true);
                        run_api(
                            app,
                            "DELETE",
                            crate::api::sbuf!(
                                "/api/v1/livetv/dvr/recordings/",
                                url_encode(&id_both),
                                "?delete_file=true"
                            ),
                            json!({}),
                            "DVR recording and file deleted",
                            "Delete failed",
                            true,
                            Some(Box::new(move |_| dvr_del_target.set(None))),
                            Some(Box::new(move || dvr_del_busy.set(false))),
                        );
                    },
                ));
            }
            lt::dialog_modal(
                dvr_del_target,
                "Delete DVR Recording?".to_string(),
                vec![k::div("stack", body)],
                foot,
            )
        }),
    );

    k::div(
        "stack",
        vec![dvr_err_banner, rec_card, rules_card, dvr_del_modal],
    )
}

// ---------------------------------------------------------------------------
// Sub-View 6: On-Demand VOD & Series Explorer + Server Download Queue
// ---------------------------------------------------------------------------

struct VodEpisode {
    id: String,
    number: i64,
    title: String,
}

impl VodEpisode {
    fn row(
        &self,
        app: AppState,
        watch_target: RwSignal<Option<Value>>,
        vid: &str,
        s_n: i64,
    ) -> AnyView {
        let ep_n = self.number;
        let label = crate::api::sbuf!("S", s_n, "E", ep_n, " · ", &self.title);
        let vid_w = vid.to_owned();
        let eid_w = self.id.clone();
        let t_w = label.clone();
        let vid_dl = vid.to_owned();
        let eid_dl = self.id.clone();
        let vid_q = vid.to_owned();
        let eid_q = self.id.clone();
        let et_q = self.title.clone();
        k::div(
            "row subbox",
            vec![
                lt::strong_sens(label),
                k::div(
                    "flex wrap",
                    vec![
                        k::btn(
                            "btn xs",
                            "Watch",
                            Box::new(move || {
                                watch_target.set(Some(json!({
                                    "scope": "vod",
                                    "id": vid_w,
                                    "episode_id": eid_w,
                                    "title": t_w,
                                })));
                            }),
                        ),
                        k::btn(
                            "btn xs",
                            "Save File",
                            Box::new(move || {
                                trigger_vod_download(app, vid_dl.clone(), eid_dl.clone())
                            }),
                        ),
                        k::btn(
                            "btn xs primary",
                            "Queue",
                            Box::new(move || {
                                run_api(
                                    app,
                                    "POST",
                                    "/api/v1/livetv/vod/downloads".into(),
                                    json!({
                                        "vod_id": vid_q,
                                        "episode_id": eid_q,
                                        "season_num": s_n,
                                        "episode_num": ep_n,
                                        "title": et_q,
                                    }),
                                    "Episode queued",
                                    "Queue failed",
                                    true,
                                    None,
                                    None,
                                );
                            }),
                        ),
                    ],
                ),
            ],
        )
    }
}

fn live_tv_vod(app: AppState, watch_target: RwSignal<Option<Value>>) -> AnyView {
    let kind = hk::sig_str("movie");
    let cat = hk::sig_str("");
    let search = hk::sig_str("");
    let offset = RwSignal::new(0usize);
    let total = RwSignal::new(0usize);
    let cats = hk::sig_vals();
    let items = hk::sig_vals();
    let downloads = hk::sig_vals();
    let vod_err = hk::sig_str("");
    let vod_gen = RwSignal::new(0u64);
    let ep_modal = RwSignal::new(Option::<Value>::None);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let k_str = kind.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        fetch_list(
            crate::api::sbuf!(
                "/api/v1/livetv/vod/categories?vod_kind=",
                url_encode(&k_str),
                "&include_adult=",
                inc_adult
            ),
            &["items"],
            cats,
        );
        fetch_list("/api/v1/livetv/vod/downloads".into(), &["items"], downloads);
    }));

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let k_str = kind.get();
        let c_str = cat.get();
        let q_str = search.get();
        let off = offset.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        let my_gen = vod_gen.get_untracked().wrapping_add(1);
        vod_gen.set(my_gen);
        vod_err.set(String::new());
        let mut url = crate::api::sbuf!(
            "/api/v1/livetv/vod/mappings?vod_kind=",
            url_encode(&k_str),
            "&limit=60&offset=",
            off,
            "&include_adult=",
            inc_adult
        );
        if !c_str.is_empty() {
            url.push_str(&crate::api::fmt_pre(
                "&category_name=",
                &(url_encode(&c_str)),
            ));
        }
        if !q_str.trim().is_empty() {
            url.push_str(&crate::api::fmt_pre(
                "&search=",
                &(url_encode(q_str.trim())),
            ));
        }
        fetch_json(
            url,
            Box::new(move |v| {
                if vod_gen.try_get_untracked() != Some(my_gen) {
                    return;
                }
                total.set(i_field(&v, &["total"]).max(0) as usize);
                items.set(arr_field(&v, &["items"]).to_vec());
            }),
            Some(Box::new(move |st| {
                if vod_gen.try_get_untracked() == Some(my_gen) && st != 503 {
                    let _ = vod_err.try_set(format!("VOD load failed (HTTP {st})"));
                }
            })),
        );
    }));

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div(
                "toolbar-group",
                vec![
                    k::div(
                        "segmented",
                        vec![
                            lt::seg_tab(
                                Box::new(move || kind.get() == "movie"),
                                "Movies",
                                Box::new(move || {
                                    kind.set("movie".into());
                                    cat.set(String::new());
                                    offset.set(0);
                                }),
                            ),
                            lt::seg_tab(
                                Box::new(move || kind.get() == "series"),
                                "Series",
                                Box::new(move || {
                                    kind.set("series".into());
                                    cat.set(String::new());
                                    offset.set(0);
                                }),
                            ),
                        ],
                    ),
                    lt::select_aria(
                        "input-sm",
                        "",
                        "VOD Category",
                        cat,
                        Some(Box::new(move || offset.set(0))),
                        Box::new(move || {
                            let mut opts = vec![(String::new(), "All Categories".to_string())];
                            for c in cats.get() {
                                let nm = s_field(&c, &["category_name"]).to_string();
                                let cnt = i_field(&c, &["item_count"]);
                                if !nm.is_empty() {
                                    opts.push((nm.clone(), crate::api::sbuf!(nm, " (", cnt, ")")));
                                }
                            }
                            opts
                        }),
                    ),
                    lt::input_ac(lt::Inp {
                        ty: "search",
                        cls: "input-sm",
                        style: "",
                        ph: "Search VOD / Series...",
                        ac: "",
                        min: "",
                        step: "",
                        sig: search,
                        on_extra: Some(Box::new(move || offset.set(0))),
                    }),
                ],
            ),
            k::div(
                "toolbar-group",
                vec![
                    k::dyn_v(Box::new(move || {
                        let tot = total.get();
                        let off = offset.get();
                        let lbl = if tot == 0 {
                            "0 items".to_string()
                        } else {
                            let start = off + 1;
                            let end = (off + 60).min(tot);
                            format!("Showing {start}–{end} of {tot}")
                        };
                        k::span("badge mono", lbl)
                    })),
                    lt::btn_d(
                        "btn xs",
                        "Prev".to_string(),
                        Box::new(move || offset.get() == 0),
                        Box::new(move || offset.update(|o| *o = o.saturating_sub(60))),
                    ),
                    lt::btn_d(
                        "btn xs",
                        "Next".to_string(),
                        Box::new(move || offset.get() + 60 >= total.get()),
                        Box::new(move || {
                            let nxt = offset.get_untracked() + 60;
                            if nxt < total.get_untracked() {
                                offset.set(nxt);
                            }
                        }),
                    ),
                ],
            ),
        ],
    );

    let catalog_card = lt::card(vec![
        sk::card_head(
            "VOD & Series Explorer",
            "Stream instant fMP4, save directly to browser, or queue downloads to your media folders",
            vec![],
        ),
        toolbar,
        k::dyn_v(Box::new(move || {
            let list = items.get();
            if list.is_empty() {
                return sk::empty_state(
                    "No cataloged VOD items match filter",
                    "Enable VOD/Series sync in Sources & Endpoints or adjust filters.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|it| {
                    let id = s_field(&it, &["id"]).to_string();
                    let title = s_field(&it, &["title"]).to_string();
                    let vk = s_field(&it, &["vod_kind"]).to_string();
                    let cat_n = s_field(&it, &["category_name"]).to_string();
                    let ext = s_field(&it, &["container_ext"]).to_string();
                    let yr = i_field(&it, &["year"]);
                    let mut badges = vec![lt::strong_sens(title.clone())];
                    if yr > 0 {
                        badges.push(k::span("badge mono", yr.to_string()));
                    }
                    if !cat_n.is_empty() {
                        badges.push(k::span("badge", cat_n));
                    }
                    if !ext.is_empty() {
                        badges.push(k::span("badge mono", ext));
                    }
                    let actions = if vk == "series" {
                        let id_ep = id;
                        vec![k::btn(
                            "btn xs primary",
                            "Episodes",
                            Box::new(move || {
                                let eid = id_ep.clone();
                                spawn_req_res(
                                    "GET",
                                    crate::api::sbuf!(
                                        "/api/v1/livetv/vod/",
                                        url_encode(&eid),
                                        "/episodes"
                                    ),
                                    None,
                                    Box::new(move |res| match res {
                                        Ok(v) => ep_modal.set(Some(v)),
                                        Err(e) => app.toast(
                                            "danger",
                                            crate::api::fmt_pre("Episodes error: ", &e),
                                        ),
                                    }),
                                );
                            }),
                        )]
                    } else {
                        let id_w = id.clone();
                        let t_w = title.clone();
                        let id_dl = id.clone();
                        let id_q = id;
                        vec![
                            k::btn(
                                "btn xs",
                                "Watch",
                                Box::new(move || {
                                    watch_target.set(Some(json!({
                                        "scope": "vod",
                                        "id": id_w,
                                        "title": t_w,
                                    })));
                                }),
                            ),
                            k::btn(
                                "btn xs",
                                "Save File",
                                Box::new(move || trigger_vod_download(app, id_dl.clone(), String::new())),
                            ),
                            k::btn(
                                "btn xs primary",
                                "To Server",
                                Box::new(move || {
                                    run_api(
                                        app,
                                        "POST",
                                        "/api/v1/livetv/vod/downloads".into(),
                                        json!({ "vod_id": id_q }),
                                        "Queued server download",
                                        "Queue failed",
                                        true,
                                        None,
                                        None,
                                    );
                                }),
                            ),
                        ]
                    };
                    k::div(
                        "row subbox",
                        vec![
                            k::div("flex wrap", badges),
                            k::div("flex wrap", actions),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ]);

    let queue_card = lt::card(vec![
        sk::card_head(
            "Server VOD Download Queue",
            "Sequential per-provider background downloads with Plex auto-scan on completion",
            vec![],
        ),
        k::dyn_v(Box::new(move || {
            let dls = downloads.get();
            if dls.is_empty() {
                return k::div_text("field-hint", "No server VOD downloads queued.".into());
            }
            let rows: Vec<AnyView> = dls
                .into_iter()
                .map(|d| {
                    let id = s_field(&d, &["id"]).to_string();
                    let id_c = id.clone();
                    let id_d = id;
                    let title = s_field(&d, &["title"]).to_string();
                    let st = s_field(&d, &["status"]).to_string();
                    let b_down = i_field(&d, &["bytes_downloaded"]).max(0) as u64;
                    let b_tot = i_field(&d, &["total_bytes"]).max(0) as u64;
                    let tone = match st.as_str() {
                        "completed" => "ok",
                        "downloading" => "accent",
                        "failed" | "cancelled" => "danger",
                        _ => "info",
                    };
                    let mut btns = Vec::new();
                    if matches!(st.as_str(), "queued" | "downloading") {
                        let title_c = title.clone();
                        btns.push(k::btn(
                            "btn xs warning",
                            "Cancel",
                            Box::new(move || {
                                ask_danger(
                                    app,
                                    "Cancel VOD Download?",
                                    title_c.clone(),
                                    "Stops the queued or active VOD download immediately.".to_string(),
                                    "Cancel Download",
                                    crate::api::sbuf!(
                                        "/api/v1/livetv/vod/downloads/",
                                        url_encode(&id_c),
                                        "/cancel"
                                    ),
                                    "POST",
                                    json!({}),
                                    "Download cancelled",
                                );
                            }),
                        ));
                    }
                    let title_del = title.clone();
                    btns.push(k::btn(
                        "btn xs danger",
                        "Delete",
                        Box::new(move || {
                            app.confirm_delete(
                                "Delete VOD Download & File?",
                                title_del.clone(),
                                "Removes this VOD queue entry and permanently deletes any downloaded media file from disk.".to_string(),
                                "Delete Entry & File",
                                crate::api::sbuf!(
                                    "/api/v1/livetv/vod/downloads/",
                                    url_encode(&id_d),
                                    "?delete_file=true"
                                ),
                                "Queue entry removed",
                            );
                        }),
                    ));
                    k::div(
                        "row subbox",
                        vec![
                            k::div(
                                "flex wrap",
                                vec![
                                    lt::strong_sens(title),
                                    sk::status_badge(tone, st),
                                    k::span(
                                        "badge mono",
                                        if b_tot > 0 {
                                            crate::api::sbuf!(
                                                fmt_bytes(b_down),
                                                " / ",
                                                fmt_bytes(b_tot)
                                            )
                                        } else {
                                            fmt_bytes(b_down)
                                        },
                                    ),
                                ],
                            ),
                            k::div("flex wrap", btns),
                        ],
                    )
                })
                .collect();
            k::div("stack", rows)
        })),
    ]);

    let episodes_dialog = k::show_if(
        Box::new(move || ep_modal.get().is_some()),
        Box::new(move || {
            let Some(data) = ep_modal.get() else {
                return sk::empty();
            };
            let vod = data.get("vod").cloned().unwrap_or(Value::Null);
            let vid = s_field(&vod, &["id"]).to_string();
            let vtitle = s_field(&vod, &["title"]).to_string();
            let mut groups = BTreeMap::<(bool, i64), Vec<VodEpisode>>::new();
            if let Some(obj) = data.get("episodes").and_then(Value::as_object) {
                for (key, rows) in obj {
                    for ep in rows.as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        let id = s_field(ep, &["id"]);
                        if id.is_empty() {
                            continue;
                        }
                        let number = key
                            .parse::<i64>()
                            .unwrap_or_else(|_| i_field(ep, &["season"]));
                        groups
                            .entry((number == 0, number))
                            .or_default()
                            .push(VodEpisode {
                                id: id.to_owned(),
                                number: i_field(ep, &["episode_num"]),
                                title: s_field(ep, &["title"]).to_owned(),
                            });
                    }
                }
            }
            let mut ep_rows = Vec::new();
            for ((_, number), episodes) in groups {
                let open = dom::sig_bool(false);
                let vid = vid.clone();
                let count = match episodes.len() {
                    1 => "1 episode".into(),
                    n => format!("{n} episodes"),
                };
                let disclosure = seasons::Disclosure {
                    expanded: Memo::new(move |_| open.get()),
                    toggle: Box::new(move || open.update(|v| *v = !*v)),
                    episodes: Box::new(move || {
                        let rows = episodes
                            .iter()
                            .map(|ep| ep.row(app, watch_target, &vid, number))
                            .collect();
                        k::div("stack", rows)
                    }),
                };
                ep_rows.push(seasons::section(
                    seasons::label(number),
                    count,
                    vec![],
                    Some(disclosure),
                ));
            }
            if ep_rows.is_empty() {
                ep_rows.push(k::div_text(
                    "field-hint",
                    "No episodes returned by provider.".into(),
                ));
            }
            lt::dialog_modal(
                ep_modal,
                if app.incognito.get() {
                    "Series Episodes".to_string()
                } else {
                    crate::api::fmt_suf(&(vtitle), " · Episodes")
                },
                ep_rows,
                vec![k::btn(
                    "btn sm ghost",
                    "Close",
                    Box::new(move || ep_modal.set(None)),
                )],
            )
        }),
    );

    let vod_err_banner = k::show_if(
        Box::new(move || !vod_err.get().is_empty()),
        Box::new(move || {
            k::div(
                "banner danger row",
                vec![
                    k::span("f-1", vod_err.get()),
                    k::btn(
                        "btn xs",
                        "Retry",
                        Box::new(move || {
                            vod_err.set(String::new());
                            app.trigger_refresh();
                        }),
                    ),
                ],
            )
        }),
    );

    k::div(
        "stack",
        vec![vod_err_banner, catalog_card, queue_card, episodes_dialog],
    )
}

fn parse_playout_items(raw: &str) -> Result<Vec<Value>, String> {
    let mut items = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.split(':').map(str::trim);
        let (Some(fid), Some(dur_str), extra, None) = (it.next(), it.next(), it.next(), it.next())
        else {
            return Err("invalid slot (use id:secs or id:secs:filler)".into());
        };
        if fid.is_empty() {
            return Err("empty media_file_id".into());
        }
        let filler = match extra {
            None => false,
            Some(f) if f.eq_ignore_ascii_case("filler") || f == "true" || f == "1" => true,
            Some(_) => return Err("invalid slot filler flag".into()),
        };
        let Ok(secs) = dur_str.parse::<i64>() else {
            return Err("invalid slot duration".into());
        };
        if secs <= 0 {
            return Err("invalid slot duration".into());
        }
        items.push(json!({
            "media_file_id": fid,
            "duration_secs": secs,
            "is_filler": filler,
        }));
    }
    if items.is_empty() {
        return Err("enter at least one slot".into());
    }
    Ok(items)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = m as u64;
    let doy = (153 * (if mp > 2 { mp - 3 } else { mp + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn nth_sunday_utc(year: i32, month: u32, nth: u32, utc_hour: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let dow = (first + 4).rem_euclid(7) as u32; // 0=Sunday (1970-01-01 was Thursday=4)
    let first_sun = 1 + (7 - dow) % 7;
    let day = first_sun + 7 * (nth - 1);
    days_from_civil(year, month, day) * 86_400 + utc_hour * 3600
}

fn last_sunday_utc(year: i32, month: u32, days_in_month: u32, utc_hour: i64) -> i64 {
    let last = days_from_civil(year, month, days_in_month);
    let dow = (last + 4).rem_euclid(7) as u32;
    let day = days_in_month - dow;
    days_from_civil(year, month, day) * 86_400 + utc_hour * 3600
}

fn playout_timezone_spec_for_year(raw: &str, base_year: i32) -> Value {
    let name = raw.trim();
    let name = if name.is_empty() { "UTC" } else { name };
    let (std_off, dst_opt, is_uk) = match name {
        "America/New_York" => (-18000, Some(-14400), false),
        "America/Chicago" => (-21600, Some(-18000), false),
        "America/Los_Angeles" => (-28800, Some(-25200), false),
        "Europe/London" => (0, Some(3600), true),
        _ => (
            name.strip_prefix("UTC")
                .and_then(|r| r.parse::<i32>().ok())
                .map(|h| h.saturating_mul(3600))
                .unwrap_or(0),
            None,
            false,
        ),
    };
    let mut transitions = Vec::new();
    if let Some(dst_off) = dst_opt {
        for y in base_year..=(base_year + 1) {
            if is_uk {
                transitions.push(json!({
                    "at_utc": last_sunday_utc(y, 3, 31, 1),
                    "offset_secs": dst_off,
                }));
                transitions.push(json!({
                    "at_utc": last_sunday_utc(y, 10, 31, 1),
                    "offset_secs": std_off,
                }));
            } else {
                // US DST: 2nd Sunday of March 02:00 standard -> 1st Sunday of November 02:00 DST
                let spring_utc = nth_sunday_utc(y, 3, 2, 2) - std_off as i64;
                let fall_utc = nth_sunday_utc(y, 11, 1, 2) - dst_off as i64;
                transitions.push(json!({
                    "at_utc": spring_utc,
                    "offset_secs": dst_off,
                }));
                transitions.push(json!({
                    "at_utc": fall_utc,
                    "offset_secs": std_off,
                }));
            }
        }
    }
    json!({
        "name": name,
        "standard_offset_secs": std_off,
        "dst_offset_secs": dst_opt.map(Value::from).unwrap_or(Value::Null),
        "transitions": transitions
    })
}

fn playout_timezone_spec(raw: &str) -> Value {
    let year = js_sys::Date::new_0().get_utc_full_year() as i32;
    playout_timezone_spec_for_year(raw, year)
}

#[inline(never)]
fn has_ascii_icase(haystack: &str, needle: &str) -> bool {
    let (hb, nb) = (haystack.as_bytes(), needle.as_bytes());
    hb.len() >= nb.len()
        && (0..=hb.len() - nb.len()).any(|i| hb[i..i + nb.len()].eq_ignore_ascii_case(nb))
}

#[inline(never)]
fn classify_watch_error(raw: &str) -> (&'static str, String) {
    let (kind, pre) = if has_ascii_icase(raw, "browser")
        || has_ascii_icase(raw, "mse")
        || has_ascii_icase(raw, "codec")
    {
        ("browser", "Browser error: ")
    } else if has_ascii_icase(raw, "device")
        || has_ascii_icase(raw, "encoder")
        || has_ascii_icase(raw, "vaapi")
        || has_ascii_icase(raw, "502")
    {
        ("device", "Device error: ")
    } else if has_ascii_icase(raw, "unsupported")
        || has_ascii_icase(raw, "422")
        || has_ascii_icase(raw, "incompatible")
    {
        ("unsupported", "Unsupported: ")
    } else {
        ("server", "Server error: ")
    };
    (kind, crate::api::fmt_pre(pre, &raw))
}

#[inline(never)]
fn pl_field(label: &'static str, ph: &'static str, sig: RwSignal<String>) -> AnyView {
    lt::field(label, lt::text_inp("mono", ph, sig))
}

fn render_playout_panel(
    app: AppState,
    st: StudioState,
    watch_target: RwSignal<Option<Value>>,
    ch_id: String,
    ch_title: String,
) -> AnyView {
    let ch_pub = ch_id.clone();
    let ch_res = ch_id.clone();
    let kids = vec![
        k::strong("Virtual Playout (tunarr.playout)".to_string()),
        lt::two_col(
            pl_field("Playout Source ID", "virtual-studio", st.pl_source_id),
            pl_field("Timezone (DST)", "UTC / America/New_York", st.pl_tz),
        ),
        lt::two_col(
            pl_field(
                "Expected Revision (CAS)",
                "blank = auto",
                st.pl_expected_rev,
            ),
            pl_field(
                "Slots (id:secs[, :filler])",
                "mf-1:30, mf-2:30:filler",
                st.pl_items_spec,
            ),
        ),
        k::div(
            "flex wrap",
            vec![
                dom::btn_busy(
                    "btn sm primary",
                    "Publish Revision",
                    st.pl_busy,
                    move || {
                        let items = match parse_playout_items(&st.pl_items_spec.get_untracked()) {
                            Ok(v) => v,
                            Err(msg) => {
                                st.pl_error.set(msg);
                                return;
                            }
                        };
                        if st.pl_busy.get_untracked() {
                            return;
                        }
                        st.pl_error.set(String::new());
                        st.pl_busy.set(true);
                        let exp = st
                            .pl_expected_rev
                            .get_untracked()
                            .trim()
                            .parse::<i64>()
                            .ok()
                            .map(Value::from)
                            .unwrap_or(Value::Null);
                        let mut fillers = Vec::new();
                        for v in &items {
                            if b_field(v, &["is_filler"]) {
                                fillers.push(Value::from(s_field(v, &["media_file_id"])));
                            }
                        }
                        let fillers = Value::Array(fillers);
                        let cid = ch_pub.clone();
                        let cid_reload = cid.clone();
                        let now_s = now_epoch_secs();
                        let body = json!({
                            "channel_id": cid,
                            "source_id": st.pl_source_id.get_untracked().trim(),
                            "expected_revision": exp,
                            "anchor_utc": now_s,
                            "published_at_utc": now_s,
                            "timezone": playout_timezone_spec(&st.pl_tz.get_untracked()),
                            "order": "ordered",
                            "items": Value::Array(items),
                            "approved_filler_ids": fillers,
                            "loop_schedule": true,
                        });
                        spawn_req_res(
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/livetv/channels/",
                                &url_encode(&cid),
                                "/playout/publish",
                            ),
                            Some(body),
                            Box::new(move |res| {
                                let _ = st.pl_busy.try_set(false);
                                match res {
                                    Ok(_) => {
                                        let _ = st.pl_error.try_set(String::new());
                                        app.toast("ok", "Published playout revision");
                                        st.load_playout(cid_reload);
                                        app.trigger_refresh();
                                    }
                                    Err(e) => {
                                        let pre = if e.status == 409 {
                                            "Stale revision (409): "
                                        } else {
                                            "Publish failed: "
                                        };
                                        let msg = crate::api::fmt_pre(pre, &e);
                                        let _ = st.pl_error.try_set(msg.clone());
                                        app.toast("danger", &msg);
                                    }
                                }
                            }),
                        );
                    },
                ),
                k::btn(
                    "btn sm",
                    "Resolve & Guide",
                    Box::new(move || st.load_playout(ch_res.clone())),
                ),
                k::btn(
                    "btn sm",
                    "Tune Virtual Channel",
                    Box::new(move || {
                        watch_target.set(Some(json!({
                            "scope": "channel",
                            "id": ch_id.clone(),
                            "title": ch_title.clone(),
                        })));
                    }),
                ),
            ],
        ),
        k::dyn_v(Box::new(move || {
            let pst = st.playout_state.get();
            let res = st.playout_resolve.get();
            let guide = st.playout_guide.get();
            let err_sig = st.pl_error.get();
            let err = if !err_sig.is_empty() {
                err_sig
            } else {
                s_field(&pst, &["error"]).to_string()
            };
            let act = pst.get("playout").and_then(|p| p.get("active"));
            let rev = act.map(|a| i_field(a, &["revision"])).unwrap_or(0);
            let s = if rev > 0 {
                let mut b = crate::api::fmt_pre("Rev #", &rev);
                let pend = pst
                    .get("playout")
                    .and_then(|p| p.get("pending"))
                    .and_then(|p| p.get("revision"))
                    .map(|r| i_field(r, &["revision"]))
                    .unwrap_or(0);
                if pend > 0 {
                    b.push_str(&crate::api::fmt_pre(" · Pending #", &pend));
                }
                let tz = s_field(&res, &["timezone_name"]);
                if !tz.is_empty() {
                    b.push_str(" · ");
                    b.push_str(tz);
                    if b_field(&res, &["is_dst"]) {
                        b.push_str(" (DST)");
                    }
                }
                let mstat = s_field(&res, &["media_status"]);
                if !mstat.is_empty() {
                    let dt = s_field(&res, &["display_title"]);
                    b.push_str(" · ");
                    b.push_str(if dt.is_empty() { mstat } else { dt });
                }
                b
            } else {
                "Unpublished".into()
            };
            let mut pane = vec![k::span("badge mono sensitive-text", s)];
            if !err.is_empty() {
                pane.push(k::div(
                    "banner danger",
                    vec![k::span("sensitive-text", err)],
                ));
            }
            for e in arr_field(&guide, &["entries"]).iter().take(6) {
                let mut row = s_field(e, &["title"]).to_string();
                row.push_str(" · ");
                row.push_str(s_field(e, &["local_start_rfc3339"]));
                row.push_str(" → ");
                row.push_str(s_field(e, &["local_stop_rfc3339"]));
                row.push_str(&crate::api::fmt_pre(" · r", &i_field(e, &["revision"])));
                if b_field(e, &["is_filler"]) {
                    row.push_str(" [Filler]");
                } else if b_field(e, &["is_dst_at_start"]) {
                    row.push_str(" [DST]");
                }
                pane.push(k::div(
                    "row small",
                    vec![k::span("sensitive-text trunc", row)],
                ));
            }
            k::div("stack", pane)
        })),
    ];
    k::div("subbox stack", kids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn livetv_reorder_and_adult_filter_helpers() {
        let mut vals = vec![json!("a"), json!("b"), json!("c")];
        reorder_vec(&mut vals, 0, 2);
        assert_eq!(vals, vec![json!("b"), json!("c"), json!("a")]);
        reorder_vec(&mut vals, 5, 1);
        assert_eq!(vals, vec![json!("b"), json!("c"), json!("a")]);

        let groups = vec![
            json!({ "id": "g1", "is_adult": true }),
            json!({ "id": "g2", "adult": false }),
        ];
        let adult = adult_group_ids(&groups);
        assert!(adult.contains("g1"));
        assert!(!adult.contains("g2"));
        assert!(is_channel_adult(&json!({ "group_id": "g1" }), &adult));
        assert!(is_channel_adult(&json!({ "is_adult": true }), &adult));
        assert!(!is_channel_adult(&json!({ "group_id": "g2" }), &adult));
    }

    #[test]
    fn livetv_fmt_bitrate_scales() {
        assert_eq!(fmt_bitrate(0), "0 kbps");
        assert_eq!(fmt_bitrate(500), "500 bps");
        assert_eq!(fmt_bitrate(450_000), "450 kbps");
        assert_eq!(fmt_bitrate(2_500_000), "2.50 Mbps");
    }

    #[test]
    fn playout_panel_helpers_validate_items_tz_and_errors() {
        let parsed = parse_playout_items("mf-1:30, mf-filler:15:filler").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["duration_secs"], json!(30));
        assert_eq!(parsed[0]["is_filler"], json!(false));
        assert_eq!(parsed[1]["is_filler"], json!(true));
        assert!(parse_playout_items("").is_err());
        assert!(parse_playout_items("mf-1:0").is_err());

        let ny = playout_timezone_spec_for_year("America/New_York", 2026);
        assert_eq!(ny["standard_offset_secs"], json!(-18000));
        assert_eq!(ny["dst_offset_secs"], json!(-14400));
        let ny_tr = ny["transitions"].as_array().unwrap();
        assert_eq!(ny_tr.len(), 4);
        assert!(ny_tr
            .windows(2)
            .all(|w| w[0]["at_utc"].as_i64() < w[1]["at_utc"].as_i64()));
        // 2026-03-08 07:00 UTC (2nd Sunday of March, 02:00 EST -> 03:00 EDT)
        assert_eq!(
            ny_tr[0]["at_utc"],
            json!(days_from_civil(2026, 3, 8) * 86_400 + 7 * 3600)
        );
        assert_eq!(ny_tr[0]["offset_secs"], json!(-14400));
        // 2026-11-01 06:00 UTC (1st Sunday of November, 02:00 EDT -> 01:00 EST)
        assert_eq!(
            ny_tr[1]["at_utc"],
            json!(days_from_civil(2026, 11, 1) * 86_400 + 6 * 3600)
        );
        assert_eq!(ny_tr[1]["offset_secs"], json!(-18000));

        let uk = playout_timezone_spec_for_year("Europe/London", 2026);
        let uk_tr = uk["transitions"].as_array().unwrap();
        assert_eq!(uk_tr.len(), 4);
        assert!(uk_tr
            .windows(2)
            .all(|w| w[0]["at_utc"].as_i64() < w[1]["at_utc"].as_i64()));
        assert_eq!(
            uk_tr[0]["at_utc"],
            json!(days_from_civil(2026, 3, 29) * 86_400 + 3600)
        );
        assert_eq!(
            uk_tr[1]["at_utc"],
            json!(days_from_civil(2026, 10, 25) * 86_400 + 3600)
        );

        let utc = playout_timezone_spec_for_year("UTC", 2026);
        assert_eq!(utc["transitions"].as_array().unwrap().len(), 0);

        assert_eq!(
            classify_watch_error("HTTP 422 incompatible").0,
            "unsupported"
        );
        assert_eq!(classify_watch_error("vaapi device lost 502").0, "device");
        assert_eq!(classify_watch_error("MSE codec unsupported").0, "browser");
        assert_eq!(classify_watch_error("HTTP 503 Off Air").0, "server");
    }
}
