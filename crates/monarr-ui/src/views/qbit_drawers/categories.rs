//! Category and tag changes are always scoped to the selected qBittorrent client.
//! The transfer queue can be filtered independently and owns its own category cache.
use super::*;

#[derive(Clone, Copy)]
struct Labels {
    app: AppState,
    client: RwSignal<String>,
    tab: RwSignal<String>,
    pending: RwSignal<Option<String>>,
    epoch: RwSignal<u64>,
    data: RwSignal<Option<Result<Vec<Value>, String>>>,
    query: RwSignal<String>,
    draft: RwSignal<Option<Value>>,
    conflict: RwSignal<Option<String>>,
    tags: RwSignal<String>,
    armed: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
}

impl Labels {
    fn locked(self) -> bool {
        client_write_block(self.app, &self.client.get()).is_some()
    }
    fn change_client(self, id: String) {
        self.pending.set(None);
        self.data.set(None);
        self.draft.set(None);
        self.tags.set(String::new());
        self.app.qbit_active_instance.set(id.clone());
        self.client.set(id);
    }
    fn reload(self, id: &str, tab: &str) {
        let ticket = self.epoch.get_untracked().wrapping_add(1);
        self.epoch.set(ticket);
        self.armed.set(None);
        self.conflict.set(None);
        self.query.set(String::new());
        self.data.set(None);
        if id.is_empty() {
            return;
        }
        let endpoint = format!("/api/v1/transfers/{tab}{}", inst_query(id));
        let field = tab.to_owned();
        leptos::task::spawn_local(async move {
            let result = crate::api::api_get(&endpoint)
                .await
                .map_err(|e| e.to_string())
                .and_then(|v| {
                    v.as_array()
                        .or_else(|| v.get(&field).and_then(Value::as_array))
                        .map(|items| items.to_vec())
                        .ok_or_else(|| format!("The client did not return a list of {field}."))
                });
            if self.epoch.try_get_untracked() == Some(ticket) {
                let _ = self.data.try_set(Some(result));
            }
        });
    }
    fn submit(
        self,
        method: &'static str,
        endpoint: String,
        body: Option<Value>,
        message: &'static str,
    ) {
        if self.busy.get_untracked()
            || self.pending.get_untracked().is_some()
            || untrack(|| self.locked())
        {
            return;
        }
        let ticket = self.epoch.get_untracked();
        let adding_tags = method == "POST" && self.tab.with_untracked(|tab| tab == "tags");
        self.busy.set(true);
        self.conflict.set(None);
        spawn_req_res(
            method,
            endpoint,
            body,
            Box::new(move |result| {
                let _ = self.busy.try_set(false);
                let current = self.epoch.try_get_untracked() == Some(ticket);
                if let Err(e) = result {
                    if current && e.status == 409 && self.draft.get_untracked().is_some() {
                        self.conflict.set(Some(e.message));
                    } else {
                        self.app
                            .toast("danger", format!("Could not update qBittorrent. {e}"));
                    }
                    return;
                }
                self.app.toast("ok", message);
                self.app.trigger_refresh();
                if current {
                    self.draft.set(None);
                    if adding_tags {
                        self.tags.set(String::new());
                    }
                    self.reload(&self.client.get_untracked(), &self.tab.get_untracked());
                }
            }),
        );
    }
    fn client_picker(self) -> AnyView {
        d::dyn_v(move || {
            let clients = self.app.qbit_instances.get();
            if clients.is_empty() {
                return d::empty_state_actions(
                    "No qBittorrent clients",
                    "Connect qBittorrent to organize its downloads.",
                    vec![d::btn("btn sm", "Open download connections", move || {
                        self.app.qbit_cats_open.set(false);
                        self.app.open_setup(crate::state::SetupTarget::Connections);
                    })],
                );
            }
            let mut buttons = vec![];
            for client in &clients {
                let id = s_field(client, &["instance_id"]).to_owned();
                if id.is_empty() {
                    continue;
                }
                let mut name = s_field(client, &["display_name"]).to_owned();
                if name.is_empty() {
                    name = id.clone();
                } else if clients.iter().any(|other| {
                    s_field(other, &["instance_id"]) != id
                        && s_field(other, &["display_name"]).eq_ignore_ascii_case(&name)
                }) {
                    name = format!("{name} ({id})");
                }
                let selected = id.clone();
                buttons.push(view! {
                    <button type="button" class="chip sensitive-text"
                        class:active={let cur = selected.clone(); move || self.client.get() == cur}
                        aria-pressed=move || (self.client.get() == selected).to_string()
                        disabled=move || self.busy.get()
                        on:click=move |_| {
                           if self.client.get_untracked() == id {
                            self.pending.set(None);
                        } else if self.draft.get_untracked().is_some()
                            || !self.tags.get_untracked().trim().is_empty()
                        {
                            self.pending.set(Some(id.clone()));
                        } else {
                            self.change_client(id.clone());
                            }
                        }>{name}</button>
                }.into_any());
            }
            d::el("chip-bar", buttons)
        })
    }
}

