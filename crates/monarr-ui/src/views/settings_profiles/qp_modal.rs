use super::rules_tab::{fmt_count, humanize_spec_label};
use super::*;

#[derive(Clone, Copy)]
struct QpModalUi {
    active_tab: RwSignal<&'static str>,
    reset_armed: RwSignal<bool>,
    drag_id: RwSignal<Option<u32>>,
    drag_over_id: RwSignal<Option<u32>>,
    was_open: RwSignal<bool>,
}

fn modal_ui(ctx: ProfilesCtx) -> QpModalUi {
    let f = ctx.qp_form;
    QpModalUi {
        active_tab: f.modal_tab,
        reset_armed: f.modal_reset_armed,
        drag_id: f.modal_drag_id,
        drag_over_id: f.modal_drag_over_id,
        was_open: f.modal_was_open,
    }
}

pub(super) fn qp_active_tab(ctx: ProfilesCtx) -> RwSignal<&'static str> {
    modal_ui(ctx).active_tab
}

pub(super) fn summarize_qp_rule(
    allowed_count: usize,
    highest_allowed: Option<&str>,
    upgrade_allowed: bool,
    cutoff_label: &str,
    cutoff_score: &str,
    min_gain: &str,
    scored_cf_count: usize,
) -> String {
    let mut out = fmt_count(allowed_count, "quality", "qualities");
    let mut s = crate::api::fmt_pre("Allows ", &out);
    if let Some(hi) = highest_allowed.filter(|h| !h.trim().is_empty()) {
        s.push_str(" (highest: ");
        s.push_str(hi.trim());
        s.push(')');
    }
    s.push_str(" · ");
    if upgrade_allowed {
        s.push_str("Upgrades until ");
        s.push_str(if cutoff_label.trim().is_empty() {
            "highest allowed"
        } else {
            cutoff_label.trim()
        });
        let cs = cutoff_score.trim();
        let cs_n: i32 = cs.parse().unwrap_or(0);
        if !cs.is_empty() && cs_n != 0 {
            s.push_str(" or score ≥ ");
            s.push_str(cs);
        }
        let mg = if scored_cf_count > 0 {
            min_gain.trim()
        } else {
            ""
        };
        let mg_n: i32 = mg.parse().unwrap_or(0);
        if !mg.is_empty() && mg_n > 0 {
            s.push_str(" (+");
            s.push_str(mg);
            s.push_str(" min gain)");
        }
    } else {
        s.push_str("Upgrades disabled");
    }
    if scored_cf_count == 0 {
        return s;
    }
    s.push_str(" · ");
    out = fmt_count(scored_cf_count, "custom format", "custom formats");
    s.push_str(&out);
    s.push_str(" scored");
    s
}

pub(super) fn move_item_by_id(list: &mut Vec<QpItemRow>, drag_id: u32, target_id: u32) -> bool {
    if drag_id == target_id {
        return false;
    }
    let Some(from) = list.iter().position(|r| r.id == drag_id) else {
        return false;
    };
    let Some(to) = list.iter().position(|r| r.id == target_id) else {
        return false;
    };
    let item = list.remove(from);
    list.insert(to, item);
    true
}

fn cf_matches_query(cf: &Value, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    if s_field(cf, &["name"]).to_ascii_lowercase().contains(q) {
        return true;
    }
    arr_field(cf, &["specs_json", "specifications", "specs"])
        .iter()
        .any(|sp| {
            let lbl = humanize_spec_label(
                s_field(sp, &["name"]),
                b_field(sp, &["negate"]),
                b_field(sp, &["required"]),
            );
            lbl.to_ascii_lowercase().contains(q)
        })
}

fn reset_all_cf_scores(f: QpForm) {
    for sig in f.cf_scores.get_untracked().values() {
        sig.set("0".to_string());
    }
    f.extra_scores.update(|m| {
        for v in m.values_mut() {
            *v = 0;
        }
    });
}

fn score_input_cls(raw: &str) -> &'static str {
    let n: i32 = raw.trim().parse().unwrap_or(0);
    if n > 0 {
        "qp-cf-input is-pos mono"
    } else if n < 0 {
        "qp-cf-input is-neg mono"
    } else {
        "qp-cf-input mono"
    }
}

