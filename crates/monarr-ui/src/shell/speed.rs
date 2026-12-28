use super::*;
use crate::api::{api_put, parse_session_paused};
use crate::state::SetupTarget;
use crate::views::settings_setup::runtime_locked;

const ROUTING: &str = "/api/v1/transfers/routing";
const LIMITS: [&str; 4] = ["dl_limit", "up_limit", "alt_dl_limit", "alt_up_limit"];
const LABELS: [&str; 4] = [
    "Download",
    "Upload",
    "Alternate download",
    "Alternate upload",
];

fn clients(routing: &Value) -> Vec<String> {
    arr_field(routing, &["registered_backends"])
        .iter()
        .filter_map(Value::as_str)
        .filter(|kind| matches!(*kind, "qbittorrent" | "transmission" | "monarr_swarm"))
        .map(str::to_string)
        .collect()
}

fn read_limits(data: &Value) -> Option<[i64; 4]> {
    let mut limits = [0; 4];
    for (i, key) in LIMITS.iter().enumerate() {
        limits[i] = data.get(key)?.as_i64()?;
        if limits[i] < 0 {
            return None;
        }
    }
    Some(limits)
}

fn input_text(bytes: i64) -> String {
    // Avoid displaying a non-zero limit below 1 KiB/s as unlimited.
    ((bytes as u64).div_ceil(1024)).to_string()
}

fn prepare_limits(initial: [i64; 4], fields: [String; 4]) -> Result<Value, String> {
    let mut values = initial;
    for (i, raw) in fields.iter().enumerate() {
        if raw.trim().is_empty() {
            return Err(format!(
                "Enter a {} limit or use 0 for unlimited.",
                LABELS[i].to_lowercase()
            ));
        }
        // Preserve the exact byte rate of the other settings when editing one field.
        if raw.trim() != input_text(initial[i]) {
            values[i] = parse_kib_limit(raw, LABELS[i])? as i64;
        }
    }
    let expected = json!({
        "dl_limit": initial[0],"up_limit": initial[1],
        "alt_dl_limit": initial[2],"alt_up_limit": initial[3]
    });
    Ok(json!({
        "dl_limit": values[0],"up_limit": values[1],
        "alt_dl_limit": values[2],"alt_up_limit": values[3],
        "expected_current": expected
    }))
}

#[derive(Clone, Copy)]
struct Editor {
    app: AppState,
    target: RwSignal<String>,
    fields: [RwSignal<String>; 4],
    saved: RwSignal<Option<[i64; 4]>>,
    error: RwSignal<String>,
    busy: RwSignal<bool>,
    loading: RwSignal<bool>,
    attempt: FetchSeq,
}
impl Editor {
    fn new(app: AppState) -> Self {
        Self {
            app,
            target: RwSignal::new(String::new()),
            fields: std::array::from_fn(|_| RwSignal::new(String::new())),
            saved: RwSignal::new(None),
            error: RwSignal::new(String::new()),
            busy: RwSignal::new(false),
            loading: RwSignal::new(false),
            attempt: FetchSeq::new(),
        }
    }
    fn apply(self, values: [i64; 4]) {
        for (field, value) in self.fields.iter().zip(values) {
            field.set(input_text(value));
        }
        self.saved.set(Some(values));
        self.error.set(String::new());
    }
    fn request(self, save: bool) {
        if self.busy.get_untracked() || self.loading.get_untracked() {
            return;
        }
        let id = self.target.get_untracked();
        if id.is_empty() {
            return;
        }
        let request = if save {
            let Some(saved) = self.saved.get_untracked() else {
                return;
            };
            if untrack(|| self.locked()) {
                return;
            }
            match prepare_limits(saved, self.fields.map(|sig| sig.get_untracked())) {
                Ok(body) => Some(body),
                Err(msg) => {
                    self.error.set(msg);
                    return;
                }
            }
        } else {
            self.saved.set(None);
            None
        };
        let seq = self.attempt.next();
        self.error.set(String::new());
        self.loading.set(!save);
        self.busy.set(save);
        spawn_local(async move {
            let url = format!("/api/v1/qbit/instances/{}/speed-limits", url_encode(&id));
            let response = if let Some(body) = request {
                api_put(&url, body).await
            } else {
                api_get(&url).await
            };
            if !self.attempt.is_current(seq) || self.target.get_untracked() != id {
                return;
            }
            self.busy.set(false);
            self.loading.set(false);
            match response {
                Ok(data) => {
                    if let Some(limits) = read_limits(&data) {
                        self.apply(limits);
                        if save {
                            self.app.toast("ok", "Speed limits saved");
                            self.app.trigger_refresh();
                        }
                    } else {
                        self.error.set(
                            "Could not verify all four limits. Reload them before saving.".into(),
                        );
                    }
                }
                Err(e) => self.error.set(format!(
                    "Could not {} speed limits. {e}",
                    if save { "save" } else { "load" }
                )),
            }
        });
    }
    fn locked(self) -> bool {
        let id = self.target.get();
        self.app.status.with(runtime_locked)
            || !self.app.module_active("bt-external")
            || self.app.qbit_fleet_error.with(Option::is_some)
            || self.app.qbit_instances.with(|rows| {
                rows.iter()
                    .find(|row| s_field(row, &["instance_id"]) == id)
                    .is_none_or(|row| b_field(row, &["read_only"]) || !b_field(row, &["reachable"]))
            })
    }
    fn has_edits(self) -> bool {
        self.saved.get().is_some_and(|values| {
            self.fields
                .iter()
                .zip(values)
                .any(|(field, raw)| field.get() != input_text(raw))
        })
    }
}

