use super::*;

#[inline(never)]
pub(super) fn format_priority_order(order: i64) -> String {
    if order >= 2_000_000_000 {
        "Default fallback".to_string()
    } else {
        crate::api::fmt_pre("#", &order)
    }
}

#[inline(never)]
pub(super) fn fmt_count(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        crate::api::sbuf!(n, " ", singular)
    } else {
        crate::api::sbuf!(n, " ", plural)
    }
}

fn strip_leading_not(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 4 && bytes[..4].eq_ignore_ascii_case(b"not ") {
        Some(raw[4..].trim_start())
    } else {
        None
    }
}

#[inline(never)]
pub(super) fn humanize_spec_label(name: &str, negate: bool, required: bool) -> String {
    let mut base = name.trim();
    if base.is_empty() {
        base = "Condition";
    }
    let mut eff_neg = negate;
    if eff_neg {
        if let Some(stripped) = strip_leading_not(base) {
            if !stripped.is_empty() {
                base = stripped;
                eff_neg = false;
            }
        }
    } else if required {
        if let Some(stripped) = strip_leading_not(base) {
            if !stripped.is_empty() {
                base = stripped;
                eff_neg = true;
            }
        }
    }
    if eff_neg {
        crate::api::fmt_pre("Excludes ", base)
    } else if required {
        crate::api::fmt_pre("Requires ", base)
    } else {
        base.to_string()
    }
}

pub(super) fn quality_res_bucket(res: i64, name: &str) -> &'static str {
    let low = name.trim().to_ascii_lowercase();
    let is_legacy = res <= 0
        || matches!(
            low.as_str(),
            "unknown"
                | "workprint"
                | "cam"
                | "telesync"
                | "telecine"
                | "regional"
                | "dvdscr"
                | "tv/raw"
                | "raw-hd"
                | "raw_hd"
        )
        || low.contains("workprint")
        || low.contains("telesync")
        || low.contains("telecine")
        || low.contains("dvdscr")
        || low.contains("regional")
        || low.contains("tv/raw");
    if is_legacy {
        "legacy"
    } else if res >= 2160 {
        "4k"
    } else if res >= 1080 {
        "1080p"
    } else if res >= 720 {
        "720p"
    } else {
        "sd"
    }
}

fn quality_source_rank(name: &str) -> u8 {
    let low = name.to_ascii_lowercase();
    if low.contains("remux") {
        0
    } else if low.contains("bluray") || low.contains("blu-ray") {
        1
    } else if low.contains("webdl") || low.contains("web-dl") {
        2
    } else if low.contains("webrip") {
        3
    } else if low.contains("hdtv") {
        4
    } else {
        5
    }
}

pub(super) fn quality_sort_key(res: i64, name: &str) -> (u8, std::cmp::Reverse<i64>, u8, String) {
    let bucket_rank = match quality_res_bucket(res, name) {
        "4k" => 0,
        "1080p" => 1,
        "720p" => 2,
        "sd" => 3,
        _ => 4,
    };
    (
        bucket_rank,
        std::cmp::Reverse(res),
        quality_source_rank(name),
        name.to_ascii_lowercase(),
    )
}

fn fmt_gb_compact(gb: f64) -> String {
    if gb <= 0.005 {
        "0".to_string()
    } else {
        fmt_fixed1(gb)
    }
}

pub(super) fn format_size_preview(
    kind: &str,
    min_mb_min: f64,
    pref_mb_min: f64,
    max_mb_min: f64,
) -> String {
    let (mins, rt_lbl) = if kind == "movie" {
        (120.0, "@ 2h")
    } else {
        (45.0, "@ 45m")
    };
    let min_gb = (min_mb_min.max(0.0) * mins) / 1000.0;
    let pref_gb = (pref_mb_min.max(0.0) * mins) / 1000.0;
    let min_s = fmt_gb_compact(min_gb);
    let pref_s = fmt_gb_compact(pref_gb);
    let max_s = if max_mb_min <= 0.0 {
        "∞".to_string()
    } else {
        fmt_gb_compact((max_mb_min * mins) / 1000.0)
    };
    crate::api::sbuf!(min_s, " – ", pref_s, " – ", max_s, " GB ", rt_lbl)
}