fn render_qp_switch(label: &'static str, sig: RwSignal<bool>, hint: &'static str) -> AnyView {
    let mut kids = vec![view! {
        <label class="qp-switch-row">
            <span class="qp-switch-text">{label}</span>
            <span class="qp-switch-ctrl">
                <input
                    type="checkbox"
                    role="switch"
                    class="qp-switch-input"
                    prop:checked=move || sig.get()
                    on:change=move |ev| sig.set(event_target_checked(&ev))
                />
                <span class="qp-switch-track" aria-hidden="true"></span>
            </span>
        </label>
    }
    .into_any()];
    if !hint.is_empty() {
        kids.push(sk::div_t("field-hint", hint.to_string()));
    }
    sk::el("stack g-4", kids)
}

fn count_allowed(f: QpForm) -> usize {
    f.items.get().iter().filter(|it| it.allowed.get()).count()
}

fn count_scored_cfs(f: QpForm) -> usize {
    let mut n = f
        .cf_scores
        .get()
        .values()
        .filter(|sig| sig.get().trim().parse::<i32>().unwrap_or(0) != 0)
        .count();
    n += f.extra_scores.get().values().filter(|&&v| v != 0).count();
    n
}

fn live_summary(f: QpForm) -> String {
    let items = f.items.get();
    let kind_s = f.kind.get();
    let cut_id = f.cutoff_id.get();
    let allowed: Vec<&QpItemRow> = items.iter().rev().filter(|it| it.allowed.get()).collect();
    let highest = allowed.first().map(|it| it.display_name_tracked());
    let cut_lbl = allowed
        .iter()
        .find(|it| it.matches_cutoff(&kind_s, cut_id))
        .map(|it| it.display_name_tracked())
        .or_else(|| lookup_quality_by_id(&kind_s, cut_id).map(|m| m.title.to_string()))
        .unwrap_or_default();
    summarize_qp_rule(
        allowed.len(),
        highest.as_deref(),
        f.upgrade_allowed.get(),
        &cut_lbl,
        &f.cutoff_format_score.get(),
        &f.min_upgrade_format_score.get(),
        count_scored_cfs(f),
    )
}

fn render_rules_tab(ctx: ProfilesCtx, f: QpForm) -> AnyView {
    let cutoff_select = sk::dyn_v(move || {
        let kind_s = f.kind.get();
        let items = f.items.get();
        let cur_cut = f.cutoff_id.get();
        let mut opts: Vec<(String, String)> = items
            .iter()
            .rev()
            .filter(|it| it.allowed.get())
            .map(|it| (it.id.to_string(), it.display_name_tracked()))
            .collect();
        if opts.is_empty() {
            opts = items
                .iter()
                .rev()
                .map(|it| {
                    (
                        it.id.to_string(),
                        crate::api::fmt_suf(&(it.display_name_tracked()), " (disabled)"),
                    )
                })
                .collect();
        }
        if !opts.iter().any(|(id, _)| id == &cur_cut.to_string()) && cur_cut > 0 {
            let lbl = lookup_quality_by_id(&kind_s, cur_cut)
                .map(|m| m.title.to_string())
                .unwrap_or_else(|| crate::api::fmt_wrap("Selected (", &(cur_cut), ")"));
            opts.push((cur_cut.to_string(), lbl));
        }
        select_cb(
            opts,
            Box::new(move || f.cutoff_id.get().to_string()),
            Box::new(move |val| {
                if let Ok(cid) = val.parse::<u32>() {
                    f.cutoff_id.set(cid);
                }
            }),
        )
    });

    let basics = sk::el2(
        "subbox stack",
        sk::strong_s("Profile basics"),
        sk::el2(
            "two-col",
            ctrl_field(
                "Profile Name",
                "",
                sig_input("text", "e.g. UHD Bluray + WEB", f.name),
            ),
            ctrl_field("Language", "", sig_select(pair_opts(LANGUAGES), f.language)),
        ),
    );

    let cutoff = ctrl_field(
        "Upgrade until",
        "Monarr stops looking for better video quality once it reaches this version.",
        cutoff_select,
    );
    let upgrades_fieldset = sk::hide_when(Box::new(move || !f.upgrade_allowed.get()), cutoff);
    let upgrades_card = sk::el2(
        "subbox stack",
        render_qp_switch(
            "Allow Upgrades",
            f.upgrade_allowed,
            "When off, Monarr keeps the first acceptable release that meets your minimum score.",
        ),
        upgrades_fieldset,
    );

    let scores = if ctx.cfs.with_untracked(Vec::is_empty)
        && untrack(|| count_scored_cfs(f)) == 0
        && f.min_format_score.get_untracked() == "0"
        && f.cutoff_format_score.get_untracked() == "0"
    {
        sk::empty()
    } else {
        sk::details_box(
            "subbox naming-options",
            "",
            sk::strong_s("Custom format scores"),
            vec![
                ctrl_field(
                    "Minimum score",
                    "Reject releases with fewer points, including the first download.",
                    sig_input("number", "0", f.min_format_score),
                ),
                sk::hide_when(
                    Box::new(move || !f.upgrade_allowed.get()),
                    sk::el2(
                        "two-col",
                        ctrl_field(
                            "Target score",
                            "Stop score upgrades at this many points.",
                            sig_input("number", "1800", f.cutoff_format_score),
                        ),
                        ctrl_field(
                            "Minimum score gain",
                            "How many extra points a replacement needs.",
                            sig_input("number", "1", f.min_upgrade_format_score),
                        ),
                    ),
                ),
            ],
        )
    };
    sk::el3("stack qp-pane", basics, upgrades_card, scores)
}

