//! Offline instructions belong to the current page. Optional connected tools
//! only check availability after the user opens their section.
use super::*;
use crate::state::{
    LibraryTab, LiveTvSubTab, OpsTab, PipelineTab, RequestsTab, Route, SettingsTab,
};

fn guide(page: &Route) -> (&'static str, &'static str) {
    match page {
        Route::Overview => ("Where to start","Open Manage → Setup & modules to connect a folder or download client. On phones, Manage is under More. Use Find & Add for a title or Controls → More tools for other tasks."),
        Route::Library(section)=>match section {
            LibraryTab::All=>("Add your first titles","Use Find & Add for one title. With TV or movies enabled, Import folders shows folder paths and title counts before you import. Open Library tools for file details and saved filters."),
            LibraryTab::Tv=>("Manage a series","Open a series to see seasons and episodes. Monitoring tells Monarr which episodes to look for. A missing episode has no matching library file yet."),
            LibraryTab::Movies=>("Manage a movie","Open a movie to see its files, available releases and transfers. A movie can be in your library before you have a playable file."),
            LibraryTab::Duplicates=>("Decide which copy to keep","Compare the files, then choose Review deletion. Confirming permanently deletes the selected copies. For a reversible move, choose Review duplicates on a title in All Media."),
            LibraryTab::Storage=>("Understand disk use","Choose a folder or title to see what takes up space. Files linked from more than one place may share the same space. Check why a file is protected before removing it."),
            LibraryTab::Youtube=>("Follow videos and feeds","Pick the source type first. For a channel or playlist, paste its public link and review the videos before choosing what to follow. Use feeds for podcasts and RSS."),
            LibraryTab::Collections=>("Group titles and label posters","A collection groups related titles. An overlay adds information to a poster. Review your choices before enabling updates to Plex."),
            LibraryTab::Schedule=>("Find a release","Choose a date to see expected releases. Filters narrow the calendar. If a title is missing, clear the filters and check whether it has a release date."),
        },
        Route::Requests(section)=>match section {
            RequestsTab::Discover=>("Request something to watch","Open a title to check availability or request it. Follow its progress in Activity → Requests. Admins can save it for later in Watchlist and requests. Requesting it there is optional."),
            RequestsTab::Requests=>("Track a request","Approval may start a download. Admins can open Watchlist and requests from Discover, then choose Requests to edit pending requests or retry failed ones."),
            RequestsTab::Issues=>("Follow up on a problem","Enter the movie or episode and describe what happens and when. Choose Send report, then track its status under Reported issues."),
            RequestsTab::Users=>("Share access","Requesters track their own requests. Managers can review everyone’s requests. Choose a role and Max accounts, then Create invite link. Use Copy Invite Link and share it privately."),
        },
        Route::Pipeline(section)=>match section {
            PipelineTab::Transfers=>("Follow a download","Open a transfer to check progress, files and warnings. Check which files you’ll keep before removing it. With Usenet enabled, open Client tools → Usenet limits and schedules."),
            PipelineTab::Wanted=>("Find missing files or subtitles","Missing lists monitored items without files. Upgrades lists existing files below your chosen quality. Use Subtitles to check language and provider settings."),
            PipelineTab::CrossSeed=>("Reuse an existing download","Cross-seeding finds another tracker where you can share files you already have. Preview matches and check the file paths before adding a match to your client."),
            PipelineTab::History=>("Trace an action","Use History to see what Monarr tried and why. The blocklist keeps unwanted releases out of future searches. Remove an entry only if you want to allow it again."),
            PipelineTab::Swarm=>("Manage Mycelium","Mycelium connects participating Monarr servers. Check the preview before confirming a request or invite. Copy the single-use invite after confirmation and share it privately."),
        },
        Route::Globe=>("Read the map","Pins show approximate peer locations. Hide details and Private mode both hide names and networks. Map pins stay visible, including your own location."),
        Route::Ops(section)=>match section {
            OpsTab::Guardian=>("Protect files you still need","Set the sharing time or ratio your tracker requires. Review protected transfers and the cleanup preview before allowing removal."),
            OpsTab::Automation=>("Review automatic work","Check what a rule will affect before enabling it. Open IRC Announcer to check whether Monarr can listen for new releases announced by trackers."),
            OpsTab::Plex=>("Connect Plex","Link your Plex account and choose a server. Check that Plex and Monarr can both see your media folders before syncing the library."),
            OpsTab::LiveTv(section)=>match section{
                LiveTvSubTab::Dashboard=>("Check live TV","Connect a provider in Sources & Clients. Check active streams here or open Guide to see what’s on."),
                LiveTvSubTab::Studio=>("Set up channels","Open a channel and use Save Channel for names, numbers and groups. Changes to backup streams need a separate Save Order. Manage providers in Sources & Clients."),
                LiveTvSubTab::Guide=>("Watch or record","Play channel live shows what’s on now. Select a future show to schedule a recording or a live show to record the rest. For missing listings, sync guide data in Sources & Clients."),
                LiveTvSubTab::Dvr=>("Manage recordings","Quick Record starts now. New Rule schedules matching shows. Keep latest deletes older files from that rule as recordings finish. Use 0 to keep them all."),
                LiveTvSubTab::Vod=>("Find on-demand programs","In Sources & Clients, choose Xtream Codes to see Sync Movies & Series. Your provider must offer on-demand titles. Open a title to watch or download it."),
                LiveTvSubTab::Endpoints=>("Connect a TV player","Open Client links → Issue Token. Choose how your player connects and save the private links or Xtream login when they appear. Later, link templates need your full token."),
            },
        },
        Route::Settings(section)=>match section {
            SettingsTab::Setup=>("Choose what you want to do","Set a folder for existing files or connect a client for new downloads. Modules are features you can turn on or off. Check which other features need a module before disabling it."),
            SettingsTab::Indexers=>("Add a search source","Choose Add Search Source, then select a preset or enter the service details. Once a source is saved, choose Check search sources → Check enabled sources to test every enabled connection."),
            SettingsTab::Profiles=>("Set preferences by media type","Choose a media type before editing its quality or naming rules. A quality profile tells Monarr which releases to accept and when to stop upgrading."),
            SettingsTab::Vault=>("Store a password or API key","Search for the service even if you haven’t added it yet. Choose Add or Replace, then test the connection if available. Keep your own copy because saved values cannot be shown again."),
            SettingsTab::Notifications=>("Choose where alerts go","Choose Add channel for chat or webhook alerts. New channels start paused so you can test them first. For email, open the email settings and save your mailbox before testing."),
            SettingsTab::Transition=>("Move from another app","Choose Review scan. Scan and save can replace Vault credentials. Check the results before choosing Preview import. For offline files, open Book and comic backups."),
            SettingsTab::System=>("Check the server","Status shows current issues. Server settings controls storage and safety. Use MCP access to connect a compatible assistant, or Diagnostics to inspect events and slow requests."),
        }
    }
}

