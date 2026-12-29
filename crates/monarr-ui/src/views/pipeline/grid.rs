use super::*;
use columns::Layout;
use metrics::cell_text;

pub(super) fn sync_scroll_cue(table: &web_sys::Element) {
    let Some(parent) = table.parent_element() else {
        return;
    };
    let sw = table.scroll_width();
    let cw = table.client_width();
    let sl = table.scroll_left();
    let has_x = sw > cw + 1;
    let can_right = has_x && sl + cw < sw - 1;
    let can_left = has_x && sl > 1;
    let set_flag = |attr: &str, on: bool| {
        if on {
            let _ = parent.set_attribute(attr, "1");
        } else {
            let _ = parent.remove_attribute(attr);
        }
    };
    set_flag("data-x-overflow", has_x);
    set_flag("data-x-right", can_right);
    set_flag("data-x-left", can_left);
}

/// Safari closes a popover on the release of the press that opened it, so a
/// right-click opens the column chooser once the mouse button is up.
fn open_after_release(button: web_sys::HtmlElement, held: bool) {
    if !held {
        button.click();
        return;
    }
    let open = Closure::once_into_js(move || button.click());
    let once = web_sys::AddEventListenerOptions::new();
    once.set_once(true);
    let _ = crate::api::window().add_event_listener_with_callback_and_add_event_listener_options(
        "mouseup",
        open.unchecked_ref(),
        &once,
    );
}

#[derive(Clone, Copy)]
pub(super) struct Queue {
    pub(super) app: AppState,
    pub(super) feed: TransferFeed,
    pub(super) rows: Memo<Vec<Arc<TransferRow>>>,
    pub(super) by_key: Memo<HashMap<String, Arc<TransferRow>>>,
    pub(super) layout: Layout,
    pub(super) scroll: RwSignal<f64>,
    pub(super) selection: RwSignal<BTreeSet<String>>,
    pub(super) focus: RwSignal<Option<String>>,
    pub(super) inspector: inspection::Inspector,
}

fn cell(row: &TransferRow, id: &'static str, incog: bool) -> AnyView {
    let text = cell_text(row, id);
    let mut title = text.clone();
    let sensitive_tip = matches!(
        id,
        "name"
            | "tags"
            | "state"
            | "tracker"
            | "tracker_status"
            | "hash"
            | "category"
            | "save_path"
            | "instance"
            | "ratio"
            | "uploaded"
    );
    let class;
    let content = match id {
        "name" => {
            class = "queue-name";
            let mut icons = Vec::new();
            if row.is_private {
                icons.push(d::span_kids_title(
                    "queue-private",
                    "Private torrent".into(),
                    vec![sk::icon(IconKind::Lock, 13)],
                ));
            }
            icons.push(d::span_t("trunc sensitive-text", text));
            icons.extend(row.verification.badge());
            d::el("flex g-6", icons)
        }
        "tags" => {
            class = "queue-tags sensitive-text";
            let mut labels = row
                .visible_tags()
                .map(|tag| d::span_t("trunc", tag.into()))
                .collect::<Vec<_>>();
            if labels.len() > 1 {
                labels.push(d::span_t(
                    "queue-more",
                    crate::api::sbuf!("+", labels.len() - 1),
                ));
            }
            let mut has_job = false;
            for job in row.jobs() {
                has_job = true;
                if title == "—" {
                    title.clear();
                } else {
                    title.push('\n');
                }
                title.push_str("Job ID · ");
                title.push_str(job);
            }
            if has_job {
                labels.push(crate::components::dom::span_s("queue-job", "ID"));
            }
            d::el("flex g-6", labels)
        }
        "category" if row.category.trim().is_empty() => {
            class = "muted";
            d::span_t("", text)
        }
        "state" => {
            class = "queue-state";
            for hint in [&row.client_state, &row.tracker_status] {
                if !hint.is_empty() && *hint != text {
                    title.push_str(" · ");
                    title.push_str(hint);
                }
            }
            let (tone, icon, _) = transfer_status_visual(&row.state, &row.client_state);
            view! { <span data-tone=tone>{sk::icon(icon, 14)}<span class="trunc">{text}</span></span> }.into_any()
        }
        "progress" => {
            class = "queue-progress";
            let fill = match transfer_bucket(&row.state, &row.client_state) {
                TransferBucket::Error => "progress-fill danger",
                TransferBucket::StalledDl => "progress-fill warn",
                _ if row.pct >= 100.0 => "progress-fill ok",
                _ => "progress-fill",
            };
            crate::components::dom::el2(
                "flex g-6",
                d::progress_track(fill, row.pct),
                d::span_t("", text),
            )
        }
        _ => {
            class = match id {
                "tracker" | "tracker_status" | "hash" | "category" | "save_path" | "instance" => {
                    "sensitive-text"
                }
                "backend" | "client_state" | "private" => "",
                "down" if row.dl > 0 => "queue-number queue-down",
                "up" if row.ul > 0 => "queue-number queue-up",
                "ratio" | "uploaded" => "queue-number sensitive-text",
                _ if text == "—" || (id == "up" || id == "down") => "queue-number muted",
                _ => "queue-number",
            };
            d::span_t("", text)
        }
    };
    let title_attr = if sensitive_tip && incog {
        None
    } else {
        Some(title)
    };
    view! { <td class=class data-col=id title=title_attr>{content}</td> }.into_any()
}

