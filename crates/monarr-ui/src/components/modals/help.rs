//! Offline instructions belong to the current page. Optional connected tools
//! only check availability after the user opens their section.
use super::*;
use crate::state::{
    LibraryTab, LiveTvSubTab, OpsTab, PipelineTab, RequestsTab, Route, SettingsTab,
};

fn guide(page: &Route) -> (&'static str, &'static str) {
    match page {
        Route::Overview => ("Where to start","Choose Set up Monarr to connect a media folder or download client. Use Find & Add to look up a title. Customize changes which sections appear here."),
        Route::Library(section)=>match section {
            LibraryTab::All=>("Add your first titles","Use Find & Add for one title. To bring in a folder of files, choose Import folder and review the matches. Monitoring lets Monarr look for future releases."),
            LibraryTab::Tv=>("Manage a series","Open a series to see seasons and episodes. Monitoring tells Monarr which episodes to look for. A missing episode has no matching library file yet."),
            LibraryTab::Movies=>("Manage a movie","Open a movie to see its files, available releases and transfers. A movie can be in your library before you have a playable file."),
            LibraryTab::Duplicates=>("Decide which copy to keep","Open a group to compare the files. Check quality, size and seeding protection before selecting any copy for removal."),
            LibraryTab::Storage=>("Understand disk use","Choose a folder or title to see what takes up space. Files linked from more than one place may share the same space. A protected file is still needed for seeding."),
            LibraryTab::Youtube=>("Follow videos and feeds","Pick the source type first. For a channel or playlist, paste its public link and review the videos before choosing what to follow. Use feeds for podcasts and RSS."),
            LibraryTab::Collections=>("Group titles and label posters","A collection groups related titles. An overlay adds information to a poster. Review your choices before enabling updates to Plex."),
            LibraryTab::Schedule=>("Find a release","Choose a date to see expected releases. Filters narrow the calendar. If a title is missing, clear the filters and check whether it has a release date."),
        },
        Route::Requests(section)=>match section {
            RequestsTab::Discover=>("Request something to watch","Search for a title and open its details. Check what is already available before requesting it. Follow your requests in Activity."),
            RequestsTab::Requests=>("Track a request","Open a request to check who asked for it and what happens next. Approval starts the request process. A title is ready to watch once it is available in the library."),
            RequestsTab::Issues=>("Follow up on a problem","Choose the affected title and describe what went wrong. Open an existing issue to read replies or update its status."),
            RequestsTab::Users=>("Share access","Create an invite to let someone request titles. Check the role and limits before sharing the link. Give administrator access only to people who should control the server."),
        },
        Route::Pipeline(section)=>match section {
            PipelineTab::Transfers=>("Follow a download","Open a transfer for its progress, files and any warnings. Pausing stops transfer traffic. Check the confirmation carefully before removing a transfer or its files."),
            PipelineTab::Wanted=>("Find missing files or subtitles","Missing lists monitored items without files. Upgrades lists existing files below your chosen quality. Use Subtitles to check language and provider settings."),
            PipelineTab::CrossSeed=>("Reuse an existing download","Cross-seeding finds another tracker where you can share files you already have. Preview matches and check the file paths before adding a match to your client."),
            PipelineTab::History=>("Trace an action","Use History to see what Monarr tried and why. The blocklist keeps unwanted releases out of future searches. Remove an entry only if you want to allow it again."),
            PipelineTab::Swarm=>("Manage Mycelium","Mycelium connects participating Monarr servers. Review the connection and sharing settings before adding a peer or sharing anything."),
        },
        Route::Globe=>("Read the map","The globe shows where connected peers are located. Start a transfer to see activity. Use Private mode to hide identifying details before sharing your screen."),
        Route::Ops(section)=>match section {
            OpsTab::Guardian=>("Protect files you still need","Set the sharing time or ratio your tracker requires. Review protected transfers and the cleanup preview before allowing removal."),
            OpsTab::Automation=>("Review automatic work","Choose the task you want to manage. Check what a rule will affect before enabling it. Use IRC to listen for new releases announced by trackers."),
            OpsTab::Plex=>("Connect Plex","Link your Plex account and choose a server. Check that Plex and Monarr can both see your media folders before syncing the library."),
            OpsTab::LiveTv(section)=>match section{
                LiveTvSubTab::Dashboard=>("Check live TV","Connect a tuner or playlist first. Check the service status here, then open the guide to see what is on."),
                LiveTvSubTab::Studio=>("Set up channels","Choose a source and preview its channels. Select the ones you want, then match them to guide listings."),
                LiveTvSubTab::Guide=>("Watch or record","Choose a program to see its time and available actions. If the schedule is empty, check your channel and guide sources in Studio."),
                LiveTvSubTab::Dvr=>("Manage recordings","Choose a program in the guide to schedule a recording. Return here to review scheduled and completed recordings."),
                LiveTvSubTab::Vod=>("Find on-demand programs","This section uses the on-demand catalog from your TV provider. Check the provider connection if no programs appear."),
                LiveTvSubTab::Endpoints=>("Connect a TV player","Choose the playlist and guide addresses for your player. Use an address the player can reach. Keep links that grant access private."),
            },
        },
        Route::Settings(section)=>match section {
            SettingsTab::Setup=>("Choose what you want to do","Set a folder for existing files or connect a client for new downloads. Modules are features you can turn on or off. Check which other features need a module before disabling it."),
            SettingsTab::Indexers=>("Add a search source","A search source tells Monarr where to look for releases. Choose a preset or enter the service address, supply the requested key and test the connection."),
            SettingsTab::Profiles=>("Set preferences by media type","Choose a media type before editing its quality or naming rules. A quality profile tells Monarr which releases to accept and when to stop upgrading."),
            SettingsTab::Vault=>("Store a password or API key","Search for the service even if you haven’t added it yet. Choose Add or Replace, then test the connection if available. Keep your own copy because saved values cannot be shown again."),
            SettingsTab::Notifications=>("Choose where alerts go","Add a channel or open Set up email. A new channel starts paused so you can send a test first. Enable it when you’re ready to receive automatic updates."),
            SettingsTab::Transition=>("Move from another app","Scan for existing apps, preview the import and check what Monarr found. Switching live services is a separate step. Starting fresh? Use Setup & modules instead."),
            SettingsTab::System=>("Check the server","Status shows current issues. Server settings controls storage and safety. Use MCP access to connect a compatible assistant, or Diagnostics to inspect events and slow requests."),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Services {
    local: bool,
    assistant: bool,
    tv: bool,
}

impl Services {
    fn read(status: &Value) -> Self {
        let helper = status.get("assistant").unwrap_or(status);
        let ready = helper
            .get("active_ready")
            .or_else(|| helper.get("ready"))
            .and_then(Value::as_bool)
            == Some(true);
        Self {
            local: b_field(status, &["native_diagnosis_configured"]),
            assistant: ready && status.get("assistant_ok").and_then(Value::as_bool) != Some(false),
            tv: b_field(status, &["tv_alerts_ok"]),
        }
    }
}

fn help_payload(page: &Route, note: &str, repair: bool) -> Value {
    let (heading, summary) = guide(page);
    let mut data =
        json!({"page":page.to_path(),"label":page.title(),"what":summary,"element_id":heading});
    if repair {
        data["note"] = json!(note.trim());
    } else {
        // The assistant reads error_text for diagnosis and note for a repair.
        data["error_text"] = json!(note.trim());
    }
    data
}

fn response(value: Value) -> AnyView {
    if value.is_null() {
        return sk::empty();
    }
    let failed = value.get("ok").and_then(Value::as_bool) == Some(false)
        || !s_field(&value, &["error"]).is_empty();
    let answer = if b_field(&value, &["auth_required"]) {
        "The assistant needs to sign in. Check its connection on the server, then try again."
    } else {
        s_field(&value, &["answer", "summary", "error", "message"])
    };
    let mut parts = vec![sk::div_t(
        if failed {
            "banner danger sensitive-text"
        } else {
            "help-answer sensitive-text"
        },
        if answer.is_empty() {
            "The assistant returned no explanation. Check the response details.".into()
        } else {
            answer.into()
        },
    )];
    if !failed && b_field(&value, &["changed"]) {
        parts.push(sk::div_t(
            "field-hint sensitive-text",
            crate::api::fmt_pre("Local branch to review · ", s_field(&value, &["branch"])),
        ));
        if b_field(&value, &["tv_alert_sent"]) {
            parts.push(sk::div_s("field-hint", "A TV alert was sent."));
        }
    }
    parts.push(sk::details_box(
        "debug-raw",
        "",
        sk::text("Response details"),
        vec![sk::el1(
            "sensitive-text",
            sk::pre_code(crate::json_lite::to_string_pretty(&value).unwrap_or_default()),
        )],
    ));
    sk::el_role(
        "stack g-6",
        if failed { "alert" } else { "status" },
        "Assistant response".into(),
        false,
        parts,
    )
}

fn connected(app: AppState, route: Route, services: Services) -> AnyView {
    let mut sections = vec![];
    if services.local || services.assistant {
        let question = sk::sig_str("");
        let pending = sk::sig_bool(false);
        let reply = sk::sig_null();
        let page = StoredValue::new(route.clone());
        let run = move |repair: bool| {
            if pending.get_untracked() || app.incognito.get_untracked() {
                return;
            }
            let note = question.get_untracked();
            if note.trim().is_empty() {
                return;
            }
            pending.set(true);
            reply.set(Value::Null);
            let endpoint = if repair {
                "/api/v1/assistant/repair"
            } else {
                "/api/v1/assistant/diagnose"
            };
            spawn_req_res(
                "POST",
                endpoint.to_string(),
                Some(help_payload(&page.get_value(), &note, repair)),
                Box::new(move |res| {
                    let _ = pending.try_set(false);
                    let _ = reply
                        .try_set(res.unwrap_or_else(|e| json!({"ok":false,"error":e.to_string()})));
                }),
            );
        };
        let disabled =
            move || pending.get() || question.with(|s| s.trim().is_empty()) || app.incognito.get();
        let mut form = vec![
            sk::div_s(
                "field-hint",
                if services.local {
                    "Local diagnosis receives this page, your question and up to 15 recent events. Leave passwords and keys out."
                } else {
                    "Your assistant receives this page, your question and up to 15 recent events. Leave passwords and keys out."
                },
            ),
            sk::labelled_control(
                "Your question",
                sk::textarea_sig("3", "sensitive-text", "What went wrong?", question),
            ),
            sk::el1(
                "flex",
                sk::btn_dis_fn(
                    "btn primary",
                    if services.local {
                        "Ask locally"
                    } else {
                        "Ask assistant"
                    },
                    Box::new(disabled),
                    "",
                    Box::new(move || run(false)),
                ),
            ),
        ];
        if services.assistant {
            form.push(sk::details_box("subbox stack","ptr fw-600",sk::text("Request a code change"),vec![
                sk::div_s("field-hint","This sends your question and recent events to the repair assistant. It can commit changes to a separate local branch and send a TV alert for review. Monarr won’t deploy changes."),
                sk::btn_dis_fn("btn","Request a local fix",Box::new(disabled),"",Box::new(move ||run(true)))
            ]));
        }
        sections.push(sk::fieldset_dis(
            "help-fields stack",
            Box::new(move || pending.get() || app.incognito.get()),
            form,
        ));
        sections.push(sk::dyn_v(move || {
            if pending.get() {
                sk::div_s("field-hint", "Waiting for the assistant…")
            } else {
                response(reply.get())
            }
        }));
    } else {
        sections.push(sk::div_s("field-hint","No assistant is available. Check the assistant service or local diagnosis settings on the server."));
    }
    if services.tv {
        let message = sk::sig_str("");
        let busy = sk::sig_bool(false);
        let title = route.title();
        sections.push(sk::details_box(
            "subbox stack",
            "ptr fw-600",
            sk::text("Send a TV alert"),
            vec![
                sk::div_s(
                    "field-hint",
                    "People watching a connected TV may see this message and the page name.",
                ),
                sk::labelled_control(
                    "Message for viewers",
                    sk::textarea_sig("2", "sensitive-text", "Write the TV message", message),
                ),
                sk::btn_dis_fn(
                    "btn",
                    "Send TV alert",
                    Box::new(move || {
                        busy.get() || app.incognito.get() || message.with(|s| s.trim().is_empty())
                    }),
                    "",
                    Box::new(move || {
                        if busy.get_untracked() || app.incognito.get_untracked() {
                            return;
                        }
                        let text = message.get_untracked();
                        if text.trim().is_empty() {
                            return;
                        }
                        busy.set(true);
                        spawn_req_res(
                            "POST",
                            "/api/v1/tv-alerts".to_string(),
                            Some(json!({"title":title,"message":text.trim()})),
                            Box::new(move |result| {
                                let _ = busy.try_set(false);
                                match result {
                                    Ok(v)
                                        if v.get("ok").and_then(Value::as_bool) != Some(false) =>
                                    {
                                        if message.try_get_untracked() == Some(text) {
                                            let _ = message.try_set(String::new());
                                        }
                                        app.toast("ok", "TV alert sent.");
                                        app.trigger_refresh();
                                    }
                                    _ => app.toast(
                                        "danger",
                                        "Couldn’t send the alert. Check the TV gateway.",
                                    ),
                                }
                            }),
                        );
                    }),
                ),
            ],
        ));
    } else {
        sections.push(sk::div_s(
            "field-hint",
            "TV alerts need a connected TV gateway.",
        ));
    }
    sk::el("stack", sections)
}

fn optional_tools(app: AppState, route: Route) -> AnyView {
    let tried = sk::sig_bool(false);
    let checking = sk::sig_bool(false);
    let current = sk::sig_null();
    let refresh = move || {
        if checking.get_untracked() {
            return;
        }
        tried.set(true);
        checking.set(true);
        spawn_req_res(
            "GET",
            "/api/v1/assistant/status".into(),
            None,
            Box::new(move |result| {
                let _ = current.try_set(result.unwrap_or_default());
                let _ = checking.try_set(false);
            }),
        );
    };
    let tools = sk::dyn_v(move || {
        if !tried.get() {
            return sk::empty();
        }
        if checking.get() {
            return sk::div_s("field-hint", "Checking connected services…");
        }
        let state = current.get();
        if state.is_null() {
            return sk::el2(
                "stack",
                sk::div_s("field-hint", "Couldn’t check connected services."),
                sk::btn("btn sm", "Try again", refresh),
            );
        }
        let services = Services::read(&state);
        let mut body = vec![
            sk::show_if(
                move || app.incognito.get(),
                || {
                    sk::div_s(
                        "banner info",
                        "Turn off Private mode to use connected services.",
                    )
                },
            ),
            connected(app, route.clone(), services),
        ];
        if !services.tv && !services.local && !services.assistant {
            body.push(sk::el1(
                "flex",
                sk::btn("btn sm", "Check connections again", refresh),
            ));
        }
        sk::el("stack mt-8", body)
    });
    view! {
        <details class="subbox help-tools" on:toggle=move |ev| {
            let open=event_target::<web_sys::HtmlElement>(&ev).has_attribute("open");
            if open && !tried.get_untracked(){refresh();}

        }>
            <summary>"Assistant and TV alerts"</summary>
            {tools}
        </details>
    }
    .into_any()
}

pub(super) fn dialog(app: AppState) -> AnyView {
    sk::dyn_v(move || {
        let Some(page) = app.help_ctx.get() else {
            return sk::empty();
        };
        let (heading, guide) = guide(&page);
        let close = move || app.help_ctx.set(None);
        modal_shell(
            "backdrop",
            "modal-card narrow",
            "Page help",
            Box::new(close),
            vec![
                sk::h3_t("", crate::api::fmt_pre("Help · ", page.title())),
                sk::btn("btn sm", "Close", close),
            ],
            vec![
                sk::el2(
                    "stack g-6",
                    sk::strong_s(heading),
                    sk::div_s("help-answer", guide),
                ),
                sk::el2(
                    "flex wrap",
                    sk::btn("btn sm", "Find a page or title", move || {
                        close();
                        app.cmd_open.set(true);
                    }),
                    sk::btn("btn sm", "Keyboard shortcuts", move || {
                        close();
                        app.shortcuts_open.set(true);
                    }),
                ),
                optional_tools(app, page),
            ],
            None,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnosis_uses_the_service_question_field_and_repair_uses_a_note() {
        let request = help_payload(&Route::Overview, "  Why is history empty?  ", false);
        assert_eq!(s_field(&request, &["error_text"]), "Why is history empty?");
        assert_eq!(s_field(&request, &["page"]), "/overview");
        assert_eq!(
            s_field(&help_payload(&Route::Overview, "explain", true), &["note"]),
            "explain"
        );
    }
    #[test]
    fn assistant_readiness_and_tv_connectivity_are_independent() {
        let state =
            json!({"assistant_ok":true,"assistant":{"active_ready":true},"tv_alerts_ok":false});
        assert_eq!(
            Services::read(&state),
            Services {
                assistant: true,
                local: false,
                tv: false
            }
        );
        let state = json!({"assistant_ok":true,"assistant":{"active_ready":false},"native_diagnosis_configured":true,"tv_alerts_ok":true});
        assert_eq!(
            Services::read(&state),
            Services {
                assistant: false,
                local: true,
                tv: true
            }
        );
    }
}
