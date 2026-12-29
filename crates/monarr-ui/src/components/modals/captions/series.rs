use super::*;

#[derive(Clone)]
enum Step {
    Closed,
    Options,
    Checking,
    Review(Value),
    Queuing,
    Queued(i64),
    Error(String),
}

#[derive(Clone, Copy)]
struct Form {
    item: StoredValue<String>,
    language: RwSignal<String>,
    model: RwSignal<String>,
    audio: RwSignal<String>,
    step: RwSignal<Step>,
    tick: RwSignal<u64>,
}

impl Form {
    // Keep the reviewed settings fixed through confirmation. The server also
    // binds the selection to the current files and rechecks it before enqueue.
    fn submit(self, confirm: bool) {
        let selection = match (self.step.get_untracked(), confirm) {
            (Step::Options | Step::Error(_), false) => String::new(),
            (Step::Review(plan), true) if i_field(&plan, &["eligible"]) > 0 => {
                let token = s_field(&plan, &["selection"]);
                if token.is_empty() {
                    return;
                }
                token.to_owned()
            }
            _ => return,
        };
        let track = self.audio.get_untracked().parse::<u32>().unwrap_or(0);
        if !(1..=64).contains(&track) {
            self.step.set(Step::Error(
                "Enter an audio track number from 1 to 64.".into(),
            ));
            return;
        }
        let mut body = json!({
            "action":"transcribe_show", "catalog_item_id":self.item.get_value(),
            "language":self.language.get_untracked().trim().to_ascii_lowercase(),
            "audio_track":track, "model":self.model.get_untracked(), "dry_run":!confirm
        });
        if confirm {
            body["selection"] = json!(selection);
            body["confirm"] = json!(true);
        }
        self.step.set(if confirm {
            Step::Queuing
        } else {
            Step::Checking
        });
        spawn_req_res(
            "POST",
            "/api/v1/subtitles/download".into(),
            Some(body),
            Box::new(move |result| {
                let next = match result {
                    Ok(v)
                        if !confirm
                            && b_field(&v, &["dry_run"])
                            && (i_field(&v, &["eligible"]) == 0
                                || !s_field(&v, &["selection"]).is_empty()) =>
                    {
                        Step::Review(v)
                    }
                    Ok(v)
                        if confirm
                            && v["dry_run"].as_bool() == Some(false)
                            && v["queued"].as_u64().is_some() =>
                    {
                        let _ = self.tick.try_update(|n| *n += 1);
                        Step::Queued(i_field(&v, &["queued"]))
                    }
                    Err(e) if !confirm => Step::Error(e.to_string()),
                    other => {
                        let _ = self.tick.try_update(|n| *n += 1);
                        let msg = other
                            .err()
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "Could not verify the response.".into());
                        Step::Error(format!(
                            "{msg} Review the current queue before trying again."
                        ))
                    }
                };
                let _ = self.step.try_set(next);
            }),
        );
    }

    fn review(self, plan: &Value, languages: RwSignal<Vec<Value>>) -> AnyView {
        let eligible = i_field(plan, &["eligible"]);
        let unchecked = i_field(plan, &["unchecked"]);
        let mut rows = vec![
            k::strong(if eligible == 0 {
                "No videos to queue".into()
            } else {
                format!(
                    "{eligible} of {} videos ready to queue",
                    i_field(plan, &["total"])
                )
            }),
            k::span(
                "",
                format!(
                    "{} · {} · Audio track {}",
                    language_name(languages, &self.language.get_untracked()),
                    model_name(&self.model.get_untracked()),
                    self.audio.get_untracked()
                ),
            ),
            k::span(
                "field-hint",
                format!(
                    "{} already subtitled · {} already queued · {} unavailable or unverified",
                    i_field(plan, &["existing"]),
                    i_field(plan, &["pending"]),
                    i_field(plan, &["unavailable"])
                ),
            ),
        ];
        if unchecked > 0 {
            rows.push(k::span("field-hint",format!("Whisper will check {unchecked} for built-in subtitles first and skip videos that already have them.")));
        }
        let mut buttons = vec![k::btn(
            "btn sm",
            "Change options",
            Box::new(move || self.step.set(Step::Options)),
        )];
        if eligible > 0 {
            rows.push(k::span("field-hint","Processing continues on the server when you close this window. Large shows can take hours.".into()));
            let label = if eligible == 1 {
                "Queue 1 video".into()
            } else {
                format!("Queue {eligible} videos")
            };
            buttons.push(dom::btn_boxed(
                "btn sm primary",
                label,
                false,
                Box::new(move || self.submit(true)),
            ));
        }
        rows.push(k::div("flex wrap", buttons));
        k::div("stack", rows)
    }

    fn options(self, languages: RwSignal<Vec<Value>>, models: &[String]) -> AnyView {
        let choices: Vec<_> = models.iter().map(|m| (m.clone(), model_name(m))).collect();
        k::div("stack", vec![
            k::div_text("field-hint", "Choose the spoken language and audio track for all videos. Whisper creates one SRT at a time on this server.".into()),
            k::div("series-caption-fields", vec![
                language_field(languages, self.language, true, "Spoken language"),
                k::div("stack", vec![
                    k::span("field-hint", "Whisper model".into()),
                    dom::select_ex("show-caption-model", "sub-video", "Whisper model for show",
                        Box::new(move || self.model.get()), Box::new(move |v| self.model.set(v)), Box::new(move || choices.clone())),
                ]),
                k::div("stack", vec![
                    k::span("field-hint", "Audio track".into()),
                    dom::input_aria("number", "sub-video", "1", "Audio track for show", self.audio, None),
                ]),
            ]),
            k::div("flex wrap", vec![
                k::btn("btn sm primary", "Preview videos", Box::new(move || self.submit(false))),
                k::span("field-hint", "Previewing won’t start any jobs.".into()),
            ]),
        ])
    }
}