impl Queue {
    #[inline(never)]
    fn controls(self, key: String, hash: String) -> AnyView {
        let pause_key = key.clone();
        let inspect = hash.clone();
        let globe_key = key.clone();
        let globe = hash.clone();
        let paused = Memo::new(move |_| {
            self.by_key.with(|rows| {
                rows.get(&pause_key).is_some_and(|r| {
                    transfer_bucket(&r.state, &r.client_state) == TransferBucket::Paused
                })
            })
        });
        let busy = hk::sig_bool(false);
        let toggle = d::dyn_v(move || {
            let h = hash.clone();
            let (action, label) = if paused.get() {
                ("resume", "Resume")
            } else {
                ("pause", "Pause")
            };
            pk::btn_stop(
                "btn sm",
                label,
                Box::new(move || busy.get()),
                Box::new(move || {
                    spawn_transfer_control(
                        self.app,
                        h.clone(),
                        action,
                        crate::api::sbuf!("Transfer ", action, "d"),
                        None,
                        Some(busy),
                        Some(self.feed),
                        None,
                    );
                }),
            )
        });
        crate::components::dom::el3(
            "queue-controls",
            pk::btn_stop(
                "btn sm",
                "Inspect",
                Box::new(|| false),
                Box::new(move || {
                    self.focus.set(Some(key.clone()));
                    self.inspector.open(inspect.clone(), "general");
                }),
            ),
            toggle,
            d::show_if(
                move || {
                    self.by_key.with(|rows| {
                        rows.get(&globe_key)
                            .is_some_and(|r| inspection::supports_globe(&r.backend, &r.hash))
                    })
                },
                move || {
                    let target = globe.clone();
                    pk::btn_stop(
                        "btn sm",
                        "Globe",
                        Box::new(|| false),
                        Box::new(move || {
                            self.app.globe_hash_filter.set(Some(target.clone()));
                            self.app.navigate(Route::Globe);
                        }),
                    )
                },
            ),
        )
    }

