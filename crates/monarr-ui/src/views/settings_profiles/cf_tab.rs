use super::rules_tab::{fmt_count, humanize_spec_label};
use super::*;
use std::rc::Rc;

const CF_CATEGORIES: &[(&str, &str)] = &[
    ("all", "All"),
    ("Streaming", "Streaming"),
    ("Quality Tiers", "Quality Tiers"),
    ("Audio & HDR", "Audio & HDR"),
    ("Unwanted / LQ", "Unwanted / LQ"),
    ("Other", "Other"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CfUsage {
    pub(super) profile_id: String,
    pub(super) profile_name: String,
    pub(super) score: i32,
}

fn has_word(hay: &str, needle: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = hay[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = idx == 0 || !hay.as_bytes()[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == hay.len() || !hay.as_bytes()[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn hay_has_any(hay: &str, phrases: &[&str], words: &[&str]) -> bool {
    phrases.iter().any(|p| hay.contains(p)) || words.iter().any(|w| has_word(hay, w))
}

pub(super) fn classify_cf_category(name: &str, specs: &[Value]) -> &'static str {
    let mut hay = name.to_ascii_lowercase();
    for sp in specs {
        let sn = s_field(sp, &["name"]);
        if !sn.is_empty() {
            hay.push(' ');
            hay.push_str(&sn.to_ascii_lowercase());
        }
    }
    if hay_has_any(
        &hay,
        &[
            "low quality",
            "br-disk",
            "brdisk",
            "bad dual",
            "no-rlsgroup",
            "upscale",
            "x265 (hd)",
            "x265 (no hdr",
            "unwanted",
            "screener",
            "telesync",
            "telecine",
        ],
        &["lq", "yify", "yts", "rarbg", "cam", "retag", "3d", "banned"],
    ) {
        "Unwanted / LQ"
    } else if hay_has_any(
        &hay,
        &[
            "dolby",
            "truehd",
            "atmos",
            "lossless",
            "surround",
            "dd+",
            "eac3",
            "hdr",
            "imax",
            "remastered",
            "7.1",
            "5.1",
        ],
        &[
            "dv", "dovi", "dts", "ddp", "flac", "aac", "opus", "pcm", "audio",
        ],
    ) {
        "Audio & HDR"
    } else if hay_has_any(
        &hay,
        &[
            "netflix",
            "amazon",
            "disney",
            "apple tv",
            "hbo max",
            "hulu",
            "peacock",
            "paramount",
            "crunchyroll",
            "funimation",
            "streaming",
        ],
        &[
            "nf", "amzn", "dsnp", "atvp", "hmax", "pcok", "pmtp", "cr", "stan", "crav", "bbc",
            "itv", "sho", "starz", "roku", "tubi", "max",
        ],
    ) {
        "Streaming"
    } else if hay_has_any(
        &hay,
        &[
            "remux",
            "bluray",
            "blu-ray",
            "web tier",
            "tier 0",
            "tier 1",
            "tier 2",
            "tier 3",
            "repack",
            "proper",
            "anime bd",
            "anime web",
        ],
        &["hd", "uhd", "4k", "1080", "1080p", "720", "720p", "hq"],
    ) {
        "Quality Tiers"
    } else {
        "Other"
    }
}

pub(super) fn compute_cf_usage_map(
    profiles: &[Value],
    cfs: &[Value],
) -> BTreeMap<String, Vec<CfUsage>> {
    let mut map: BTreeMap<String, Vec<CfUsage>> = BTreeMap::new();
    for prof in profiles {
        let pid = s_field(prof, &["id"]).to_string();
        let pname = s_field(prof, &["name"]).to_string();
        let scores = extract_format_scores(profile_inner(prof));
        for cf in cfs {
            let cid = s_field(cf, &["id"]);
            if cid.is_empty() {
                continue;
            }
            let sc = cf_score_lookup(&scores, cf);
            if sc != 0 {
                map.entry(cid.to_string()).or_default().push(CfUsage {
                    profile_id: pid.clone(),
                    profile_name: pname.clone(),
                    score: sc,
                });
            }
        }
    }
    map
}

pub(super) fn matches_cf_query(name: &str, specs: &[Value], usages: &[CfUsage], q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    if name.to_ascii_lowercase().contains(q) {
        return true;
    }
    if usages
        .iter()
        .any(|u| u.profile_name.to_ascii_lowercase().contains(q))
    {
        return true;
    }
    specs.iter().any(|sp| {
        if s_field(sp, &["name"]).to_ascii_lowercase().contains(q) {
            return true;
        }
        let val = sp
            .pointer("/fields/value")
            .or_else(|| sp.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("");
        val.to_ascii_lowercase().contains(q)
    })
}

fn spec_chip_label(sp: &Value) -> String {
    humanize_spec_label(
        s_field(sp, &["name"]),
        b_field(sp, &["negate"]),
        b_field(sp, &["required"]),
    )
}

#[inline(never)]
pub(super) fn render_custom_formats_tab(ctx: ProfilesCtx) -> AnyView {
    let usage_filter = RwSignal::new("all");
    let cat_filter = RwSignal::new("all");

    let head = sk::card_head(
        "Custom Formats",
        "Match releases by title regex, group, codec, HDR, language, size & flags",
        vec![
            sk::btn("btn sm", "Import JSON", move || {
                ctx.cf_import_txt.set(String::new());
                ctx.cf_import_open.set(true);
            }),
            sk::btn("btn sm primary", "+ Add Custom Format", move || {
                let k = ctx.kind.get_untracked();
                ctx.cf_form.open_blank(&k);
            }),
        ],
    );

    let toolbar = sk::el2(
        "cf-toolbar stack g-10",
        sk::el2(
            "cf-toolbar-top",
            sk::input_sig(
                "search",
                "input-sm cf-search",
                "Search format, spec term, or profile name...",
                ctx.cf_search,
            ),
            sk::span_dyn(
                "field-hint cf-count-lbl",
                Box::new(move || {
                    let cfs = ctx.cfs.get();
                    let profiles = ctx.qp.get();
                    let usage_map = compute_cf_usage_map(&profiles, &cfs);
                    let q = ctx.cf_search.get().trim().to_ascii_lowercase();
                    let uf = usage_filter.get();
                    let cf_cat = cat_filter.get();
                    let total = cfs.len();
                    let shown = cfs
                        .iter()
                        .filter(|c| {
                            let id = s_field(c, &["id"]);
                            let name = s_field(c, &["name"]);
                            let specs = arr_field(c, &["specs_json", "specifications", "specs"]);
                            let usages = usage_map.get(id).map(Vec::as_slice).unwrap_or(&[]);
                            let rename_inc = b_field(
                                c,
                                &["include_when_renaming", "includeCustomFormatWhenRenaming"],
                            );
                            if uf == "used" && usages.is_empty() {
                                return false;
                            }
                            if uf == "unused" && !usages.is_empty() {
                                return false;
                            }
                            if uf == "rename" && !rename_inc {
                                return false;
                            }
                            if cf_cat != "all" && classify_cf_category(name, specs) != cf_cat {
                                return false;
                            }
                            matches_cf_query(name, specs, usages, &q)
                        })
                        .count();
                    crate::api::sbuf!("Showing ", shown, " of ", total, " formats")
                }),
            ),
        ),
        sk::el2(
            "cf-filter-row",
            {
                let mk_u = |key: &'static str, lbl: &'static str| {
                    sk::chip_btn_dyn(
                        Box::new(move || usage_filter.get() == key),
                        Box::new(move || lbl.to_string()),
                        Box::new(move || usage_filter.set(key)),
                    )
                };
                sk::el4(
                    "chip-bar",
                    mk_u("all", "All"),
                    mk_u("used", "Used in profiles"),
                    mk_u("unused", "Unused"),
                    mk_u("rename", "Rename"),
                )
            },
            {
                let btns: Vec<AnyView> = CF_CATEGORIES
                    .iter()
                    .copied()
                    .map(|(k, lbl)| {
                        sk::chip_btn_dyn(
                            Box::new(move || cat_filter.get() == k),
                            Box::new(move || lbl.to_string()),
                            Box::new(move || cat_filter.set(k)),
                        )
                    })
                    .collect();
                sk::el("chip-bar cf-cat-bar", btns)
            },
        ),
    );

    let list = sk::dyn_v(move || {
        let cfs = ctx.cfs.get();
        let profiles = ctx.qp.get();
        let kind = ctx.kind.get();
        let q = ctx.cf_search.get().trim().to_ascii_lowercase();
        let uf = usage_filter.get();
        let cf_cat = cat_filter.get();
        let usage_map = compute_cf_usage_map(&profiles, &cfs);
        let prof_by_id: BTreeMap<String, Value> = profiles
            .into_iter()
            .map(|p| (s_field(&p, &["id"]).to_string(), p))
            .collect();

        let filtered: Vec<Value> = cfs
            .into_iter()
            .filter(|c| {
                let id = s_field(c, &["id"]);
                let name = s_field(c, &["name"]);
                let specs = arr_field(c, &["specs_json", "specifications", "specs"]);
                let usages = usage_map.get(id).map(Vec::as_slice).unwrap_or(&[]);
                let rename_inc = b_field(
                    c,
                    &["include_when_renaming", "includeCustomFormatWhenRenaming"],
                );
                if uf == "used" && usages.is_empty() {
                    return false;
                }
                if uf == "unused" && !usages.is_empty() {
                    return false;
                }
                if uf == "rename" && !rename_inc {
                    return false;
                }
                if cf_cat != "all" && classify_cf_category(name, specs) != cf_cat {
                    return false;
                }
                matches_cf_query(name, specs, usages, &q)
            })
            .collect();

        if filtered.is_empty() {
            return sk::empty_state(
                if q.is_empty() && uf == "all" && cf_cat == "all" {
                    "No custom formats yet"
                } else {
                    "No matching custom formats"
                },
                "Adjust filters, add a custom format manually, import JSON, or sync TRaSH Guides.",
            );
        }

        let rows: Vec<AnyView> = filtered
            .into_iter()
            .map(|c| {
                let id = s_field(&c, &["id"]).to_string();
                let name = s_field(&c, &["name"]).to_string();
                let rename_inc = b_field(
                    &c,
                    &["include_when_renaming", "includeCustomFormatWhenRenaming"],
                );
                let specs = arr_field(&c, &["specs_json", "specifications", "specs"]).to_vec();
                let cat = classify_cf_category(&name, &specs);
                let usages = usage_map.get(&id).cloned().unwrap_or_default();

                let mut spec_views: Vec<AnyView> = vec![sk::span_t(
                    "field-hint cf-spec-count",
                    fmt_count(specs.len(), "spec", "specs"),
                )];
                for sp in specs.iter().take(3) {
                    spec_views.push(sk::span_t("badge cf-spec-chip", spec_chip_label(sp)));
                }
                if specs.len() > 3 {
                    spec_views.push(sk::span_t(
                        "field-hint mono",
                        crate::api::fmt_wrap("+", &(specs.len() - 3), " more"),
                    ));
                }

                let usage_views: Vec<AnyView> = if usages.is_empty() {
                    vec![sk::span_s("field-hint", "Unused")]
                } else {
                    usages
                        .into_iter()
                        .map(|u| {
                            let prof_opt = prof_by_id.get(&u.profile_id).cloned();
                            let k_open = kind.clone();
                            let cls = if u.score > 0 {
                                "cf-usage-badge is-pos mono"
                            } else {
                                "cf-usage-badge is-neg mono"
                            };
                            let lbl = crate::api::sbuf!(
                                u.profile_name,
                                " ",
                                crate::api::SignedVal(&u.score)
                            );
                            let aria = crate::api::fmt_pre(
                                "Open Custom Formats for ",
                                &u.profile_name,
                            );
                            view! {
                                <button
                                    type="button"
                                    class=cls
                                    aria-label=aria
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        if let Some(ref prow) = prof_opt {
                                            super::qp_modal::qp_active_tab(ctx).set("cf");
                                            let cur_cfs = ctx.cfs.get_untracked();
                                            ctx.qp_form.open_from_row(prow, &k_open, false, &cur_cfs);
                                        }
                                    }
                                >
                                    {lbl}
                                </button>
                            }
                            .into_any()
                        })
                        .collect()
                };

                let c_rc = Rc::new(c);
                let c_edit = c_rc.clone();
                let c_clone = c_rc.clone();
                let c_click = c_rc;
                let k_edit = kind.clone();
                let k_clone = kind.clone();
                let k_click = kind.clone();
                let id_del = id;
                let name_edit_aria = crate::api::fmt_pre("Edit ", &name);
                let name_clone_aria = crate::api::fmt_pre("Clone ", &name);
                let name_del_aria = crate::api::fmt_pre("Delete ", &name);
                let name_del = name.clone();

                let mut meta_badges = vec![sk::span_s("badge cf-cat-chip", cat)];
                if rename_inc {
                    meta_badges.push(sk::span_s("badge accent", "Rename"));
                }

                let main_col = sk::el2(
                    "cf-col-main",
                    sk::el2(
                        "flex wrap cf-title-row",
                        sk::strong_cls("trunc sensitive-text", name),
                        sk::el("flex wrap", meta_badges),
                    ),
                    sk::el("cf-spec-line", spec_views),
                );

                let usage_col = sk::el("cf-col-usage", usage_views);

                let actions_col = sk::div_stop_prop(
                    "cf-col-actions",
                    vec![
                        sk::btn_aria(
                            "btn xs ghost",
                            "Edit".to_string(),
                            name_edit_aria,
                            String::new(),
                            false,
                            move || {
                                ctx.cf_form.apply_value(&c_edit, &k_edit, false, false);
                            },
                        ),
                        sk::btn_aria(
                            "btn xs ghost",
                            "Clone".to_string(),
                            name_clone_aria,
                            String::new(),
                            false,
                            move || {
                                ctx.cf_form.apply_value(&c_clone, &k_clone, true, false);
                            },
                        ),
                        sk::btn_aria(
                            "btn xs ghost rules-del-btn",
                            "Delete".to_string(),
                            name_del_aria,
                            String::new(),
                            false,
                            move || {
                                open_simple_delete(
                                    ctx,
                                    DeleteKind::CustomFormat,
                                    id_del.clone(),
                                    name_del.clone(),
                                );
                            },
                        ),
                    ],
                );

                let click_cb = Rc::new(move || {
                    ctx.cf_form.apply_value(&c_click, &k_click, false, false);
                });
                let key_cb = click_cb.clone();
                view! {
                    <div
                        class="cf-row"
                        role="button"
                        tabindex="0"
                        on:click=move |_| click_cb()
                        on:keydown=move |e| {
                            let key = e.key();
                            if key == "Enter" || key == " " {
                                if let (Some(tgt), Some(cur)) = (e.target(), e.current_target()) {
                                    if tgt != cur {
                                        return;
                                    }
                                }
                                e.prevent_default();
                                key_cb();
                            }
                        }
                    >
                        {main_col}
                        {usage_col}
                        {actions_col}
                    </div>
                }
                .into_any()
            })
            .collect();

        sk::el("cf-list", rows)
    });

    sk::el3("card stack", head, toolbar, list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cf(id: &str, name: &str, spec_names: &[&str]) -> Value {
        let specs: Vec<Value> = spec_names
            .iter()
            .map(|n| j_obj(&[("name", j_s((*n).to_string()))]))
            .collect();
        j_obj(&[
            ("id", j_s(id.to_string())),
            ("name", j_s(name.to_string())),
            ("specifications", Value::Array(specs)),
        ])
    }

    #[test]
    fn classify_cf_category_maps_expected_buckets() {
        assert_eq!(classify_cf_category("NF", &[]), "Streaming");
        assert_eq!(classify_cf_category("ATVP", &[]), "Streaming");
        assert_eq!(classify_cf_category("DV HDR10+", &[]), "Audio & HDR");
        assert_eq!(classify_cf_category("TrueHD ATMOS", &[]), "Audio & HDR");
        assert_eq!(classify_cf_category("WEB Tier 01", &[]), "Quality Tiers");
        assert_eq!(classify_cf_category("Remux Tier 02", &[]), "Quality Tiers");
        assert_eq!(
            classify_cf_category("LQ (Release Title)", &[]),
            "Unwanted / LQ"
        );
        assert_eq!(classify_cf_category("BR-DISK", &[]), "Unwanted / LQ");
        assert_eq!(classify_cf_category("Custom Info Group", &[]), "Other");
    }

    #[test]
    fn compute_cf_usage_map_links_nonzero_profiles() {
        let cfs = vec![
            mk_cf("cf-nf", "NF", &["Netflix"]),
            mk_cf("cf-unused", "Obscure", &["Foo"]),
            mk_cf("cf-lq", "LQ", &["YIFY"]),
        ];
        let profiles = vec![
            j_obj(&[
                ("id", j_s("p1".to_string())),
                ("name", j_s("720p TV".to_string())),
                (
                    "profile_json",
                    j_obj(&[(
                        "format_scores",
                        j_obj(&[
                            ("cf-nf", Value::from(1700)),
                            ("cf-unused", Value::from(0)),
                            ("cf-lq", Value::from(-10000)),
                        ]),
                    )]),
                ),
            ]),
            j_obj(&[
                ("id", j_s("p2".to_string())),
                ("name", j_s("UHD".to_string())),
                (
                    "profile_json",
                    j_obj(&[("format_scores", j_obj(&[("cf-lq", Value::from(-10000))]))]),
                ),
            ]),
        ];
        let map = compute_cf_usage_map(&profiles, &cfs);
        assert_eq!(
            map.get("cf-nf"),
            Some(&vec![CfUsage {
                profile_id: "p1".to_string(),
                profile_name: "720p TV".to_string(),
                score: 1700,
            }])
        );
        assert!(!map.contains_key("cf-unused"));
        assert_eq!(map.get("cf-lq").map(Vec::len), Some(2));
    }

    #[test]
    fn matches_cf_query_searches_name_specs_and_profiles() {
        let specs = vec![j_obj(&[
            ("name", j_s("Netflix".to_string())),
            ("value", j_s(r"\bnf\b".to_string())),
        ])];
        let usages = vec![CfUsage {
            profile_id: "p1".to_string(),
            profile_name: "720p TV".to_string(),
            score: 1700,
        }];
        assert!(matches_cf_query("NF", &specs, &usages, "nf"));
        assert!(matches_cf_query("NF", &specs, &usages, "netflix"));
        assert!(matches_cf_query("NF", &specs, &usages, "720p tv"));
        assert!(!matches_cf_query("NF", &specs, &usages, "atmos"));
    }
}
