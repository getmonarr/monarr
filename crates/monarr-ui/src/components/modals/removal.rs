//! One review for a single title or a selection. The server receipt stays
//! private to this dialog and is invalidated on target change or failed use.
use super::*;

fn count(n: usize, singular: &str, plural: &str) -> String {
    format!("{n} {}", if n == 1 { singular } else { plural })
}

fn impact(preview: &Value) -> (usize, AnyView) {
    let items = arr_field(preview, &["items"]);
    let mut total = 0usize;
    let mut bytes = 0u64;
    let mut extras = 0usize;
    let mut rows = vec![];
    for item in items {
        let files = arr_field(item, &["files"]);
        total += files.len();
        extras += item["sidecar_count"].as_u64().unwrap_or(0) as usize;
        let mut paths = vec![];
        for file in files {
            let size = file["size_bytes"].as_u64().unwrap_or(0);
            bytes = bytes.saturating_add(size);
            paths.push(k::div(
                "remove-path",
                vec![
                    k::span("sensitive-text", s_field(file, &["path"]).into()),
                    k::span(
                        "field-hint",
                        if b_field(file, &["safe_to_delete"]) {
                            fmt_bytes(size)
                        } else {
                            "Protected".into()
                        },
                    ),
                ],
            ));
        }
        let title = s_field(item, &["title"]);
        let kind = match s_field(item, &["kind"]) {
            "movie" => "Movie",
            "tv" => "Series",
            _ => "Title",
        };
        let label = format!("{kind} · {title}");
        rows.push(k::div_text("sensitive-text remove-name", label));
        if paths.is_empty() {
            rows.push(k::div_text("field-hint", "No linked files".into()));
        } else {
            rows.extend(paths);
        }
    }
    let mut summary = count(total, "media file", "media files");
    if total > 0 {
        summary.push_str(&format!(" · {}", fmt_bytes(bytes)));
    }
    if extras > 0 {
        summary.push_str(&format!(
            " · {}",
            count(extras, "related file", "related files")
        ));
    }
    let details = if total > 0 || rows.len() > 2 {
        view! {<details class="remove-details">
            <summary>{summary.clone()}</summary>
            <div class="remove-list">{rows}</div>
        </details>}
        .into_any()
    } else {
        k::div_text("field-hint", "No linked files on disk.".into())
    };
    (total, details)
}

// A single, verified, unlinked title has nothing to keep or erase on
// disk. Its explicit removal button is still required. Keep a separate
// acknowledgement for bulk changes, protected titles and linked activity.
fn needs_acknowledgement(preview: &Value, disk: bool) -> bool {
    let [item] = arr_field(preview, &["items"]) else {
        return true;
    };
    disk || s_field(preview, &["disposition"]) != "known_safe"
        || !arr_field(item, &["files"]).is_empty()
        || !arr_field(item, &["linked_transfers"]).is_empty()
        || i_field(item, &["sidecar_count"]) != 0
        || i_field(item, &["protected_file_count"]) != 0
}

#[derive(Clone, Copy)]
struct Review {
    preview: RwSignal<Value>,
    error: RwSignal<String>,
    loading: RwSignal<bool>,
    disk: RwSignal<bool>,
    exclude: RwSignal<bool>,
    confirm: RwSignal<bool>,
    busy: RwSignal<bool>,
    generation: RwSignal<u32>,
}
impl Review {
    fn load(self, app: AppState) {
        if self.busy.get_untracked() {
            return;
        }
        let request = self.generation.get_untracked().wrapping_add(1);
        self.generation.set(request);
        self.disk.set(false);
        self.exclude.set(false);
        self.confirm.set(false);
        self.preview.set(Value::Null);
        self.error.set(String::new());
        let Some(target) = app.delete_target.get_untracked() else {
            return;
        };
        self.loading.set(true);
        spawn_req_res(
            "POST",
            "/api/v1/library/bulk-delete/preview".into(),
            Some(json!({"ids":target.ids})),
            Box::new(move |res| {
                if self.generation.try_get_untracked() != Some(request) {
                    return;
                }
                match res {
                    Ok(p) => self.preview.set(p),
                    Err(_) => self.error.set(
                        "Monarr couldn’t check this selection. Nothing has been removed.".into(),
                    ),
                }
                self.loading.set(false);
            }),
        );
    }

