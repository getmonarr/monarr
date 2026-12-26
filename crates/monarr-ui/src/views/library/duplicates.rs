//! One catalog-level dialog survives poster refreshes and filtering after
//! a move. The client submits only single-use server-reviewed actions.
use super::*;
use crate::state::FetchSeq;

const ENDPOINT: &str = "/api/v1/library/duplicates";

fn delete_pick_aria_label(incognito: bool, item_label: &str) -> String {
    if incognito {
        "Select duplicate file for deletion".to_string()
    } else {
        crate::api::fmt_wrap("Select ", item_label, " for deletion")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Loading,
    Error,
    Compare,
    Move,
    Restore(usize),
    Delete,
    Working,
}

#[derive(Clone, Copy)]
pub(super) struct Review {
    app: AppState,
    mass_edit: RwSignal<bool>,
    target: NodeRef<leptos::html::Dialog>,
    heading: NodeRef<leptos::html::H3>,
    item: RwSignal<String>,
    report: RwSignal<Value>,
    step: RwSignal<Step>,
    selected: RwSignal<BTreeSet<usize>>,
    deleting: RwSignal<BTreeSet<usize>>,
    confirmed: RwSignal<bool>,
    message: RwSignal<String>,
    stop: RwSignal<bool>,
    seq: FetchSeq,
}

fn eligible(row: &Value) -> bool {
    !s_field(row, &["review_digest"]).is_empty() && s_field(row, &["reason"]).is_empty()
}

fn described(file: &Value) -> bool {
    !s_field(file, &["id"]).is_empty()
        && !s_field(file, &["path"]).is_empty()
        && i_field(file, &["bytes"]) > 0
        && !s_field(file, &["resolution"]).is_empty()
}

fn can_delete(row: &Value) -> bool {
    let (file, keep) = (&row["file"], &row["keep"]);
    !s_field(row, &["delete_digest"]).is_empty()
        && s_field(row, &["delete_reason"]).is_empty()
        && described(file)
        && described(keep)
        && file["id"] != keep["id"]
        && file["path"] != keep["path"]
}

fn pair(row: &Value) -> Option<(&Value, &Value)> {
    let files = arr_field(row, &["files"]);
    let find = |key| {
        let id = s_field(row, &[key]);
        files
            .iter()
            .find(|f| !id.is_empty() && s_field(f, &["id"]) == id)
    };
    let (keep, old) = (find("keep_id")?, find("move_id")?);
    (eligible(row)
        && files.len() == 2
        && keep != old
        && ["identical", "target"].contains(&s_field(row, &["match_kind"]))
        && row["lower_resolution"].is_boolean()
        && described(keep)
        && described(old))
    .then_some((keep, old))
}

fn label(row: &Value) -> String {
    let name = s_field(row, &["episode", "edition"]);
    if name.is_empty() {
        "Movie".into()
    } else {
        name.to_string()
    }
}

fn file_line(file: &Value, role: &'static str, class: &'static str) -> AnyView {
    crate::components::dom::el3(
        "dup-file",
        span_t(class, role.into()),
        strong_t(crate::api::sbuf!(
            s_field(file, &["resolution"]),
            " · ",
            fmt_bytes(file["bytes"].as_u64().unwrap_or_default())
        )),
        span_t("dup-path sensitive-text", s_field(file, &["path"]).into()),
    )
}

fn status(message: String) -> AnyView {
    el_role(
        "dup-note",
        "status",
        String::new(),
        false,
        vec![text_s(message)],
    )
}

impl Review {
    pub fn new(app: AppState, mass_edit: RwSignal<bool>) -> Self {
        Self {
            app,
            mass_edit,
            target: NodeRef::new(),
            heading: NodeRef::new(),
            item: sig_str(""),
            report: sig_null(),
            step: RwSignal::new(Step::Loading),
            selected: RwSignal::new(BTreeSet::new()),
            deleting: RwSignal::new(BTreeSet::new()),
            confirmed: sig_bool(false),
            message: sig_str(""),
            stop: sig_bool(false),
            seq: FetchSeq::new(),
        }
    }

    pub fn compact_button(
        self,
        item: &Value,
        duplicates: bool,
        label: String,
        tip: String,
    ) -> AnyView {
        if self.mass_edit.get() {
            return empty();
        }
        let id = s_field(item, &["id"]).to_owned();
        let action = if duplicates {
            "Review duplicates"
        } else {
            "View recovery"
        };
        let aria = if self.app.incognito.get() {
            action.into()
        } else {
            crate::api::sbuf!(action, " for ", s_field(item, &["title"]))
        };
        view! {
            <button type="button" class="btn xs duplicate-open qual-dup-btn"
                title=tip aria-label=aria
                on:click=move |ev|{
                    ev.stop_propagation();
                    if let Some(d)=self.target.get_untracked() {
                        if d.show_modal().is_ok() {
                            self.item.set(id.clone());
                            self.message.set(String::new());
                            self.load();
                        }
                    }
                }>{label}</button>
        }
        .into_any()
    }

    fn load(self) {
        let page = self
            .report
            .with_untracked(|v| v["page"].as_u64().unwrap_or_default());
        self.load_page(page);
    }

    fn load_page(self, page: u64) {
        let fetch = self.seq.next();
        let id = self.item.get_untracked();
        let mut request = json!({"action":"review","item_id":id});
        if page > 0 {
            request["page"] = json!(page);
        }
        self.selected.update(BTreeSet::clear);
        self.deleting.update(BTreeSet::clear);
        self.confirmed.set(false);
        self.report.set(Value::Null);
        self.step.set(Step::Loading);
        self.focus();
        crate::api::spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(request),
            Box::new(move |result| {
                if !self.seq.is_current(fetch) {
                    return;
                }
                match result {
                    Ok(v)
                        if s_field(&v, &["item_id"]) == id
                            && v["groups"].is_array()
                            && v["recycled"].is_array() =>
                    {
                        self.report.set(v);
                        self.step.set(Step::Compare);
                    }
                    _ => self.step.set(Step::Error),
                }
            }),
        );
    }

    fn focus(self) {
        if let Some(h) = self.heading.get_untracked() {
            let _ = h.focus();
        }
    }

    fn close(self) {
        if self.step.get_untracked() == Step::Working {
            self.stop.set(true);
            return;
        }
        self.seq.invalidate();
        if let Some(d) = self.target.get_untracked() {
            d.close();
        }
        self.report.set(Value::Null);
        self.step.set(Step::Loading);
    }

    fn show(self, step: Step) {
        self.confirmed.set(false);
        self.message.set(String::new());
        self.step.set(step);
        self.focus();
    }

    pub fn dialog(self) -> AnyView {
        let target = self.target;
        let heading = self.heading;
        view!{
            <dialog class="modal-card duplicate-review" node_ref=target aria-labelledby="duplicate-heading"
                on:cancel=move|ev:web_sys::Event|{ev.prevent_default();self.close();}
                on:keydown=move|ev|ev.stop_propagation()>
                <div class="modal-head">
                    <div>
                        <h3 id="duplicate-heading" tabindex="-1" node_ref=heading>{move || match self.step.get(){
                            Step::Move=>"Confirm move",Step::Restore(_)=>"Restore file",Step::Delete=>"Confirm permanent deletion",Step::Working=>"Checking files",_=>"Review duplicates"
                        }}</h3>
                        <div class="sensitive-text">{move|| self.report.with(|v|s_field(v,&["title"]).to_string())}</div>
                    </div>
                    {btn_dyn(||"btn sm",move||self.step.get()==Step::Working && self.stop.get(),
                        move||if self.step.get()==Step::Working {"Stop after this file".into()}else{"Close".into()},move||self.close())}
                </div>
                {dyn_v(move||{
                    let step=self.step.get();
                    if step==Step::Working {
                        return crate::components::dom::el1("modal-body", view!{<div role="status">{move||self.message.get()}</div>}.into_any());
                    }
                    let mut body=Vec::new();
                    if !self.message.get().is_empty(){body.push(status(self.message.get()));}
                    let footer=match step {
                        Step::Error=>{
                            body.push(status("Couldn’t load the review. Check your connection and try again.".into()));
                            btn("btn","Retry",move||self.load())
                        },
                        Step::Loading=>{body.push(status("Checking copies…".into())); empty()},
                        _ if self.app.incognito.get()=>{
                            body.push(status("Privacy mask is on. Turn it off to check titles and paths before making changes.".into()));
                            empty()
                        },
                        _=>self.report.with(|v|self.content(v,step,&mut body)),
                    };
                    vec![el("modal-body",body),crate::components::dom::el1("modal-foot", footer)].into_any()
                })}
            </dialog>
        }.into_any()
    }

    fn comparison(self, index: usize, row: &Value, confirm: bool) -> AnyView {
        let Some((keep, old)) = pair(row) else {
            let reason = s_field(row, &["reason"]);
            let mut content = vec![
                strong_t(label(row)),
                div_t(
                    "field-hint",
                    if reason.is_empty() {
                        "Incomplete comparison. Keep all copies.".into()
                    } else {
                        reason.into()
                    },
                ),
            ];
            for file in arr_field(row, &["files"]) {
                content.push(file_line(file, "Protected", "badge"));
            }
            return el("dup-group", content);
        };
        let heading = if confirm {
            strong_cls("sensitive-text", label(row))
        } else {
            let item_lbl = label(row);
            view!{
                <label class="dup-pick">
                    <input type="checkbox" disabled=move||!self.deleting.with(BTreeSet::is_empty) prop:checked=move||self.selected.with(|s|s.contains(&index))
                        on:change=move |ev|self.selected.update(|s|{
                            if event_target_checked(&ev){s.insert(index);}else{s.remove(&index);}
                        })/>
                    <span class="sensitive-text">{item_lbl}</span>
                </label>
            }.into_any()
        };
        let note = if b_field(row, &["lower_resolution"]) {
            crate::components::dom::span_s("badge warn", "Keeps lower resolution")
        } else if s_field(row, &["match_kind"]) == "identical" {
            crate::components::dom::span_s("badge info", "Matching checksums")
        } else {
            crate::components::dom::span_s("badge info", "Matches target")
        };
        crate::components::dom::el2(
            "dup-group",
            crate::components::dom::el2("dup-line", heading, note),
            crate::components::dom::el2(
                "dup-pair",
                file_line(keep, "Keep", "badge ok"),
                file_line(old, "To recovery", "badge warn"),
            ),
        )
    }

    fn recovery_row(self, index: usize, row: &Value, confirm: bool) -> AnyView {
        let mut line = vec![];
        let deletable = can_delete(row);
        if confirm || !deletable {
            line.push(strong_cls("sensitive-text", label(row)));
        } else {
            let item_lbl = label(row);
            let aria_lbl = item_lbl.clone();
            let app = self.app;
            line.push(view!{
                <label class="dup-pick">
                    <input type="checkbox" aria-label=move||delete_pick_aria_label(app.incognito.get(), &aria_lbl)
                        disabled=move||!self.selected.with(BTreeSet::is_empty)
                        prop:checked=move||self.deleting.with(|s|s.contains(&index))
                        on:change=move|ev|self.deleting.update(|s|{
                            if event_target_checked(&ev){s.insert(index);}else{s.remove(&index);}
                        })/>
                    <span class="sensitive-text">{item_lbl}</span>
                </label>
            }.into_any());
        }
        if !confirm && eligible(row) && described(&row["file"]) {
            line.push(btn("btn", "Restore", move || {
                self.show(Step::Restore(index))
            }));
        }
        if confirm && b_field(row, &["lower_resolution"]) {
            line.push(crate::components::dom::span_s(
                "badge warn",
                "Keeps lower resolution",
            ));
        }
        let mut content = vec![el("dup-line", line)];
        let original = if confirm {
            file_line(&row["file"], "Delete", "badge danger")
        } else {
            file_line(&row["file"], "In recovery", "badge info")
        };
        if deletable {
            content.push(crate::components::dom::el2(
                "dup-pair",
                file_line(&row["keep"], "Keep", "badge ok"),
                original,
            ));
        } else {
            content.push(original);
            let reason = s_field(row, &["delete_reason"]);
            if !reason.is_empty() && reason != s_field(row, &["reason"]) {
                content.push(div_t("field-hint", reason.into()));
            }
        }
        if !confirm && !eligible(row) {
            content.push(div_t("field-hint", s_field(row, &["reason"]).into()));
        }
        el("dup-group", content)
    }

    fn selection_footer(self, movable: bool) -> AnyView {
        dyn_v(move || {
            let deleting = self.deleting.with(BTreeSet::len);
            if deleting > 0 {
                return vec![
                    el_role(
                        "",
                        "status",
                        String::new(),
                        false,
                        vec![text_s(crate::api::fmt_suf(
                            &deleting,
                            " selected for deletion",
                        ))],
                    ),
                    btn("btn", "Clear selection", move || {
                        self.deleting.update(BTreeSet::clear)
                    }),
                    btn("btn warning", "Review deletion", move || {
                        self.show(Step::Delete)
                    }),
                ]
                .into_any();
            }
            if !movable {
                return empty();
            }
            vec![
                el_role(
                    "",
                    "status",
                    String::new(),
                    false,
                    vec![span_dyn(
                        "",
                        Box::new(move || {
                            crate::api::fmt_suf(&self.selected.with(BTreeSet::len), " selected")
                        }),
                    )],
                ),
                btn_dis_fn(
                    "btn primary",
                    "Review selection",
                    Box::new(move || self.selected.with(BTreeSet::is_empty)),
                    "",
                    Box::new(move || self.show(Step::Move)),
                ),
            ]
            .into_any()
        })
    }

    fn content(self, v: &Value, step: Step, body: &mut Vec<AnyView>) -> AnyView {
        let rows = arr_field(v, &["groups"]);
        let recycled = arr_field(v, &["recycled"]);
        let target = i_field(v, &["target_resolution"]);
        let back = || btn("btn", "Back", move || self.show(Step::Compare));
        if step == Step::Delete {
            let selected = self.deleting.get_untracked();
            let count = selected.len();
            let files = if count == 1 { "file" } else { "files" };
            let bytes = selected.iter().fold(0u64, |sum, &i| {
                sum.saturating_add(recycled[i]["file"]["bytes"].as_u64().unwrap_or_default())
            });
            body.push(strong_t(crate::api::sbuf!(
                "Remove ",
                count,
                " ",
                files,
                " from recovery · ",
                fmt_bytes(bytes),
                " in total"
            )));
            body.push(crate::components::dom::p_s("field-hint", "Only the recovery copies marked Delete will be erased. Check the original paths below. Snapshots may delay or reduce the space you regain."));
            for i in selected {
                body.push(self.recovery_row(i, &recycled[i], true));
            }
            body.push(
                view! {
                    <label class="dup-pick dup-ack">
                        <input type="checkbox" prop:checked=move||self.confirmed.get()
                            on:change=move|ev|self.confirmed.set(event_target_checked(&ev))/>
                        <span>"I understand that deleted files cannot be restored."</span>
                    </label>
                }
                .into_any(),
            );
            return vec![
                back(),
                btn_dyn(
                    || "btn danger",
                    move || !self.confirmed.get(),
                    move || crate::api::sbuf!("Permanently delete ", count, " ", files),
                    move || self.apply(),
                ),
            ]
            .into_any();
        }
        if let Step::Restore(i) = step {
            let row = &recycled[i];
            body.push(crate::components::dom::p_s("", "This file will return to its original path. Existing files will never be overwritten."));
            body.push(crate::components::dom::el2(
                "dup-group",
                strong_t(label(row)),
                file_line(&row["file"], "Restore", "badge info"),
            ));
            return vec![
                back(),
                btn("btn primary", "Restore file", move || self.apply()),
            ]
            .into_any();
        }
        if step == Step::Move {
            let selected = self.selected.get_untracked();
            let mut lower = 0;
            let mut bytes = 0u64;
            for &i in &selected {
                if let Some((_, old)) = pair(&rows[i]) {
                    bytes = bytes.saturating_add(old["bytes"].as_u64().unwrap_or_default());
                    lower += usize::from(b_field(&rows[i], &["lower_resolution"]));
                }
            }
            body.push(strong_t(crate::api::fmt_suf(
                &fmt_bytes(bytes),
                " will move out of the library. Recovery still uses this space.",
            )));
            if lower > 0 {
                body.push(div_t(
                    "banner warn",
                    crate::api::sbuf!(
                        "Keeping the ",
                        target,
                        "p target means lower resolution for ",
                        lower,
                        " of ",
                        selected.len(),
                        " selections."
                    ),
                ));
            }
            body.push(crate::components::dom::p_s("field-hint", "Monarr checks playback, transfers, checksums and tracks before each move. You can restore files here or use the In recovery filter."));
            for &i in &selected {
                body.push(self.comparison(i, &rows[i], true));
            }
            let count = selected.len();
            return vec![
                back(),
                btn_s(
                    "btn primary",
                    crate::api::sbuf!(
                        "Move ",
                        count,
                        if count == 1 {
                            " file to recovery"
                        } else {
                            " files to recovery"
                        }
                    ),
                    move || self.apply(),
                ),
            ]
            .into_any();
        }
        let pages = v["pages"].as_u64().unwrap_or(1);
        if pages > 1 {
            let page = v["page"].as_u64().unwrap_or_default().min(pages - 1);
            let has_selection = move || {
                !self.selected.with(BTreeSet::is_empty) || !self.deleting.with(BTreeSet::is_empty)
            };
            body.push(crate::components::dom::el3(
                "dup-line",
                btn_dis_fn(
                    "btn",
                    "Previous",
                    Box::new(move || page == 0 || has_selection()),
                    "",
                    Box::new(move || self.load_page(page.saturating_sub(1))),
                ),
                strong_t(crate::api::sbuf!("Page ", page + 1, " of ", pages)),
                btn_dis_fn(
                    "btn",
                    "Next",
                    Box::new(move || page + 1 >= pages || has_selection()),
                    "",
                    Box::new(move || self.load_page(page + 1)),
                ),
            ));
            body.push(crate::components::dom::div_s("field-hint", "Selections apply to this page only. Finish or clear your selection to change pages."));
        }
        if !recycled.is_empty() {
            body.push(h3_t(
                "",
                crate::api::fmt_pre("In recovery · ", &recycled.len()),
            ));
            let choices: BTreeSet<_> = recycled
                .iter()
                .enumerate()
                .filter_map(|(i, row)| can_delete(row).then_some(i))
                .collect();
            let count = choices.len();
            if count > 0 {
                body.push(crate::components::dom::p_s("field-hint", "To free space, select recovery copies for permanent deletion. Check the original paths and the files you’ll keep. You’ll confirm before anything is erased."));
            }
            if count > 1 {
                body.push(crate::components::dom::el1(
                    "dup-line",
                    btn_dyn(
                        || "btn sm",
                        move || !self.selected.with(BTreeSet::is_empty),
                        move || crate::api::fmt_wrap("Select ", &count, " eligible for deletion"),
                        move || self.deleting.set(choices.clone()),
                    ),
                ));
            }
            for (index, row) in recycled.iter().enumerate() {
                body.push(self.recovery_row(index, row, false));
            }
        }
        if rows.is_empty() {
            if recycled.is_empty() {
                body.push(status(
                    "No duplicate groups or recovery files remain for this title.".into(),
                ));
            }
            return self.selection_footer(false);
        }
        let choices: BTreeSet<_> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| pair(r).map(|_| i))
            .collect();
        let n = choices.len();
        body.push(strong_t(crate::api::sbuf!(
            n,
            " eligible · ",
            rows.len() - n,
            " protected · ",
            target,
            "p target"
        )));
        if n > 0 {
            body.push(crate::components::dom::p_s("field-hint", "Compare the two copies before choosing. Recovery removes a file from the library and keeps it on disk. Torrents and automation settings stay unchanged."));
            if n > 1 {
                body.push(crate::components::dom::el2(
                    "dup-line",
                    btn_dis_fn(
                        "btn sm",
                        "Select all eligible",
                        Box::new(move || !self.deleting.with(BTreeSet::is_empty)),
                        "",
                        Box::new(move || self.selected.set(choices.clone())),
                    ),
                    btn("btn sm", "Clear selection", move || {
                        self.selected.update(BTreeSet::clear);
                        self.deleting.update(BTreeSet::clear);
                    }),
                ));
            }
        }
        for (i, row) in rows.iter().enumerate() {
            body.push(self.comparison(i, row, false));
        }
        self.selection_footer(n > 0)
    }

    fn apply(self) {
        if self.app.incognito.get_untracked() {
            return;
        }
        let step = self.step.get_untracked();
        let action = match step {
            Step::Move => "move",
            Step::Restore(_) => "restore",
            Step::Delete if self.confirmed.get_untracked() => "delete",
            _ => return,
        };
        let digest = if step == Step::Delete {
            "delete_digest"
        } else {
            "review_digest"
        };
        let mut jobs = Vec::new();
        let item = self.item.get_untracked();
        self.report.with_untracked(|v| {
            let mut add = |row: &Value, file: &Value| {
                jobs.push((
                    s_field(file, &["id"]).to_owned(),
                    s_field(row, &[digest]).to_owned(),
                    label(row),
                    file["bytes"].as_u64(),
                ));
            };
            match step {
                Step::Move => {
                    for index in self.selected.get_untracked() {
                        let row = &arr_field(v, &["groups"])[index];
                        if let Some((_, old)) = pair(row) {
                            add(row, old);
                        }
                    }
                }
                Step::Restore(index) => {
                    let row = &arr_field(v, &["recycled"])[index];
                    if eligible(row) {
                        add(row, &row["file"]);
                    }
                }
                Step::Delete => {
                    for index in self.deleting.get_untracked() {
                        let row = &arr_field(v, &["recycled"])[index];
                        if can_delete(row) {
                            add(row, &row["file"]);
                        }
                    }
                }
                _ => {}
            }
        });
        if jobs.is_empty()
            || (step == Step::Delete && jobs.len() != self.deleting.with_untracked(BTreeSet::len))
        {
            return;
        }
        self.stop.set(false);
        self.show(Step::Working);
        let seq = self.seq.next();
        spawn_local(async move {
            let total = jobs.len();
            let mut done = 0;
            let mut note = String::new();
            let mut deleted_bytes = 0u64;
            for (file, token, title, bytes) in jobs {
                if !self.seq.is_current(seq) {
                    return;
                }
                if self.stop.get_untracked() || self.app.incognito.get_untracked() {
                    note = "Stopped before the next file.".into();
                    break;
                }
                self.message.set(crate::api::sbuf!(
                    "Checking ",
                    title,
                    " · ",
                    done + 1,
                    " of ",
                    total,
                    ". Large files can take a few minutes."
                ));
                let mut request =
                    json!({"action":action,"item_id":item,"file_id":file,"review_digest":token});
                if step == Step::Delete {
                    request["confirm_permanent"] = json!(true);
                }
                let result = api_post(ENDPOINT, request).await;
                if !self.seq.is_current(seq) {
                    return;
                }
                match result {
                    Ok(v)
                        if s_field(&v, &["item_id"]) == item
                            && s_field(&v, &["action"]) == action
                            && s_field(&v, &["file_id"]) == file
                            && b_field(&v, &["completed"])
                            && (step != Step::Delete || v["deleted_bytes"].as_u64() == bytes) =>
                    {
                        deleted_bytes = deleted_bytes
                            .saturating_add(v["deleted_bytes"].as_u64().unwrap_or_default());
                        done += 1
                    }
                    Ok(v) if v["completed"].as_bool() == Some(false) => {
                        note = crate::api::fmt_wrap(
                            "Stopped at ",
                            &title,
                            ". A final file, playback or transfer check blocked the change.",
                        );
                        break;
                    }
                    Err(e) if e.status == 409 => {
                        note = crate::api::fmt_wrap(
                            "Stopped at ",
                            &title,
                            ". This review changed or expired. Check the new comparison.",
                        );
                        break;
                    }
                    _ => {
                        note = crate::api::fmt_wrap(
                            "Couldn’t confirm ",
                            &title,
                            ". Check the refreshed list and recovery before trying again.",
                        );
                        break;
                    }
                }
            }
            let result = match step {
                Step::Delete => crate::api::sbuf!(
                    "Permanently deleted · ",
                    done,
                    " of ",
                    total,
                    " · ",
                    fmt_bytes(deleted_bytes)
                ),
                Step::Restore(_) => crate::api::sbuf!("Restored · ", done, " of ", total),
                _ => crate::api::sbuf!("Moved to recovery · ", done, " of ", total),
            };
            self.message.set(crate::api::sbuf!(result, ". ", note));
            self.app.trigger_refresh();
            self.load();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deletion_needs_a_distinct_kept_file_and_a_separate_review() {
        let mut row = json!({"file":{"id":"b","path":"old","bytes":20,"resolution":"1080p"},
            "keep":{"id":"a","path":"new","bytes":10,"resolution":"720p"},"review_digest":"restore"});
        assert!(!can_delete(&row));
        row["delete_digest"] = json!("delete");
        assert!(can_delete(&row));
        row["delete_reason"] = json!("held");
        assert!(!can_delete(&row));
        row["delete_reason"] = json!("");
        row["keep"]["path"] = json!("old");
        assert!(!can_delete(&row));
        row["keep"] = Value::Null;
        assert!(!can_delete(&row));
    }

    #[test]
    fn incomplete_or_protected_previews_cannot_be_selected() {
        let mut row = json!({"review_digest":"ok","keep_id":"a","move_id":"b","match_kind":"target","lower_resolution":true,
            "files":[{"id":"b","path":"old","bytes":20,"resolution":"1080p"},{"id":"a","path":"new","bytes":10,"resolution":"720p"}]});
        assert_eq!(s_field(pair(&row).unwrap().0, &["id"]), "a");
        for (key, value) in [
            ("reason", json!("held")),
            ("review_digest", Value::Null),
            ("keep_id", json!("b")),
            ("lower_resolution", Value::Null),
        ] {
            let before = row[key].clone();
            row[key] = value;
            assert!(pair(&row).is_none());
            row[key] = before;
        }
    }

    #[test]
    fn incognito_redacts_duplicate_checkbox_aria_label() {
        assert_eq!(
            delete_pick_aria_label(false, "Severance.S02E01.2160p"),
            "Select Severance.S02E01.2160p for deletion"
        );
        assert_eq!(
            delete_pick_aria_label(true, "Severance.S02E01.2160p"),
            "Select duplicate file for deletion"
        );
    }
}