fn format_release_summary(
    req_n: usize,
    ign_n: usize,
    pref_n: usize,
    indexer_ids: &[String],
    tags: &[String],
) -> String {
    let mut parts = vec![
        crate::api::fmt_wrap("Must match (", &req_n, ")"),
        crate::api::fmt_wrap("Block (", &ign_n, ")"),
    ];
    if pref_n > 0 {
        parts.push(crate::api::fmt_wrap("Preferred (", &pref_n, ")"));
    }
    if indexer_ids.is_empty() {
        parts.push("All indexers".to_string());
    } else {
        parts.push(fmt_count(indexer_ids.len(), "indexer", "indexers"));
    }
    if !tags.is_empty() {
        parts.push(crate::api::fmt_pre("Tags: ", &tags.join(", ")));
    }
    parts.join(" · ")
}

fn format_delay_summary(
    pref: &str,
    t_mins: i64,
    u_mins: i64,
    is_default: bool,
    tags: &[String],
) -> String {
    let pref_lbl = if pref.eq_ignore_ascii_case("usenet") {
        "Usenet"
    } else if pref.eq_ignore_ascii_case("torrent") {
        "Torrent"
    } else {
        pref
    };
    let tail = if !tags.is_empty() {
        crate::api::fmt_pre("Tags: ", &tags.join(", "))
    } else if is_default {
        "Default for untagged titles".to_string()
    } else {
        "All untagged titles".to_string()
    };
    crate::api::sbuf!(
        "Prefer ",
        pref_lbl,
        " · Wait ",
        t_mins,
        "m Torrent / ",
        u_mins,
        "m Usenet · ",
        tail
    )
}

fn qd_range_svg(min_v: f64, pref_v: f64, max_v: f64) -> AnyView {
    let scale_max = if max_v > 0.0 {
        max_v.max(10.0)
    } else {
        pref_v.max(min_v).max(100.0) * 1.25
    };
    let x1 = ((min_v.max(0.0) / scale_max) * 100.0).clamp(0.0, 98.0);
    let x2 = if max_v <= 0.0 {
        100.0
    } else {
        ((max_v / scale_max) * 100.0).clamp(x1 + 2.0, 100.0)
    };
    let xp = ((pref_v.max(min_v.max(0.0)) / scale_max) * 100.0).clamp(x1, x2);
    let w = (x2 - x1).max(2.0);
    view! {
        <svg class="qd-range-svg" viewBox="0 0 100 6" aria-hidden="true" preserveAspectRatio="none">
            <rect class="qd-range-bg" x="0" y="1" width="100" height="4" rx="2" />
            <rect class="qd-range-span" x=fmt_fixed1(x1) y="1" width=fmt_fixed1(w) height="4" rx="2" />
            <rect class="qd-range-pref" x=fmt_fixed1((xp - 1.2).max(0.0)) y="0" width="2.4" height="6" rx="1" />
        </svg>
    }
    .into_any()
}

#[inline(never)]
fn qd_input_cell(
    sig: RwSignal<String>,
    dirty: RwSignal<bool>,
    ph: &'static str,
    aria: String,
) -> AnyView {
    sk::input_num_aria(
        Box::new(|| "qd-num-input mono"),
        "0.1",
        "0",
        ph,
        aria,
        Box::new(move || sig.get()),
        Box::new(move |v| {
            sig.set(v);
            dirty.set(true);
        }),
    )
}

fn render_qd_row(d: QdRowData, kind: String) -> AnyView {
    let dirty = d.dirty;
    let qn = d.quality_name.clone();
    let res_chip = if d.res > 0 {
        crate::api::sbuf!(d.res, "p")
    } else {
        "Other".to_string()
    };
    let src_txt = d.source.clone();
    let min_s = d.min_size;
    let pref_s = d.preferred_size;
    let max_s = d.max_size;
    let k_prev = kind;

    let preview = sk::dyn_v(move || {
        let min_v = min_s.get().trim().parse::<f64>().unwrap_or(0.0);
        let pref_v = pref_s.get().trim().parse::<f64>().unwrap_or(0.0);
        let max_v = max_s.get().trim().parse::<f64>().unwrap_or(0.0);
        sk::el2(
            "qd-preview-cell",
            sk::span_t(
                "qd-preview-txt mono",
                format_size_preview(&k_prev, min_v, pref_v, max_v),
            ),
            qd_range_svg(min_v, pref_v, max_v),
        )
    });

    let dirty_badge = sk::show_if(
        move || dirty.get(),
        || sk::span_s("badge warn qd-mod-chip", "Modified"),
    );

    let row_cls = move || {
        if dirty.get() {
            "qd-row is-dirty"
        } else {
            "qd-row"
        }
    };

    view! {
        <tr class=row_cls>
            <td data-label="Quality" class="qd-col-quality">
                <div class="qd-quality-meta">
                    <strong class="qd-qname">{d.quality_name}</strong>
                    <span class="badge mono qd-res-chip">{res_chip}</span>
                    {(!src_txt.is_empty()).then(|| sk::span_t("field-hint qd-src-hint", src_txt))}
                    {dirty_badge}
                </div>
            </td>
            <td data-label="Min MB/min" class="qd-col-num">
                {qd_input_cell(min_s, dirty, "0", crate::api::fmt_suf(&qn, " Min MB/min"))}
            </td>
            <td data-label="Preferred" class="qd-col-num">
                {qd_input_cell(pref_s, dirty, "95", crate::api::fmt_suf(&qn, " Preferred MB/min"))}
            </td>
            <td data-label="Max (0 = ∞)" class="qd-col-num">
                {qd_input_cell(max_s, dirty, "0", crate::api::fmt_suf(&qn, " Max MB/min"))}
            </td>
            <td data-label="Size preview" class="qd-col-preview">
                {preview}
            </td>
        </tr>
    }
    .into_any()
}

