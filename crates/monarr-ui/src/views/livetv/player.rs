use super::kit;
use crate::api::{get_token, s_field, spawn_req_res, url_encode};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;

pub(crate) fn render_watch_modal(watch_target: RwSignal<Option<Value>>) -> AnyView {
    let mode = dom::sig_str("remux");
    let src_url = dom::sig_str("");
    let err_msg = dom::sig_str("");
    let play_state = dom::sig_str("connecting");
    let req_gen = crate::components::dom::sig_u64(0);
    let retry_tick = crate::components::dom::sig_u64(0);

    k::effect(Box::new(move || {
        let target = watch_target.get();
        let m = mode.get();
        let _retry = retry_tick.get();
        let my_gen = req_gen.get_untracked().wrapping_add(1);
        req_gen.set(my_gen);
        err_msg.set(String::new());
        src_url.set(String::new());

        let Some(t) = target else {
            play_state.set("idle".into());
            return;
        };
        play_state.set("connecting".into());

        let scope = s_field(&t, &["scope"]).to_string();
        let id = s_field(&t, &["id"]).to_string();
        let ep_id = s_field(&t, &["episode_id"]).to_string();
        if id.is_empty() {
            err_msg.set("Missing channel or title identifier.".into());
            play_state.set("error".into());
            return;
        }
        let base = if scope == "vod" {
            let mut u =
                crate::api::sbuf!("/api/v1/livetv/vod/", url_encode(&id), "/watch?mode=", m);
            if !ep_id.is_empty() {
                u.push_str(&crate::api::fmt_pre("&episode_id=", &url_encode(&ep_id)));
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
                                let _ = err_msg.try_set("Could not obtain a watch ticket.".into());
                                let _ = play_state.try_set("error".into());
                            } else {
                                let _ = err_msg.try_set(String::new());
                                let _ = src_url.try_set(crate::api::sbuf!(
                                    base,
                                    "&wt=",
                                    url_encode(wt)
                                ));
                            }
                        }
                        Err(e) => {
                            let (_, msg) = kit::classify_watch_error(&e.to_string());
                            let _ = err_msg.try_set(msg);
                            let _ = play_state.try_set("error".into());
                        }
                    }
                }),
            );
        } else {
            src_url.set(base);
        }
    }));

    let app = expect_context::<AppState>();
    k::show_if(
        Box::new(move || watch_target.get().is_some()),
        Box::new(move || {
            let title = watch_target
                .get()
                .map(|v| s_field(&v, &["title"]).to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Live player".into());
            let controls = crate::components::dom::el2(
                "lt-player-bar",
                crate::components::dom::el2(
                    "segmented",
                    kit::seg_tab(
                        Box::new(move || mode.get() == "remux"),
                        "Remux (Fast)",
                        Box::new(move || mode.set("remux".into())),
                    ),
                    kit::seg_tab(
                        Box::new(move || mode.get() == "transcode"),
                        "Transcode (H.264)",
                        Box::new(move || mode.set("transcode".into())),
                    ),
                ),
                k::dyn_v(Box::new(move || {
                    let st = play_state.get();
                    let (tone, lbl) = match st.as_str() {
                        "playing" => ("ok", "Playing"),
                        "error" => ("warn", "Playback issue"),
                        _ => ("info", "Connecting…"),
                    };
                    dom::status_badge(tone, lbl.to_string())
                })),
            );
            let err_banner = k::show_if(
                Box::new(move || !err_msg.get().is_empty()),
                Box::new(move || {
                    dom::el_role(
                        "banner warn lt-alert-row",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            dom::span_t("f-1", err_msg.get()),
                            crate::components::dom::el2(
                                "flex wrap g-6",
                                k::btn(
                                    "btn sm",
                                    "Retry",
                                    Box::new(move || retry_tick.update(|n| *n += 1)),
                                ),
                                k::btn(
                                    "btn sm primary",
                                    "Switch to Transcode",
                                    Box::new(move || {
                                        if mode.get_untracked() == "transcode" {
                                            retry_tick.update(|n| *n += 1);
                                        } else {
                                            mode.set("transcode".into());
                                        }
                                    }),
                                ),
                            ),
                        ],
                    )
                }),
            );
            let player = dom::show_if_boxed(
                Box::new(move || !src_url.get().is_empty()),
                Box::new(move || watch_video(src_url, err_msg, play_state)),
            );
            kit::dialog_modal(
                watch_target,
                "modal-card wide player-dialog",
                if app.incognito.get() {
                    "Live player".to_string()
                } else {
                    title
                },
                vec![controls, err_banner, player],
                vec![k::btn(
                    "btn sm ghost",
                    "Close",
                    Box::new(move || {
                        src_url.set(String::new());
                        watch_target.set(None);
                    }),
                )],
            )
        }),
    )
}

#[inline(never)]
fn watch_video(
    src_url: RwSignal<String>,
    err_msg: RwSignal<String>,
    play_state: RwSignal<String>,
) -> AnyView {
    view! {
        <video
            controls=true
            autoplay=true
            playsinline=true
            class="lt-video"
            prop:src=move || src_url.get()
            on:playing=move |_| {
                let _ = err_msg.try_set(String::new());
                let _ = play_state.try_set("playing".into());
            }
            on:error=move |_| {
                if src_url.try_get_untracked().is_some_and(|s| !s.is_empty()) {
                    let (_, msg) = kit::classify_watch_error(
                        "stream load failed or tuner unavailable",
                    );
                    let _ = err_msg.try_set(msg);
                    let _ = play_state.try_set("error".into());
                }
            }
        />
    }
    .into_any()
}
