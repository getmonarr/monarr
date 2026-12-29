use super::kit::{self, CreateIntent};
use super::LiveTvCtx;
use crate::api::{
    arr_field, b_field, f_field, fmt_trimmed2, i_field, s_field, spawn_req_res, url_encode,
};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::components::primitives::calc_virtual_window;
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;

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
    bound_saved: RwSignal<Vec<Value>>,
    drag_from: RwSignal<Option<usize>>,
    drag_over: RwSignal<Option<usize>>,
    add_stream_id: RwSignal<String>,
    ed_name: RwSignal<String>,
    ed_number: RwSignal<String>,
    ed_group: RwSignal<String>,
    ed_profile: RwSignal<String>,
    ed_enabled: RwSignal<bool>,
    ed_hd: RwSignal<bool>,
    show_new_ch: RwSignal<bool>,
    show_new_grp: RwSignal<bool>,
    new_ch_intent: CreateIntent,
    new_ch_name: RwSignal<String>,
    new_ch_num: RwSignal<String>,
    new_grp_intent: CreateIntent,
    new_grp_name: RwSignal<String>,
    new_grp_adult: RwSignal<bool>,
    show_rule_form: RwSignal<bool>,
    rules: RwSignal<Vec<Value>>,
    rule_name: RwSignal<String>,
    rule_src: RwSignal<String>,
    rule_grp_re: RwSignal<String>,
    rule_name_re: RwSignal<String>,
    rule_action: RwSignal<String>,
    rule_params: RwSignal<String>,
    rules_preview: RwSignal<Value>,
    rules_preview_busy: RwSignal<bool>,
    playout_state: RwSignal<Value>,
    playout_resolve: RwSignal<Value>,
    playout_guide: RwSignal<Value>,
    pl_source_id: RwSignal<String>,
    pl_tz: RwSignal<String>,
    pl_expected_rev: RwSignal<String>,
    pl_items_spec: RwSignal<String>,
    pl_error: RwSignal<String>,
    pl_busy: RwSignal<bool>,
    sel_gen: RwSignal<u64>,
    studio_err: RwSignal<String>,
}

impl StudioState {
    fn new() -> Self {
        Self {
            groups: dom::sig_vals(),
            stream_profiles: dom::sig_vals(),
            sources: dom::sig_vals(),
            catalog_mode: dom::sig_str("channels"),
            search: dom::sig_str(""),
            filter_group: dom::sig_str(""),
            filter_source: dom::sig_str(""),
            channels: dom::sig_vals(),
            channels_total: RwSignal::new(0),
            ch_offset: RwSignal::new(0),
            streams: dom::sig_vals(),
            streams_total: RwSignal::new(0),
            st_offset: RwSignal::new(0),
            scroll_top: RwSignal::new(0.0),
            selected_channel: RwSignal::new(None),
            bound_streams: dom::sig_vals(),
            bound_saved: dom::sig_vals(),
            drag_from: RwSignal::new(None),
            drag_over: RwSignal::new(None),
            add_stream_id: dom::sig_str(""),
            ed_name: dom::sig_str(""),
            ed_number: dom::sig_str(""),
            ed_group: dom::sig_str(""),
            ed_profile: dom::sig_str(""),
            ed_enabled: dom::sig_bool(true),
            ed_hd: dom::sig_bool(true),
            show_new_ch: dom::sig_bool(false),
            show_new_grp: dom::sig_bool(false),
            new_ch_intent: CreateIntent::new(),
            new_ch_name: dom::sig_str(""),
            new_ch_num: dom::sig_str(""),
            new_grp_intent: CreateIntent::new(),
            new_grp_name: dom::sig_str(""),
            new_grp_adult: dom::sig_bool(false),
            show_rule_form: dom::sig_bool(false),
            rules: dom::sig_vals(),
            rule_name: dom::sig_str(""),
            rule_src: dom::sig_str(""),
            rule_grp_re: dom::sig_str(""),
            rule_name_re: dom::sig_str(""),
            rule_action: dom::sig_str("create_channel"),
            rule_params: dom::sig_str("{}"),
            rules_preview: dom::sig_null(),
            rules_preview_busy: dom::sig_bool(false),
            playout_state: dom::sig_null(),
            playout_resolve: dom::sig_null(),
            playout_guide: dom::sig_null(),
            pl_source_id: dom::sig_str("virtual-studio"),
            pl_tz: dom::sig_str("UTC"),
            pl_expected_rev: dom::sig_str(""),
            pl_items_spec: dom::sig_str(""),
            pl_error: dom::sig_str(""),
            pl_busy: dom::sig_bool(false),
            sel_gen: crate::components::dom::sig_u64(0),
            studio_err: dom::sig_str(""),
        }
    }