// Only offer actions available in this installation. The public requests
// portal has its own navigation and does not mount this admin help dialog.
fn page_guide(app: AppState, page: &Route) -> (&'static str, &'static str) {
    if app.modules.with(Vec::is_empty) {
        return guide(page);
    }
    match page {
        Route::Library(LibraryTab::All) if !["media-tv", "media-movies", "media-music", "media-books", "media-illustrated", "media-feeds"].iter().any(|id| app.module_active(id)) =>
            ("Media management unavailable", "Open Setup & modules and choose which kinds of media to manage before adding titles."),
        Route::Library(LibraryTab::Tv) if !app.module_active("media-tv") =>
            ("Series management unavailable", "Open Setup & modules to check TV series support before monitoring episodes."),
        Route::Library(LibraryTab::Movies) if !app.module_active("media-movies") =>
            ("Movie management unavailable", "Open Setup & modules to check movie support before adding titles."),
        Route::Library(LibraryTab::Youtube) if !app.module_active("media-feeds") =>
            ("YouTube & Feeds unavailable", "Open module settings to check whether this server can follow channels, podcasts and feeds."),
        Route::Library(LibraryTab::Collections) if !app.module_active("collections") =>
            ("Collections unavailable", "Choose Open module settings to check whether Collections is installed and running."),
        Route::Requests(_) if !app.module_active("requests") => {
            if !app.is_module_compiled("requests") {
                ("Requests unavailable", "This server needs a version of Monarr that includes Requests to accept title requests and issue reports.")
            } else if matches!(page, Route::Requests(RequestsTab::Users)) {
                ("Share access", "You can manage sign-ins and invites here. To let people request titles or report issues, check Requests in Setup.")
            } else {
                ("Requests unavailable", "Open Requests setup to see what the server needs before people can request titles or report issues.")
            }
        }
        Route::Settings(SettingsTab::Indexers) if !app.module_active("indexers") => {
            if app.is_module_compiled("indexers") {
                ("Search sources unavailable", "Open indexer setup to check the search service before connecting sites.")
            } else {
                ("Search sources unavailable", "You need a version of Monarr that includes Indexers to connect search sources.")
            }
        }
        Route::Settings(SettingsTab::Notifications) if !app.module_active("notifications") => {
            if app.is_module_compiled("notifications") {
                ("Choose where alerts go", "Email works independently. For chat alerts or webhooks, choose Open notification module.")
            } else {
                ("Set up email", "This installation supports email only. Open the email settings and save your mailbox before testing it.")
            }
        }
        Route::Pipeline(PipelineTab::Transfers) if !app.has_transfer_client() =>
            ("Connect a download client", "Open setup to see which download clients this installation supports."),
        Route::Pipeline(PipelineTab::Wanted) if !app.is_module_compiled("media-subtitles") =>
            ("Find missing files", "Missing lists monitored items without files. Upgrades lists files below your chosen quality. Unreleased shows titles still to come."),
        Route::Pipeline(PipelineTab::CrossSeed) if !app.module_active("cross-seed") => {
            if app.is_module_compiled("cross-seed") {
                ("Cross-Seed is off", "Choose Open Cross-Seed setup to check what you need before sharing existing files on another tracker.")
            } else {
                ("Cross-Seed unavailable", "This installation does not include Cross-Seed.")
            }
        }
        Route::Pipeline(PipelineTab::Swarm) if app.incognito.get() =>
            ("Private mode is on", "Turn off Private mode to review Mycelium transfers and manage invites."),
        Route::Pipeline(PipelineTab::Swarm) if !app.module_active("swarm") => {
            if app.is_module_compiled("swarm") {
                ("Mycelium is off", "Choose Open Mycelium setup for the server configuration and restart steps.")
            } else {
                ("Mycelium unavailable", "This installation does not include Mycelium.")
            }
        }
        Route::Ops(OpsTab::Guardian) if !app.module_active("guardian") =>
            ("Seeding protection unavailable", "Do not assume it’s safe to remove a transfer. Guardian must be installed and running to review seeding rules and shared files."),
        Route::Ops(OpsTab::Plex) if !app.module_active("plex") =>
            ("Plex unavailable", "Check whether your installation includes Plex. Once it’s running, link your account and choose a server."),
        Route::Ops(OpsTab::LiveTv(_)) if !app.module_active("live-tv") => {
            if app.is_module_compiled("live-tv") {
                ("Live TV unavailable", "Check Live TV in Setup before adding a provider. The service needs to be running to watch or record channels.")
            } else {
                ("Live TV unavailable", "This installation does not include Live TV.")
            }
        }
        _ => guide(page),
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Services {
    builtin: bool,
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
        let builtin = b_field(status, &["builtin_diagnosis"]);
        Self {
            builtin,
            local: builtin || b_field(status, &["native_diagnosis_configured"]),
            assistant: !builtin
                && ready
                && status.get("assistant_ok").and_then(Value::as_bool) != Some(false),
            tv: b_field(status, &["tv_alerts_ok"]),
        }
    }
}

fn help_payload(page: &Route, (heading, summary): (&str, &str), note: &str, repair: bool) -> Value {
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
            let page = page.get_value();
            let intro = untrack(|| page_guide(app, &page));
            spawn_req_res(
                "POST",
                endpoint.to_string(),
                Some(help_payload(&page, intro, &note, repair)),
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
                if services.builtin {
                    "Monarr checks your question against built-in troubleshooting rules on this server. It cannot change settings or repair files. Leave passwords and keys out."
                } else if services.local {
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
                    if services.builtin {
                        "Check symptoms"
                    } else if services.local {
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
    } else if !services.builtin {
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
        let current = page.clone();
        let intro = sk::dyn_v(move || {
            let (heading, guide) = page_guide(app, &current);
            sk::el2(
                "stack g-6",
                sk::strong_s(heading),
                sk::div_s("help-answer", guide),
            )
        });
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
                intro,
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
        let intro = guide(&Route::Overview);
        let request = help_payload(&Route::Overview, intro, "  Why is history empty?  ", false);
        assert_eq!(s_field(&request, &["error_text"]), "Why is history empty?");
        assert_eq!(s_field(&request, &["page"]), "/overview");
        let repair = help_payload(&Route::Overview, intro, "explain", true);
        assert_eq!(s_field(&repair, &["note"]), "explain");
    }
    #[test]
    fn assistant_readiness_and_tv_connectivity_are_independent() {
        let local =
            Services::read(&json!({"builtin_diagnosis":true, "assistant":{"active_ready":true}}));
        assert!(local.builtin && local.local && !local.assistant);
        let state =
            json!({"assistant_ok":true,"assistant":{"active_ready":true},"tv_alerts_ok":false});
        assert_eq!(
            Services::read(&state),
            Services {
                builtin: false,
                assistant: true,
                local: false,
                tv: false
            }
        );
        let state = json!({"assistant_ok":true,"assistant":{"active_ready":false},"native_diagnosis_configured":true,"tv_alerts_ok":true});
        assert_eq!(
            Services::read(&state),
            Services {
                builtin: false,
                assistant: false,
                local: true,
                tv: true
            }
        );
    }
}