fn setup(app: AppState) -> AnyView {
    dom::btn("btn sm", "Open download connections", move || {
        app.open_setup(SetupTarget::Connections)
    })
}

fn routing(app: AppState, busy: RwSignal<bool>) -> AnyView {
    let data = RwSignal::new(Value::Null);
    let failure = RwSignal::new(String::new());
    let load = move || {
        failure.set(String::new());
        spawn_local(async move {
            match api_get(ROUTING).await {
                Ok(value) => {
                    let _ = data.try_set(value);
                }
                Err(e) => {
                    let _ = failure.try_set(format!("Could not check torrent clients. {e}"));
                }
            }
        })
    };
    load();
    dom::dyn_v(move || {
        let r = data.get();
        let error = failure.get();
        if !error.is_empty() {
            return dom::el(
                "stack g-6",
                vec![
                    dom::div_t("field-hint fg-danger", error),
                    dom::btn("btn sm", "Retry client check", load),
                ],
            );
        }
        if r.is_null() {
            return dom::div_t("field-hint", "Checking torrent clients…".into());
        }
        let kinds = clients(&r);
        if kinds.is_empty() {
            return dom::empty();
        }
        let active = s_field(&r, &["default_backend"]);
        let mut rows = Vec::new();
        if kinds.len() > 1 || !kinds.iter().any(|kind| kind == active) {
            rows.push(dom::strong_t("Default for new torrents".into()));
            rows.push(dom::div_t("field-hint","Changing the default leaves existing transfers where they are. Tracker rules still apply.".into()));
            if !kinds.iter().any(|kind| kind == active) {
                rows.push(dom::div_t(
                    "field-hint",
                    "The current default is unavailable.".into(),
                ));
            }
            for kind in kinds {
                let label = backend_display_name(&kind).to_owned();
                let choices = arr_field(&r, &["clients"])
                    .iter()
                    .filter(|c| s_field(c, &["backend"]) == kind)
                    .collect::<Vec<_>>();
                let offline = !choices.is_empty()
                    && choices
                        .iter()
                        .all(|row| !b_field(row, &["reachable"]) || b_field(row, &["read_only"]));
                if kind == active {
                    rows.push(dom::span_t(
                        "field-hint",
                        format!(
                            "Default · {label}{}",
                            if offline {
                                " (offline or read-only)"
                            } else {
                                ""
                            }
                        ),
                    ));
                } else if offline {
                    rows.push(dom::span_t(
                        "field-hint",
                        format!("{label} is offline or read-only."),
                    ));
                } else {
                    rows.push(dom::btn_dyn_boxed(
                        Box::new(|| "btn sm"),
                        Box::new(move || busy.get() || app.status.with(runtime_locked)),
                        Box::new(move || format!("Set {label} as default")),
                        Box::new(move || {
                            let kind = kind.clone();
                            busy.set(true);
                            spawn_local(async move {
                                let response =
                                    api_post(ROUTING, json!({"default_backend":kind.clone()}))
                                        .await;
                                if busy.try_get_untracked().is_none() {
                                    return;
                                }
                                busy.set(false);
                                match response {
                                    Ok(updated) => {
                                        data.set(updated);
                                        app.trigger_refresh();
                                        app.toast(
                                            "ok",
                                            format!(
                                                "New torrents will use {}",
                                                backend_display_name(&kind)
                                            ),
                                        );
                                    }
                                    Err(e) => app.toast(
                                        "danger",
                                        format!("Could not change the default client. {e}"),
                                    ),
                                }
                            });
                        }),
                    ));
                }
            }
        }
        if r.get("tracker_routes")
            .and_then(Value::as_object)
            .is_some_and(|rules| !rules.is_empty())
        {
            let (text, tip) = format_tracker_pins_summary(&r);
            rows.push(dom::div_t_title(
                "field-hint sensitive-text",
                incognito_title(app, &tip),
                text,
            ));
        }
        if rows.is_empty() {
            dom::empty()
        } else {
            dom::el("speed-section", rows)
        }
    })
}

