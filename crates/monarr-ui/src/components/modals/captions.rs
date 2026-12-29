use super::*;

mod series;
pub(super) use series::whole_show;

pub(super) fn job_status(app: AppState, job: &Value, tick: RwSignal<u64>) -> AnyView {
    let status = s_field(job, &["status"]);
    if status.is_empty() {
        return sk::empty();
    }
    let stage = s_field(job, &["stage"]);
    let problem = s_field(job, &["error"]);
    let active = matches!(status, "queued" | "running" | "retry_wait");
    let text = match status {
        "succeeded" if !s_field(job, &["skipped"]).is_empty() => {
            "Skipped · already subtitled".into()
        }
        "succeeded" => "Subtitles saved".into(),
        "running" if !stage.is_empty() => stage.to_owned(),
        "queued" => "Waiting to start".into(),
        "cancelled" => "Cancelled".into(),
        _ if !problem.is_empty() => problem.to_owned(),
        _ => format!("Subtitle job · {}", status.replace('_', " ")),
    };
    let mut row = vec![k::span("", text)];
    if active {
        let id = s_field(job, &["id"]).to_owned();
        row.push(k::btn(
            "btn xs",
            "Check progress",
            Box::new(move || tick.update(|v| *v += 1)),
        ));
        row.push(k::btn(
            "btn xs",
            "Cancel job",
            Box::new(move || {
                spawn_mutation(
                    app,
                    "POST",
                    format!("/api/v1/postprocess/jobs/{}/cancel", url_encode(&id)),
                    Some(json!({})),
                    "Cancellation requested",
                    Some(tick),
                );
            }),
        ));
    }
    k::div(
        if problem.is_empty() {
            "flex wrap"
        } else {
            "banner warn"
        },
        row,
    )
}

pub(super) fn language_name(languages: RwSignal<Vec<Value>>, code: &str) -> String {
    languages.with(|catalog| {
        catalog
            .iter()
            .find(|row| s_field(row, &["code"]) == code)
            .map(|row| s_field(row, &["name"]))
            .filter(|name| !name.trim().is_empty() && !name.eq_ignore_ascii_case(code))
            .map(str::to_owned)
            .unwrap_or_else(|| dom::language_name(code))
    })
}

pub(super) fn language_picker(
    languages: RwSignal<Vec<Value>>,
    selected: RwSignal<String>,
    primary: bool,
) -> AnyView {
    language_field(
        languages,
        selected,
        primary,
        if primary {
            "Caption language"
        } else {
            "Upload language"
        },
    )
}

fn language_field(
    languages: RwSignal<Vec<Value>>,
    selected: RwSignal<String>,
    primary: bool,
    label: &'static str,
) -> AnyView {
    k::dyn_v(Box::new(move || {
        let mut options: Vec<_> = languages.with(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let code = s_field(row, &["code"]);
                    if code.is_empty() || (primary && code.len() != 2) {
                        return None;
                    }
                    Some((code.to_owned(), s_field(row, &["name"]).to_owned()))
                })
                .collect()
        });
        if options.is_empty() {
            return k::input("Language code", "text", "en", selected);
        }
        crate::api::sort_slice_by(&mut options, |a, b| a.1.cmp(&b.1));
        k::div(
            "stack",
            vec![
                k::div_text("field-hint", label.into()),
                dom::select_ex(
                    "",
                    "sub-video",
                    label,
                    Box::new(move || selected.get()),
                    Box::new(move |v| selected.set(v)),
                    Box::new(move || options.clone()),
                ),
            ],
        )
    }))
}

fn model_name(key: &str) -> String {
    let (family, quant) = key.split_once("-q").unwrap_or((key, ""));
    let name = match family {
        "tiny" => "Tiny",
        "base" => "Base",
        "small" => "Small",
        "medium" => "Medium",
        "large-v1" => "Large v1",
        "large-v2" => "Large v2",
        "large-v3" => "Large v3",
        "large-v3-turbo" => "Large v3 Turbo",
        _ => return key.to_owned(),
    };
    if quant.is_empty() {
        name.into()
    } else {
        format!("{name} · Q{quant}")
    }
}