fn save_quality_definitions(ctx: ProfilesCtx) {
    let k_cur = ctx.kind.get_untracked();
    if !ctx.qdefs_loaded.get_untracked() {
        return;
    }
    let dirty_rows: Vec<QdRowData> = ctx.qdefs[usize::from(k_cur == "movie")]
        .get_untracked()
        .into_iter()
        .filter(|r| r.dirty.get_untracked())
        .collect();
    if dirty_rows.is_empty() {
        return;
    }
    let mut payloads = Vec::with_capacity(dirty_rows.len());
    for r in &dirty_rows {
        let parse_qd = |sig: RwSignal<String>, lbl: &str| -> Result<f64, ()> {
            sig.get_untracked().trim().parse::<f64>().map_err(|_| {
                ctx.app.toast(
                    "warn",
                    crate::api::sbuf!("Invalid ", lbl, " size for ", r.quality_name),
                );
            })
        };
        let Ok(min_sz) = parse_qd(r.min_size, "Min") else {
            return;
        };
        let Ok(pref_sz) = parse_qd(r.preferred_size, "Preferred") else {
            return;
        };
        let Ok(max_sz) = parse_qd(r.max_size, "Max") else {
            return;
        };
        if !min_sz.is_finite()
            || !pref_sz.is_finite()
            || !max_sz.is_finite()
            || min_sz < 0.0
            || pref_sz < 0.0
            || max_sz < 0.0
            || pref_sz < min_sz
            || (max_sz > 0.0 && (min_sz > max_sz || pref_sz > max_sz))
        {
            ctx.app.toast(
                "warn",
                crate::api::fmt_pre(
                    "Use a preferred size between the minimum and maximum (0 means no maximum) for ",
                    &r.quality_name,
                ),
            );
            return;
        }
        payloads.push(j_obj(&[
            ("kind", j_s(k_cur.clone())),
            ("id", Value::from(r.id)),
            ("quality", j_obj(&[("id", Value::from(r.id))])),
            ("title", j_s(r.title.get_untracked().trim().to_string())),
            ("minSize", Value::from(min_sz)),
            ("preferredSize", Value::from(pref_sz)),
            ("maxSize", Value::from(max_sz)),
        ]));
    }
    if ctx.modal_saving.get_untracked() {
        return;
    }
    ctx.modal_saving.set(true);
    spawn_batch_req(
        "PUT",
        "/api/v1/profiles/quality-definitions",
        payloads,
        Box::new(move |saved, first_err| {
            let _ = ctx.modal_saving.try_set(false);
            if let Some(err) = first_err {
                ctx.app.toast(
                    "danger",
                    crate::api::sbuf!(
                        "Saved ",
                        saved,
                        " size limits. Check your changes and retry. ",
                        err
                    ),
                );
            } else {
                for row in &dirty_rows {
                    let _ = row.dirty.try_set(false);
                }
                ctx.app.toast(
                    "ok",
                    crate::api::fmt_pre(
                        "Saved size limits for ",
                        &fmt_count(saved, "quality", "qualities"),
                    ),
                );
            }
            bump_local_tick(ctx);
        }),
    );
}