#[inline(never)]
pub fn render_qbit_cats_drawer(app: AppState) -> AnyView {
    d::modal_wide(
        app.qbit_cats_open,
        "qBittorrent categories and tags",
        Box::new(|| {
            modal_hdr("Categories and tags","Categories can set folders and seeding limits. Use tags to group downloads across categories.")
        }),
        Box::new(move || {
            let ui = Labels {
                app,
                client: d::sig_str(&active_instance_id(app)),
                tab: d::sig_str("categories"),
                pending: d::sig_opt_str(),
                epoch: d::sig_u64(0),
                data: RwSignal::new(None),
                query: d::sig_str(""),
                draft: d::sig_opt_val(),
                conflict: d::sig_opt_str(),
                tags: d::sig_str(""),
                armed: d::sig_opt_str(),
                busy: d::sig_bool(false),
            };
            Effect::new(move |_| {
                let id = ui.client.get();
                if id.is_empty() {
                    if let Some(first) = app
                        .qbit_instances
                        .with(|rows| {
                            rows.first()
                                .map(|i| s_field(i, &["instance_id"]).to_owned())
                        })
                        .filter(|name| !name.is_empty())
                    {
                        ui.client.set(first);
                        return;
                    }
                }
                ui.reload(&id, &ui.tab.get());
            });
            vec![
                ui.client_picker(),
                d::show_if(
                    move || ui.pending.get().is_some(),
                    move || {
                        d::el3(
                            "banner warn flex wrap g-8 ai-c",
                            d::div_s("f-1", "Discard this draft to switch clients?"),
                            d::btn("btn sm", "Keep editing", move || ui.pending.set(None)),
                            d::btn("btn sm danger", "Discard and switch", move || {
                                if let Some(next) = ui.pending.get_untracked() {
                                    ui.change_client(next);
                                }
                            }),
                        )
                    },
                ),
                d::show_if(
                    move || !ui.client.get().is_empty(),
                    move || {
                        d::fieldset_dis(
                            "client-fields stack g-10",
                            Box::new(move || ui.busy.get() || ui.pending.get().is_some()),
                            vec![
                                d::show_if(
                                    move || ui.draft.get().is_none(),
                                    move || {
                                        d::el2(
                                            "flex wrap g-8 ai-c",
                                            d::segmented_cb(
                                                vec![
                                                    ("categories", "Categories"),
                                                    ("tags", "Tags"),
                                                ],
                                                ui.tab,
                                                move |tab| {
                                                    if ui.tab.get_untracked() != tab {
                                                        ui.data.set(None);
                                                        ui.tab.set(tab.to_owned());
                                                    }
                                                },
                                            ),
                                            d::btn("btn sm", "Refresh", move || {
                                                app.trigger_refresh();
                                                ui.reload(
                                                    &ui.client.get_untracked(),
                                                    &ui.tab.get_untracked(),
                                                );
                                            }),
                                        )
                                    },
                                ),
                                d::dyn_v(move || {
                                    if let Some(reason) = client_write_block(app, &ui.client.get())
                                    {
                                        d::div_s("banner warn", reason)
                                    } else {
                                        d::empty()
                                    }
                                }),
                                d::dyn_v(move || {
                                    if let Some(category) = ui.draft.get() {
                                        return category_form(ui, &category);
                                    }
                                    let is_tag = ui.tab.get() == "tags";
                                    match ui.data.get() {
                                        None => d::div_s(
                                            "field-hint",
                                            if is_tag {
                                                "Loading tags…"
                                            } else {
                                                "Loading categories…"
                                            },
                                        ),
                                        Some(Err(err)) => d::div_t(
                                            "banner warn sensitive-text",
                                            format!("Could not load this list. {err}"),
                                        ),
                                        Some(Ok(rows)) => label_list(ui, rows, is_tag),
                                    }
                                }),
                            ],
                        )
                    },
                ),
            ]
        }),
        Box::new(Vec::new),
    )
}