pub(super) fn actions(
    app: AppState,
    item: StoredValue<String>,
    file: RwSignal<String>,
    data: RwSignal<Value>,
    languages: RwSignal<Vec<Value>>,
    tick: RwSignal<u64>,
) -> AnyView {
    let fid = file.get_untracked();
    let (tools, links, active) = data.with_untracked(|d| {
        let row = arr_field(d, &["files"])
            .iter()
            .find(|f| s_field(f, &["media_file_id"]) == fid);
        (
            d["caption_tools"].clone(),
            row.map(|r| str_list(r, "youtube_ids")).unwrap_or_default(),
            row.is_some_and(|r| {
                matches!(
                    s_field(&r["caption_job"], &["status"]),
                    "queued" | "running" | "retry_wait"
                )
            }),
        )
    });
    let ready_yt = b_field(&tools, &["youtube"]);
    let ready_local = b_field(&tools, &["whisper"]);
    let models = str_list(&tools, "models");
    let model = dom::sig_str(models.first().map(String::as_str).unwrap_or("base"));
    let lang = dom::sig_str("en");
    let audio = dom::sig_str("1");
    let video = dom::sig_str(links.first().map(String::as_str).unwrap_or(""));
    let automatic = dom::sig_bool(false);
    let available = dom::sig_null();
    let busy = dom::sig_bool(false);
    let issue = dom::sig_str("");
    let queue = move |action: &'static str| {
        if busy.get_untracked() {
            return;
        }
        let track = audio.get_untracked().parse::<u32>().unwrap_or(0);
        let body = json!({
            "action":action,"catalog_item_id":item.get_value(),"media_file_id":file.get_untracked(),
            "language":lang.get_untracked().trim().to_ascii_lowercase(),"video_id":video.get_untracked(),
            "automatic":automatic.get_untracked(),"model":model.get_untracked(),"audio_track":track
        });
        busy.set(true);
        issue.set(String::new());
        spawn_req_res(
            "POST",
            "/api/v1/subtitles/download".into(),
            Some(body),
            Box::new(move |result| {
                let _ = busy.try_set(false);
                match result {
                    Ok(info) if action == "caption_languages" => {
                        let _ = available.try_set(info);
                    }
                    Ok(_) => {
                        let _ = tick.try_update(|n| *n += 1);
                    }
                    Err(e) => {
                        let _ = issue.try_set(e.to_string());
                    }
                }
            }),
        );
    };
    let mut youtube = vec![k::div_text("card-title", "YouTube captions".into())];
    if !ready_yt {
        youtube.push(k::div_text(
            "field-hint",
            "Public YouTube captions are unavailable for this video. Try another caption source."
                .into(),
        ));
    } else if links.len() > 1 {
        youtube.push(k::div_text(
            "banner warn",
            "Multiple YouTube videos link to this file. Resolve the source before downloading."
                .into(),
        ));
    } else {
        if let Some(link) = links.first() {
            youtube.push(k::div_text(
                "field-hint sensitive-text",
                format!("Linked YouTube video · {link}"),
            ));
        } else {
            youtube.push(k::input(
                "Exact YouTube video ID",
                "text",
                "11 characters after v=",
                video,
            ));
            youtube.push(k::div_text(
                "field-hint",
                "Only use the exact original video so the captions line up.".into(),
            ));
        }
        youtube.push(k::btn_dis(
            "btn xs",
            "Check languages",
            Box::new(move || busy.get() || video.get().trim().len() != 11),
            "Check this video without downloading it",
            Box::new(move || queue("caption_languages")),
        ));
        youtube.push(k::dyn_v(Box::new(move || {
            let info = available.get();
            if info.is_null() || s_field(&info, &["video_id"]) != video.get().trim() {
                return sk::empty();
            }
            let mut rows = Vec::new();
            for (key, label) in [("creator", "Creator"), ("automatic", "Automatic")] {
                let codes = str_list(&info, key);
                rows.push(k::span(
                    "field-hint",
                    format!(
                        "{label} · {}",
                        if codes.is_empty() {
                            "None available".into()
                        } else {
                            codes
                                .iter()
                                .map(|c| language_name(languages, c))
                                .collect::<Vec<_>>()
                                .join(", ")
                        }
                    ),
                ));
            }
            k::div("stack", rows)
        })));
        youtube.push(k::check(
            "Use automatic captions instead of creator captions",
            automatic,
        ));
        youtube.push(k::btn_dis(
            "btn sm",
            "Get YouTube captions",
            Box::new(move || {
                let info = available.get();
                let checked =
                    !info.is_null() && s_field(&info, &["video_id"]) == video.get().trim();
                let codes = str_list(
                    &info,
                    if automatic.get() {
                        "automatic"
                    } else {
                        "creator"
                    },
                );
                active
                    || (checked && !codes.contains(&lang.get().trim().to_ascii_lowercase()))
                    || busy.get()
                    || video.get().trim().len() != 11
                    || !app.is_module_running("media-subtitles")
            }),
            "Fetch just this language for the selected video",
            Box::new(move || queue("youtube_captions")),
        ));
    }
    let mut local = vec![k::div_text("card-title", "Generate from audio".into())];
    if !ready_local {
        let issue = tools["whisper_issue"].as_str().unwrap_or(
            "Set MONARR_WHISPER_MODELS to a server folder containing multilingual APR v2 or GGML weights.",
        );
        local.push(k::div_text("field-hint", issue.to_owned()));
    } else {
        local.push(k::div_text("field-hint","Choose the spoken language above. Whisper transcribes one audio track locally. Larger models take more memory and time.".into()));
        local.push(k::div_text("field-hint", "Whisper model".into()));
        local.push(dom::select_sig(
            "sub-video",
            models
                .into_iter()
                .map(|key| {
                    let name = model_name(&key);
                    (key, name)
                })
                .collect(),
            model,
        ));
        local.push(k::input("Audio track number", "number", "1", audio));
        local.push(k::btn_dis(
            "btn sm",
            "Generate subtitles",
            Box::new(move || active || busy.get() || !app.is_module_running("media-subtitles")),
            "Transcribe this video and save a new SRT",
            Box::new(move || queue("transcribe_audio")),
        ));
    }
    k::div(
        "card sub-file",
        vec![
            k::div_text("card-title", "Other subtitle sources".into()),
            k::div_text(
                "field-hint",
                "These actions apply to the selected video only. Existing subtitle files are kept."
                    .into(),
            ),
            if ready_yt || ready_local {
                language_picker(languages, lang, true)
            } else {
                sk::empty()
            },
            k::div(
                "sub-choices",
                vec![k::div("stack", youtube), k::div("stack", local)],
            ),
            k::dyn_v(Box::new(move || {
                if issue.get().is_empty() {
                    sk::empty()
                } else {
                    k::div_text("banner warn", issue.get())
                }
            })),
        ],
    )
}