fn rule_item_row(
    title: String,
    badges: Vec<AnyView>,
    summary: String,
    on_edit: Box<dyn Fn()>,
    on_del: Box<dyn Fn()>,
) -> AnyView {
    let mut head = vec![sk::strong_t(title)];
    head.extend(badges);
    sk::el2(
        "subbox row rules-item-row",
        sk::el2(
            "mw-0 f-1 stack g-4",
            sk::el("flex wrap", head),
            sk::div_t("field-hint", summary),
        ),
        sk::el2(
            "flex wrap rules-item-actions",
            sk::btn_boxed("btn xs ghost", "Edit".to_string(), false, on_edit),
            sk::btn_boxed(
                "btn xs ghost rules-del-btn",
                "Delete".to_string(),
                false,
                on_del,
            ),
        ),
    )
}

fn rule_section_card(
    title: &'static str,
    sub: &'static str,
    add_lbl: &'static str,
    on_add: Box<dyn Fn()>,
    rows: Vec<AnyView>,
) -> AnyView {
    sk::el2(
        "card",
        sk::card_head(
            title,
            sub,
            vec![sk::btn_boxed(
                "btn sm primary",
                add_lbl.to_string(),
                false,
                on_add,
            )],
        ),
        if rows.is_empty() {
            sk::empty()
        } else {
            sk::el("stack g-8", rows)
        },
    )
}