fn live_controls(ctx: Editor) -> AnyView {
    let app = ctx.app;
    dom::dyn_v(move || {
        let id = ctx.target.get();
        let Some(row) = app.qbit_instances.with(|rows| {
            rows.iter()
                .find(|row| s_field(row, &["instance_id"]) == id)
                .cloned()
        }) else {
            return dom::empty();
        };
        if ctx.locked() {
            let why = if !b_field(&row, &["reachable"]) {
                "This client is offline. Check its connection before changing limits."
            } else {
                "Settings are read-only. Check this client and the server's write permissions in Setup."
            };
            return dom::el(
                "stack g-6",
                vec![dom::div_t("field-hint", why.into()), setup(app)],
            );
        }
        let Some(state) = row.get("server_state") else {
            return dom::empty();
        };
        let mut actions = Vec::new();
        if let Some(alt) = state.get("use_alt_speed_limits").and_then(Value::as_bool) {
            let toggle_id = id.clone();
            actions.push(dom::btn_dyn_boxed(
                Box::new(|| "btn sm"),
                Box::new(move || ctx.busy.get() || ctx.has_edits()),
                Box::new(move || {
                    if alt {
                        "Use regular limits now"
                    } else {
                        "Use alternate limits now"
                    }
                    .into()
                }),
                Box::new(move || {
                    let url = limits_endpoint(&toggle_id);
                    ctx.busy.set(true);
                    spawn_local(async move {
                        let response = api_put(&url, json!({"alt_speed_enabled": !alt})).await;
                        if ctx.busy.try_get_untracked().is_none() {
                            return;
                        }
                        ctx.busy.set(false);
                        match response {
                            Ok(data)
                                if data.get("alt_speed_enabled").and_then(Value::as_bool)
                                    == Some(!alt) =>
                            {
                                app.toast(
                                    "ok",
                                    if alt {
                                        "Regular limits active"
                                    } else {
                                        "Alternate limits active"
                                    },
                                );
                                fetch_qbit_instances(app);
                            }
                            Ok(_) => app.toast(
                                "warn",
                                "Could not verify the active limits. Refresh this client.",
                            ),
                            Err(e) => app.toast("danger", format!("Could not switch limits. {e}")),
                        }
                    });
                }),
            ));
        }
        if row
            .get("capabilities")
            .is_some_and(|caps| b_field(caps, &["supports_pause_session"]))
        {
            if let Some(paused) = parse_session_paused(state) {
                actions.push(dom::btn_dyn_boxed(
                    Box::new(|| "btn sm"),
                    Box::new(move || ctx.busy.get()),
                    Box::new(move || {
                        if paused {
                            "Resume this client"
                        } else {
                            "Pause this client"
                        }
                        .into()
                    }),
                    Box::new(move || spawn_qbit_session_toggle(app, id.clone(), paused, ctx.busy)),
                ));
            }
        }
        if actions.is_empty() {
            return dom::empty();
        }
        dom::el(
            "stack g-6",
            vec![
                dom::div_t(
                    "field-hint",
                    "These actions take effect immediately for every transfer on this client."
                        .into(),
                ),
                dom::el("flex wrap g-6", actions),
            ],
        )
    })
}