fn progress(data: &Value, tick: RwSignal<u64>) -> AnyView {
    let (mut waiting, mut running, mut saved, mut skipped, mut failed) = (0, 0, 0, 0, 0);
    for file in arr_field(data, &["files"]) {
        let job = &file["caption_job"];
        if !b_field(job, &["series"]) {
            continue;
        }
        match s_field(job, &["status"]) {
            "queued" | "retry_wait" => waiting += 1,
            "running" => running += 1,
            "succeeded" if s_field(job, &["skipped"]).is_empty() => saved += 1,
            "succeeded" | "cancelled" => skipped += 1,
            _ => failed += 1,
        }
    }
    if waiting + running + saved + skipped + failed == 0 {
        return sk::empty();
    }
    k::div("flex wrap", vec![
        k::span("field-hint",format!("Latest show jobs · {waiting} waiting · {running} running · {saved} saved · {skipped} skipped · {failed} failed")),
        k::btn("btn xs","Refresh progress",Box::new(move ||tick.update(|n|*n+=1))),
        k::span("field-hint","Select a video below to check its job or cancel it.".into()),
    ])
}

pub fn whole_show(
    app: AppState,
    item: StoredValue<String>,
    data: RwSignal<Value>,
    languages: RwSignal<Vec<Value>>,
    tick: RwSignal<u64>,
) -> AnyView {
    k::show_if(
        Box::new(move || {
            app.is_module_running("media-subtitles")
                && data.with(|d| !arr_field(d, &["files"]).is_empty())
        }),
        Box::new(move || {
            let tools = data.with_untracked(|d| d["caption_tools"].clone());
            let models = str_list(&tools, "models");
            if !b_field(&tools, &["whisper"]) || models.is_empty() {
                return k::div_text(
                    "banner info",
                    tools["whisper_issue"]
                        .as_str()
                        .unwrap_or("Install a supported speech model on the server to generate subtitles for a whole show.")
                        .to_owned(),
                );
            }
            let step = RwSignal::new(Step::Closed);
            let form = Form {
                item,
                language: dom::sig_str("en"),
                model: dom::sig_str(&models[0]),
                audio: dom::sig_str("1"),
                step,
                tick,
            };
            k::div(
                "card sub-file stack",
                vec![
                    k::dyn_v(Box::new(move || {
                        let state = step.get();
                        let button = match state {
                            Step::Closed => k::btn(
                                "btn primary sm",
                                "Generate for entire show",
                                Box::new(move || step.set(Step::Options)),
                            ),
                            Step::Checking | Step::Queuing => sk::empty(),
                            Step::Queued(_) => {
                                k::btn("btn sm", "Done", Box::new(move || step.set(Step::Closed)))
                            }
                            _ => {
                                k::btn("btn sm", "Cancel", Box::new(move || step.set(Step::Closed)))
                            }
                        };
                        let content = match state {
                            Step::Closed => k::div_text(
                                "field-hint",
                                "Transcribe missing subtitles from local audio. Existing subtitles are kept.".into(),
                            ),
                            Step::Options => form.options(languages, &models),
                            Step::Checking => div_role("field-hint", "status", vec![
                                k::span("", "Checking videos and existing subtitles…".into())
                            ]),
                            Step::Queuing => div_role("field-hint", "status", vec![
                                k::span("", "Adding videos to the queue…".into())
                            ]),
                            Step::Review(plan) => form.review(&plan, languages),
                            Step::Queued(count) => div_role("banner ok", "status", vec![
                                k::span("", format!("Queued {count} for local transcription."))
                            ]),
                            Step::Error(msg) => k::div("stack", vec![
                                div_role("banner warn", "alert", vec![k::span("", msg)]),
                                form.options(languages, &models),
                            ]),
                        };
                        k::div(
                            "stack",
                            vec![k::card_head("All seasons".into(), button), content],
                        )
                    })),
                    k::dyn_v(Box::new(move || data.with(|d| progress(d, tick)))),
                ],
            )
        }),
    )
}
