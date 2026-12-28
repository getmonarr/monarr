use super::*;
use crate::components::icons::IconKind;

/// Save rules as disabled drafts. Enabling automation and writing to Plex are separate decisions.
#[derive(Clone, Copy)]
struct RuleForm {
    id: RwSignal<String>,
    name: RwSignal<String>,
    target: RwSignal<String>,
    condition: RwSignal<String>,
    value: RwSignal<String>,
    schedule: RwSignal<String>,
    saving: RwSignal<bool>,
}

const CONDITIONS: &[(&str, &str)] = &[
    ("year_eq", "Release year is"),
    ("year_gte", "Released in or after"),
    ("genre", "Genre is"),
    ("title_contains", "Title contains"),
    ("studio", "Studio is"),
    ("all_items", "Every title in this library"),
];

impl RuleForm {
    fn new() -> Self {
        Self {
            id: sig_str(""),
            name: sig_str(""),
            target: sig_str(""),
            condition: sig_str("year_eq"),
            value: sig_str(""),
            schedule: sig_str("never"),
            saving: sig_bool(false),
        }
    }
    fn edit(self, rule: &Value) {
        self.id.set(s_field(rule, &["id"]).into());
        self.name.set(s_field(rule, &["name"]).into());
        let kind = s_field(rule, &["media_kind"]);
        let section = arr_field(rule, &["plex_section_keys"])
            .first()
            .and_then(Value::as_str)
            .unwrap_or("");
        self.target.set(if kind.is_empty() {
            String::new()
        } else {
            crate::api::sbuf!(kind, ":", section)
        });
        let cfg = rule.get("builder_config_json").unwrap_or(&Value::Null);
        let filter = cfg.pointer("/smart_filter/args").unwrap_or(&Value::Null);
        let key = s_field(filter, &["field"]);
        self.condition.set(
            if b_field(cfg, &["all_items"]) {
                "all_items"
            } else if key.is_empty() {
                "year_eq"
            } else {
                key
            }
            .into(),
        );
        self.value.set(if key.starts_with("year") {
            i_field(filter, &["value"]).to_string()
        } else {
            s_field(filter, &["value"]).into()
        });
        self.schedule.set(
            if s_field(rule, &["schedule_cron"]) == "all" {
                "all"
            } else {
                "never"
            }
            .into(),
        );
    }
    fn save(self, app: AppState) {
        let name = self.name.get_untracked();
        let target = self.target.get_untracked();
        let Some((kind, section)) = target.split_once(':') else {
            return app.toast("warn", "Choose a library.");
        };
        if name.trim().is_empty() {
            return app.toast("warn", "Name the collection.");
        }
        let field = self.condition.get_untracked();
        let input = self.value.get_untracked();
        let cfg = if field == "all_items" {
            json!({"all_items":true})
        } else {
            let value = if field.starts_with("year") {
                let Some(year) = input
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|y| (1800..=2200).contains(y))
                else {
                    return app.toast("warn", "Enter a four-digit release year.");
                };
                json!(year)
            } else {
                if input.trim().is_empty() {
                    return app.toast("warn", "Enter a value for this condition.");
                }
                json!(input.trim())
            };
            json!({"smart_filter":{"op":"predicate","args":{"field":field,"value":value}}})
        };
        let scope: Vec<String> = if section.is_empty() {
            vec![]
        } else {
            vec![section.to_string()]
        };
        let payload = json!({"name":name.trim(),"media_kind":kind,"builder_type":"smart_filter","builder_config_json":cfg,
            "plex_section_keys":scope,"enabled":false,"schedule_cron":self.schedule.get_untracked(),
            "presentation_json":{"sync_mode":"append"}});
        let id = self.id.get_untracked();
        self.saving.set(true);
        spawn_local(async move {
            let res = if id.is_empty() {
                api_post("/api/v1/collections/rules", payload).await
            } else {
                api_put(
                    &crate::api::fmt_pre("/api/v1/collections/rules/", &url_encode(&id)),
                    payload,
                )
                .await
            };
            if self.saving.try_get_untracked().is_none() {
                return;
            }
            self.saving.set(false);
            match res {
                Ok(_) => {
                    self.edit(&Value::Null);
                    app.toast("ok", "Draft saved. Preview titles before enabling it.");
                    app.trigger_refresh();
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    }
    fn render(self, app: AppState, data: RwSignal<Value>) -> AnyView {
        let library = labelled_control(
            "Plex library",
            select_ex(
                "",
                "",
                "Plex library",
                Box::new(move || self.target.get()),
                Box::new(move |v| self.target.set(v)),
                Box::new(move || {
                    let mut opts = vec![("".into(), "Choose a library".into())];
                    for section in arr_field(&data.get(), &["sections"]) {
                        let kind = if s_field(section, &["kind"]) == "show" {
                            "tv"
                        } else {
                            "movie"
                        };
                        opts.push((
                            format!("{kind}:{}", s_field(section, &["key"])),
                            format!("{} · {kind}", s_field(section, &["title"])),
                        ));
                    }
                    opts.extend([
                        ("movie:".to_owned(), "All movie libraries".to_owned()),
                        ("tv:".to_owned(), "All series libraries".to_owned()),
                    ]);
                    opts
                }),
            ),
        );
        let condition = labelled_control(
            "Include titles when",
            select_ex(
                "",
                "",
                "Include titles when",
                Box::new(move || self.condition.get()),
                Box::new(move |field| {
                    let same_year = field.starts_with("year")
                        && self.condition.with_untracked(|old| old.starts_with("year"));
                    if !same_year {
                        self.value.set(String::new());
                    }
                    self.condition.set(field);
                }),
                Box::new(|| {
                    CONDITIONS
                        .iter()
                        .map(|&(id, label)| (id.into(), label.into()))
                        .collect()
                }),
            ),
        );
        let value = dyn_v(move || match self.condition.get().as_str() {
            "all_items" => div_s("banner warn", "Every title in this library will match."),
            "genre" => field_input("Genre", "Comedy", self.value),
            "title_contains" => field_input("Words in the title", "Planet", self.value),
            "studio" => field_input("Studio name", "Studio name", self.value),
            _ => field_input("Release year", "2026", self.value),
        });
        let fields = el(
            "collection-fields",
            vec![
                library,
                field_input("Collection name", "Movies from 2026", self.name),
                condition,
                value,
                field_select(
                    "Updates once enabled",
                    self.schedule,
                    &[
                        ("never", "Manual updates only"),
                        ("all", "Use the automatic schedule"),
                    ],
                ),
            ],
        );
        let actions = el2(
            "flex wrap g-8",
            btn_busy_lbl(
                "btn primary",
                "Save draft",
                "Saving…",
                Box::new(move || self.saving.get()),
                Box::new(move || self.save(app)),
            ),
            show_if(
                move || !self.id.get().is_empty(),
                move || btn("btn sm", "Cancel edit", move || self.edit(&Value::Null)),
            ),
        );
        el("card stack",vec![
            view!{<h3 tabindex="-1" id="collection-form-title">{move ||if self.id.with(String::is_empty) {"Create a collection"}else{"Edit collection"}}</h3>}.into_any(),
            dyn_v(move ||if self.id.with(String::is_empty) {
                div_s("overview-detail","Save a draft to preview matching titles. It won’t change Plex until you enable and run it.")
            } else {
                div_s("banner warn","Saving this edit pauses the rule. Review the new matches before enabling it again.")
            }),
            show_if(move ||data.with(|v| !v.is_null() && arr_field(v,&["sections"]).is_empty()),move || {
                el2("flex wrap ai-c g-8",div_s("field-hint","No individual Plex libraries found. You can still draft a shelf for all movies or all series."),
                    btn("btn sm","Check Plex",move||app.navigate(Route::Ops(crate::state::OpsTab::Plex))))
            }),
            fieldset_dis("stack collection-form",Box::new(move||self.saving.get()),vec![fields,actions])
        ])
    }
}

fn describe(r: &Value) -> String {
    let cfg = r.get("builder_config_json").unwrap_or(&Value::Null);
    if b_field(cfg, &["all_items"]) {
        return "Every title".into();
    }
    if let Some(p) = cfg.pointer("/smart_filter/args") {
        let key = s_field(p, &["field"]);
        if let Some((_, label)) = CONDITIONS.iter().find(|(field, _)| *field == key) {
            let v = if key.starts_with("year") {
                i_field(p, &["value"]).to_string()
            } else {
                s_field(p, &["value"]).into()
            };
            return crate::api::sbuf!(label, " ", v);
        }
        return "Advanced filter".into();
    }
    if s_field(r, &["builder_type"]) == "smart_filter" {
        "No condition · edit before enabling".into()
    } else {
        s_field(r, &["builder_type"]).replace('_', " ")
    }
}

fn rule_list(app: AppState, data: RwSignal<Value>, form: RuleForm, posters: bool) -> AnyView {
    let diff = sig_null();
    let busy = sig_bool(false);
    let preview_seq = crate::components::dom::sig_u64(0);
    let selected = sig_null();
    Effect::new(move |_| {
        let _ = data.get();
        preview_seq.update(|n| *n = n.wrapping_add(1));
        diff.set(Value::Null);
    });
    dyn_v(move || {
        let model = data.get();
        let mut rows = vec![];
        let schedule = s_field(&model, &["schedule"]);
        let schedule_mode = if b_field(&model, &["automatic_preview"]) {
            "preview only"
        } else {
            "live when permitted"
        };
        for rule in arr_field(&model, &["rules"])
            .iter()
            .filter(|r| (s_field(r, &["rule_kind"]) == "overlay") == posters)
        {
            let name = s_field(rule, &["name"]).to_owned();
            let id = s_field(rule, &["id"]).to_owned();
            let ep = crate::api::fmt_pre("/api/v1/collections/rules/", &url_encode(&id));
            let del = ep.clone();
            let enabled = b_field(rule, &["enabled"]);
            let criteria = describe(rule);
            let kind = s_field(rule, &["media_kind"]);
            let mode = match s_field(rule, &["schedule_cron"]) {
                "never" => "Manual only".into(),
                "" | "all" => {
                    if schedule.is_empty() {
                        "Automatic schedule unavailable".to_string()
                    } else {
                        crate::api::sbuf!("Automatic · ", schedule, " UTC · ", schedule_mode)
                    }
                }
                s => crate::api::sbuf!(s, " · ", schedule_mode),
            };
            let desc = crate::api::sbuf!(kind, " · ", criteria, " · ", mode);
            let del_name = name.clone();
            let mut actions = vec![];
            if !posters {
                let edit = rule.clone();
                if s_field(rule, &["builder_type"]) == "smart_filter"
                    && !criteria.starts_with("Advanced")
                    && arr_field(rule, &["plex_section_keys"]).len() <= 1
                    && matches!(s_field(rule, &["schedule_cron"]), "" | "never" | "all")
                    && rule.get("source_yaml_hash").is_none_or(Value::is_null)
                {
                    actions.push(btn("btn sm", "Edit conditions", move || {
                        if form.saving.get_untracked() {
                            return;
                        }
                        form.edit(&edit);
                        request_animation_frame(|| {
                            if let Some(node) =
                                crate::api::document().get_element_by_id("collection-form-title")
                            {
                                if let Some(el) = node.dyn_ref::<web_sys::HtmlElement>() {
                                    let _ = el.focus();
                                }
                                node.scroll_into_view();
                            }
                        });
                    }));
                }
                let r = rule.clone();
                actions.push(btn_dyn(
                    || "btn sm primary",
                    move || busy.get(),
                    || "Preview titles".into(),
                    move || {
                        if busy.get_untracked() {
                            return;
                        }
                        let seq = preview_seq.get_untracked().wrapping_add(1);
                        preview_seq.set(seq);
                        busy.set(true);
                        selected.set(r.clone());
                        diff.set(Value::Null);
                        let payload = json!({"rule_ids":[id.clone()]});
                        spawn_local(async move {
                            let res = api_post("/api/v1/collections/dry-run", payload).await;
                            let _ = busy.try_set(false);
                            if preview_seq.try_get_untracked() != Some(seq) {
                                return;
                            }
                            match res {
                                Ok(v) => {
                                    let _ = diff.try_set(v);
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    },
                ));
            }
            let summary = desc.clone();
            let enable_name = name.clone();
            actions.push(btn(
                "btn sm",
                if enabled { "Disable" } else { "Enable" },
                move || {
                    app.danger_confirm.set(Some(DangerConfirmReq {
                        title: if enabled {
                            "Disable this rule?"
                        } else {
                            "Enable this rule?"
                        }
                        .into(),
                        subtitle: enable_name.clone(),
                        blast_summary: summary.clone(),
                        confirm_label: if enabled { "Disable" } else { "Enable" }.into(),
                        ack_label: None,
                        endpoint: ep.clone(),
                        method: "PUT".into(),
                        payload: json!({"enabled":!enabled}),
                        on_done_msg: "Rule updated".into(),
                    }));
                },
            ));
            actions.push(btn("btn sm danger", "Delete", move || {
                app.danger_confirm.set(Some(DangerConfirmReq {
                    title: "Delete this rule?".into(),
                    subtitle: del_name.clone(),
                    blast_summary:
                        "Stops future runs. Existing Plex artwork and collections remain in place."
                            .into(),
                    confirm_label: "Delete rule".into(),
                    ack_label: None,
                    endpoint: del.clone(),
                    method: "DELETE".into(),
                    payload: json!({}),
                    on_done_msg: "Rule deleted".into(),
                }));
            }));
            rows.push(crate::components::dom::el3(
                "subbox stack",
                crate::components::dom::el2(
                    "flex wrap",
                    strong_cls("sensitive-text", name),
                    status_badge(
                        if enabled { "ok" } else { "info" },
                        if enabled { "Enabled" } else { "Disabled" }.into(),
                    ),
                ),
                div_t("overview-detail sensitive-text", desc),
                el("flex wrap", actions),
            ));
        }
        if rows.is_empty() {
            return if posters {
                div_s("field-hint", "No automatic poster rules.")
            } else {
                empty()
            };
        }
        if !posters {
            rows.push(dyn_v(move||{
                let v=diff.get();if v.is_null(){return empty()}
                let r=selected.get();
                let mut body=vec![strong_cls("sensitive-text",s_field(&r,&["name"]).into()),render_overlay_studio_body(Value::Null,v.clone(),vec![])];
                if b_field(&v,&["dry_run"]) && b_field(&v,&["plex_configured"]) && !arr_field(&v,&["diffs"]).is_empty() {
                    if b_field(&r,&["enabled"]) && arr_field(&v,&["missing_candidates"]).is_empty() {
                        let n=i_field(&v,&["items_added"]);
                        let m=i_field(&v,&["items_removed"]);
                        let name=s_field(&r,&["name"]).to_owned();
                        let payload=json!({"dry_run":false,"rule_ids":[s_field(&r,&["id"])],"review_hash":s_field(&v,&["review_hash"])});
                        body.push(btn("btn primary","Review Plex sync",move||{
                            app.danger_confirm.set(Some(DangerConfirmReq{
                                title:"Sync this rule to Plex?".into(),subtitle:name.clone(),
                                blast_summary:crate::api::sbuf!(n, " additions · ", m, " removals. Applies the listed changes, including any collection creation or deletion and configured presentation. No poster badges."),
                                confirm_label:"Sync this rule".into(),ack_label:Some("I reviewed all affected libraries and titles.".into()),
                                endpoint:"/api/v1/collections/sync".into(),method:"POST".into(),payload:payload.clone(),on_done_msg:"Collection sync finished".into()
                            }));
                        }));
                    }else{body.push(crate::components::dom::div_s("field-hint", "Only enabled rules without new download requests can sync here. Preview again after enabling."));}
                }
                el("card stack",body)
            }));
        }
        el("stack", rows)
    })
}

fn backup_list(
    app: AppState,
    overlays: RwSignal<Value>,
    overlays_err: RwSignal<String>,
) -> AnyView {
    dyn_v(move || {
        let err = overlays_err.get();
        let status = overlays.get();
        if status.is_null() {
            let msg = if err.is_empty() {
                "Backup status unavailable. Refresh to retry.".to_string()
            } else {
                crate::api::fmt_pre("Backup status unavailable: ", &err)
            };
            return crate::components::dom::el2(
                "banner warn",
                div_t("f-1", msg),
                btn("btn sm", "Retry", move || app.trigger_refresh()),
            );
        }
        let mut rows = vec![strong_t(format!(
            "{} applied · {} in tracked backups",
            i_field(&status, &["applied_count"]),
            fmt_bytes(i_field(&status, &["originals_bytes"]).max(0) as u64)
        ))];
        for st in arr_field(&status, &["states"])
            .iter()
            .filter(|s| !s_field(s, &["applied_hash"]).is_empty())
        {
            let rk = s_field(st, &["plex_item_rating_key"]).to_string();
            let cid = s_field(st, &["catalog_item_id"]).to_string();
            let verified = sig_bool(false);
            let verifying = sig_bool(false);
            let verify_seq = crate::components::dom::sig_u64(0);
            let check = rk.clone();
            rows.push(crate::components::dom::el3("subbox flex wrap", span_t("sensitive-text",crate::api::sbuf!("Plex #", rk, " · ", cid)), btn_busy_lbl("btn sm","Verify backup","Verifying…",Box::new(move||verifying.get()),Box::new(move||{
                    if verifying.get_untracked() {
                        return;
                    }
                    let seq = verify_seq.get_untracked().wrapping_add(1);
                    verify_seq.set(seq);
                    verifying.set(true);
                    let id=check.clone();
                    verified.set(false);
                    spawn_local(async move{
                        let res=api_post(&crate::api::fmt_pre("/api/v1/collections/overlays/preview/",&url_encode(&id)),json!({"__fetch_original":true})).await;
                        let _ = verifying.try_set(false);
                        if verify_seq.try_get_untracked() != Some(seq) {
                            return;
                        }
                        match res {
                            Ok(v) if s_field(&v,&["rating_key"])==id=>{let _=verified.try_set(true);},
                            Err(e)=>app.toast("danger",crate::api::fmt_pre("Backup verification failed: ", &e)),
                            _=>app.toast("warn","Backup missing or identity check failed.")
                        }
                    });
                })), show_if(move||verified.get(),move||{
                    let id=rk.clone();
                    btn("btn sm danger","Restore this poster",move||{
                        app.danger_confirm.set(Some(DangerConfirmReq{
                            title:"Restore one poster?".into(),subtitle:crate::api::fmt_pre("Plex #", &id),blast_summary:"Checks the verified original and remote edits again before restoring only this artwork.".into(),
                            confirm_label:"Restore poster".into(),ack_label:None,endpoint:"/api/v1/collections/overlays/reset".into(),method:"POST".into(),payload:json!({"item_id":id.clone()}),on_done_msg:"One poster restored".into()
                        }));
                    })
                })));
        }
        details_box(
            "work-disclosure",
            "",
            text("Review backups and restore a poster"),
            rows,
        )
    })
}

fn poster_editor(app: AppState) -> AnyView {
    let query = sig_str("");
    let choices = sig_vals();
    let selection = sig_str("");
    let generation = crate::components::dom::sig_u64(0);
    let result = sig_null();
    let preview = sig_null();
    let batch = sig_vals();
    let bulk = sig_bool(false);
    let confirm = sig_bool(false);
    let busy = sig_bool(false);
    let error = sig_str("");
    let load_error = sig_bool(false);
    let finding = sig_bool(false);
    let last_query = sig_str("");
    let res = sig_bool(true);
    let hdr = sig_bool(false);
    let audio = sig_bool(false);
    let ratings = sig_bool(false);
    let status = sig_bool(false);
    let languages = sig_bool(false);
    let top = sig_bool(false);
    let style = move || {
        json!({"show_resolution":res.get(),"show_hdr":hdr.get(),"show_audio":audio.get(),
        "show_ratings":ratings.get(),"show_status":status.get(),"show_audio_languages":languages.get(),"show_top_250":top.get()})
    };
    let serial = crate::components::dom::sig_u64(0);

    Effect::new(move |_| {
        let _ = (selection.get(), style(), bulk.get());
        serial.update(|x| *x += 1);
        preview.set(Value::Null);
        confirm.set(false);
        error.set(String::new());
    });
    let fetch = move || {
        let term = query.get_untracked();
        finding.set(true);
        last_query.set(term.trim().into());
        let n = generation.get_untracked().wrapping_add(1);
        generation.set(n);
        selection.set(String::new());
        choices.set(Vec::new());
        load_error.set(false);
        spawn_local(async move {
            let data = api_get(&format!(
                "/api/v1/library?limit=200&q={}",
                url_encode(term.trim())
            ))
            .await;
            if generation.try_get_untracked() != Some(n) {
                return;
            }
            finding.set(false);
            match data {
                Ok(v) => choices.set(
                    v.as_array()
                        .cloned()
                        .unwrap_or_else(|| arr_field(&v, &["items", "series", "movies"]).to_vec()),
                ),
                Err(_) => load_error.set(true),
            }
        });
    };
    fetch();
    let generate = move || {
        let id = selection.get_untracked();
        if id.is_empty() {
            return app.toast("warn", "Choose one title.");
        }
        if busy.get_untracked() {
            return;
        }
        let snapshot = untrack(style);
        let n = serial.get_untracked();
        confirm.set(false);
        busy.set(true);
        preview.set(Value::Null);
        result.set(Value::Null);
        error.set(String::new());
        spawn_local(async move {
            let resp = api_post(
                &crate::api::fmt_pre("/api/v1/collections/overlays/preview/", &url_encode(&id)),
                json!({"style":snapshot}),
            )
            .await;
            let _ = busy.try_set(false);
            if serial.try_get_untracked() != Some(n) {
                return;
            }
            match resp {
                Ok(mut v) => {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("style".into(), snapshot);
                    }
                    preview.set(v);
                }
                Err(e) => error.set(e.to_string()),
            }
        });
    };
    let candidate = move || {
        let v = preview.get();
        if v.is_null() {
            return Value::Null;
        }
        json!({"rating_key":s_field(&v,&["rating_key"]),"title":s_field(&v,&["title"]),"item_id":s_field(&v,&["item_id"]),
            "review_hash":s_field(&v,&["review_hash"]),"style":v.get("style").cloned(),"badges":v.get("badges").cloned()})
    };
    let add = move || {
        let v = untrack(candidate);
        if v.is_null() {
            return;
        }
        if batch.with_untracked(|items| items.len() >= 100) {
            return app.toast("warn", "Preview at most 100 posters in one batch.");
        }
        batch.update(|items| {
            items.retain(|row| s_field(row, &["rating_key"]) != s_field(&v, &["rating_key"]));
            items.push(v);
        });
        confirm.set(false);
    };
    let reviewed = move || {
        if bulk.get() {
            batch.get()
        } else {
            let v = candidate();
            if v.is_null() {
                vec![]
            } else {
                vec![v]
            }
        }
    };
    let apply = move || {
        let rows = untrack(reviewed);
        if rows.is_empty() || busy.get_untracked() || !confirm.get_untracked() {
            return;
        }
        let payload = json!({"dry_run":false,"reviewed":rows,"bulk":bulk.get_untracked()});
        busy.set(true);
        confirm.set(false);
        result.set(Value::Null);
        error.set(String::new());
        spawn_local(async move {
            let resp = api_post("/api/v1/collections/overlays/apply", payload).await;
            if busy.try_get_untracked().is_none() {
                return;
            }
            busy.set(false);
            match resp {
                Ok(v) => {
                    result.set(v);
                    preview.set(Value::Null);
                    batch.set(Vec::new());

                    app.trigger_refresh();
                }
                Err(e) => error.set(crate::api::fmt_pre(
                    "Check the affected artwork before retrying. ",
                    &e,
                )),
            }
        });
    };
    el("card stack",vec![
        strong_s("Preview a poster"),
        crate::components::dom::div_s("overview-detail", "Choose a title linked to Plex. Changing a poster updates the artwork people see. Your video files stay the same."),
        el2("collection-fields", labelled_control("Search your library",input_aria("search","","Title","Search your library",query,Some(Box::new(fetch)))),
            btn_busy_lbl("btn sm","Find titles","Searching…",Box::new(move||finding.get()),Box::new(fetch))),
        dyn_v(move|| {
            if finding.get(){return div_s("field-hint","Looking for titles…")}
            if load_error.get(){return div_s("banner warn","Could not load titles. Choose Find titles to try again.")}
            if !choices.with(|items| items.iter().any(|it| !item_is_youtube(it) && !item_is_podcast(it))) {
                return if last_query.with(String::is_empty) {
                    el2("flex wrap ai-c g-8",div_s("field-hint","Add a title to the library first, then link it to Plex to preview its poster."),
                        btn("btn","Open Library",move||app.navigate(Route::Library(LibraryTab::All))))
                } else {
                    el2("flex wrap ai-c g-8",div_s("field-hint","No matching titles."),btn("btn","Clear search",move || {query.set(String::new());fetch();}))
                };
            }
            labelled_control("Choose a title",select_ex("","","Choose a title",Box::new(move || selection.get()),Box::new(move|v|selection.set(v)),Box::new(move||{
                let mut opts=vec![("".to_owned(),"Choose a title".to_owned())];
                opts.extend(choices.get().iter().filter(|it|!item_is_youtube(it)&&!item_is_podcast(it)).map(|it|(s_field(it,&["id"]).to_owned(),format_item_label(it))));
                opts
            })))
        }),
        show_if(move||!selection.with(String::is_empty),move || el("stack g-8",vec![
            strong_s("Badges to include"),
            el("flex wrap",vec![
                checkbox_row("check-row","Resolution",res),checkbox_row("check-row","HDR",hdr),checkbox_row("check-row","Audio",audio),
                checkbox_row("check-row","Audio languages",languages),checkbox_row("check-row","Ratings",ratings),checkbox_row("check-row","Status",status),checkbox_row("check-row","Top 250",top)
            ]),
            el2("flex wrap", btn_dyn(||"btn primary",move||busy.get()||selection.get().is_empty(),||"Preview poster".into(),generate), checkbox_row("check-row","Review several posters together",bulk)),
        ])),
        dyn_v(move||if busy.get(){crate::components::dom::div_s("field-hint", "Checking artwork…")}else if !error.get().is_empty(){div_t("banner warn sensitive-text",error.get())}else{empty()}),
        dyn_v(move||{
            let v=preview.get();if v.is_null(){return empty()}
            let backup=if b_field(&v,&["backup_verified"]){"Original backup verified"}else{"No tracked backup yet. Monarr will back up the original before the first upload."};
            crate::components::dom::el3("stack", div_t("field-hint",backup.into()), render_overlay_studio_body(v,Value::Null,choices.get()), if bulk.get(){btn("btn","Add preview to selection",add)}else{empty()})
        }),
        dyn_v(move||{
            let rows=reviewed();
            if rows.is_empty(){return empty()}
            let count=rows.len();
            let mut actions=vec![strong_t(crate::api::sbuf!(count, " ", if count==1 {"poster"}else{"posters"}, " selected"))];
            for (index,row) in rows.iter().enumerate(){
                let badges=arr_field(row,&["badges"]).iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" · ");
                let label=crate::api::sbuf!(s_field(row,&["title"]), " · Plex #", s_field(row,&["rating_key"]), " · ", badges);
                actions.push(crate::components::dom::el2("flex wrap", span_t("sensitive-text",label), if bulk.get(){btn("btn xs","Remove",move||{confirm.set(false);batch.update(|items|{if index<items.len(){items.remove(index);}});})}else{empty()}));
            }
            if confirm.get(){
                actions.push(crate::components::dom::div_s("banner warn", "This changes only the listed artwork in Plex. If an upload fails, earlier uploads may remain. Restores require a verified backup and unchanged remote artwork."));
                actions.push(crate::components::dom::el2("flex wrap", btn("btn","Cancel",move||confirm.set(false)), btn_s("btn danger",crate::api::sbuf!("Confirm ", count, " ", if count==1{"poster update"}else{"poster updates"}),apply)));
            }else{
                actions.push(btn_dyn(||"btn primary",move||busy.get(),move||if bulk.get(){"Review selected posters"}else{"Review this poster update"}.into(),move||confirm.set(true)));
            }
            el("subbox stack",actions)
        }),
        dyn_v(move||{
            let v=result.get();if v.is_null(){return empty()}
            let failures=arr_field(&v,&["failures"]);
            let mut out=vec![strong_t(crate::api::sbuf!("Update ", s_field(&v,&["outcome"]), " · ", i_field(&v,&["applied"]), " uploaded · ", i_field(&v,&["skipped"]), " unchanged · ", failures.len(), " failed"))];
            for row in failures {out.push(div_t("banner warn sensitive-text",crate::api::sbuf!("Plex #", s_field(row,&["rating_key"]), " · ", s_field(row,&["error"]))));}
            el("stack",out)
        }),
    ])
}

pub(super) fn workspace(app: AppState, yaml_open: RwSignal<bool>, yaml_modal: AnyView) -> AnyView {
    let data = sig_null();
    let rules_err = sig_str("");
    let overlays = sig_null();
    let overlays_err = sig_str("");
    let form = RuleForm::new();
    let posters = sig_bool(false);
    let loading = sig_bool(true);
    let seq = crate::components::dom::sig_u64(0);
    Effect::new(move |_| {
        let _ = app.refresh_tick.get();
        let n = seq.get_untracked().wrapping_add(1);
        seq.set(n);
        loading.set(true);
        rules_err.set(String::new());
        overlays_err.set(String::new());
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let rules = api_get("/api/v1/collections/rules").await;
            if seq.try_get_untracked() != Some(n) {
                return;
            }
            match rules {
                Ok(v) => {
                    data.set(v);
                    rules_err.set(String::new());
                }
                Err(e) => {
                    data.set(Value::Null);
                    rules_err.set(if e.status > 0 {
                        crate::api::sbuf!("HTTP ", e.status, ": ", e.message)
                    } else {
                        e.to_string()
                    });
                }
            }
            loading.set(false);
            let status = api_get("/api/v1/collections/overlays").await;
            if seq.try_get_untracked() == Some(n) {
                match status {
                    Ok(v) => {
                        overlays.set(v);
                        overlays_err.set(String::new());
                    }
                    Err(e) => {
                        overlays.set(Value::Null);
                        overlays_err.set(if e.status > 0 {
                            crate::api::sbuf!("HTTP ", e.status, ": ", e.message)
                        } else {
                            e.to_string()
                        });
                    }
                }
            }
        });
    });
    let choice = move |is_art: bool, label: &'static str, detail: &'static str, kind: IconKind| {
        view!{
            <button type="button" class="collection-choice" aria-pressed=move ||(posters.get()==is_art).to_string() on:click=move |_|posters.set(is_art)>
                {icon(kind,28)}<strong>{label}</strong><span>{detail}</span>
            </button>
        }.into_any()
    };
    el(
        "page-wrap collections-page",
        vec![
            crate::components::dom::el2(
                "collection-paths",
                choice(
                    false,
                    "Organize titles",
                    "Create a Plex shelf such as Movies from 2026.",
                    IconKind::Library,
                ),
                choice(
                    true,
                    "Add poster badges",
                    "Put a 4K or audio badge on selected artwork.",
                    IconKind::Movie,
                ),
            ),
            dyn_v(move || {
                if loading.get() {
                    crate::components::dom::div_s("field-hint", "Checking saved rules…")
                } else if data.get().is_null() {
                    let err = rules_err.get();
                    let msg = if err.is_empty() {
                        "Rules unavailable.".to_string()
                    } else {
                        crate::api::fmt_pre("Rules unavailable: ", &err)
                    };
                    crate::components::dom::el2(
                        "banner warn",
                        div_t("f-1", msg),
                        btn("btn sm", "Retry", move || app.trigger_refresh()),
                    )
                } else {
                    empty()
                }
            }),
            show_if(
                move || !posters.get(),
                move || {
                    crate::components::dom::el2(
                        "stack",
                        form.render(app, data),
                        rule_list(app, data, form, false),
                    )
                },
            ),
            show_if(
                move || posters.get(),
                move || {
                    crate::components::dom::el3(
                        "stack",
                        poster_editor(app),
                        backup_list(app, overlays, overlays_err),
                        details_box(
                            "work-disclosure",
                            "",
                            text("Automatic poster rules"),
                            vec![
                                dyn_v(move || {
                                    div_t("overview-detail",if b_field(&data.get(),&["poster_automation"]){"Poster automation configured. Only enabled matching rules can run."}else{"Automatic poster processing is off."}.into())
                                }),
                                rule_list(app, data, form, true),
                            ],
                        ),
                    )
                },
            ),
            details_box(
                "work-disclosure",
                "",
                text("Advanced · import YAML"),
                vec![btn("btn", "Import rules from YAML", move || {
                    yaml_open.set(true)
                })],
            ),
            yaml_modal,
        ],
    )
}