fn label_name(row: &Value) -> &str {
    row.as_str().unwrap_or_else(|| s_field(row, &["name"]))
}
#[inline(never)]
fn label_list(ui: Labels, mut rows: Vec<Value>, tags: bool) -> AnyView {
    crate::api::sort_slice_by(&mut rows, |a, b| {
        label_name(a)
            .to_lowercase()
            .cmp(&label_name(b).to_lowercase())
    });
    let mut kids = vec![];
    let add = if tags {
        d::el2(
            "flex wrap ai-end g-8",
            d::el1(
                "f-1",
                d::labelled_control(
                    "New tags, separated by commas",
                    d::input_aria(
                        "text",
                        "sensitive-text",
                        "weekends, favorites",
                        "New tags",
                        ui.tags,
                        None,
                    ),
                ),
            ),
            d::btn_dis_fn(
                "btn sm primary",
                "Add tags",
                Box::new(move || !ui.tags.with(|s| s.split(',').any(|v| !v.trim().is_empty()))),
                "",
                Box::new(move || {
                    let mut names = ui.tags.with_untracked(|s| {
                        s.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    });
                    names.sort_unstable();
                    names.dedup();
                    if names.is_empty() {
                        return;
                    }
                    let body = json!({"instance_id":ui.client.get_untracked(),"tags":names});
                    ui.submit(
                        "POST",
                        "/api/v1/transfers/tags".to_owned(),
                        Some(body),
                        "Tags added",
                    );
                }),
            ),
        )
    } else {
        d::btn("btn sm primary", "Add category", move || {
            ui.armed.set(None);
            ui.draft.set(Some(Value::Null));
        })
    };
    kids.push(d::hide_when(Box::new(move || ui.locked()), add));
    if rows.is_empty() {
        kids.push(d::div_s(
            "field-hint",
            if tags {
                "This client has no tags yet."
            } else {
                "This client has no categories yet."
            },
        ));
    } else {
        if rows.len() > 6 {
            let name = if tags {
                "Find a tag"
            } else {
                "Find a category"
            };
            kids.push(d::input_aria(
                "search",
                "sensitive-text",
                name,
                name,
                ui.query,
                None,
            ));
        }
        kids.push(d::dyn_v(move || {
            let query = ui.query.get().trim().to_lowercase();
            let mut items = vec![];
            for row in &rows {
                let name = label_name(row);
                if name.is_empty() || !name.to_lowercase().contains(&query) {
                    continue;
                }
                items.push(label_row(ui, row, name, tags));
            }
            if items.is_empty() {
                return d::div_s("field-hint", "No matches. Try a shorter name.");
            }
            d::el("stack g-6", items)
        }));
    }
    d::el("stack g-10", kids)
}