fn limits_panel(ctx: Editor) -> AnyView {
    let [dl, up, alt_dl, alt_up] = ctx.fields;
    let alt_active = move || {
        ctx.app.qbit_instances.with(|rows| {
            rows.iter()
                .find(|row| s_field(row, &["instance_id"]) == ctx.target.get())
                .and_then(|row| row.get("server_state"))
                .is_some_and(|ss| b_field(ss, &["use_alt_speed_limits"]))
        })
    };
    let presets = [
        ("0", "Unlimited"),
        ("5120", "5 MiB/s"),
        ("25600", "25 MiB/s"),
        ("51200", "50 MiB/s"),
    ]
    .into_iter()
    .map(|(val, label)| speed_preset_chip(val, label, dl, up))
    .collect();
    let edit = dom::fieldset_dis(
        "speed-fields stack g-8",
        Box::new(move || ctx.busy.get() || ctx.locked()),
        vec![
            dom::strong_t("Regular limits".into()),
            dom::div_t(
                "field-hint",
                "A preset fills in both directions. Enter 0 for unlimited.".into(),
            ),
            dom::el_role(
                "chip-bar speed-presets",
                "group",
                "Regular download and upload presets".into(),
                false,
                presets,
            ),
            speed_cap_row("speed-dl-cap", "Download (KiB/s)", dl),
            speed_cap_row("speed-ul-cap", "Upload (KiB/s)", up),
            dom::details_box_open(
                "stack g-6",
                "speed-summary",
                untrack(alt_active),
                dom::strong_t("Alternate limits".into()),
                vec![
                    dom::div_t(
                        "field-hint",
                        "A second set of limits for schedules or temporary changes.".into(),
                    ),
                    speed_cap_row("alternate-dl", "Alternate download (KiB/s)", alt_dl),
                    speed_cap_row("alternate-ul", "Alternate upload (KiB/s)", alt_up),
                ],
            ),
            dom::el(
                "flex wrap g-6",
                vec![
                    dom::btn_dyn_boxed(
                        Box::new(|| "btn sm primary"),
                        Box::new(move || !ctx.has_edits()),
                        Box::new(|| "Save limits".into()),
                        Box::new(move || ctx.request(true)),
                    ),
                    dom::show_if(
                        move || ctx.has_edits(),
                        move || {
                            dom::btn("btn sm", "Discard edits", move || {
                                if let Some(values) = ctx.saved.get_untracked() {
                                    ctx.apply(values);
                                }
                            })
                        },
                    ),
                ],
            ),
        ],
    );
    dom::el(
        "speed-section",
        vec![
            dom::span_dyn(
                "field-hint",
                Box::new(move || {
                    if alt_active() {
                        "Alternate limits are active"
                    } else {
                        "Regular limits are active"
                    }
                    .into()
                }),
            ),
            dom::show_if(
                move || ctx.loading.get(),
                || dom::div_t("field-hint", "Loading speed limits…".into()),
            ),
            dom::hide_when(Box::new(move || ctx.saved.get().is_none()), edit),
            dom::dyn_v(move || {
                let msg = ctx.error.get();
                if msg.is_empty() {
                    return dom::empty();
                }
                dom::el(
                    "stack g-6",
                    vec![
                        dom::div_t("banner danger", msg),
                        dom::btn(
                            "btn sm",
                            if ctx.has_edits() {
                                "Discard edits and reload"
                            } else {
                                "Reload limits"
                            },
                            move || ctx.request(false),
                        ),
                    ],
                )
            }),
            live_controls(ctx),
        ],
    )
}