    fn bound_ids(list: &[Value]) -> Vec<String> {
        list.iter()
            .map(|r| {
                r.get("binding")
                    .map(|b| s_field(b, &["stream_id"]))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| s_field(r, &["stream_id", "id"]))
                    .to_string()
            })
            .collect()
    }

    fn is_bound_dirty(&self) -> bool {
        let cur = Self::bound_ids(&self.bound_streams.get());
        let saved = Self::bound_ids(&self.bound_saved.get());
        cur != saved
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
        kit::fetch_json(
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
                let _ = p_rev.try_set(if rev > 0 {
                    rev.to_string()
                } else {
                    String::new()
                });
                let _ = p_state.try_set(v);
            }),
            Some(Box::new(move |st, _| {
                if sel_gen.try_get_untracked() == Some(my_gen) && st != 404 && st != 503 {
                    let _ = p_err.try_set(crate::api::fmt_wrap(
                        "Schedule load failed (HTTP ",
                        &st,
                        ")",
                    ));
                }
            })),
        );
        let ch2 = ch_id.clone();
        kit::fetch_json(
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
                    let _ = p_res.try_set(v);
                }
            }),
            None,
        );
        kit::fetch_json(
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
                    let _ = p_guide.try_set(v);
                }
            }),
            None,
        );
    }

    fn load_channel_streams(&self, ch_id: String) {
        let bound = self.bound_streams;
        let saved = self.bound_saved;
        let selected = self.selected_channel;
        let sel_gen = self.sel_gen;
        let studio_err = self.studio_err;
        let my_gen = sel_gen.get_untracked().wrapping_add(1);
        sel_gen.set(my_gen);
        let ch_chk = ch_id.clone();
        kit::fetch_json_gen(
            sel_gen,
            my_gen,
            crate::api::fmt_wrap("/api/v1/livetv/channels/", &url_encode(&ch_id), "/streams"),
            Box::new(move |v| {
                if selected
                    .try_get_untracked()
                    .flatten()
                    .as_ref()
                    .map(|c| s_field(c, &["id"]))
                    != Some(ch_chk.as_str())
                {
                    return;
                }
                let list = arr_field(&v, &["streams", "items"]).to_vec();
                let _ = saved.try_set(list.clone());
                let _ = bound.try_set(list);
            }),
            Box::new(move |st, msg| {
                let _ = bound.try_set(Vec::new());
                let _ = saved.try_set(Vec::new());
                let _ = studio_err.try_set(crate::api::sbuf!(
                    "Could not load channel streams (HTTP ",
                    st,
                    ": ",
                    msg,
                    ")"
                ));
            }),
        );
    }

    fn select_channel(&self, ch: Value) {
        let id = s_field(&ch, &["id"]).to_string();
        self.ed_name.set(s_field(&ch, &["name"]).to_string());
        let num = f_field(&ch, &["channel_number"]);
        self.ed_number.set(if num > 0.0 {
            fmt_trimmed2(num)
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

    fn save_bound_streams(&self, ctx: LiveTvCtx) {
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
        kit::run_api(
            ctx.app,
            "PUT",
            crate::api::fmt_wrap("/api/v1/livetv/channels/", &url_encode(&ch_id), "/streams"),
            json!({ "streams": items, "stream_ids": stream_ids }),
            "Failover priority saved",
            "Could not save stream priority",
            false,
            Some(Box::new(move |_| st.load_channel_streams(reload_id))),
            None,
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Load {
    Pending,
    Ready,
    Failed,
}

#[derive(Clone, Copy)]
struct CatalogInput {
    name: &'static str,
    generation: RwSignal<u64>,
    status: RwSignal<Load>,
}

impl CatalogInput {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            generation: dom::sig_u64(0),
            status: RwSignal::new(Load::Pending),
        }
    }

    fn fetch(
        self,
        url: String,
        keys: &'static [&'static str],
        apply: Box<dyn FnOnce(Value, Vec<Value>)>,
    ) {
        let next = self.generation.get_untracked().wrapping_add(1);
        self.generation.set(next);
        self.status.set(Load::Pending);
        kit::fetch_rows_gen(
            self.generation,
            next,
            url,
            keys,
            Box::new(move |v, rows| {
                apply(v, rows);
                let _ = self.status.try_set(Load::Ready);
            }),
            Box::new(move |_, _| {
                let _ = self.status.try_set(Load::Failed);
            }),
        );
    }
}

#[inline(never)]
pub(crate) fn view(ctx: LiveTvCtx) -> AnyView {
    let app = ctx.app;
    let st = StudioState::new();
    // Each of these lists can rule out a first-time setup, even if the others are empty.
    let catalog = [
        "channel groups",
        "TV providers",
        "auto-rules",
        "channels",
        "raw streams",
    ]
    .map(CatalogInput::new);
    let [groups, sources, rules, channels, streams] = catalog;
    let tools_open = dom::sig_bool(false);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        groups.fetch(
            crate::api::fmt_wrap(
                "/api/v1/livetv/groups?include_adult=",
                inc_adult,
                "&include_hidden=true",
            ),
            &["groups", "items"],
            Box::new(move |_, rows| {
                let _ = st.groups.try_set(rows);
            }),
        );
        kit::fetch_json(
            "/api/v1/livetv/stream-profiles".into(),
            Box::new(move |v| {
                let _ = st
                    .stream_profiles
                    .try_set(arr_field(&v, &["stream_profiles", "profiles", "items"]).to_vec());
            }),
            None,
        );
        sources.fetch(
            "/api/v1/livetv/sources".into(),
            &["sources", "items"],
            Box::new(move |_, rows| {
                let _ = st.sources.try_set(rows);
            }),
        );
        rules.fetch(
            "/api/v1/livetv/rules".into(),
            &["rules", "items"],
            Box::new(move |_, next| {
                if st.rules.try_get_untracked().as_ref() != Some(&next) {
                    let _ = st.rules.try_set(next);
                    let _ = st.rules_preview.try_set(Value::Null);
                }
            }),
        );
    }));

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
            url.push_str(&crate::api::fmt_pre("&q=", &url_encode(q.trim())));
        }
        if !gid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&group_id=", &url_encode(&gid)));
        }
        st.studio_err.set(String::new());
        channels.fetch(
            url,
            &["items", "channels"],
            Box::new(move |v, items| {
                let total = i_field(&v, &["total"]).max(items.len() as i64) as usize;
                let _ = st.channels.try_set(items.clone());
                let _ = st.channels_total.try_set(total);
                ctx.mark_loaded();

                if let Some(sel) = st.selected_channel.try_get_untracked().flatten() {
                    let sid = s_field(&sel, &["id"]);
                    if !sid.is_empty()
                        && q.trim().is_empty()
                        && gid.is_empty()
                        && off == 0
                        && total <= items.len()
                    {
                        if let Some(updated) = items.iter().find(|c| s_field(c, &["id"]) == sid) {
                            let _ = st.selected_channel.try_set(Some(updated.clone()));
                        } else {
                            let _ = st.selected_channel.try_set(None);
                            let _ = st.bound_streams.try_set(Vec::new());
                            let _ = st.bound_saved.try_set(Vec::new());
                        }
                    }
                }
                if let Some(focus_id) = app.livetv_focus_channel.try_get_untracked().flatten() {
                    let _ = app.livetv_focus_channel.try_set(None);
                    if let Some(found) = items.into_iter().find(|c| s_field(c, &["id"]) == focus_id)
                    {
                        st.select_channel(found);
                    }
                }
            }),
        );
    }));

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        if st.catalog_mode.get() == "rules" && streams.status.get_untracked() != Load::Failed {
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
            url.push_str(&crate::api::fmt_pre("&q=", &url_encode(q.trim())));
        }
        if !sid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&source_id=", &url_encode(&sid)));
        }
        streams.fetch(
            url,
            &["items", "streams"],
            Box::new(move |v, items| {
                let total = i_field(&v, &["total"]).max(items.len() as i64) as usize;
                let _ = st.streams.try_set(items);
                let _ = st.streams_total.try_set(total);
            }),
        );
    }));

    k::effect(Box::new(move || {
        if app.incognito.get() {
            let adult_ids = kit::adult_group_ids(&st.groups.get());
            if let Some(sel) = st.selected_channel.get_untracked() {
                if kit::is_channel_adult(&sel, &adult_ids) {
                    st.selected_channel.set(None);
                    st.bound_streams.set(Vec::new());
                    st.bound_saved.set(Vec::new());
                }
            }
        }
    }));

    let headline = k::dyn_v(Box::new(move || {
        let ch_n = st.channels_total.get();
        let st_n = st.streams_total.get();
        let rl_n = st.rules.with(|l| l.len());
        dom::h2_cls(
            "workspace-title headline",
            vec![
                dom::text_s(crate::api::sbuf!(
                    ch_n,
                    " curated channel",
                    if ch_n == 1 { "" } else { "s" },
                    "."
                )),
                dom::span_t(
                    "quiet",
                    crate::api::sbuf!(" ", st_n, " raw streams · ", rl_n, " auto-rules."),
                ),
            ],
        )
    }));

    let heading_bar = kit::view_head(
        headline,
        vec![
            dom::btn_dyn(
                move || {
                    if st.show_new_ch.get() {
                        "btn sm primary"
                    } else {
                        "btn sm"
                    }
                },
                move || false,
                move || "+ New Channel".to_string(),
                move || {
                    let next = !st.show_new_ch.get_untracked();
                    st.show_new_ch.set(next);
                    if next {
                        st.show_new_grp.set(false);
                    }
                },
            ),
            dom::btn_dyn(
                move || {
                    if st.show_new_grp.get() {
                        "btn sm primary"
                    } else {
                        "btn sm"
                    }
                },
                move || false,
                move || "+ New Group".to_string(),
                move || {
                    let next = !st.show_new_grp.get_untracked();
                    st.show_new_grp.set(next);
                    if next {
                        st.show_new_ch.set(false);
                    }
                },
            ),
        ],
    );

    let new_ch_composer = k::show_if(
        Box::new(move || st.show_new_ch.get()),
        Box::new(move || {
            kit::card(vec![
                kit::section_head(
                    "Create Channel",
                    "Add a curated channel and bind backup streams in the inspector".into(),
                    vec![k::btn(
                        "btn sm ghost",
                        "Cancel",
                        Box::new(move || st.show_new_ch.set(false)),
                    )],
                ),
                kit::two_col(
                    kit::field(
                        "Channel Name",
                        kit::text_inp("", "e.g. BBC One HD", st.new_ch_name),
                    ),
                    kit::field(
                        "Channel Number",
                        kit::num_inp("", "101", "0", "", "0.1", st.new_ch_num),
                    ),
                ),
                crate::components::dom::el2(
                    "lt-composer-foot",
                    crate::components::dom::span_s(
                        "field-hint",
                        "Uses the currently filtered group if one is selected.",
                    ),
                    dom::btn_busy(
                        "btn primary",
                        "Create Channel",
                        st.new_ch_intent.busy,
                        move || {
                            if st.new_ch_intent.busy.get_untracked() {
                                return;
                            }
                            let n = st.new_ch_name.get_untracked().trim().to_string();
                            if n.is_empty() {
                                app.toast("warn", "Enter a channel name.");
                                return;
                            }
                            let num = st.new_ch_num.get_untracked().parse::<f64>().ok();
                            let gid = st.filter_group.get_untracked();
                            st.new_ch_intent.busy.set(true);
                            kit::run_api(
                                app,
                                "POST",
                                "/api/v1/livetv/channels".into(),
                                st.new_ch_intent.identify(
                                    "ch-",
                                    json!({
                                        "name": n,
                                        "channel_number": num,
                                        "group_id": if gid.is_empty() { Value::Null } else { json!(gid) },
                                        "enabled": true,
                                        "is_hd": true,
                                    }),
                                ),
                                "Channel created",
                                "Could not create channel",
                                true,
                                Some(Box::new(move |_| {
                                    let _ = st.new_ch_intent.retry.try_set(None);
                                    let _ = st.new_ch_name.try_set(String::new());
                                    let _ = st.new_ch_num.try_set(String::new());
                                    let _ = st.show_new_ch.try_set(false);
                                })),
                                Some(Box::new(move || {
                                    let _ = st.new_ch_intent.busy.try_set(false);
                                })),
                            );
                        },
                    ),
                ),
            ])
        }),
    );

    let new_grp_composer = k::show_if(
        Box::new(move || st.show_new_grp.get()),
        Box::new(move || {
            kit::card(vec![
                kit::section_head(
                    "Create Group",
                    "Organize channels for the Guide and client lineups".into(),
                    vec![k::btn(
                        "btn sm ghost",
                        "Cancel",
                        Box::new(move || st.show_new_grp.set(false)),
                    )],
                ),
                crate::components::dom::el2(
                    "lt-composer-foot",
                    crate::components::dom::el2(
                        "flex wrap g-12 f-1",
                        kit::text_inp("f-1", "e.g. Sports, News, Movies", st.new_grp_name),
                        k::check("Mark as adult group", st.new_grp_adult),
                    ),
                    dom::btn_busy(
                        "btn primary",
                        "Create Group",
                        st.new_grp_intent.busy,
                        move || {
                            if st.new_grp_intent.busy.get_untracked() {
                                return;
                            }
                            let gn = st.new_grp_name.get_untracked().trim().to_string();
                            if gn.is_empty() {
                                app.toast("warn", "Enter a group name.");
                                return;
                            }
                            let adult = st.new_grp_adult.get_untracked();
                            st.new_grp_intent.busy.set(true);
                            kit::run_api(
                                app,
                                "POST",
                                "/api/v1/livetv/groups".into(),
                                st.new_grp_intent.identify(
                                    "grp-",
                                    json!({ "name": gn, "is_adult": adult, "hidden": false, "sort_order": 0 }),
                                ),
                                "Group created",
                                "Could not create group",
                                true,
                                Some(Box::new(move |_| {
                                    let _ = st.new_grp_intent.retry.try_set(None);
                                    let _ = st.new_grp_name.try_set(String::new());
                                    let _ = st.new_grp_adult.try_set(false);
                                    let _ = st.show_new_grp.try_set(false);
                                })),
                                Some(Box::new(move || {
                                    let _ = st.new_grp_intent.busy.try_set(false);
                                })),
                            );
                        },
                    ),
                ),
            ])
        }),
    );

    let ready = Memo::new(move |_| {
        catalog
            .iter()
            .all(|input| input.status.get() == Load::Ready)
    });
    let error = Memo::new(move |_| {
        match catalog
            .iter()
            .find(|input| input.status.get() == Load::Failed)
        {
            Some(input) => format!(
                "Could not load {}. Try again to refresh your channels.",
                input.name
            ),
            None => st.studio_err.get(),
        }
    });
    let err_view = k::show_if(
        Box::new(move || !error.with(String::is_empty)),
        Box::new(move || {
            kit::error_banner(
                error.get(),
                Box::new(move || {
                    st.studio_err.set(String::new());
                    app.trigger_refresh();
                }),
            )
        }),
    );

    let toolbar = crate::components::dom::el1(
        "lt-toolbar",
        crate::components::dom::el3(
            "lt-toolbar-group",
            dom::segmented_cb(
                vec![
                    ("channels", "Curated"),
                    ("streams", "Raw Streams"),
                    ("rules", "Auto-Rules"),
                ],
                st.catalog_mode,
                move |m| {
                    st.catalog_mode.set(m.to_string());
                    st.scroll_top.set(0.0);
                },
            ),
            kit::input_ac(kit::Inp {
                ty: "search",
                cls: "input-sm lt-search",
                ph: "Search channels…",
                ac: "",
                min: "",
                max: "",
                step: "",
                sig: st.search,
                on_extra: Some(Box::new(move || {
                    st.ch_offset.set(0);
                    st.st_offset.set(0);
                    st.scroll_top.set(0.0);
                })),
            }),
            kit::select_aria(
                "input-sm",
                "Filter by channel group",
                st.filter_group,
                Some(Box::new(move || {
                    st.ch_offset.set(0);
                    st.scroll_top.set(0.0);
                })),
                kit::group_options(app, st.groups, "All groups"),
            ),
        ),
    );

    let editor = Memo::new(move |previous: Option<&bool>| {
        // Keep a visible editor in place while refreshing, including unsaved edits.
        if !ready.get() {
            return previous.copied().unwrap_or(false);
        }
        let fresh = st.studio_err.with(String::is_empty)
            && st.sources.with(Vec::is_empty)
            && st.channels_total.get() == 0
            && st.streams_total.get() == 0
            && st.rules.with(Vec::is_empty)
            && st.groups.with(Vec::is_empty)
            && st.search.with(String::is_empty)
            && st.filter_group.with(String::is_empty)
            && st.filter_source.with(String::is_empty)
            && !tools_open.get()
            && !st.show_new_ch.get()
            && !st.show_new_grp.get()
            && !st.show_rule_form.get();
        !fresh
    });
    let manual = dom::el(
        "stack lt-view-stack",
        vec![
            heading_bar,
            new_ch_composer,
            new_grp_composer,
            toolbar,
            k::dyn_v(Box::new(move || match st.catalog_mode.get().as_str() {
                "rules" => rules_view(app, st),
                mode => catalog_view(ctx, st, mode == "streams"),
            })),
        ],
    );
    dom::el(
        "stack lt-view-stack",
        vec![
            err_view,
            dom::show_if(
                move || !editor.get() && !ready.get() && error.with(String::is_empty),
                || kit::loading_box("Checking your channels…"),
            ),
            dom::show_if(
                move || !editor.get() && ready.get(),
                move || {
                    dom::empty_state_actions("Set up your channels",
                "Sync a provider to choose which channels appear in the guide. You can also create channels, groups and rules by hand.",
                vec![
                    dom::btn("btn primary", "Open Sources & Clients", move || app.navigate(
                        crate::state::Route::Ops(crate::state::OpsTab::LiveTv(crate::state::LiveTvSubTab::Endpoints)))),
                    dom::btn("btn", "Open channel editor", move || tools_open.set(true)),
                ])
                },
            ),
            dom::hide_when(Box::new(move || !editor.get()), manual),
        ],
    )
}

