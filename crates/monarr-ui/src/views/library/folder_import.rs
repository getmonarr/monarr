//! A folder scan can affect other media types. Preview it in place and let
//! the person importing decide whether new titles should be monitored.
use super::*;
use crate::api::spawn_req_res;

#[derive(Clone, Copy)]
pub(super) struct FolderImport {
    app: AppState,
    open: RwSignal<bool>,
    busy: RwSignal<bool>,
    sync_settings: RwSignal<bool>,
    monitor_new: RwSignal<bool>,
    report: RwSignal<Value>,
    error: RwSignal<String>,
}

impl FolderImport {
    pub(super) fn new(app: AppState) -> Self {
        Self {
            app,
            open: sig_bool(false),
            busy: sig_bool(false),
            sync_settings: sig_bool(false),
            monitor_new: sig_bool(false),
            report: sig_null(),
            error: sig_str(""),
        }
    }

    pub(super) fn visible(self) -> bool {
        self.open.get()
    }

    pub(super) fn trigger(self, settings: bool) -> AnyView {
        btn_dyn(
            move || if settings { "btn sm" } else { "btn" },
            move || self.busy.get(),
            move || {
                if settings {
                    "Preview folders and external settings"
                } else {
                    "Import folders"
                }
                .into()
            },
            move || {
                if !self.open.get_untracked() || settings != self.sync_settings.get_untracked() {
                    self.sync_settings.set(settings);
                    self.open.set(true);
                    self.scan(true);
                }
                request_animation_frame(move || {
                    if let Some(node) =
                        crate::api::document().get_element_by_id("folder-import-title")
                    {
                        if let Some(el) = node.dyn_ref::<web_sys::HtmlElement>() {
                            let _ = el.focus();
                        }
                        node.scroll_into_view();
                    }
                });
            },
        )
    }

    fn scan(self, preview: bool) {
        if self.busy.get_untracked() {
            return;
        }
        // Each preview starts a new decision. An earlier failed import must
        // never turn monitoring on while a later preview hides the checkbox.
        if preview {
            self.monitor_new.set(false);
        }
        let monitor = !preview
            && self.monitor_new.get_untracked()
            && self.report.with_untracked(|report| {
                b_field(report, &["dry_run"]) && i_field(report, &["fs_added"]) > 0
            });
        self.busy.set(true);
        self.error.set(String::new());
        self.report.set(Value::Null);
        let app = self.app;
        spawn_req_res(
            "POST",
            "/api/v1/library/discover".into(),
            Some(json!({
                "sync_arr": self.sync_settings.get_untracked(),
                "monitor_new": monitor,
                "dry_run": preview,
            })),
            Box::new(move |response| {
                if !preview {
                    // A network error can follow a successful write. Refresh before retrying.
                    app.trigger_refresh();
                }
                if self.busy.try_set(false).is_some() {
                    return;
                }
                match response {
                    Ok(report) if report.get("dry_run").and_then(Value::as_bool) == Some(preview) => self.report.set(report),
                    Ok(_) => self.error.set("Monarr could not confirm the scan result. Review the library before trying again.".into()),
                    Err(e) => self.error.set(if preview {
                        format!("Could not preview the folders. {e}")
                    } else {
                        format!("The import could not be confirmed. Check the library before retrying. {e}")
                    }),
                }
            }),
        );
    }