pub(super) fn popover(app: AppState) -> AnyView {
    let ctx = Editor::new(app);
    let targets = Memo::new(move |_| {
        app.qbit_instances.with(|list| {
            list.iter()
                .filter_map(|row| {
                    let id = s_field(row, &["instance_id"]);
                    let name = s_field(row, &["display_name"]);
                    if id.is_empty() {
                        return None;
                    }
                    Some((
                        id.to_string(),
                        if name.is_empty() || name == id {
                            id.into()
                        } else {
                            format!("{name} ({id})")
                        },
                    ))
                })
                .collect::<Vec<(String, String)>>()
        })
    });
    Effect::new(move |_| {
        let options = targets.get();
        if options
            .iter()
            .any(|(key, _)| key == &ctx.target.get_untracked())
        {
            return;
        }
        let preferred = app.qbit_active_instance.get_untracked();
        let next = options
            .iter()
            .find(|(key, _)| key == &preferred)
            .or_else(|| options.first())
            .map(|(key, _)| key.clone())
            .unwrap_or_default();
        ctx.target.set(next);
    });
    Effect::new(move |_| {
        let id = ctx.target.get();
        ctx.attempt.invalidate();
        ctx.saved.set(None);
        ctx.loading.set(false);
        ctx.busy.set(false);
        if !id.is_empty() {
            ctx.request(false);
        }
    });
    let title = "Torrent clients and speed";
    popover_shell(
        app.speed_popover_open,
        "popover-card speed-popover",
        title,
        vec![
            dom::el(
                "row",
                vec![
                    dom::strong_t(title.into()),
                    dom::btn("btn xs", "Close", move || app.speed_popover_open.set(false)),
                ],
            ),
            routing(app, ctx.busy),
            dom::dyn_v(move || {
                let options = targets.get();
                if options.is_empty() {
                    return dom::el("stack g-8",vec![
                    dom::div_t("field-hint",if app.qbit_fleet_error.with(Option::is_some) {
                        "Could not check qBittorrent connections. Open Setup to check your clients."
                    }else{"Connect qBittorrent in Setup to control download and upload speeds."}.into()),setup(app)]);
                }
                if options.len() == 1 {
                    return dom::strong_t(format!("qBittorrent · {}", options[0].1));
                }
                dom::fieldset_dis(
                    "speed-fields",
                    Box::new(move || ctx.busy.get() || ctx.has_edits()),
                    vec![dom::labelled_control(
                        "qBittorrent client",
                        dom::select_sig("", options, ctx.target),
                    )],
                )
            }),
            dom::dyn_v(move || {
                if ctx.target.get().is_empty() {
                    dom::empty()
                } else {
                    limits_panel(ctx)
                }
            }),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_torrent_clients_can_receive_new_torrents() {
        assert!(clients(&json!({"registered_backends":["usenet"]})).is_empty());
        assert_eq!(
            clients(
                &json!({"registered_backends":["qbittorrent","transmission","usenet","monarr_swarm"]})
            ),
            ["qbittorrent", "transmission", "monarr_swarm"]
        );
    }
    #[test]
    fn changing_one_limit_preserves_precise_other_limits_and_checks_original_values() {
        let previous = [3, 9999, 0, 45000001];
        let mut fields = previous.map(input_text);
        fields[1] = "128".into();
        let body = prepare_limits(previous, fields.clone()).unwrap();
        assert_eq!(read_limits(&body), Some([3, 131072, 0, 45000001]));
        assert_eq!(
            read_limits(body.get("expected_current").unwrap()),
            Some(previous)
        );
        fields[1].clear();
        assert!(prepare_limits(previous, fields).is_err());
        assert_eq!(read_limits(&json!({"dl_limit": 2})), None);
    }
}