fn catalog_view(ctx: LiveTvCtx, st: StudioState, is_streams: bool) -> AnyView {
    let app = ctx.app;
    let mut head_right = Vec::new();
    if is_streams {
        head_right.push(kit::select_aria(
            "input-sm",
            "Filter streams by source",
            st.filter_source,
            Some(Box::new(move || st.st_offset.set(0))),
            kit::named_options(st.sources, "All sources", usize::MAX),
        ));
    }
    head_right.push(kit::btn_d(
        "btn xs",
        "Prev".to_string(),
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
    head_right.push(kit::btn_d(
        "btn xs",
        "Next".to_string(),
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

    let vp_h = RwSignal::new(kit::estimate_vlist_height(false));
    let left_card = kit::card(vec![
        k::dyn_v(Box::new(move || {
            let (off, tot) = if is_streams {
                (st.st_offset.get(), st.streams_total.get())
            } else {
                (st.ch_offset.get(), st.channels_total.get())
            };
            let range = if tot == 0 {
                String::new()
            } else {
                crate::api::sbuf!(off + 1, "–", (off + 250).min(tot), " of ", tot)
            };
            kit::section_head(
                if is_streams {
                    "Raw Streams"
                } else {
                    "Curated Channels"
                },
                range,
                vec![],
            )
        })),
        dom::el("lt-pager-bar", head_right),
        kit::vlist_viewport(
            "",
            "listbox",
            if is_streams {
                "Raw streams list"
            } else {
                "Channels list"
            },
            st.scroll_top,
            vp_h,
            k::dyn_v(Box::new(move || {
                let row_h = if app.density.get() == "compact" {
                    38.0
                } else {
                    46.0
                };
                let incog = app.incognito.get();
                let adult_ids = kit::adult_group_ids(&st.groups.get());
                let rows: Vec<Value> = if is_streams {
                    st.streams.get()
                } else {
                    st.channels
                        .get()
                        .into_iter()
                        .filter(|c| !(incog && kit::is_channel_adult(c, &adult_ids)))
                        .collect()
                };
                if rows.is_empty() {
                    return kit::empty_box(
                        if is_streams {
                            "No provider streams on this page"
                        } else {
                            "No channels to display"
                        },
                        "Sync a provider under Sources & Clients, add a channel, or clear the filters.",
                        (!st.search.get().is_empty() || !st.filter_group.get().is_empty() || !st.filter_source.get().is_empty()).then(|| {
                            dom::btn("btn sm", "Clear filters", move || {
                                st.search.set(String::new());
                                st.filter_group.set(String::new());
                                st.filter_source.set(String::new());
                                st.ch_offset.set(0);
                                st.st_offset.set(0);
                            })
                        }),
                    );
                }
                let win =
                    calc_virtual_window(rows.len(), st.scroll_top.get(), vp_h.get(), row_h, 6);
                let sel_id = st
                    .selected_channel
                    .get()
                    .map(|c| s_field(&c, &["id"]).to_string())
                    .unwrap_or_default();
                let mut kids = Vec::with_capacity(win.end - win.start + 2);
                kids.push(kit::spacer(win.top_pad_px));
                for item in rows[win.start..win.end].iter().cloned() {
                    if is_streams {
                        kids.push(render_raw_stream_row(app, st, item, win.row_h));
                    } else {
                        kids.push(render_channel_row(st, item, &sel_id, win.row_h));
                    }
                }
                kids.push(kit::spacer(win.bottom_pad_px));
                dom::el("", kids)
            })),
        ),
    ]);

    let right_card = kit::card(vec![
        kit::section_head("Channel Inspector", String::new(), vec![]),
        k::dyn_v(Box::new(move || render_inspector(ctx, st))),
    ]);

    crate::components::dom::el2("lt-studio-grid", left_card, right_card)
}

fn render_raw_stream_row(app: AppState, st: StudioState, item: Value, row_h: f64) -> AnyView {
    let sid = s_field(&item, &["id"]).to_string();
    let sname = s_field(&item, &["name"]).to_string();
    let grp = s_field(&item, &["group_title"]).to_string();
    let hint = s_field(&item, &["url_display_hint"]).to_string();
    let stale = b_field(&item, &["stale"]);
    let fails = i_field(&item, &["consecutive_failures"]);

    let mut left = vec![dom::span_t("sensitive-text trunc", sname)];
    if !grp.is_empty() {
        left.push(dom::span_t("badge sensitive-text desktop-only", grp));
    }
    if stale {
        left.push(crate::components::dom::badge_s("warn", "Stale"));
    }
    if fails > 0 {
        left.push(dom::status_badge(
            "danger",
            crate::api::fmt_suf(&fails, " err"),
        ));
    }

    kit::row_height(
        "vlist-row",
        row_h,
        vec![
            dom::el("flex g-6 mw-0 f-1", left),
            crate::components::dom::el2(
                "flex g-6",
                dom::span_t("sensitive-text field-hint mono trunc desktop-only", hint),
                k::btn(
                    "btn xs",
                    "+ Bind",
                    Box::new(move || {
                        if st.selected_channel.get_untracked().is_none() {
                            app.toast("info", "Select a channel in the inspector first.");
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
                        app.toast("ok", "Added to backup chain. Click Save Order to keep it.");
                    }),
                ),
            ),
        ],
    )
}

fn render_channel_row(st: StudioState, item: Value, sel_id: &str, row_h: f64) -> AnyView {
    let cid = s_field(&item, &["id"]).to_string();
    let cname = s_field(&item, &["name"]).to_string();
    let cnum = f_field(&item, &["channel_number"]);
    let logo = s_field(&item, &["logo_signed_path"]).to_string();
    let en = b_field(&item, &["enabled"]);
    let hd = b_field(&item, &["is_hd"]);
    let active = cid == sel_id;

    let mut right = Vec::new();
    if hd {
        right.push(crate::components::dom::span_s("badge", "HD"));
    }
    right.push(dom::status_badge(
        if en { "ok" } else { "info" },
        if en { "On" } else { "Off" }.into(),
    ));

    kit::vlist_option(
        active,
        row_h,
        Box::new(move || st.select_channel(item.clone())),
        vec![
            crate::components::dom::el3(
                "flex g-8 mw-0 f-1",
                kit::channel_avatar(&cname, &logo, "sm"),
                dom::span_t(
                    "mono field-hint",
                    if cnum > 0.0 {
                        fmt_trimmed2(cnum)
                    } else {
                        "—".into()
                    },
                ),
                dom::span_t("sensitive-text trunc", cname),
            ),
            dom::el("flex g-4", right),
        ],
    )
}

fn render_inspector(ctx: LiveTvCtx, st: StudioState) -> AnyView {
    let app = ctx.app;
    let Some(ch) = st.selected_channel.get() else {
        return kit::empty_box(
            "Select a channel",
            "Pick any channel on the left to edit its details or order backup streams.",
            None,
        );
    };
    let ch_id = s_field(&ch, &["id"]).to_string();
    let ch_id_save = ch_id.clone();
    let ch_id_del = ch_id.clone();
    let ch_id_watch = ch_id.clone();
    let ch_title = s_field(&ch, &["name"]).to_string();
    let ch_logo = s_field(&ch, &["logo_signed_path"]).to_string();
    let ch_title_del = ch_title.clone();
    let ch_title_watch = ch_title.clone();
    let ch_title_pl = ch_title.clone();

    dom::el(
        "stack g-14",
        vec![
            crate::components::dom::el2(
                "lt-detail-head",
                crate::components::dom::el2(
                    "lt-ch-cell mw-0 f-1",
                    kit::channel_avatar(&ch_title, &ch_logo, "lg"),
                    kit::strong_sens(ch_title),
                ),
                crate::components::dom::el2(
                    "flex wrap g-6",
                    k::btn(
                        "btn sm",
                        "Watch",
                        Box::new(move || {
                            ctx.watch_target.set(Some(json!({
                                "scope": "channel",
                                "id": ch_id_watch,
                                "title": ch_title_watch,
                            })));
                        }),
                    ),
                    k::btn(
                        "btn sm danger",
                        "Delete",
                        Box::new(move || {
                            kit::ask_danger(
                                app,
                                "Delete channel?",
                                ch_title_del.clone(),
                                "Removes this channel and its backup stream links.".to_string(),
                                "Delete channel",
                                crate::api::fmt_pre(
                                    "/api/v1/livetv/channels/",
                                    &url_encode(&ch_id_del),
                                ),
                                "DELETE",
                                json!({}),
                                "Channel deleted",
                            );
                        }),
                    ),
                ),
            ),
            kit::two_col(
                kit::field("Channel Name", kit::text_inp("", "", st.ed_name)),
                kit::field("Number", kit::num_inp("", "", "0", "", "0.1", st.ed_number)),
            ),
            kit::two_col(
                kit::field(
                    "Group",
                    kit::select_aria(
                        "",
                        "Channel group",
                        st.ed_group,
                        None,
                        kit::group_options(app, st.groups, "Ungrouped"),
                    ),
                ),
                kit::field(
                    "Stream Profile",
                    kit::select_aria(
                        "",
                        "Channel stream profile",
                        st.ed_profile,
                        None,
                        kit::named_options(st.stream_profiles, "Default", usize::MAX),
                    ),
                ),
            ),
            crate::components::dom::el2(
                "lt-composer-foot",
                crate::components::dom::el2(
                    "flex wrap g-12",
                    k::check("Enabled", st.ed_enabled),
                    k::check("HD", st.ed_hd),
                ),
                k::btn(
                    "btn sm primary",
                    "Save Channel",
                    Box::new(move || {
                        let id = ch_id_save.clone();
                        let grp = st.ed_group.get_untracked();
                        let prof = st.ed_profile.get_untracked();
                        kit::run_api(
                            app,
                            "PUT",
                            crate::api::fmt_pre("/api/v1/livetv/channels/", &url_encode(&id)),
                            json!({
                                "id": id,
                                "name": st.ed_name.get_untracked(),
                                "channel_number": st.ed_number.get_untracked().parse::<f64>().ok(),
                                "group_id": if grp.is_empty() { Value::Null } else { json!(grp) },
                                "stream_profile_id": if prof.is_empty() { Value::Null } else { json!(prof) },
                                "enabled": st.ed_enabled.get_untracked(),
                                "is_hd": st.ed_hd.get_untracked(),
                            }),
                            "Channel saved",
                            "Save failed",
                            true,
                            None,
                            None,
                        );
                    }),
                ),
            ),
            crate::components::dom::el4(
                "lt-section-divider stack g-10",
                crate::components::dom::el2(
                    "lt-detail-head",
                    crate::components::dom::el2(
                        "mw-0",
                        crate::components::dom::strong_s("Failover stream order"),
                        crate::components::dom::div_s(
                            "field-hint",
                            "Drag rows, press Alt+↑/↓, or use buttons. #1 plays first.",
                        ),
                    ),
                    k::btn(
                        "btn sm primary",
                        "Save Order",
                        Box::new(move || st.save_bound_streams(ctx)),
                    ),
                ),
                k::show_if(
                    Box::new(move || st.is_bound_dirty()),
                    Box::new(move || {
                        crate::components::dom::el2(
                            "lt-dirty-bar",
                            crate::components::dom::span_s("", "Unsaved priority changes."),
                            k::btn(
                                "btn xs ghost",
                                "Reset",
                                Box::new(move || {
                                    st.bound_streams.set(st.bound_saved.get_untracked());
                                }),
                            ),
                        )
                    }),
                ),
                crate::components::dom::el2(
                    "flex wrap g-6",
                    crate::components::dom::el1(
                        "f-1 mw-0",
                        kit::select_aria(
                            "input-sm",
                            "Stream to add to backup chain",
                            st.add_stream_id,
                            None,
                            kit::named_options(st.streams, "Add a raw stream…", 120),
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
                            let dup = st.bound_streams.with_untracked(|list| {
                                list.iter().any(|row| {
                                    s_field(row.get("binding").unwrap_or(row), &["stream_id"])
                                        == sid
                                })
                            });
                            if dup {
                                app.toast("info", "That stream is already bound.");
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
                ),
                k::dyn_v(Box::new(move || {
                    let list = st.bound_streams.get();
                    let len = list.len();
                    if list.is_empty() {
                        return crate::components::dom::div_s(
                            "field-hint",
                            "No streams bound yet. Add one above or switch to Raw Streams.",
                        );
                    }
                    let rows: Vec<AnyView> = list
                        .into_iter()
                        .enumerate()
                        .map(|(idx, row)| {
                            let sr = row.get("stream").unwrap_or(&row);
                            let sname = s_field(sr, &["name", "stream_id", "id"]).to_string();
                            let hint = s_field(sr, &["url_display_hint"]).to_string();
                            let fails = i_field(sr, &["consecutive_failures"]);
                            let role_tag = if idx == 0 {
                                "#1 Primary".to_string()
                            } else {
                                crate::api::fmt_wrap("#", &(idx + 1), " Backup")
                            };
                            let aria_lbl = if app.incognito.get() {
                                crate::api::fmt_suf(
                                    &role_tag,
                                    ". Press Alt+Up or Alt+Down to reorder.",
                                )
                            } else {
                                crate::api::sbuf!(
                                    role_tag,
                                    " ",
                                    sname,
                                    ". Press Alt+Up or Alt+Down to reorder."
                                )
                            };
                            let mut name_col = vec![dom::span_t("sensitive-text trunc", sname)];
                            if !hint.is_empty() {
                                name_col
                                    .push(dom::div_t("field-hint mono trunc sensitive-text", hint));
                            }
                            let mut left = vec![
                                dom::span_t("badge mono", role_tag),
                                dom::el("mw-0 f-1", name_col),
                            ];
                            if fails > 0 {
                                left.push(dom::status_badge(
                                    "warn",
                                    crate::api::fmt_suf(&fails, " err"),
                                ));
                            }
                            kit::priority_row(
                                idx,
                                len,
                                aria_lbl,
                                st.bound_streams,
                                st.drag_from,
                                st.drag_over,
                                vec![
                                    dom::el("flex g-8 mw-0 f-1", left),
                                    crate::components::dom::el3(
                                        "flex g-4",
                                        dom::btn_aria(
                                            "btn xs touch-target",
                                            "↑".into(),
                                            "Move up".into(),
                                            "Move up".into(),
                                            idx == 0,
                                            move || {
                                                st.bound_streams.update(|l| {
                                                    kit::reorder_vec(l, idx, idx.saturating_sub(1));
                                                });
                                            },
                                        ),
                                        dom::btn_aria(
                                            "btn xs touch-target",
                                            "↓".into(),
                                            "Move down".into(),
                                            "Move down".into(),
                                            idx + 1 >= len,
                                            move || {
                                                st.bound_streams.update(|l| {
                                                    let to =
                                                        (idx + 1).min(l.len().saturating_sub(1));
                                                    kit::reorder_vec(l, idx, to);
                                                });
                                            },
                                        ),
                                        dom::btn_aria(
                                            "btn xs danger touch-target",
                                            "×".into(),
                                            "Remove stream".into(),
                                            "Remove stream".into(),
                                            false,
                                            move || {
                                                st.bound_streams.update(|l| {
                                                    if idx < l.len() {
                                                        l.remove(idx);
                                                    }
                                                });
                                            },
                                        ),
                                    ),
                                ],
                            )
                        })
                        .collect();
                    dom::el_role("priority-list", "list", String::new(), false, rows)
                })),
            ),
            dom::details_box(
                "work-disclosure lt-disclosure",
                "",
                dom::text("Virtual channel schedule"),
                vec![render_playout_panel(ctx, st, ch_id, ch_title_pl)],
            ),
        ],
    )
}

fn rules_view(app: AppState, st: StudioState) -> AnyView {
    let rule_intent = CreateIntent::new();
    let left_card = kit::card(vec![
        k::dyn_v(Box::new(move || {
            let cnt = st.rules.with(|r| r.len());
            kit::section_head(
                "Auto-Curation Rules",
                if cnt == 0 {
                    String::new()
                } else {
                    cnt.to_string()
                },
                vec![k::btn(
                    "btn xs",
                    "+ Add Rule",
                    Box::new(move || st.show_rule_form.update(|v| *v = !*v)),
                )],
            )
        })),
        k::show_if(
            Box::new(move || st.show_rule_form.get()),
            Box::new(move || {
                dom::el(
                    "lt-form-block stack g-10",
                    vec![
                        kit::two_col(
                            kit::field(
                                "Rule Name",
                                kit::text_inp("", "e.g. Sports HD", st.rule_name),
                            ),
                            k::select(
                                "Action",
                                st.rule_action,
                                &[
                                    ("create_channel", "Create channel"),
                                    ("assign_group", "Assign group"),
                                    ("hide", "Hide matching streams"),
                                    ("prune_stale", "Remove stale streams"),
                                ],
                            ),
                        ),
                        kit::two_col(
                            kit::field(
                                "Group Regex",
                                kit::text_inp("mono", "^US\\|SPORTS.*", st.rule_grp_re),
                            ),
                            kit::field(
                                "Name Regex",
                                kit::text_inp("mono", "(ESPN|NFL).*(HD|4K)", st.rule_name_re),
                            ),
                        ),
                        kit::field(
                            "Source (optional)",
                            kit::select_aria(
                                "",
                                "Source scope",
                                st.rule_src,
                                None,
                                kit::named_options(st.sources, "Any source", usize::MAX),
                            ),
                        ),
                        dom::details_box(
                            "work-disclosure lt-disclosure",
                            "",
                            dom::text("Advanced action options (JSON)"),
                            vec![kit::text_inp("mono", "{}", st.rule_params)],
                        ),
                        crate::components::dom::el2(
                            "lt-composer-foot",
                            k::btn(
                                "btn sm ghost",
                                "Cancel",
                                Box::new(move || st.show_rule_form.set(false)),
                            ),
                            dom::btn_busy(
                                "btn sm primary",
                                "Save Rule",
                                rule_intent.busy,
                                move || {
                                    if rule_intent.busy.get_untracked() {
                                        return;
                                    }
                                    let n = st.rule_name.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter a rule name.");
                                        return;
                                    }
                                    let src = st.rule_src.get_untracked();
                                    let gre = st.rule_grp_re.get_untracked();
                                    let nre = st.rule_name_re.get_untracked();
                                    let act = st.rule_action.get_untracked();
                                    let params_raw = st.rule_params.get_untracked();
                                    let payload = rule_intent.identify(
                                        "rule-",
                                        json!({
                                            "name": n,
                                            "priority": 100,
                                            "enabled": true,
                                            "match_source_id": if src.is_empty() { Value::Null } else { json!(src) },
                                            "match_group_regex": if gre.trim().is_empty() { Value::Null } else { json!(gre.trim()) },
                                            "match_name_regex": if nre.trim().is_empty() { Value::Null } else { json!(nre.trim()) },
                                            "action_kind": act,
                                            "action_params_json": if params_raw.trim().is_empty() { "{}" } else { params_raw.trim() },
                                        }),
                                    );
                                    rule_intent.busy.set(true);
                                    kit::run_api(
                                        app,
                                        "POST",
                                        "/api/v1/livetv/rules".into(),
                                        payload,
                                        "Rule saved",
                                        "Could not save rule",
                                        true,
                                        Some(Box::new(move |_| {
                                            let _ = rule_intent.retry.try_set(None);
                                            let _ = st.rule_name.try_set(String::new());
                                            let _ = st.rule_grp_re.try_set(String::new());
                                            let _ = st.rule_name_re.try_set(String::new());
                                            let _ = st.rules_preview.try_set(Value::Null);
                                            let _ = st.show_rule_form.try_set(false);
                                        })),
                                        Some(Box::new(move || {
                                            let _ = rule_intent.busy.try_set(false);
                                        })),
                                    );
                                },
                            ),
                        ),
                    ],
                )
            }),
        ),
        k::dyn_v(Box::new(move || {
            let list = st.rules.get();
            if list.is_empty() {
                return kit::empty_box(
                    "No curation rules yet",
                    "Use rules to automatically group, hide, or create channels from raw provider streams.",
                    Some(k::btn(
                        "btn sm",
                        "+ Add Rule",
                        Box::new(move || st.show_rule_form.set(true)),
                    )),
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|r| {
                    let rid = s_field(&r, &["id"]).to_string();
                    let rname = s_field(&r, &["name"]).to_string();
                    let rname_del = rname.clone();
                    let ract = s_field(&r, &["action_kind"]).to_string();
                    let gre = s_field(&r, &["match_group_regex"]).to_string();
                    let nre = s_field(&r, &["match_name_regex"]).to_string();
                    let en = b_field(&r, &["enabled"]);
                    crate::components::dom::el2(
                        "lt-list-row",
                        crate::components::dom::el2(
                            "lt-list-main",
                            crate::components::dom::el2(
                                "flex wrap g-6",
                                kit::strong_sens(rname),
                                dom::status_badge(if en { "ok" } else { "info" }, ract),
                            ),
                            dom::div_t(
                                "field-hint mono trunc sensitive-text",
                                crate::api::sbuf!(
                                    "group: ",
                                    if gre.is_empty() { "*" } else { &gre },
                                    " · name: ",
                                    if nre.is_empty() { "*" } else { &nre }
                                ),
                            ),
                        ),
                        crate::components::dom::el1(
                            "lt-list-actions",
                            k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete curation rule?",
                                        rname_del.clone(),
                                        "Removes this rule and clears any pending preview."
                                            .to_string(),
                                        "Delete rule",
                                        crate::api::fmt_pre(
                                            "/api/v1/livetv/rules/",
                                            &url_encode(&rid),
                                        ),
                                        "Rule deleted",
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

    let right_card = kit::card(vec![
        kit::section_head(
            "Preview & Apply",
            String::new(),
            vec![
                kit::btn_d(
                    "btn sm",
                    "Preview changes".to_string(),
                    Box::new(move || st.rules_preview_busy.get()),
                    Box::new(move || {
                        if st.rules_preview_busy.get_untracked() {
                            return;
                        }
                        st.rules_preview_busy.set(true);
                        kit::run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/rules/preview".into(),
                            json!({ "dry_run": true }),
                            "Preview ready",
                            "Preview failed",
                            false,
                            Some(Box::new(move |v| {
                                let _ = st.rules_preview.try_set(v);
                            })),
                            Some(Box::new(move || {
                                let _ = st.rules_preview_busy.try_set(false);
                            })),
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
                    kit::btn_d(
                        "btn sm danger",
                        "Apply Plan".to_string(),
                        Box::new(move || disabled),
                        Box::new(move || {
                            let h = hash.clone();
                            kit::ask_danger(
                                app,
                                "Apply curation changes?",
                                crate::api::sbuf!(
                                    "+",
                                    create_n,
                                    " created · ~",
                                    upd_n,
                                    " updated · -",
                                    prune_n,
                                    " pruned"
                                ),
                                crate::api::sbuf!(
                                    "Applies +",
                                    create_n,
                                    " channel(s), ~",
                                    upd_n,
                                    " update(s), -",
                                    dis_n,
                                    " disabled, -",
                                    prune_n,
                                    " stale removed, +",
                                    grp_n,
                                    " group(s), +",
                                    bind_n,
                                    " stream link(s)."
                                ),
                                "Apply changes",
                                "/api/v1/livetv/rules/apply".into(),
                                "POST",
                                json!({ "plan_hash": h, "dry_run": false }),
                                "Curation changes applied",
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
                return kit::empty_box(
                    "Preview before applying",
                    "Apply stays locked until you run a dry-run preview of what will change.",
                    None,
                );
            }
            let sum = prev.get("summary").unwrap_or(&prev);
            let chips = vec![
                dom::status_badge(
                    "ok",
                    crate::api::fmt_wrap("+", &i_field(sum, &["channels_to_create"]), " channels"),
                ),
                dom::status_badge(
                    "accent",
                    crate::api::fmt_wrap("~", &i_field(sum, &["channels_to_update"]), " updated"),
                ),
                dom::status_badge(
                    "info",
                    crate::api::fmt_wrap("+", &i_field(sum, &["groups_to_create"]), " groups"),
                ),
                dom::status_badge(
                    "info",
                    crate::api::fmt_wrap("+", &i_field(sum, &["bindings_to_add"]), " links"),
                ),
                dom::status_badge(
                    "warn",
                    crate::api::fmt_wrap("-", &i_field(sum, &["channels_to_disable"]), " disabled"),
                ),
                dom::status_badge(
                    "warn",
                    crate::api::fmt_wrap("-", &i_field(sum, &["stale_to_prune"]), " stale"),
                ),
            ];
            let hash = s_field(&prev, &["plan_hash"]).to_string();
            crate::components::dom::el3(
                "stack g-12",
                dom::el("flex wrap g-6", chips),
                if !hash.is_empty() {
                    dom::div_t(
                        "field-hint mono trunc",
                        crate::api::fmt_pre("Verification token: ", &hash),
                    )
                } else {
                    dom::empty()
                },
                dom::details_box(
                    "work-disclosure lt-disclosure",
                    "",
                    dom::text("Inspect raw preview details"),
                    vec![crate::components::dom::el1(
                        "sensitive-text",
                        dom::structured(prev, "", true),
                    )],
                ),
            )
        })),
    ]);

    crate::components::dom::el2("lt-dvr-grid", left_card, right_card)
}

fn render_playout_panel(
    ctx: LiveTvCtx,
    st: StudioState,
    ch_id: String,
    ch_title: String,
) -> AnyView {
    let app = ctx.app;
    let ch_pub = ch_id.clone();
    let ch_res = ch_id.clone();
    crate::components::dom::el4(
        "stack g-10",
        kit::two_col(
            kit::field(
                "Source ID",
                kit::text_inp("mono", "virtual-studio", st.pl_source_id),
            ),
            kit::field(
                "Timezone",
                kit::text_inp("mono", "UTC / America/New_York", st.pl_tz),
            ),
        ),
        kit::two_col(
            kit::field(
                "Expected revision",
                kit::text_inp("mono", "blank = auto", st.pl_expected_rev),
            ),
            kit::field(
                "Slots (id:secs[, :filler])",
                kit::text_inp("mono", "mf-1:30, mf-2:30:filler", st.pl_items_spec),
            ),
        ),
        crate::components::dom::el3(
            "flex wrap g-6",
            dom::btn_busy(
                "btn sm primary",
                "Publish Schedule",
                st.pl_busy,
                move || {
                    let items = match kit::parse_playout_items(&st.pl_items_spec.get_untracked()) {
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
                    let fillers: Vec<Value> = items
                        .iter()
                        .filter(|v| b_field(v, &["is_filler"]))
                        .map(|v| Value::from(s_field(v, &["media_file_id"])))
                        .collect();
                    let cid = ch_pub.clone();
                    let cid_reload = cid.clone();
                    let now_s = kit::now_epoch_secs();
                    let body = json!({
                        "channel_id": cid,
                        "source_id": st.pl_source_id.get_untracked().trim(),
                        "expected_revision": exp,
                        "anchor_utc": now_s,
                        "published_at_utc": now_s,
                        "timezone": kit::playout_timezone_spec(&st.pl_tz.get_untracked()),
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
                                    app.toast("ok", "Schedule published");
                                    st.load_playout(cid_reload);
                                    app.trigger_refresh();
                                }
                                Err(e) => {
                                    let msg = if e.status == 409 {
                                        crate::api::fmt_pre(
                                            "Schedule changed elsewhere (409): ",
                                            &e,
                                        )
                                    } else {
                                        crate::api::fmt_pre("Publish failed: ", &e)
                                    };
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
                "Refresh Preview",
                Box::new(move || st.load_playout(ch_res.clone())),
            ),
            k::btn(
                "btn sm",
                "Tune Channel",
                Box::new(move || {
                    ctx.watch_target.set(Some(json!({
                        "scope": "channel",
                        "id": ch_id.clone(),
                        "title": ch_title.clone(),
                    })));
                }),
            ),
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
            let rev = pst
                .get("playout")
                .and_then(|p| p.get("active"))
                .map(|a| i_field(a, &["revision"]))
                .unwrap_or(0);
            let status_line = if rev > 0 {
                let mut b = crate::api::fmt_pre("Rev #", &rev);
                let tz = s_field(&res, &["timezone_name"]);
                if !tz.is_empty() {
                    b.push_str(" · ");
                    b.push_str(tz);
                    if b_field(&res, &["is_dst"]) {
                        b.push_str(" (DST)");
                    }
                }
                let dt = s_field(&res, &["display_title"]);
                let mstat = s_field(&res, &["media_status"]);
                if !dt.is_empty() {
                    b.push_str(" · ");
                    b.push_str(dt);
                } else if !mstat.is_empty() {
                    b.push_str(" · ");
                    b.push_str(mstat);
                }
                b
            } else {
                "Not published yet".into()
            };
            let mut pane = vec![dom::span_t("badge mono sensitive-text", status_line)];
            if !err.is_empty() {
                pane.push(dom::div_t("banner danger sensitive-text", err));
            }
            for e in arr_field(&guide, &["entries"]).iter().take(6) {
                let mut row = crate::api::sbuf!(
                    s_field(e, &["title"]),
                    " · ",
                    s_field(e, &["local_start_rfc3339"]),
                    " → ",
                    s_field(e, &["local_stop_rfc3339"]),
                    " · r",
                    i_field(e, &["revision"])
                );
                if b_field(e, &["is_filler"]) {
                    row.push_str(" [Filler]");
                }
                pane.push(dom::div_t("field-hint mono trunc sensitive-text", row));
            }
            dom::el("stack g-6", pane)
        })),
    )
}