    // Focus follows the (client, hash) key. No per-torrent requests are needed
    // to browse the list or see the live summary with the arrow keys.
    pub(super) fn details(self) -> AnyView {
        // Keep focus on the shortcuts as rates change, but update them if the client changes.
        let target = Memo::new(move |_| {
            if self.layout.cards.get() {
                return None;
            }
            let key = self.focus.get()?;
            self.by_key.with(|rows| {
                rows.get(&key)
                    .map(|r| (key, r.hash.clone(), r.backend.clone()))
            })
        });
        d::dyn_v(move || {
            let Some((key, hash, backend)) = target.get() else {
                return d::empty();
            };
            let controls = self.controls(key.clone(), hash.clone());
            let mut tabs = vec![controls];
            for (id, title) in [
                ("files", "Files"),
                ("trackers", "Trackers"),
                ("peers", "Peers"),
                ("limits", "Limits"),
            ] {
                if !inspection::supports_tab(&backend, id) {
                    continue;
                }
                let hash = hash.clone();
                tabs.push(d::btn("btn sm ghost", title, move || {
                    self.inspector.open(hash.clone(), id)
                }));
            }
            let summary = d::dyn_v(move || {
                self.by_key.with(|rows| {
                    let Some(row) = rows.get(&key) else {
                        return d::empty();
                    };
                    let mut fields = vec![d::span_t(
                        "queue-full-name sensitive-text",
                        row.name.clone(),
                    )];
                    if !row.verification.description().is_empty() {
                        fields.push(d::span_t(
                            "queue-proof-detail",
                            row.verification.description().into(),
                        ));
                    }
                    for job in row.jobs() {
                        fields.push(crate::components::dom::el2(
                            "queue-stat",
                            crate::components::dom::span_s("", "Job ID"),
                            d::span_t("sensitive-text mono", job.into()),
                        ));
                    }
                    for id in [
                        "size",
                        "downloaded",
                        "uploaded",
                        "ratio",
                        "seed_time",
                        "availability",
                        "last_active",
                        "tracker",
                        "category",
                        "tags",
                        "save_path",
                        "instance",
                        "tracker_status",
                    ] {
                        let value = cell_text(row, id);
                        if value != "—" {
                            fields.push(crate::components::dom::el2(
                                "queue-stat",
                                d::span_t("", columns::label(id).into()),
                                d::span_t("sensitive-text", value),
                            ));
                        }
                    }
                    d::el("queue-stats", fields)
                })
            });
            view! {
                <section class="queue-details" aria-label="Transfer details">
                    <div class="queue-shortcuts">
                        {tabs}
                        <button class="btn sm ghost" type="button" aria-label="Close details"
                            on:click=move |_| self.focus.set(None)>{sk::icon(IconKind::Close, 16)}</button>
                    </div>
                    {summary}
                </section>
            }.into_any()
        })
    }

    fn row(self, key: String, hash: String) -> AnyView {
        let checked = key.clone();
        let picked = key.clone();
        let check = d::td_stop(d::checkbox_aria(
            "Select transfer".into(),
            Box::new(move || self.selection.with(|s| s.contains(&checked))),
            Box::new(move |on| {
                self.selection.update(|s| {
                    if on {
                        s.insert(picked.clone());
                    } else {
                        s.remove(&picked);
                    }
                })
            }),
        ));
        let lookup = key.clone();
        let row = Memo::new(move |_| self.by_key.with(|m| m.get(&lookup).cloned()));
        let cells = move || {
            row.with(|item| {
                let Some(r) = item else { return Vec::new() };
                if self.layout.cards.get() {
                    return vec![
                        d::td_v(
                            "",
                            render_transfer_name_cell(
                                r,
                                self.app.qbit_instances.with(Vec::len) > 1,
                            ),
                        ),
                        d::td_v("", render_transfer_state_cell(r)),
                        d::td_v("", render_transfer_progress_cell(r)),
                        d::td_v(
                            "queue-mobile-rates",
                            crate::components::dom::el3(
                                "flex",
                                d::span_t("", fmt_bytes(r.total_bytes)),
                                d::span_t("queue-down", crate::api::sbuf!("↓ ", fmt_speed(r.dl))),
                                d::span_t("queue-up", crate::api::sbuf!("↑ ", fmt_speed(r.ul))),
                            ),
                        ),
                    ];
                }
                let incog = self.app.incognito.get();
                self.layout
                    .visible
                    .with(|ids| ids.iter().map(|id| cell(r, id, incog)).collect())
            })
        };
        let control_key = key.clone();
        let control_hash = hash.clone();
        let controls = d::show_if(
            move || self.layout.cards.get(),
            move || d::td_stop(self.controls(control_key.clone(), control_hash.clone())),
        );
        let selected = key.clone();
        let focused = key.clone();
        view! {
            <tr class="clickable"
                class:row-selected=move || self.selection.with(|s| s.contains(&selected))
                class:row-focused=move || self.focus.with(|k| k.as_ref() == Some(&focused))
                on:click=move |ev| {
                    self.focus.set(Some(key.clone()));
                    if self.layout.cards.get_untracked() || ev.detail() == 2 {
                        self.inspector.open(hash.clone(), "general");
                    }
                }>
                {check}{cells}{controls}
            </tr>
        }
        .into_any()
    }