fn label_row(ui: Labels, row: &Value, name: &str, tags: bool) -> AnyView {
    let mut summary = vec![d::div_t("fw-600 sensitive-text brk-word", name.to_owned())];
    if !tags {
        let path = s_field(row, &["save_path"]);
        summary.push(if path.is_empty() {
            d::div_s("field-hint", "Client’s default folder")
        } else {
            d::div_t("field-hint mono sensitive-text brk-word", path.to_owned())
        });
        let temp = s_field(row, &["download_path"]);
        if !temp.is_empty() && row["download_path_enabled"].as_bool() != Some(false) {
            summary.push(d::div_t(
                "field-hint sensitive-text brk-word",
                format!("While downloading · {temp}"),
            ));
        }
    }
    let mut actions = vec![];
    if !tags {
        let saved = row.clone();
        actions.push(d::btn("btn sm", "Edit", move || {
            ui.armed.set(None);
            ui.draft.set(Some(saved.clone()));
        }));
    }
    let arm = name.to_owned();
    actions.push(d::btn("btn sm ghost", "Delete", move || {
        ui.armed.set(Some(arm.clone()))
    }));
    let check = name.to_owned();
    let name = name.to_owned();
    let count = i_field(row, &["torrent_count", "count", "torrents"]);
    d::el2(
        "subbox stack g-6",
        d::el2(
            "flex wrap ai-c g-8",
            d::el("stack f-1 g-2 mw-0", summary),
            d::hide_when(
                Box::new(move || ui.locked() || ui.armed.get().as_ref() == Some(&check)),
                d::el("flex wrap g-6", actions),
            ),
        ),
        d::dyn_v(move || {
            if ui.armed.get().as_ref() != Some(&name) || ui.locked() {
                return d::empty();
            }
            let kind = if tags { "tag" } else { "category" };
            let field = if tags { "tags" } else { "categories" };
            let impact = match count {
                1 => "One download uses it. ".to_string(),
                n if n > 1 => format!("{n} downloads use it. "),
                _ => String::new(),
            };
            let endpoint = format!(
                "/api/v1/transfers/{field}/{}{}",
                url_encode(&name),
                inst_query(&ui.client.get())
            );
            d::el3("flex wrap ai-c g-6",
                d::div_t("field-hint",format!("{impact}Remove this {kind} from the client and its downloads? Files are kept.")),
                d::btn("btn sm","Cancel",move ||ui.armed.set(None)),
                d::btn("btn sm danger",if tags {"Delete tag"} else {"Delete category"},move || {
                    ui.submit("DELETE",endpoint.clone(),None,if tags {"Tag deleted"} else {"Category deleted"});
                }))
        }),
    )
}

fn optional_limits(body: &mut Value, values: [&str; 3]) -> Result<(), &'static str> {
    for (key, raw) in [
        "ratio_limit",
        "seeding_time_limit",
        "inactive_seeding_time_limit",
    ]
    .into_iter()
    .zip(values)
    {
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        if key == "ratio_limit" {
            let value = text
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && (*v >= 0.0 || *v == -1.0 || *v == -2.0))
                .ok_or("Use a positive ratio, zero, −1 or −2.")?;
            body[key] = json!(value);
        } else {
            let value = text
                .parse::<i64>()
                .ok()
                .filter(|v| *v >= -2)
                .ok_or("Use whole minutes, −1 or −2 for seeding times.")?;
            body[key] = json!(value);
        }
    }
    Ok(())
}

fn relative_folder(value: &str) -> bool {
    let path = value.trim();
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with(r"\\")
        && !matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn category_payload(
    client: &str,
    name: &str,
    original: &Value,
    save: &str,
    download: &str,
) -> Result<Value, &'static str> {
    let edit = !original.is_null();
    let old_download = s_field(original, &["download_path"]);
    if relative_folder(save) && save != s_field(original, &["save_path"]) {
        return Err("Enter a full path for finished downloads or leave it blank.");
    }
    if relative_folder(download) && download != old_download {
        return Err("Enter a full path for downloads in progress or leave it blank.");
    }
    let mut body = json!({
        "instance_id": client,
        "name": name,
        "write_mode": if edit { "edit" } else { "create" },
        "save_path": save,
    });
    if edit {
        body["expected_current"] = original.clone();
    }
    if !download.trim().is_empty() {
        body["download_path"] = json!(download);
    } else if !old_download.is_empty() {
        body["download_path_enabled"] = json!(false);
    }
    Ok(body)
}

