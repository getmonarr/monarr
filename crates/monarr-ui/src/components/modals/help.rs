//! Offline instructions belong to the current page. Optional connected tools
//! only check availability after the user opens their section.
use super::*;
use crate::state::{
    LibraryTab, LiveTvSubTab, OpsTab, PipelineTab, RequestsTab, Route, SettingsTab,
};

fn guide(page: &Route) -> (&'static str, &'static str) {
    match page {
        Route::Overview => ("Where to start","Choose Set up Monarr to connect a folder or download client. Use Find & Add for a title. Admins can open Controls → More tools or search by tool name in Find outside Private mode."),
        Route::Library(section)=>match section {
            LibraryTab::All=>("Add your first titles","Use Find & Add for one title or Import folders to preview matches for existing files. Open Library tools for Library file tools or, with music enabled, Albums and tags."),
            LibraryTab::Tv=>("Manage a series","Open a series to see seasons and episodes. Monitoring tells Monarr which episodes to look for. A missing episode has no matching library file yet."),
            LibraryTab::Movies=>("Manage a movie","Open a movie to see its files, available releases and transfers. A movie can be in your library before you have a playable file."),
            LibraryTab::Duplicates=>("Decide which copy to keep","Choose Review duplicates to compare copies. You can restore a file moved to recovery. To reclaim space, delete it from recovery. That step is permanent."),
            LibraryTab::Storage=>("Understand disk use","Choose a folder or title to see what takes up space. Files linked from more than one place may share the same space. A protected file is still needed for seeding."),
            LibraryTab::Youtube=>("Follow videos and feeds","Pick the source type first. For a channel or playlist, paste its public link and review the videos before choosing what to follow. Use feeds for podcasts and RSS."),
            LibraryTab::Collections=>("Group titles and label posters","A collection groups related titles. An overlay adds information to a poster. Review your choices before enabling updates to Plex."),
            LibraryTab::Schedule=>("Find a release","Choose a date to see expected releases. Filters narrow the calendar. If a title is missing, clear the filters and check whether it has a release date."),
        },
        Route::Requests(section)=>match section {
            RequestsTab::Discover=>("Request something to watch","Open a title to check availability or request it. Follow its progress in Activity → Requests. Admins can save it for later in Watchlist and requests. Requesting it there is optional."),
            RequestsTab::Requests=>("Track a request","Approval may start a download. Admins can open Watchlist and requests from Discover, then choose Requests to edit pending requests or retry failed ones."),
            RequestsTab::Issues=>("Follow up on a problem","Enter the movie or episode and describe what happens and when. Choose Send report, then track its status under Reported issues."),
            RequestsTab::Users=>("Share access","Choose Requester or Manager and set Max accounts. Create the invite, then open Show link and code. Share it privately because anyone with the link can claim an account."),
        },
        Route::Pipeline(section)=>match section {
            PipelineTab::Transfers=>("Follow a download","Open a transfer to check progress, files and warnings. Check which files you’ll keep before removing it. For Usenet, open Usenet limits and schedules to preview feed rules and sorting."),
            PipelineTab::Wanted=>("Find missing files or subtitles","Missing lists monitored items without files. Upgrades lists existing files below your chosen quality. Use Subtitles to check language and provider settings."),
            PipelineTab::CrossSeed=>("Reuse an existing download","Cross-seeding finds another tracker where you can share files you already have. Preview matches and check the file paths before adding a match to your client."),
            PipelineTab::History=>("Trace an action","Use History to see what Monarr tried and why. The blocklist keeps unwanted releases out of future searches. Remove an entry only if you want to allow it again."),
            PipelineTab::Swarm=>("Manage Mycelium","Mycelium connects participating Monarr servers. Check the preview before confirming a request or invite. Copy the single-use invite after confirmation and share it privately."),
        },
        Route::Globe=>("Read the map","Pins show approximate peer locations. Hide details and Private mode both hide names and networks. Map pins stay visible, including your own location."),
        Route::Ops(section)=>match section {
            OpsTab::Guardian=>("Protect files you still need","Set the sharing time or ratio your tracker requires. Review protected transfers and the cleanup preview before allowing removal."),
            OpsTab::Automation=>("Review automatic work","Choose the task you want to manage. Check what a rule will affect before enabling it. Use IRC to listen for new releases announced by trackers."),
            OpsTab::Plex=>("Connect Plex","Link your Plex account and choose a server. Check that Plex and Monarr can both see your media folders before syncing the library."),
            OpsTab::LiveTv(section)=>match section{
                LiveTvSubTab::Dashboard=>("Check live TV","Connect a provider in Sources & Clients. Check active streams here or open Guide to see what’s on."),
                LiveTvSubTab::Studio=>("Set up channels","Open a channel and use Save Channel for names, numbers and groups. Changes to backup streams need a separate Save Order. Manage providers in Sources & Clients."),
                LiveTvSubTab::Guide=>("Watch or record","Play channel live shows what’s on now. Select a future show to schedule a recording or a live show to record the rest. For missing listings, sync guide data in Sources & Clients."),
                LiveTvSubTab::Dvr=>("Manage recordings","Quick Record starts now. New Rule schedules matching shows. Keep latest deletes older files from that rule as recordings finish. Use 0 to keep them all."),
                LiveTvSubTab::Vod=>("Find on-demand programs","For an empty catalog, turn on Sync Movies & Series in Sources & Clients. Open a title to watch it, save it to the server library or download it in your browser."),
                LiveTvSubTab::Endpoints=>("Connect a TV player","Open Client links → Issue Token. Choose how your player connects and save the private links or Xtream login when they appear. Later, link templates need your full token."),
            },
        },
        Route::Settings(section)=>match section {
            SettingsTab::Setup=>("Choose what you want to do","Set a folder for existing files or connect a client for new downloads. Modules are features you can turn on or off. Check which other features need a module before disabling it."),
            SettingsTab::Indexers=>("Add a search source","Choose a preset or enter the service address and key. To contact every enabled service and test its connection, choose Check search sources → Check enabled sources."),
            SettingsTab::Profiles=>("Set preferences by media type","Choose a media type before editing its quality or naming rules. A quality profile tells Monarr which releases to accept and when to stop upgrading."),
            SettingsTab::Vault=>("Store a password or API key","Search for the service even if you haven’t added it yet. Choose Add or Replace, then test the connection if available. Keep your own copy because saved values cannot be shown again."),
            SettingsTab::Notifications=>("Choose where alerts go","Add a channel or open Set up email. A new channel starts paused so you can send a test first. Enable it when you’re ready to receive automatic updates."),
            SettingsTab::Transition=>("Move from another app","Scan for apps, then choose Preview import. Switching live services is separate. Open Book and comic backups to preview and save records for review without moving files."),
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
        let find_label = if app.incognito.get() {
            "Go to a page"
        } else {
            "Find a page, task or title"
        };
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
                    sk::btn("btn sm", find_label, move || {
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