#[inline(never)]
pub(super) fn render_definitions_rules_tab(ctx: ProfilesCtx) -> AnyView {
    let res_filter = RwSignal::new("all");

    let rules_top = sk::dyn_v(move || {
        let kind = ctx.kind.get();
        let k_rel = kind.clone();
        let rel_rows: Vec<AnyView> = ctx
            .release_profiles
            .get()
            .into_iter()
            .map(|r| {
                let id = s_field(&r, &["id"]).to_string();
                let name = s_field(&r, &["name"]).to_string();
                let pj = profile_inner(&r);
                let enabled = r
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| pj.get("enabled").and_then(Value::as_bool).unwrap_or(true));
                let summary = format_release_summary(
                    arr_field(pj, &["required"]).len(),
                    arr_field(pj, &["ignored"]).len(),
                    arr_field(pj, &["preferred"]).len(),
                    &crate::api::str_list(pj, "indexer_ids"),
                    &crate::api::str_list(pj, "tags"),
                );
                let (k_e, name_d) = (kind.clone(), name.clone());
                rule_item_row(
                    name,
                    vec![sk::status_badge(
                        if enabled { "ok" } else { "warn" },
                        if enabled { "Enabled" } else { "Disabled" }.to_string(),
                    )],
                    summary,
                    Box::new(move || ctx.rel_form.open_from_row(&r, &k_e)),
                    Box::new(move || {
                        open_simple_delete(
                            ctx,
                            DeleteKind::ReleaseProfile,
                            id.clone(),
                            name_d.clone(),
                        )
                    }),
                )
            })
            .collect();
        let rel_card = rule_section_card(
            "Release Profiles",
            "Require, block or prefer words in release names.",
            "+ Add Release Profile",
            Box::new(move || ctx.rel_form.open_blank(&k_rel)),
            rel_rows,
        );

        let k_del = kind.clone();
        let del_rows: Vec<AnyView> = ctx
            .delay_profiles
            .get()
            .into_iter()
            .map(|d| {
                let id = s_field(&d, &["id"]).to_string();
                let name = s_field(&d, &["name"]).to_string();
                let order = i_field(&d, &["order_index"]);
                let is_default = order >= 2_000_000_000;
                let pj = profile_inner(&d);
                let pref_raw = s_field(pj, &["preferred_protocol", "preferredProtocol"]);
                let pref = if pref_raw.is_empty() {
                    "torrent"
                } else {
                    pref_raw
                };
                let summary = format_delay_summary(
                    pref,
                    i_field(pj, &["torrent_delay_mins", "torrentDelay"]),
                    i_field(pj, &["usenet_delay_mins", "usenetDelay"]),
                    is_default,
                    &crate::api::str_list(pj, "tags"),
                );
                let (k_e, name_d) = (kind.clone(), name.clone());
                rule_item_row(
                    name,
                    vec![
                        sk::span_t(
                            if is_default { "badge" } else { "badge mono" },
                            format_priority_order(order),
                        ),
                        sk::span_t(
                            "badge accent",
                            crate::api::fmt_pre(
                                "Prefer ",
                                if pref.eq_ignore_ascii_case("usenet") {
                                    "Usenet"
                                } else {
                                    "Torrent"
                                },
                            ),
                        ),
                    ],
                    summary,
                    Box::new(move || ctx.del_form.open_from_row(&d, &k_e)),
                    Box::new(move || {
                        open_simple_delete(
                            ctx,
                            DeleteKind::DelayProfile,
                            id.clone(),
                            name_d.clone(),
                        )
                    }),
                )
            })
            .collect();
        let del_card = rule_section_card(
            "Delay Profiles",
            "Wait for a preferred download method or a better version.",
            "+ Add Delay Profile",
            Box::new(move || ctx.del_form.open_blank(&k_del)),
            del_rows,
        );

        sk::el2("rules-top-grid", rel_card, del_card)
    });

    let filter_bar = {
        let mk = |key: &'static str, lbl: &'static str| {
            sk::chip_btn_dyn(
                Box::new(move || res_filter.get() == key),
                Box::new(move || lbl.to_string()),
                Box::new(move || res_filter.set(key)),
            )
        };
        sk::el(
            "chip-bar",
            vec![
                mk("all", "All"),
                mk("4k", "4K"),
                mk("1080p", "1080p"),
                mk("720p", "720p"),
                mk("sd", "SD / Other"),
            ],
        )
    };

    let defs_for_kind = move || ctx.qdefs[usize::from(ctx.kind.get() == "movie")];
    let qd_body = move || {
        sk::dyn_v(move || {
            if !ctx.qdefs_loaded.get() {
                return sk::div_s(
                    "field-hint",
                    if ctx.aux_err.get().is_some() {
                        "Size limits are unavailable. Retry above to load them."
                    } else {
                        "Loading size limits…"
                    },
                );
            }
            let mut defs = defs_for_kind().get();
            if defs.is_empty() {
                return sk::empty_state(
                    "No quality definitions loaded",
                    "Reload preferences or verify the media module is running.",
                );
            }
            crate::api::sort_slice_by_key(&mut defs, |d| quality_sort_key(d.res, &d.quality_name));
            let kind = ctx.kind.get();
            let filt = res_filter.get();

            let mut primary_rows = Vec::new();
            let mut legacy_rows = Vec::new();
            for d in defs {
                let bucket = quality_res_bucket(d.res, &d.quality_name);
                let show = match filt {
                    "all" => true,
                    "sd" => bucket == "sd" || bucket == "legacy",
                    _ => bucket == filt,
                };
                if !show {
                    continue;
                }
                if bucket == "legacy" {
                    legacy_rows.push(render_qd_row(d, kind.clone()));
                } else {
                    primary_rows.push(render_qd_row(d, kind.clone()));
                }
            }

            let headers = [
                "Quality",
                "Min MB/min",
                "Preferred",
                "Max (0 = ∞)",
                "Live Size Preview",
            ];
            let main_view = if primary_rows.is_empty() && legacy_rows.is_empty() {
                sk::div_s(
                    "field-hint",
                    "No sizes in this group. Choose All to see every quality.",
                )
            } else if primary_rows.is_empty() {
                sk::empty()
            } else {
                sk::table_wrap(&headers, "qd-table-wrap", primary_rows)
            };

            let legacy_view = if legacy_rows.is_empty() {
                sk::empty()
            } else {
                let cnt = legacy_rows.len();
                let tbl = sk::table_wrap(&headers, "qd-table-wrap", legacy_rows);
                sk::details_box(
                    "qd-legacy-box",
                    "qd-legacy-summary",
                    sk::text_s(crate::api::fmt_wrap(
                        "Pre-release / Legacy qualities (",
                        &cnt,
                        ")",
                    )),
                    vec![tbl],
                )
            };

            sk::el2("stack g-10", main_view, legacy_view)
        })
    };

    let dirty_count = Memo::new(move |_| {
        defs_for_kind().with(|defs| defs.iter().filter(|r| r.dirty.get()).count())
    });
    let summary = sk::span_dyn(
        "field-label",
        Box::new(move || match dirty_count.get() {
            0 => "File size limits by quality".into(),
            n => crate::api::fmt_wrap("File size limits · ", &n, " unsaved"),
        }),
    );
    let qd_action_bar = sk::show_if(
        move || dirty_count.get() > 0,
        move || {
            let locked = move || !ctx.qdefs_loaded.get() || ctx.modal_saving.get();
            sk::el2(
                "qd-action-bar",
                sk::btn_dyn(
                    || "btn sm",
                    locked,
                    || "Discard size changes".into(),
                    move || {
                        defs_for_kind().with_untracked(|rows| {
                            for row in rows {
                                row.dirty.set(false);
                            }
                        });
                        bump_local_tick(ctx);
                    },
                ),
                sk::btn_dyn(
                    || "btn sm primary",
                    locked,
                    move || crate::api::fmt_wrap("Save size limits (", &dirty_count.get(), ")"),
                    move || save_quality_definitions(ctx),
                ),
            )
        },
    );
    // Construct the editable table only when requested. Drafts live in
    // ProfilesCtx, so folding this section never discards an edit.
    let opened = RwSignal::new(false);
    let body = sk::show_if(
        move || opened.get(),
        move || {
            sk::fieldset_dis(
                "size-limit-table",
                Box::new(move || ctx.modal_saving.get()),
                vec![qd_body()],
            )
        },
    );
    let qd_card = view! {
        <details class="card size-limits" on:toggle=move |ev| {
            let target = event_target::<web_sys::HtmlElement>(&ev);
            opened.set(target.has_attribute("open"));
        }>
            <summary>{summary}</summary>
            <div class="stack g-10">
                <p class="field-hint">"Sizes are in megabytes per minute of video. Use 0 for no maximum. The preview estimates the size of one file."</p>
                {filter_bar}{body}{qd_action_bar}
            </div>
        </details>
    }.into_any();
    sk::el2("stack", rules_top, qd_card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_priority_order_hides_sentinel_max() {
        assert_eq!(format_priority_order(2_147_483_647), "Default fallback");
        assert_eq!(format_priority_order(2_000_000_000), "Default fallback");
        assert_eq!(format_priority_order(10), "#10");
        assert_eq!(format_priority_order(1), "#1");
    }

    #[test]
    fn fmt_count_handles_singular_and_plural() {
        assert_eq!(fmt_count(0, "spec", "specs"), "0 specs");
        assert_eq!(fmt_count(1, "spec", "specs"), "1 spec");
        assert_eq!(fmt_count(101, "spec", "specs"), "101 specs");
        assert_eq!(fmt_count(1, "quality", "qualities"), "1 quality");
        assert_eq!(fmt_count(4, "quality", "qualities"), "4 qualities");
    }

    #[test]
    fn humanize_spec_label_removes_double_negatives() {
        assert_eq!(
            humanize_spec_label("Not REMUX", true, true),
            "Requires REMUX"
        );
        assert_eq!(humanize_spec_label("NOT Remux", true, false), "Remux");
        assert_eq!(humanize_spec_label("Foo", true, false), "Excludes Foo");
        assert_eq!(humanize_spec_label("Foo", false, true), "Requires Foo");
        assert_eq!(humanize_spec_label("Foo", false, false), "Foo");
        assert_eq!(humanize_spec_label("Not Foo", false, true), "Excludes Foo");
    }

    #[test]
    fn quality_sorting_orders_best_first_with_legacy_last() {
        let mut list = vec![
            (0, "Unknown"),
            (480, "DVD"),
            (1080, "Bluray-1080p"),
            (1080, "WEBDL-1080p"),
            (2160, "Remux-2160p"),
            (720, "HDTV-720p"),
            (480, "CAM"),
            (480, "DVDSCR"),
            (1080, "Raw-HD"),
        ];
        list.sort_by_key(|(r, n)| quality_sort_key(*r, n));
        let names: Vec<_> = list.into_iter().map(|(_, n)| n).collect();
        assert_eq!(
            names,
            vec![
                "Remux-2160p",
                "Bluray-1080p",
                "WEBDL-1080p",
                "HDTV-720p",
                "DVD",
                "Raw-HD",
                "CAM",
                "DVDSCR",
                "Unknown",
            ]
        );
    }

    #[test]
    fn size_preview_formats_movie_and_tv_durations() {
        assert_eq!(
            format_size_preview("movie", 0.0, 95.0, 100.0),
            "0 – 11.4 – 12.0 GB @ 2h"
        );
        assert_eq!(
            format_size_preview("tv", 0.0, 20.0, 0.0),
            "0 – 0.9 – ∞ GB @ 45m"
        );
    }

    #[test]
    fn summaries_read_in_plain_english() {
        assert_eq!(
            format_delay_summary("usenet", 0, 0, true, &[]),
            "Prefer Usenet · Wait 0m Torrent / 0m Usenet · Default for untagged titles"
        );
        assert_eq!(
            format_release_summary(2, 5, 1, &[], &[]),
            "Must match (2) · Block (5) · Preferred (1) · All indexers"
        );
    }
}