    fn select_all(self) -> AnyView {
        d::checkbox_aria(
            "Select all visible transfers".into(),
            Box::new(move || {
                self.rows.with(|list| {
                    !list.is_empty()
                        && self
                            .selection
                            .with(|s| list.iter().all(|r| s.contains(&r.key)))
                })
            }),
            Box::new(move |checked| {
                self.rows.with_untracked(|list| {
                    self.selection.update(|s| {
                        for r in list {
                            if checked {
                                s.insert(r.key.clone());
                            } else {
                                s.remove(&r.key);
                            }
                        }
                    })
                })
            }),
        )
    }

    pub(super) fn table(self, vwin: Memo<crate::components::primitives::VirtualWindow>) -> AnyView {
        let layout = self.layout;
        let headers = d::dyn_v(move || {
            if layout.cards.get() {
                return view! { <th colspan="5">{layout.sort_controls(self.scroll)}</th> }
                    .into_any();
            }
            layout
                .visible
                .with(|ids| {
                    ids.iter()
                        .map(|id| layout.header(id, self.scroll))
                        .collect::<Vec<_>>()
                })
                .into_any()
        });
        let span = move || {
            if layout.cards.get() {
                6
            } else {
                layout.visible.with(Vec::len) + 1
            }
        };
        view! {
            <div class="table-wrap vscroll-table" role="region" aria-label="Transfer queue" tabindex="0"
                on:scroll=move |ev| {
                    on_virtual_scroll(self.scroll)(ev.clone());
                    if let Some(el) = ev
                        .current_target()
                        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    {
                        sync_scroll_cue(&el);
                    }
                }>
                <table style:width=move || if layout.cards.get() { "100%".into() } else { layout.table_width() }
                    style:--queue-name-width=move || layout.name_width()
                    style:--queue-row=move || crate::api::sbuf!(vwin.get().row_h as i32, "px")>
                    <thead on:contextmenu=move |ev| {
                        if !layout.cards.get_untracked() {
                            if let Some(button) = crate::api::document().get_element_by_id("queue-columns-toggle")
                                .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok()) {
                                ev.prevent_default();
                                open_after_release(button, ev.buttons() != 0);
                            }
                        }
                    }><tr><th class="pipeline-pick-row">{self.select_all()}</th>{headers}</tr></thead>
                    <tbody>
                        {move || {
                            let top = vwin.get().top_pad_px;
                            (top > 0.).then(|| d::vpad_tr(span(), top))
                        }}
                        <For each=move || {
                            let w = vwin.get();
                            self.rows.with(|list| {
                                list[w.start.min(list.len())..w.end.min(list.len())].iter()
                                    .map(|r| (r.key.clone(), r.hash.clone())).collect::<Vec<_>>()
                            })
                        } key=|(key, _)| key.clone() children=move |(key, hash)| self.row(key, hash)/>
                        {move || {
                            let bottom = vwin.get().bottom_pad_px;
                            (bottom > 0.).then(|| d::vpad_tr(span(), bottom))
                        }}
                    </tbody>
                </table>
            </div>
        }.into_any()
    }
}