    fn submit(self, app: AppState, ids: &[String]) {
        if !app.can_review_change()
            || self.busy.get_untracked()
            || app
                .delete_target
                .get_untracked()
                .is_none_or(|t| t.ids != ids)
        {
            return;
        }
        let disk = self.disk.get_untracked();
        let exclude = self.exclude.get_untracked();
        let preview = self.preview.get_untracked();
        let dp = parse_delete_preview(
            &preview,
            &self.error.get_untracked(),
            self.loading.get_untracked(),
            ids,
        );
        if dp.execute_disabled(disk)
            || (needs_acknowledgement(&preview, disk) && !self.confirm.get_untracked())
        {
            return;
        }
        let expected = arr_field(&preview, &["items"])
            .iter()
            .map(|i| arr_field(i, &["files"]).len())
            .sum::<usize>();
        if disk && expected == 0 {
            return;
        }
        let n = ids.len();
        let request = self.generation.get_untracked();
        self.busy.set(true);
        self.confirm.set(false);
        let payload = json!({
            "ids": ids.to_vec(),
            "delete_files": disk,
            "add_import_exclusion": exclude,
            "review_digest": dp.review_digest
        });
        spawn_req_res(
            "POST",
            "/api/v1/library/bulk-delete".into(),
            Some(payload),
            Box::new(move |res| {
                if self.busy.try_set(false).is_some()
                    || self.generation.try_get_untracked() != Some(request)
                {
                    return;
                }
                app.trigger_refresh();
                let err = match res {
                    Ok(report) if opt_i_field(&report,&["failed_count"]) == Some(0)
                        && i_field(&report,&["deleted_count"]) == n as i64 => {
                        let results = arr_field(&report,&["results"]);
                        let files = results.iter()
                            .map(|r| i_field(&r["report"], &["files_deleted"]))
                            .sum::<i64>();
                        let missed = disk && files != expected as i64
                            || exclude && (results.len() != n || results.iter()
                                .any(|r| !b_field(&r["report"], &["exclusion_added"])));
                        app.delete_target.set(None);
                        app.detail_target.set(None);
                        if missed {
                            app.toast("warn","Removed from library. Check file and import settings for incomplete changes.");
                        } else if disk {
                            app.toast("ok","Removed from library and deleted files");
                        } else {
                            app.toast("ok", if expected == 0 { "Removed from library." } else { "Removed from library. Files kept." });
                        }
                        return;
                    }
                    Ok(report) => format!("Removed {} of {n}. Review the remaining titles in your library before trying again.", i_field(&report,&["deleted_count"])),
                    Err(_) => "Removal could not be confirmed. Check your library and review the selection again.".into(),
                };
                if app.incognito.get_untracked() {
                    app.toast("warn", &err);
                }
                self.error.set(err);
                self.disk.set(false);
                self.exclude.set(false);
                self.preview.set(Value::Null);
            }),
        );
    }

    fn choice(self, delete: bool, disabled: bool, description: String) -> AnyView {
        let title = if delete { "Delete files" } else { "Keep files" };
        view!{
            <label class="remove-choice">
                <input type="radio" name="removal-mode"
                    prop:checked=move||self.disk.get()==delete
                    disabled=move||disabled||self.busy.get()
                    on:change=move|_|{if !disabled && !self.busy.get_untracked() {self.confirm.set(false);self.disk.set(delete);}} />
                <span><strong>{title}</strong><span class="remove-note">{description}</span></span>
            </label>
        }.into_any()
    }