    pub(super) fn panel(self) -> AnyView {
        show_if(
            move || self.visible(),
            move || {
                let close = move || self.open.set(false);
                let result = dyn_v(move || {
                    let error = self.error.get();
                    if !error.is_empty() {
                        return el2(
                            "stack g-8",
                            div_t("field-hint danger-text sensitive-text", error),
                            btn("btn", "Preview again", move || self.scan(true)),
                        );
                    }
                    self.report.with(|report| {
                    if report.is_null() {
                        return text(if self.busy.get() { "Scanning configured folders…" } else { "Reading the result…" });
                    }
                    let preview = b_field(report, &["dry_run"]);
                    let new = i_field(report, &["fs_added"]);
                    let existing = i_field(report, &["fs_skipped_existing"]);
                    let roots = arr_field(report,&["discovered_roots"]);
                    let issues:Vec<_> = report.get("errors").and_then(Value::as_object).into_iter()
                        .flat_map(|errors| errors.iter())
                        .map(|(name,msg)|div_t("field-hint sensitive-text",format!("{name} · {}",msg.as_str().unwrap_or("Could not scan"))))
                        .collect();
                    let mut rows = vec![strong_t(summary(preview,new,existing))];
                    if !roots.is_empty() {
                        let paths = roots.iter().map(|root| {
                            let path = s_field(root, &["path"]);
                            let line = match root["item_count"].as_u64() {
                                Some(n) => format!("{path} · {n} found"),
                                None => path.to_owned(),
                            };
                            div_t("setup-path sensitive-text", line)
                        }).collect();
                        rows.push(details_box("setup-paths","", text_s(format!("Folders found ({})",roots.len())), paths));
                    } else if new == 0 && existing == 0 {
                        rows.push(div_s("field-hint","Check that Monarr can read your media folders."));
                        let app = self.app;
                        rows.push(btn("btn", "Check folders in Setup", move || app.open_setup(crate::state::SetupTarget::Folders)));
                    }
                    if !issues.is_empty(){
                        rows.push(details_box_open("setup-paths","",true,text_s(format!("Scan problems ({})",issues.len())),issues));
                    }
                    let settings = self.sync_settings.get_untracked();
                    if settings {
                        let profiles = i_field(report, &["ported_profiles"]);
                        rows.push(div_t("field-hint", format!("External quality profiles · {profiles}")));
                    }
                    if preview {
                        if new > 0 {
                            rows.push(checkbox_row("check-row","Allow automatic downloads for new titles",self.monitor_new));
                            rows.push(div_s("field-hint","Leave off to browse your files only. Existing titles keep their monitoring settings."));
                        }
                        let can_apply = new > 0 || existing > 0 || !roots.is_empty() || (settings && i_field(report,&["ported_profiles"]) > 0);
                        let mut actions = vec![];
                        if can_apply {
                            rows.push(div_s("field-hint", "Monarr scans again when you confirm. New files can change these counts."));
                            let label = if settings { "Import folders and settings" } else if new > 0 { "Import to library" } else { "Rescan and update library" };
                            actions.push(btn("btn primary", label, move || self.scan(false)));
                        }
                        actions.push(btn("btn", if can_apply {"Cancel"} else {"Close"}, close));
                        rows.push(el("flex wrap g-8",actions));
                    } else {
                        rows.push(btn("btn","Done", close));
                    }
                    el("stack g-8",rows)
                })
                });
                view! {
                <section class="card stack g-8" aria-labelledby="folder-import-title">
                    <h3 id="folder-import-title" tabindex="-1">
                        {move || if self.report.with(|v| !v.is_null() && !b_field(v,&["dry_run"])) { "Import results" } else { "Import folders" }}
                    </h3>
                    <p class="workspace-description">
                        {move || if self.sync_settings.get() {
                            "All media folders and enabled Lidarr or Readarr settings. Use Migration for Sonarr or Radarr."
                        } else {"All configured media folders, across the whole library. Your files stay where they are."}}
                    </p>
                    <div role="status">{result}</div>
                </section>
            }.into_any()
            },
        )
    }
}

fn summary(preview: bool, new: i64, existing: i64) -> String {
    let noun = if new == 1 { "title" } else { "titles" };
    let action = if preview {
        if new == 0 {
            "No new titles found".into()
        } else {
            format!("{new} new {noun} found")
        }
    } else {
        format!("{new} {noun} added")
    };
    if existing == 0 {
        action
    } else {
        format!("{action} · {existing} existing or skipped")
    }
}