fn render_qualities_tab(f: QpForm, ui: QpModalUi) -> AnyView {
    let group_bar = sk::show_if(
        move || f.items.get().iter().filter(|it| it.selected.get()).count() >= 2,
        move || {
            let create_btn = sk::btn_dyn(
                || "btn sm primary",
                move || f.items.get().iter().filter(|it| it.selected.get()).count() < 2,
                move || {
                    let n = f.items.get().iter().filter(|it| it.selected.get()).count();
                    crate::api::fmt_wrap("Group Selected (", &n, ")")
                },
                move || {
                    let k = f.kind.get_untracked();
                    let cut = f.cutoff_id.get_untracked();
                    let draft = f.group_name_draft.get_untracked();
                    f.items.update(|list| {
                        let idxs: Vec<usize> = list
                            .iter()
                            .enumerate()
                            .filter(|(_, it)| it.selected.get_untracked())
                            .map(|(i, _)| i)
                            .collect();
                        if idxs.len() < 2 {
                            return;
                        }
                        let insert_at = idxs[0];
                        let mut member_keys = Vec::new();
                        let mut any_allowed = false;
                        let mut had_cutoff = false;
                        for &i in idxs.iter().rev() {
                            let removed = list.remove(i);
                            if removed.matches_cutoff(&k, cut) {
                                had_cutoff = true;
                            }
                            any_allowed |= removed.allowed.get_untracked();
                            if let Some(q) = removed.quality {
                                member_keys.push(q);
                            }
                            member_keys.extend(removed.items);
                        }
                        member_keys.reverse();
                        let next_gid =
                            list.iter().map(|it| it.id).max().unwrap_or(999).max(999) + 1;
                        let gname = if draft.trim().is_empty() {
                            crate::api::fmt_pre("Quality Group ", &next_gid)
                        } else {
                            draft.trim().to_string()
                        };
                        list.insert(
                            insert_at.min(list.len()),
                            f.rows.get_value().with(|| {
                                QpItemRow::new_group(next_gid, gname, member_keys, any_allowed)
                            }),
                        );
                        if had_cutoff {
                            f.cutoff_id.set(next_gid);
                        }
                    });
                    f.group_name_draft.set(String::new());
                },
            );
            let clear_btn = sk::btn("btn sm ghost", "Clear", move || {
                for it in f.items.get_untracked() {
                    it.selected.set(false);
                }
            });
            sk::el2(
                "qp-group-bar",
                sig_input("text", "Group name (e.g. WEB 1080p)", f.group_name_draft),
                sk::el2("flex wrap", create_btn, clear_btn),
            )
        },
    );

    let allowed_ladder = sk::dyn_v(move || {
        let items = f.items.get();
        let kind_s = f.kind.get();
        let allowed_idxs: Vec<usize> = items
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, it)| it.allowed.get())
            .map(|(i, _)| i)
            .collect();
        if allowed_idxs.is_empty() {
            return sk::empty_state(
                "No qualities allowed",
                "Allow at least one quality from the list below.",
            );
        }
        let total = allowed_idxs.len();
        let mut rows = Vec::with_capacity(total);
        for (rank, vec_idx) in allowed_idxs.into_iter().enumerate() {
            let item = items[vec_idx].clone();
            let item_id = item.id;
            let is_group = item.is_group();
            let disp_name = item.display_name_untracked();
            let prev_vec_idx = (rank > 0).then_some(rank);
            let next_vec_idx = (rank + 1 < total).then_some(rank);

            let item_cls = item.clone();
            let kind_cls = kind_s.clone();
            let item_cut_chk = item.clone();
            let kind_cut_chk = kind_s.clone();
            let item_cut_btn = item.clone();
            let kind_cut_btn = kind_s.clone();
            let item_allow = item.clone();
            let kind_allow = kind_s.clone();
            let item_sel = item.clone();

            let allow_cb = check_cb(
                "Allow quality",
                Box::new(move || item_allow.allowed.get()),
                Box::new(move |b| {
                    item_allow.allowed.set(b);
                    if !b && item_allow.matches_cutoff(&kind_allow, f.cutoff_id.get_untracked()) {
                        if let Some(next_ok) = f
                            .items
                            .get_untracked()
                            .iter()
                            .rev()
                            .find(|it| it.allowed.get_untracked())
                        {
                            f.cutoff_id.set(next_ok.id);
                        }
                    }
                }),
            );

            let rank_badge = sk::span_t("qp-rank mono", crate::api::fmt_pre("#", &(rank + 1)));
            let grip = sk::span_t_title(
                "qp-drag-handle",
                "Drag to reorder priority".to_string(),
                "⋮⋮".to_string(),
            );

            let target_btn = sk::dyn_v(move || {
                if item_cut_chk.matches_cutoff(&kind_cut_chk, f.cutoff_id.get()) {
                    sk::span_s("badge accent qp-target-pill", "Upgrade until")
                } else {
                    sk::empty()
                }
            });

            let set_target_btn = sk::dyn_v(move || {
                if item_cut_btn.allowed.get()
                    && !item_cut_btn.matches_cutoff(&kind_cut_btn, f.cutoff_id.get())
                {
                    sk::btn("btn xs ghost", "Upgrade until", move || {
                        f.cutoff_id.set(item_id)
                    })
                } else {
                    sk::empty()
                }
            });

            let mk_move = |up: bool, disabled: bool| {
                let (sym, dir, tip) = if up {
                    ("↑", " up", "Move up (higher priority)")
                } else {
                    ("↓", " down", "Move down (lower priority)")
                };
                sk::btn_aria(
                    "btn xs ghost qp-move-btn",
                    sym.to_string(),
                    crate::api::fmt_wrap("Move ", &disp_name, dir),
                    tip.to_string(),
                    disabled,
                    move || {
                        f.items.update(|list| {
                            let Some(pos) = list.iter().position(|r| r.id == item_id) else {
                                return;
                            };
                            let target = if up {
                                ((pos + 1)..list.len()).find(|&i| list[i].allowed.get_untracked())
                            } else {
                                (0..pos).rev().find(|&i| list[i].allowed.get_untracked())
                            };
                            if let Some(idx) = target {
                                list.swap(pos, idx);
                            }
                        });
                    },
                )
            };
            let up_btn = mk_move(true, prev_vec_idx.is_none());
            let dn_btn = mk_move(false, next_vec_idx.is_none());

            let content = if is_group {
                let member_chips: Vec<AnyView> = item
                    .items
                    .iter()
                    .map(|q| {
                        let t = lookup_quality_by_key(q)
                            .map(|m| m.title.to_string())
                            .unwrap_or_else(|| q.clone());
                        sk::span_t("badge qp-member-chip", t)
                    })
                    .collect();
                let ungroup_btn = sk::btn("btn xs ghost", "Ungroup", move || {
                    f.items.update(|list| {
                        let Some(pos) = list.iter().position(|r| r.id == item_id) else {
                            return;
                        };
                        let grp = list.remove(pos);
                        let grp_allowed = grp.allowed.get_untracked();
                        let mut first_id = 0u32;
                        let k = f.kind.get_untracked();
                        for (offset, qk) in grp.items.into_iter().enumerate() {
                            let row = f
                                .rows
                                .get_value()
                                .with(|| QpItemRow::new_single(&k, &qk, grp_allowed));
                            if offset == 0 {
                                first_id = row.id;
                            }
                            list.insert(pos + offset, row);
                        }
                        if f.cutoff_id.get_untracked() == grp.id && first_id > 0 {
                            f.cutoff_id.set(first_id);
                        }
                    });
                });
                let line1 = sk::el2(
                    "qp-qrow-main",
                    sk::el4(
                        "qp-qrow-left",
                        grip,
                        rank_badge,
                        allow_cb,
                        sk::el2(
                            "qp-grp-name-wrap",
                            sk::span_s("badge", "Group"),
                            sig_input("text", "Group name", item.name),
                        ),
                    ),
                    sk::el4(
                        "qp-qrow-actions",
                        target_btn,
                        set_target_btn,
                        ungroup_btn,
                        sk::el2("qp-move-pair", up_btn, dn_btn),
                    ),
                );
                let line2 = sk::el("qp-grp-members", member_chips);
                sk::el2("qp-grp-card", line1, line2)
            } else {
                let res_badge = item
                    .quality
                    .as_deref()
                    .and_then(lookup_quality_by_key)
                    .map(|m| sk::span_t("badge mono qp-res-chip", m.res_label.to_string()))
                    .unwrap_or_else(sk::empty);
                let sel_cb = sk::el1(
                    "qp-sel-group",
                    sk::checkbox_aria(
                        crate::api::fmt_wrap("Select ", &disp_name, " to group"),
                        Box::new(move || item_sel.selected.get()),
                        Box::new(move |v| item_sel.selected.set(v)),
                    ),
                );
                sk::el2(
                    "qp-qrow-main",
                    sk::el4(
                        "qp-qrow-left",
                        grip,
                        rank_badge,
                        allow_cb,
                        sk::el3(
                            "qp-single-meta",
                            sel_cb,
                            sk::strong_cls("trunc", disp_name),
                            res_badge,
                        ),
                    ),
                    sk::el3(
                        "qp-qrow-actions",
                        target_btn,
                        set_target_btn,
                        sk::el2("qp-move-pair", up_btn, dn_btn),
                    ),
                )
            };

            let row_cls = move || {
                let is_cut = item_cls.matches_cutoff(&kind_cls, f.cutoff_id.get());
                let is_over = ui.drag_over_id.get() == Some(item_id);
                if is_over {
                    "qp-qrow is-drag-over"
                } else if is_cut {
                    "qp-qrow is-cutoff"
                } else {
                    "qp-qrow"
                }
            };

            rows.push(
                view! {
                    <div
                        class=row_cls
                        draggable="true"
                        on:dragstart=move |ev: web_sys::DragEvent| {
                            ui.drag_id.set(Some(item_id));
                            if let Some(dt) = ev.data_transfer() {
                                let _ = dt.set_data("text/plain", &item_id.to_string());
                                dt.set_effect_allowed("move");
                            }
                        }
                        on:dragover=move |ev: web_sys::DragEvent| {
                            ev.prevent_default();
                            if ui.drag_id.get_untracked().is_some_and(|d| d != item_id) {
                                ui.drag_over_id.set(Some(item_id));
                            }
                        }
                        on:dragleave=move |_| {
                            if ui.drag_over_id.get_untracked() == Some(item_id) {
                                ui.drag_over_id.set(None);
                            }
                        }
                        on:drop=move |ev: web_sys::DragEvent| {
                            ev.prevent_default();
                            let src = ui.drag_id.get_untracked().or_else(|| {
                                ev.data_transfer()
                                    .and_then(|dt| dt.get_data("text/plain").ok())
                                    .and_then(|s| s.parse::<u32>().ok())
                            });
                            if let Some(src_id) = src {
                                f.items.update(|list| {
                                    move_item_by_id(list, src_id, item_id);
                                });
                            }
                            ui.drag_id.set(None);
                            ui.drag_over_id.set(None);
                        }
                        on:dragend=move |_| {
                            ui.drag_id.set(None);
                            ui.drag_over_id.set(None);
                        }
                    >
                        {content}
                    </div>
                }
                .into_any(),
            );
        }
        sk::el("stack g-6", rows)
    });

    let disabled_section = sk::dyn_v(move || {
        let items = f.items.get();
        let mut existing: BTreeSet<String> = BTreeSet::new();
        let mut off_rows: Vec<AnyView> = Vec::new();
        let mut off_count = 0usize;

        for it in items.iter().rev() {
            for k in &it.items {
                existing.insert(k.clone());
            }
            if let Some(ref q) = it.quality {
                existing.insert(q.clone());
            }
            if !it.allowed.get() {
                off_count += 1;
                let it_allow = it.clone();
                let name = it.display_name_tracked();
                let extra = if it.is_group() {
                    let members = it
                        .items
                        .iter()
                        .map(|q| {
                            lookup_quality_by_key(q)
                                .map(|m| m.title)
                                .unwrap_or(q.as_str())
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    sk::span_t("field-hint trunc", members)
                } else {
                    it.quality
                        .as_deref()
                        .and_then(lookup_quality_by_key)
                        .map(|m| sk::span_t("badge mono", m.res_label.to_string()))
                        .unwrap_or_else(sk::empty)
                };
                off_rows.push(sk::el2(
                    "qp-disabled-row",
                    sk::el2("flex wrap mw-0 f-1", sk::span_t("trunc", name), extra),
                    sk::btn("btn xs ghost", "+ Allow", move || {
                        it_allow.allowed.set(true)
                    }),
                ));
            }
        }

        for q in QUALITIES
            .iter()
            .rev()
            .filter(|q| q.serde_key != "unknown" && !existing.contains(q.serde_key))
        {
            off_count += 1;
            let key = q.serde_key;
            off_rows.push(sk::el2(
                "qp-disabled-row",
                sk::el2(
                    "flex wrap mw-0 f-1",
                    sk::span_t("trunc", q.title.to_string()),
                    sk::span_t("badge mono", q.res_label.to_string()),
                ),
                sk::btn("btn xs ghost", "+ Allow", move || {
                    let k = f.kind.get_untracked();
                    f.items.update(|list| {
                        list.push(
                            f.rows
                                .get_value()
                                .with(|| QpItemRow::new_single(&k, key, true)),
                        );
                    });
                }),
            ));
        }

        if off_count == 0 {
            return sk::empty();
        }
        let summary_lbl = crate::api::fmt_wrap("Disabled & Available (", &off_count, ")");
        sk::details_box(
            "qp-disabled-section",
            "qp-disabled-summary",
            sk::text_s(summary_lbl),
            vec![sk::el("qp-disabled-list", off_rows)],
        )
    });

    let ladder_head = sk::el2(
        "row wrap",
        sk::el2(
            "stack g-2",
            sk::strong_s("Allowed qualities (top = highest priority)"),
            sk::div_s(
                "field-hint",
                "Drag rows or use arrows to reorder. Check 2+ singles to group them.",
            ),
        ),
        sk::dyn_v(move || {
            let n = count_allowed(f);
            sk::span_t(
                "badge mono",
                crate::api::fmt_suf(&fmt_count(n, "entry", "entries"), " allowed"),
            )
        }),
    );

    sk::el2(
        "stack qp-pane",
        sk::el3("stack", ladder_head, group_bar, allowed_ladder),
        disabled_section,
    )
}

fn render_cf_tab(ctx: ProfilesCtx, f: QpForm, ui: QpModalUi) -> AnyView {
    if ctx.cfs.with_untracked(Vec::is_empty) {
        return sk::empty_state("No custom formats to score",
            "Save this profile first. In Media preferences, choose Custom formats to create a rule, then return here to set its points.");
    }
    let toolbar = sk::el2(
        "qp-cf-toolbar",
        sk::el2(
            "qp-cf-toolbar-left",
            sk::input_aria(
                "search",
                "input-sm qp-cf-search",
                "Search names or conditions",
                "Search custom formats",
                f.cf_search,
                None,
            ),
            sk::dyn_v(move || {
                let map = f.cf_scores.get();
                let mut scored = 0usize;
                let mut pos = 0usize;
                let mut neg = 0usize;
                for sig in map.values() {
                    let n = sig.get().trim().parse::<i32>().unwrap_or(0);
                    if n != 0 {
                        scored += 1;
                    }
                    if n > 0 {
                        pos += 1;
                    } else if n < 0 {
                        neg += 1;
                    }
                }
                let mk = |key: &'static str, lbl: String| {
                    sk::chip_btn_dyn(
                        Box::new(move || f.cf_filter.get() == key),
                        Box::new(move || lbl.clone()),
                        Box::new(move || f.cf_filter.set(key.to_string())),
                    )
                };
                sk::el4(
                    "chip-bar",
                    mk("all", "All".to_string()),
                    mk("scored", crate::api::fmt_wrap("Scored (", &scored, ")")),
                    mk("pos", crate::api::fmt_wrap("Preferred + (", &pos, ")")),
                    mk("neg", crate::api::fmt_wrap("Rejected − (", &neg, ")")),
                )
            }),
        ),
        sk::dyn_v(move || {
            if ui.reset_armed.get() {
                sk::el2(
                    "qp-reset-confirm",
                    sk::btn("btn xs danger", "Confirm reset", move || {
                        reset_all_cf_scores(f);
                        ui.reset_armed.set(false);
                    }),
                    sk::btn("btn xs ghost", "Cancel", move || {
                        ui.reset_armed.set(false);
                    }),
                )
            } else {
                sk::btn("btn xs ghost qp-reset-btn", "Reset all scores", move || {
                    ui.reset_armed.set(true);
                })
            }
        }),
    );

    let list = sk::dyn_v(move || {
        let cfs = ctx.cfs.get();
        let scores_map = f.cf_scores.get();
        let q = f.cf_search.get().trim().to_ascii_lowercase();
        let filt = f.cf_filter.get();

        let rows: Vec<AnyView> = cfs
            .iter()
            .filter_map(|cf| {
                let cid = s_field(cf, &["id"]).to_string();
                let cname = s_field(cf, &["name"]).to_string();
                if !cf_matches_query(cf, &q) {
                    return None;
                }
                let score_sig = scores_map.get(&cid).copied()?;
                let cur_n: i32 = score_sig.get_untracked().trim().parse().unwrap_or(0);
                match filt.as_str() {
                    "scored" if cur_n == 0 => return None,
                    "pos" if cur_n <= 0 => return None,
                    "neg" if cur_n >= 0 => return None,
                    _ => {}
                }
                let spec_cnt = arr_field(cf, &["specs_json", "specifications", "specs"]).len();
                let spec_lbl = fmt_count(spec_cnt, "spec", "specs");
                let aria_in = crate::api::fmt_suf(&cname, " score");
                let input_cls = move || score_input_cls(&score_sig.get());
                Some(sk::el2(
                    "qp-cf-row",
                    sk::el2(
                        "qp-cf-meta",
                        sk::span_t("qp-cf-name trunc sensitive-text", cname),
                        sk::span_t("field-hint qp-cf-spec-cnt", spec_lbl),
                    ),
                    sk::el3(
                        "qp-cf-controls",
                        sk::btn("btn xs ghost qp-quick-pill", "Reject -10000", move || {
                            score_sig.set("-10000".to_string());
                        }),
                        sk::btn("btn xs ghost qp-quick-pill", "0", move || {
                            score_sig.set("0".to_string());
                        }),
                        sk::input_num_aria(
                            Box::new(input_cls),
                            "",
                            "",
                            "",
                            aria_in,
                            Box::new(move || score_sig.get()),
                            Box::new(move |v| score_sig.set(v)),
                        ),
                    ),
                ))
            })
            .collect();

        if rows.is_empty() {
            sk::empty_state(
                "No matching custom formats",
                "Adjust your search or score filter.",
            )
        } else {
            sk::el("qp-cf-list", rows)
        }
    });

    sk::el2("stack qp-pane", toolbar, list)
}