#[inline(never)]
fn category_form(ui: Labels, category: &Value) -> AnyView {
    let edit = !category.is_null();
    let name = d::sig_str(label_name(category));
    let initial_save = s_field(category, &["save_path"]);
    let save = d::sig_str(initial_save);
    let initial_path = s_field(category, &["download_path"]);
    let download = d::sig_str(initial_path);
    let mut fields = vec![];
    if edit {
        fields.push(d::div_t(
            "fw-600 sensitive-text brk-word",
            format!("Edit {}", name.get_untracked()),
        ));
    } else {
        fields.push(d::labelled_control(
            "Category name",
            d::input_aria(
                "text",
                "sensitive-text",
                "TV or TV/4K",
                "Category name",
                name,
                None,
            ),
        ));
        fields.push(d::div_s(
            "field-hint",
            "Use a slash to create a subcategory, such as TV/4K.",
        ));
    }
    fields.push(d::el2(
        "two-col",
        d::labelled_control(
            "Finished downloads",
            d::input_aria(
                "text",
                "sensitive-text",
                "Client default",
                "Finished downloads",
                save,
                None,
            ),
        ),
        d::labelled_control(
            "While downloading",
            d::input_aria(
                "text",
                "sensitive-text",
                "Client default",
                "While downloading",
                download,
                None,
            ),
        ),
    ));
    fields.push(d::div_s(
        "field-hint",
        if relative_folder(initial_save) || relative_folder(initial_path) {
            "Relative folders stay relative to this client. Use a full path to change folders."
        } else {
            "Use full paths on the selected client. Leave a folder blank for the client default."
        },
    ));
    let supports_limits = ui.app.qbit_instances.with_untracked(|rows| {
        rows.iter()
            .find(|row| s_field(row, &["instance_id"]) == ui.client.get_untracked())
            .is_some_and(|row| b_field(&row["capabilities"], &["supports_category_share_limits"]))
    });
    let limits = [
        "ratio_limit",
        "seeding_time_limit",
        "inactive_seeding_time_limit",
    ]
    .map(|field| {
        let value = category[field]
            .as_f64()
            .map(|n| n.to_string())
            .unwrap_or_default();
        d::sig_str(&value)
    });
    let held = s_field(category, &["share_limit_action"]);
    let danger = removal_label(held);
    let action = d::sig_str(if danger.is_some() { "" } else { held });
    let action_opts = category_action_opts(held, edit);
    let mode = d::sig_str(s_field(category, &["share_limits_mode"]));
    if let Some(label) = danger {
        fields.push(d::div_t("banner warn",format!("At the limit, qBittorrent will use “{label}”. Saving keeps that action unless you replace it.")));
    }
    if supports_limits {
        let mut controls = vec![];
        for (label, signal) in [
            "Upload ratio",
            "Seeding time (minutes)",
            "Inactive time (minutes)",
        ]
        .into_iter()
        .zip(limits)
        {
            controls.push(d::labelled_control(
                label,
                d::input_aria(
                    "text",
                    "",
                    if edit { "Unchanged" } else { "Client default" },
                    label,
                    signal,
                    None,
                ),
            ));
        }
        controls.push(d::field_select(
            "When limits apply",
            mode,
            if edit {
                SHARE_LIMITS_MODE_OPTS
            } else {
                NEW_CATEGORY_MODE_OPTS
            },
        ));
        controls.push(d::labelled_control(
            "At the limit",
            d::select_ex(
                "",
                "",
                "At the limit",
                Box::new(move || action.get()),
                Box::new(move |v| action.set(v)),
                Box::new(move || action_opts.clone()),
            ),
        ));
        fields.push(d::details_box("work-disclosure","",d::strong_s("Seeding limits"),vec![
            d::div_s("field-hint","−1 means unlimited. −2 uses the client setting. Leave a limit blank to keep its current value."),
            d::el("two-col",controls)]));
    }
    let error = d::sig_str("");
    fields.push(d::dyn_v(move || {
        let e = ui.conflict.get().unwrap_or_else(|| error.get());
        if e.is_empty() {
            d::empty()
        } else {
            d::div_t("banner warn", e)
        }
    }));
    let original = category.clone();
    fields.push(d::el2("flex wrap g-8",
        d::btn_dis_fn("btn sm primary",if edit {"Save changes"}else{"Create category"},
        Box::new(move || ui.locked() || (edit && ui.conflict.get().is_some()) || name.with(|s|s.trim().is_empty())), "",
        Box::new(move || {
            let nm=name.get_untracked().trim().to_owned();
            if nm.is_empty() {return;}
            ui.conflict.set(None);
            if !edit && ui.data.with_untracked(|v|matches!(v,Some(Ok(rows)) if rows.iter().any(|row|label_name(row).eq_ignore_ascii_case(&nm)))){
                error.set("This category already exists. Cancel and choose Edit to change it.".into());
                return;
            }
            let mut body = match category_payload(
                &ui.client.get_untracked(), &nm, &original, &save.get_untracked(), &download.get_untracked(),
            ) {
                Ok(body) => body,
                Err(reason) => {
                    error.set(reason.to_owned());
                    return;
                }
            };
            if supports_limits {
                let raw=limits.map(|v|v.get_untracked());
                if let Err(reason)=optional_limits(&mut body,[&raw[0],&raw[1],&raw[2]]){
                    error.set(reason.to_owned());return;
                }
                for (key,value) in [("share_limits_mode",mode),("share_limit_action",action)]{
                    if let Some(s)=non_empty(value.get_untracked()){body[key]=json!(s);}
                }
            }
            error.set(String::new());
            ui.submit("POST","/api/v1/transfers/categories".into(),Some(body),"Category saved");
        })),
        d::dyn_v(move || {
            if ui.conflict.get().is_some() {
                d::btn("btn sm", "Discard draft and refresh", move || {
                    ui.draft.set(None);
                    ui.reload(&ui.client.get_untracked(), &ui.tab.get_untracked());
                })
            } else {
                d::btn("btn sm","Cancel",move ||ui.draft.set(None))
            }
        })));
    d::el("subbox stack g-10", fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_intent_keeps_existing_relative_folders_only() {
        let original = json!({"name":"TV", "save_path":"tv/4k", "download_path":"incomplete/tv", "ratio_limit":1.5});
        let edit = category_payload("second", "TV", &original, "tv/4k", "incomplete/tv").unwrap();
        assert_eq!(edit["instance_id"].as_str(), Some("second"));
        assert_eq!(edit["write_mode"].as_str(), Some("edit"));
        assert_eq!(edit["expected_current"]["name"].as_str(), Some("TV"));
        assert_eq!(edit["expected_current"]["ratio_limit"].as_f64(), Some(1.5));
        assert_eq!(edit["save_path"].as_str(), Some("tv/4k"));
        assert_eq!(edit["download_path"].as_str(), Some("incomplete/tv"));
        assert!(category_payload("second", "TV", &original, "movies", "").is_err());
        assert!(category_payload("second", "TV", &original, "tv/4k", "new").is_err());
        assert!(category_payload("second", "TV", &Value::Null, "tv/4k", "").is_err());
        let cleared = category_payload("second", "TV", &original, "", "").unwrap();
        assert_eq!(cleared["download_path_enabled"].as_bool(), Some(false));
        let create = category_payload("second", "TV", &Value::Null, "/data/TV", "").unwrap();
        assert_eq!(create["write_mode"].as_str(), Some("create"));
        assert!(create.get("expected_current").is_none());
        assert!(create.get("download_path_enabled").is_none());
    }

    #[test]
    fn reject_bad_limits_instead_of_saving_a_partial_category() {
        for values in [
            ["NaN", "", ""],
            ["0.5", "1.5", ""],
            ["-0.1", "", ""],
            ["", "", "-3"],
        ] {
            assert!(optional_limits(&mut json!({}), values).is_err());
        }
        let mut data = json!({});
        optional_limits(&mut data, ["0.75", "", "-2"]).unwrap();
        assert_eq!(data["ratio_limit"].as_f64(), Some(0.75));
        assert!(data.get("seeding_time_limit").is_none());
        assert_eq!(data["inactive_seeding_time_limit"].as_i64(), Some(-2));
    }
}