    fn content(self, app: AppState, ids: &[String]) -> AnyView {
        if self.loading.get() {
            return div_role(
                "field-hint",
                "status",
                vec![k::span("", "Checking linked files and transfers…".into())],
            );
        }
        let preview = self.preview.get();
        let error = self.error.get();
        let dp = parse_delete_preview(&preview, &error, false, ids);
        if !dp.db_only_allowed {
            let message = if !error.is_empty() {
                error
            } else if dp.kind == SafetyVerdictKind::Protected {
                "Removal is locked. Resolve the library protections before trying again.".into()
            } else {
                "Monarr couldn’t verify this selection. Removal is unavailable until the checks pass.".into()
            };
            return div_role(
                "banner warn",
                "alert",
                vec![
                    k::span("", message),
                    k::btn("btn", "Check again", Box::new(move || self.load(app))),
                ],
            );
        }
        let (total, details) = impact(&preview);
        let mut actions = vec![self.choice(false, false, "Leave all files on disk.".into())];
        if total > 0 {
            let desc = if dp.disk_delete_allowed {
                "Permanently erase the linked media and related files. This can’t be undone.".into()
            } else {
                "File deletion is blocked to protect linked files or transfers.".into()
            };
            actions.push(self.choice(true, !dp.disk_delete_allowed, desc));
        }
        let linked = arr_field(&preview, &["items"])
            .iter()
            .any(|i| !arr_field(i, &["linked_transfers"]).is_empty());
        let instructions = match (ids.len() == 1, linked) {
            (true, false) => "Monarr will remove this title and stop monitoring it.",
            (true, true) => {
                "Monarr will stop monitoring this title. Linked transfers will continue."
            }
            (false, false) => "Monarr will remove these titles and stop monitoring them.",
            (false, true) => {
                "Monarr will stop monitoring these titles. Linked transfers will continue."
            }
        };
        let needs_ack = needs_acknowledgement(&preview, false);
        let titles = if ids.len() > 1 {
            let rows = arr_field(&preview, &["items"]);
            let mut names = rows
                .iter()
                .take(3)
                .map(|item| s_field(item, &["title"]))
                .collect::<Vec<_>>()
                .join(" · ");
            if rows.len() > 3 {
                names.push_str(&format!(" and {} more", rows.len() - 3));
            }
            k::div_text("sensitive-text remove-name", names)
        } else {
            sk::empty()
        };
        view!{
            <div class="remove-review">
                {titles}
                <p>{instructions}</p>
                {details}
                {(total > 0).then(|| view! { <fieldset><legend>"What happens to the files?"</legend>{actions}</fieldset> })}
                <label class="remove-check">
                    <input type="checkbox" prop:checked=move||self.exclude.get()
                        disabled=move||self.busy.get()
                        on:change=move|ev|{self.confirm.set(false);self.exclude.set(event_target_checked(&ev));}/>
                    <span><strong>"Prevent automatic re-import"</strong><span class="remove-note">"Skip these titles when syncing import lists."</span></span>
                </label>
                {needs_ack.then(|| view! {<label class="remove-check remove-ack">
                    <input type="checkbox" prop:checked=move||self.confirm.get()
                        disabled=move||self.busy.get()
                        on:change=move|ev|self.confirm.set(event_target_checked(&ev))/>
                    <span>{move||if self.disk.get(){"I understand that the selected files will be permanently deleted."}else if total > 0 {"I understand the files will stay on disk after removal."}else{"I understand the selected titles will be removed from my library."}}</span>
                </label>})}
            </div>
        }.into_any()
    }
}

pub(super) fn dialog(app: AppState) -> AnyView {
    let r = Review {
        preview: dom::sig_null(),
        error: dom::sig_str(""),
        loading: dom::sig_bool(false),
        disk: dom::sig_bool(false),
        exclude: dom::sig_bool(false),
        confirm: dom::sig_bool(false),
        busy: dom::sig_bool(false),
        generation: RwSignal::new(0),
    };
    // Keep an in-flight review alive so a partial result can be read after unmasking.
    k::effect(Box::new(move || {
        if app.incognito.get() && app.delete_target.with_untracked(Option::is_some) {
            r.confirm.set(false);
            if !r.busy.get_untracked() {
                app.delete_target.set(None);
            }
        }
    }));
    k::effect(Box::new(move || {
        let _ = app.delete_target.get();
        r.load(app);
    }));
    k::dyn_v(Box::new(move || {
        if app.incognito.get() {
            return sk::empty();
        }
        let Some(target) = app.delete_target.get() else {
            return sk::empty();
        };
        let ids = target.ids.clone();
        let label = if ids.len() == 1 {
            target.label
        } else {
            count(ids.len(), "title selected", "titles selected")
        };
        let close = move || {
            if !r.busy.get_untracked() {
                app.delete_target.set(None);
            }
        };
        let submit_ids = ids.clone();
        let check = ids.clone();
        let submit=view!{
            <button type="button" class="btn remove-submit" class:danger=move||r.disk.get()
                disabled=move||r.busy.get() || r.preview.with(|preview| {
                    let disk = r.disk.get();
                    parse_delete_preview(preview,&r.error.get(),r.loading.get(),&check).execute_disabled(disk)
                        || (needs_acknowledgement(preview,disk) && !r.confirm.get())
                })
                on:click=move|_|r.submit(app,&submit_ids)>
                {move||if r.busy.get(){"Removing…"}else if r.disk.get(){"Remove and delete files"}else{"Remove from library"}}
            </button>
        }.into_any();
        modal_shell("backdrop confirm-layer","modal-card library-removal","Remove from library",Box::new(close),
            vec![view!{<div><h3>"Remove from library"</h3><div class="remove-subject sensitive-text">{label}</div></div>}.into_any(),
                k::btn_dis("btn sm","Close",Box::new(move||r.busy.get()),"",Box::new(close))],
            vec![k::dyn_v(Box::new(move||r.content(app,&ids)))],
            Some(vec![k::btn_dis("btn","Cancel",Box::new(move||r.busy.get()),"",Box::new(close)),submit]))
    }))
}