#[inline(never)]
pub(super) fn render_qp_editor_modal(ctx: ProfilesCtx) -> AnyView {
    let f = ctx.qp_form;
    let ui = modal_ui(ctx);

    crate::components::modals::ui_kit::effect(Box::new(move || {
        let now_open = f.open.get();
        let was_open = ui.was_open.get_untracked();
        if was_open && !now_open {
            ui.active_tab.set("rules");
            ui.reset_armed.set(false);
            ui.drag_id.set(None);
            ui.drag_over_id.set(None);
        }
        ui.was_open.set(now_open);
    }));

    sk::show_if(
        move || f.open.get(),
        move || {
            let head = vec![
                sk::el2(
                    "qp-modal-head-copy",
                    sk::el2(
                        "flex wrap qp-modal-title-row",
                        sk::h3_dyn(Box::new(move || {
                            let n = f.name.get();
                            if f.id.get().trim().is_empty() {
                                "Customize quality profile".to_string()
                            } else {
                                crate::api::fmt_pre("Edit Quality Profile — ", &n)
                            }
                        })),
                        sk::dyn_v(move || {
                            let lbl = if f.kind.get() == "movie" {
                                "Movies"
                            } else {
                                "TV series"
                            };
                            sk::span_s("badge", lbl)
                        }),
                    ),
                    sk::dyn_v(move || sk::div_t("qp-modal-summary", live_summary(f))),
                ),
                sk::btn("btn sm", "Close", move || f.open.set(false)),
            ];

            let tab_bar = sk::el_role(
                "qp-modal-tabs",
                "tablist",
                "Quality profile sections".into(),
                false,
                vec![
                    sk::tab_btn_dyn(
                        Box::new(move || ui.active_tab.get() == "rules"),
                        Box::new(|| "Rules & Upgrades".to_string()),
                        Box::new(move || ui.active_tab.set("rules")),
                    ),
                    sk::tab_btn_dyn(
                        Box::new(move || ui.active_tab.get() == "qualities"),
                        Box::new(move || {
                            crate::api::fmt_wrap("Qualities (", &count_allowed(f), " allowed)")
                        }),
                        Box::new(move || ui.active_tab.set("qualities")),
                    ),
                    sk::tab_btn_dyn(
                        Box::new(move || ui.active_tab.get() == "cf"),
                        Box::new(move || {
                            crate::api::fmt_wrap(
                                "Custom Formats (",
                                &count_scored_cfs(f),
                                " scored)",
                            )
                        }),
                        Box::new(move || ui.active_tab.set("cf")),
                    ),
                ],
            );

            let pane = sk::dyn_v(move || match ui.active_tab.get() {
                "qualities" => render_qualities_tab(f, ui),
                "cf" => render_cf_tab(ctx, f, ui),
                _ => render_rules_tab(ctx, f),
            });

            let foot = vec![sk::el2(
                "flex wrap",
                sk::btn("btn", "Cancel", move || f.open.set(false)),
                preferences::save_button(ctx, false),
            )];

            crate::components::modals::ui_kit::modal_shell(
                "backdrop",
                "modal-card wide qp-editor-modal",
                String::new(),
                Box::new(move || f.open.set(false)),
                head,
                vec![tab_bar, pane],
                Some(foot),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_qp_rule_formats_upgrades_and_counts() {
        assert_eq!(
            summarize_qp_rule(5, Some("WEB 720p"), true, "WEB 720p", "5000", "2000", 12),
            "Allows 5 qualities (highest: WEB 720p) · Upgrades until WEB 720p or score ≥ 5000 (+2000 min gain) · 12 custom formats scored"
        );
        assert_eq!(
            summarize_qp_rule(1, Some("Remux-1080p"), false, "Remux-1080p", "0", "0", 1),
            "Allows 1 quality (highest: Remux-1080p) · Upgrades disabled · 1 custom format scored"
        );
    }

    #[test]
    fn move_item_by_id_reorders_without_losing_rows() {
        Owner::new().with(|| {
            let mut items = vec![
                QpItemRow::new_single("movie", "sdtv", true),
                QpItemRow::new_single("movie", "hdtv720p", true),
                QpItemRow::new_single("movie", "bluray1080p", true),
            ];
            let id0 = items[0].id;
            let id2 = items[2].id;
            assert!(move_item_by_id(&mut items, id0, id2));
            let keys: Vec<_> = items
                .iter()
                .map(|r| r.quality.as_deref().unwrap_or(""))
                .collect();
            assert_eq!(keys, vec!["hdtv720p", "bluray1080p", "sdtv"]);
            assert!(!move_item_by_id(&mut items, id0, id0));
            assert!(!move_item_by_id(&mut items, 99999, id2));
        });
    }

    #[test]
    fn score_input_cls_distinguishes_polarity() {
        assert_eq!(score_input_cls("1600"), "qp-cf-input is-pos mono");
        assert_eq!(score_input_cls("-10000"), "qp-cf-input is-neg mono");
        assert_eq!(score_input_cls("0"), "qp-cf-input mono");
        assert_eq!(score_input_cls(""), "qp-cf-input mono");
    }

    #[test]
    fn modal_ui_signals_survive_open_from_row_cleanup() {
        use crate::json_lite::json;
        Owner::new().with(|| {
            let form = QpForm::new();
            form.modal_tab.set("cf");
            form.modal_was_open.set(true);
            let row = json!({
                "id": "qp-1",
                "name": "HD-1080p",
                "kind": "movie",
                "items_json": []
            });
            // Calling Edit then Clone invokes `self.rows.with_cleanup(...)`.
            form.open_from_row(&row, "movie", false, &[]);
            assert_eq!(form.modal_tab.get_untracked(), "cf");
            assert!(form.modal_was_open.get_untracked());
            form.open_from_row(&row, "movie", true, &[]);
            assert_eq!(form.modal_tab.get_untracked(), "cf");
            assert!(form.modal_was_open.get_untracked());
        });
    }
}
