//! Rich catalog views (`Overview`, `Details`, sortable `Table`), triage pills,
//! inline series actions, and in-place bulk workbench kept inside `monarr_admin.wasm`.
use super::*;
use crate::api::{fmt_bytes, item_completion_pct, spawn_req_res, url_encode};
use crate::components::modals::MONITOR_STRATEGIES;
use crate::components::show_tags;
use crate::state::ISearchTarget;
use std::collections::BTreeMap;

#[inline(never)]
pub(super) fn apply_profiles_payload(profiles: RwSignal<Vec<String>>, pv: &Value) {
    let names: Vec<String> = arr_field(pv, &["profiles", "items"])
        .iter()
        .map(|p| {
            let n = s_field(p, &["name"]);
            if !n.is_empty() {
                n
            } else {
                s_field(p, &["id"])
            }
        })
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if !names.is_empty() {
        let _ = profiles.try_set(names);
    }
}

#[inline(never)]
pub(super) fn apply_library_payload(
    kind: &'static str,
    tag_index: show_tags::TagIndexes,
    selected: RwSignal<BTreeSet<String>>,
    total: RwSignal<usize>,
    items: RwSignal<Vec<Value>>,
    mut v: Value,
) {
    tag_index.load(&v);
    let list = if v["items"].is_array() {
        let Value::Array(list) = v["items"].take() else {
            return;
        };
        list
    } else {
        arr_field(&v, &["series", "movies"]).to_vec()
    };
    let present: BTreeSet<String> = list
        .iter()
        .map(|it| s_field(it, &["id"]).to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let _ = selected.try_update(|sel| sel.retain(|sid| present.contains(sid)));
    total.set(
        list.iter()
            .filter(|it| item_matches_kind_filter(it, kind, "all"))
            .count(),
    );
    items.set(list);
}

#[inline(never)]
pub(super) fn profile_options(
    profiles: RwSignal<Vec<String>>,
    items: RwSignal<Vec<Value>>,
    kind: &'static str,
    blank: &'static str,
) -> Vec<(String, String)> {
    let mut set: BTreeSet<String> = profiles.get().into_iter().collect();
    items.with(|list| {
        for it in list
            .iter()
            .filter(|i| item_matches_kind_filter(i, kind, "all"))
        {
            let qp = s_field(it, &["quality_profile"]).trim();
            if !qp.is_empty() {
                set.insert(qp.to_string());
            }
        }
    });
    let mut opts = vec![(String::new(), blank.to_string())];
    opts.extend(set.into_iter().map(|p| (p.clone(), p)));
    opts
}

#[inline(never)]
pub(super) fn bucket_options(app: AppState) -> Vec<(String, String)> {
    let mut opts = vec![(String::new(), "No Bucket".to_string())];
    for b in app.buckets.get() {
        let bid = s_field(&b, &["id"]).to_string();
        if !bid.is_empty() {
            opts.push((bid, s_field(&b, &["name"]).to_string()));
        }
    }
    opts
}

pub(super) fn series_status_key(item: &Value) -> &'static str {
    let raw = s_field(&item["metadata_json"], &["series_status", "seriesStatus"]);
    let src = if raw.trim().is_empty() {
        s_field(item, &["status"])
    } else {
        raw
    };
    match src.trim().to_ascii_lowercase().as_str() {
        "continuing" | "returning" | "in_production" | "on_air" => "continuing",
        "ended" | "canceled" | "cancelled" => "ended",
        "upcoming" | "announced" | "tba" => "upcoming",
        _ => "",
    }
}

pub(super) fn series_status_label(key: &str) -> &'static str {
    match key {
        "continuing" => "Continuing",
        "ended" => "Ended",
        "upcoming" => "Upcoming",
        _ => "—",
    }
}

pub(super) fn series_type_key(item: &Value) -> &'static str {
    match s_field(&item["metadata_json"], &["series_type", "seriesType"])
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "anime" => "anime",
        "daily" => "daily",
        _ => "standard",
    }
}

pub(super) fn series_network(item: &Value) -> &str {
    s_field(&item["metadata_json"], &["network"]).trim()
}

pub(super) fn episode_counts(item: &Value) -> Option<(i64, i64)> {
    let meta = &item["metadata_json"];
    let total = i_field(meta, &["episode_count"]);
    (total > 0)
        .then(|| meta.get("episode_file_count").and_then(Value::as_i64))
        .flatten()
        .map(|have| (have.max(0), total))
}

#[cfg(test)]
pub(super) fn missing_episodes(item: &Value) -> i64 {
    episode_counts(item).map_or(0, |(have, total)| (total - have).max(0))
}

pub(super) fn season_count(item: &Value) -> i64 {
    i_field(&item["metadata_json"], &["season_count", "seasonCount"])
}

pub(super) fn select_range(
    visible_ids: &[String],
    anchor: Option<&str>,
    target: &str,
) -> Vec<String> {
    let (Some(a), Some(b)) = (
        anchor.and_then(|x| visible_ids.iter().position(|id| id == x)),
        visible_ids.iter().position(|id| id == target),
    ) else {
        return vec![target.to_string()];
    };
    visible_ids[a.min(b)..=a.max(b)].to_vec()
}

pub(super) fn visible_selection(
    rows: &[Value],
    visible: &[usize],
    selected: &BTreeSet<String>,
) -> BTreeSet<String> {
    visible
        .iter()
        .filter_map(|&index| selected.get(s_field(&rows[index], &["id"])))
        .cloned()
        .collect()
}

fn availability_text(item: &Value, compact: bool) -> (String, i64) {
    if let Some((have, total)) = episode_counts(item) {
        let miss = (total - have).max(0);
        let txt = match (miss > 0, compact) {
            (true, true) => crate::api::sbuf!(have, " / ", total, " · ", miss, " miss"),
            (true, false) => crate::api::sbuf!(have, " / ", total, " eps · ", miss, " missing"),
            (false, true) => crate::api::sbuf!(have, " / ", total),
            (false, false) => crate::api::sbuf!(have, " / ", total, " eps"),
        };
        return (txt, (have.saturating_mul(100) / total.max(1)).clamp(0, 100));
    }
    (
        frames::words(item),
        (item_completion_pct(item).round() as i64).clamp(0, 100),
    )
}

fn prog_bar(pct: i64) -> AnyView {
    el1(
        "series-prog-wrap",
        progress_bar_i(
            if pct >= 100 {
                "progress-fill complete"
            } else {
                "progress-fill"
            },
            pct,
        ),
    )
}

#[inline(never)]
fn sel_chk(checked: bool, aria: String, on_click: Box<dyn Fn(bool)>) -> AnyView {
    view! {
        <input type="checkbox" class="series-check" prop:checked=checked aria-label=aria
            on:click=move |ev: web_sys::MouseEvent| {
                ev.stop_propagation();
                on_click(ev.shift_key());
            } />
    }
    .into_any()
}

#[inline(never)]
fn row_chk(
    id: &str,
    title: &str,
    checked: bool,
    actions: CatalogActions,
    vis: &Rc<Vec<String>>,
) -> AnyView {
    let id_c = id.to_string();
    let vis_c = Rc::clone(vis);
    let aria = if actions.app.incognito.get() {
        "Select media item".into()
    } else {
        crate::api::fmt_pre("Select ", title)
    };
    sel_chk(
        checked,
        aria,
        Box::new(move |shift| actions.toggle_select(&vis_c, &id_c, shift)),
    )
}

#[inline(never)]
fn row_click(actions: CatalogActions, vis: Rc<Vec<String>>, id: String) -> Box<dyn Fn()> {
    Box::new(move || {
        if actions.batch_busy.get_untracked() {
            return;
        }
        if actions.mass_edit.get_untracked() {
            actions.toggle_select(&vis, &id, false);
        } else {
            actions.app.detail_target.set(Some(DetailTarget {
                item_id: id.clone(),
                initial_tab: "overview".to_string(),
            }));
        }
    })
}

fn act_btn(
    cls: &'static str,
    ico: IconKind,
    label: &'static str,
    compact: bool,
    aria: String,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let kids = if compact {
        vec![icon(ico, 14)]
    } else {
        vec![icon(ico, 14), span_s("", label)]
    };
    div_stop_prop(
        "inline-act",
        vec![btn_kids(cls, aria.clone(), aria, on_click, kids)],
    )
}

struct RowInfo {
    id: String,
    title: String,
    yr: i64,
    network: String,
    status_k: &'static str,
    avail_txt: String,
    pct: i64,
    bytes: u64,
    qp: String,
    k_cls: &'static str,
    k_lbl: &'static str,
    is_sel: bool,
    mass: bool,
}

#[inline(never)]
fn row_info(it: &Value, actions: CatalogActions, compact_ep: bool) -> RowInfo {
    let id = s_field(it, &["id"]).to_string();
    let (avail_txt, pct) = availability_text(it, compact_ep);
    let (k_cls, k_lbl) = kind_badge_spec(it);
    RowInfo {
        is_sel: actions.selected.with(|s| s.contains(&id)),
        id,
        title: s_field(it, &["title"]).to_string(),
        yr: i_field(it, &["year"]),
        network: series_network(it).to_string(),
        status_k: series_status_key(it),
        avail_txt,
        pct,
        bytes: quality::item_bytes(it),
        qp: s_field(it, &["quality_profile"]).to_string(),
        k_cls,
        k_lbl,
        mass: actions.mass_edit.get(),
    }
}

#[derive(Clone, Copy)]
pub(super) struct CatalogActions {
    pub app: AppState,
    pub items: RwSignal<Vec<Value>>,
    pub saving_mon: RwSignal<BTreeSet<String>>,
    pub selected: RwSignal<BTreeSet<String>>,
    pub targets: Memo<BTreeSet<String>>,
    pub scope: Memo<BulkScope>,
    pub review: RwSignal<Option<BulkReview>>,
    pub last_selected: RwSignal<Option<String>>,
    pub batch_busy: RwSignal<bool>,
    pub batch_message: RwSignal<String>,
    pub tag_index: show_tags::TagIndexes,
    pub mass_edit: RwSignal<bool>,
    pub sheet: frames::Frames,
    pub profiles: RwSignal<Vec<String>>,
}

impl CatalogActions {
    #[inline(never)]
    pub(super) fn toggle_monitored(self, id: String, current: bool) {
        if self.saving_mon.with_untracked(|s| s.contains(&id)) {
            return;
        }
        save_monitoring(self, BTreeSet::from([id]), !current, false);
    }

    pub(super) fn toggle_select(self, visible_ids: &[String], id: &str, shift: bool) {
        let anchor = self.last_selected.get_untracked();
        if shift {
            let range = select_range(visible_ids, anchor.as_deref(), id);
            self.selected.update(|sel| sel.extend(range));
        } else {
            self.selected.update(|sel| {
                if !sel.remove(id) {
                    sel.insert(id.to_string());
                }
            });
        }
        self.last_selected.set(Some(id.to_string()));
    }

    #[inline(never)]
    fn monitor_btn(self, item: &Value, compact: bool) -> AnyView {
        let id = s_field(item, &["id"]).to_string();
        let title = s_field(item, &["title"]);
        let mon = b_field(item, &["monitored"]);
        let aria = if self.app.incognito.get() {
            if mon {
                "Pause monitoring"
            } else {
                "Enable monitoring"
            }
            .to_string()
        } else {
            crate::api::fmt_pre(
                if mon {
                    "Pause monitoring for "
                } else {
                    "Monitor "
                },
                title,
            )
        };
        let id_busy = id.clone();
        let inner = act_btn(
            if mon {
                "btn xs mon-toggle active"
            } else {
                "btn xs ghost mon-toggle"
            },
            if mon { IconKind::Eye } else { IconKind::EyeOff },
            if mon {
                "Stop monitoring"
            } else {
                "Start monitoring"
            },
            compact,
            aria,
            Box::new(move || self.toggle_monitored(id.clone(), mon)),
        );
        el_cls_dyn(
            move || {
                if self.saving_mon.with(|s| s.contains(&id_busy)) {
                    "inline-act saving"
                } else {
                    "inline-act"
                }
            },
            vec![inner],
        )
    }

    #[inline(never)]
    fn search_btn(self, item: &Value, compact: bool) -> AnyView {
        let id = s_field(item, &["id"]).to_string();
        let title = s_field(item, &["title"]).to_string();
        let kind = canonical_item_kind(item);
        let prefer_youtube = b_field(&item["metadata_json"], &["is_youtube"])
            || series_network(item).eq_ignore_ascii_case("youtube");
        let aria = if self.app.incognito.get() {
            "Interactive search".to_string()
        } else {
            crate::api::fmt_pre("Interactive search for ", &title)
        };
        act_btn(
            "btn xs ghost",
            IconKind::Search,
            "Search",
            compact,
            aria,
            Box::new(move || {
                self.app.isearch_target.set(Some(ISearchTarget {
                    prefer_youtube,
                    youtube_target: crate::state::YouTubeTarget::for_item(&kind, false),
                    special_episode: false,
                    item_id: id.clone(),
                    title: title.clone(),
                    query: title.clone(),
                    node_id: None,
                }));
            }),
        )
    }

    fn item_tags_and_bucket(self, item: &Value) -> AnyView {
        let mut extras: Vec<AnyView> = self.tag_index.row_badges(item);
        extras.extend(bucket_badge_view(self.app, s_field(item, &["bucket_id"])));
        if extras.is_empty() {
            empty()
        } else {
            el("flex wrap g-4 ai-c", extras)
        }
    }

    fn fault_view(self, id: &str, fallback: String, cls: &'static str) -> AnyView {
        match self.sheet.fault_of(id) {
            Some(true) => span_s("wrong-text", "Files are missing"),
            Some(false) => span_s("wrong-text", "A transfer stopped"),
            None => span_t(cls, fallback),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct TriageSignals {
    pub progress: RwSignal<String>,
    pub mon_filter: RwSignal<String>,
    pub status_filter: RwSignal<String>,
    pub fault_only: RwSignal<bool>,
    pub copies: RwSignal<String>,
}

#[derive(Clone, Copy)]
enum TriageAct {
    Clear,
    Prog(&'static str),
    Fault,
    Dups,
    Unmon,
    Status(&'static str),
}

impl TriageAct {
    fn apply(self, t: TriageSignals) {
        let flip = |sig: RwSignal<String>, on: &'static str, off: &'static str| {
            sig.set(if sig.get_untracked() == on { off } else { on }.into());
        };
        match self {
            Self::Clear => {
                t.progress.set(String::new());
                t.mon_filter.set("all".into());
                t.status_filter.set(String::new());
                t.fault_only.set(false);
                t.copies.set(String::new());
            }
            Self::Prog(v) => flip(t.progress, v, ""),
            Self::Fault => t.fault_only.update(|v| *v = !*v),
            Self::Dups => flip(t.copies, "duplicates", ""),
            Self::Unmon => flip(t.mon_filter, "unmonitored", "all"),
            Self::Status(v) => flip(t.status_filter, v, ""),
        }
    }
}

fn triage_chip(
    lbl: &'static str,
    n: usize,
    active: bool,
    fault: bool,
    triage: TriageSignals,
    act: TriageAct,
) -> AnyView {
    let (cls, a_cls) = if fault {
        ("chip triage-chip fault", "chip triage-chip fault active")
    } else {
        ("chip triage-chip", "chip triage-chip active")
    };
    btn_pressed_dyn(
        cls,
        a_cls,
        Box::new(move || active),
        crate::api::sbuf!(lbl, " (", n, ")"),
        Box::new(move || act.apply(triage)),
    )
}

#[inline(never)]
pub(super) fn triage_strip(
    app: AppState,
    kind: &'static str,
    items: RwSignal<Vec<Value>>,
    quality: quality::CatalogQuality,
    sheet: frames::Frames,
    triage: TriageSignals,
) -> AnyView {
    dyn_v(move || {
        let (all_n, filling, nothing, unmon, cont, ended, faults, dups) = items.with(|list| {
            let summaries = quality.summaries.read();
            let (mut all_n, mut filling, mut nothing, mut unmon, mut cont, mut ended, mut dups) =
                (0usize, 0, 0, 0, 0, 0, 0);
            let mut ids = Vec::new();
            for it in list
                .iter()
                .filter(|i| item_matches_kind_filter(i, kind, "all"))
            {
                all_n += 1;
                match frames::here(it) {
                    frames::Here::Part(_) => filling += 1,
                    frames::Here::Nothing => nothing += 1,
                    frames::Here::All => {}
                }
                unmon += usize::from(!b_field(it, &["monitored"]));
                if kind == "tv" {
                    match series_status_key(it) {
                        "continuing" => cont += 1,
                        "ended" => ended += 1,
                        _ => {}
                    }
                }
                let id = s_field(it, &["id"]);
                dups += usize::from(
                    summaries
                        .get(id)
                        .is_some_and(|q| i_field(q, &["duplicate_count"]) > 0),
                );
                ids.push(id);
            }
            (
                all_n,
                filling,
                nothing,
                unmon,
                cont,
                ended,
                sheet.fault_count(ids.into_iter()),
                dups,
            )
        });
        if all_n == 0 {
            return empty();
        }
        let (prog, mon, st, f_only, cp) = (
            triage.progress.get(),
            triage.mon_filter.get(),
            triage.status_filter.get(),
            triage.fault_only.get(),
            triage.copies.get(),
        );
        let is_all = prog.is_empty() && mon == "all" && st.is_empty() && !f_only && cp.is_empty();
        let mut chips = vec![triage_chip(
            "All",
            all_n,
            is_all,
            false,
            triage,
            TriageAct::Clear,
        )];
        for (show, lbl, n, active, fault, act) in [
            (
                filling > 0 || prog == "filling",
                "Filling in",
                filling,
                prog == "filling",
                false,
                TriageAct::Prog("filling"),
            ),
            (
                nothing > 0 || prog == "nothing",
                "Not here",
                nothing,
                prog == "nothing",
                false,
                TriageAct::Prog("nothing"),
            ),
            (
                faults > 0 || f_only,
                "Faults",
                faults,
                f_only,
                true,
                TriageAct::Fault,
            ),
            (
                dups > 0 || cp == "duplicates",
                "Duplicates",
                dups,
                cp == "duplicates",
                false,
                TriageAct::Dups,
            ),
            (
                unmon > 0 || mon == "unmonitored",
                "Unmonitored",
                unmon,
                mon == "unmonitored",
                false,
                TriageAct::Unmon,
            ),
            (
                kind == "tv" && (cont > 0 || st == "continuing"),
                "Continuing",
                cont,
                st == "continuing",
                false,
                TriageAct::Status("continuing"),
            ),
            (
                kind == "tv" && (ended > 0 || st == "ended"),
                "Ended",
                ended,
                st == "ended",
                false,
                TriageAct::Status("ended"),
            ),
        ] {
            if show {
                chips.push(triage_chip(lbl, n, active, fault, triage, act));
            }
        }
        if dups > 0 {
            chips.push(btn_s(
                "btn xs ghost triage-cleanup",
                "Clean up →".into(),
                move || app.navigate(Route::Library(LibraryTab::Duplicates)),
            ));
        }
        el_role(
            "triage-strip",
            "group",
            "Quick filters".into(),
            false,
            chips,
        )
    })
}

#[inline(never)]
pub(super) fn overview_list(
    list: Vec<Value>,
    actions: CatalogActions,
    vis: Rc<Vec<String>>,
    show_kind_badge: bool,
) -> AnyView {
    let rows = list
        .into_iter()
        .map(|it| {
            let r = row_info(&it, actions, false);
            let type_k = series_type_key(&it);
            let seasons_n = season_count(&it);
            let mut head_bits = vec![library_title(
                "overview-title sensitive-text",
                r.title.clone(),
            )];
            if r.yr > 0 {
                head_bits.push(span_t("field-hint mono", r.yr.to_string()));
            }
            if show_kind_badge {
                head_bits.push(span_t(r.k_cls, r.k_lbl.to_string()));
            }
            if !r.network.is_empty() {
                head_bits.push(span_t("field-hint sensitive-text", r.network));
            }
            if !r.status_k.is_empty() {
                head_bits.push(span_t("badge", series_status_label(r.status_k).to_string()));
            }
            if type_k != "standard" {
                head_bits.push(span_s(
                    "badge",
                    if type_k == "anime" { "Anime" } else { "Daily" },
                ));
            }
            head_bits.extend(verification::item_badge(verification::flag(&it), false));

            let mut meta_bits = vec![
                prog_bar(r.pct),
                actions.fault_view(&r.id, r.avail_txt, "series-avail-txt"),
            ];
            if seasons_n > 0 {
                meta_bits.push(span_t(
                    "field-hint",
                    crate::api::sbuf!(
                        seasons_n,
                        if seasons_n == 1 {
                            " season"
                        } else {
                            " seasons"
                        }
                    ),
                ));
            }
            if r.bytes > 0 {
                meta_bits.push(span_t("field-hint mono", fmt_bytes(r.bytes)));
            }
            if !r.qp.is_empty() {
                meta_bits.push(span_t("badge", r.qp));
            }

            let mut kids = Vec::new();
            if r.mass {
                kids.push(row_chk(&r.id, &r.title, r.is_sel, actions, &vis));
            }
            kids.push(actions.sheet.frame_box(&it, "series-thumb"));
            kids.push(el3(
                "series-main",
                el("series-head", head_bits),
                el("series-meta-bar", meta_bits),
                el2(
                    "series-foot",
                    quality::badges(&it, false),
                    actions.item_tags_and_bucket(&it),
                ),
            ));
            if !r.mass {
                kids.push(div_stop_prop(
                    "series-actions",
                    vec![
                        actions.monitor_btn(&it, false),
                        actions.search_btn(&it, false),
                        play_button(actions.app, &it),
                    ],
                ));
            }
            el_click(
                if r.is_sel {
                    "series-row selected"
                } else {
                    "series-row"
                },
                row_click(actions, Rc::clone(&vis), r.id),
                kids,
            )
        })
        .collect();
    el_role(
        "series-list",
        "list",
        "Catalog overview".into(),
        false,
        rows,
    )
}

fn selected_summary(actions: CatalogActions, vis_count: Option<usize>) -> String {
    let sel_count = actions.targets.with(BTreeSet::len);
    let hidden = actions
        .selected
        .with(BTreeSet::len)
        .saturating_sub(sel_count);
    let total_bytes = actions.targets.with(|sel| {
        actions.items.with(|all| {
            all.iter()
                .filter(|it| sel.contains(s_field(it, &["id"])))
                .try_fold(0u64, |acc, it| {
                    let bytes = quality::item_bytes(it);
                    (bytes > 0).then(|| acc.saturating_add(bytes))
                })
                .unwrap_or_default()
        })
    });
    let mut summary = match (vis_count, total_bytes > 0) {
        (Some(v), true) => {
            crate::api::sbuf!(sel_count, " of ", v, " selected · ", fmt_bytes(total_bytes))
        }
        (Some(v), false) => crate::api::sbuf!(sel_count, " of ", v, " selected"),
        (None, true) => crate::api::sbuf!(sel_count, " selected · ", fmt_bytes(total_bytes)),
        (None, false) => crate::api::sbuf!(sel_count, " selected"),
    };
    if hidden > 0 {
        summary.push_str(&crate::api::sbuf!(" · ", hidden, " hidden (excluded)"));
    }
    summary
}

fn sort_th_btn(
    label: &'static str,
    asc_key: &'static str,
    desc_key: &'static str,
    sort: RwSignal<String>,
) -> AnyView {
    btn_dyn(
        || "th-sort",
        || false,
        move || {
            let cur = sort.get();
            let arrow = if cur == asc_key {
                " ↑"
            } else if (!desc_key.is_empty() && cur == desc_key)
                || (asc_key.is_empty() && cur == "title_desc")
            {
                " ↓"
            } else {
                ""
            };
            crate::api::fmt_pre(label, arrow)
        },
        move || {
            let cur = sort.get_untracked();
            if asc_key.is_empty() {
                sort.set(if cur.is_empty() { "title_desc" } else { "" }.into());
            } else if cur == asc_key {
                sort.set(desc_key.into());
            } else {
                sort.set(asc_key.into());
            }
        },
    )
}

fn sort_th(
    label: &'static str,
    asc_key: &'static str,
    desc_key: &'static str,
    sort: RwSignal<String>,
) -> AnyView {
    th_cell("", "", sort_th_btn(label, asc_key, desc_key, sort))
}

#[inline(never)]
pub(super) fn power_table(
    list: Vec<Value>,
    actions: CatalogActions,
    vis: Rc<Vec<String>>,
    kind: &'static str,
    sort: RwSignal<String>,
) -> AnyView {
    let is_tv = kind == "tv";
    let show_kind = kind == "all";
    let mass = actions.mass_edit.get();
    let mut head_cells = Vec::new();
    if mass {
        let all_checked = !vis.is_empty()
            && actions
                .selected
                .with(|s| vis.iter().all(|id| s.contains(id)));
        let vis_hdr = Rc::clone(&vis);
        head_cells.push(th_cell(
            "col-chk",
            "Select all matching titles across all pages",
            sel_chk(
                all_checked,
                format!("Select all {} matches across all pages", vis.len()),
                Box::new(move |_| {
                    actions.selected.update(|sel| {
                        let full = vis_hdr.iter().all(|id| sel.contains(id));
                        for id in vis_hdr.iter() {
                            if full {
                                sel.remove(id);
                            } else {
                                sel.insert(id.clone());
                            }
                        }
                    });
                }),
            ),
        ));
    }
    head_cells.push(sort_th("Title", "", "title_desc", sort));
    if show_kind {
        head_cells.push(th_cell("", "", text("Kind")));
    }
    if is_tv {
        head_cells.push(th_cell("", "", text("Status")));
    }
    head_cells.push(sort_th("Episodes", "missing", "completion_asc", sort));
    head_cells.push(sort_th("Quality", "resolution", "duplicate_count", sort));
    head_cells.push(th_cell(
        "col-size",
        "",
        sort_th_btn("Size", "size_desc", "", sort),
    ));
    head_cells.push(th_cell("", "", text("Profile")));
    head_cells.push(th_cell("col-mon", "Monitored", text("Mon")));
    head_cells.push(th_cell("col-act", "", text("Actions")));

    let rows: Vec<AnyView> = list
        .into_iter()
        .map(|it| {
            let r = row_info(&it, actions, true);
            let sub_meta = match (r.yr > 0, r.network.is_empty()) {
                (true, false) => crate::api::sbuf!(r.yr, " · ", r.network),
                (true, true) => r.yr.to_string(),
                (false, false) => r.network,
                (false, true) => String::new(),
            };
            let mut cells = Vec::new();
            if r.mass {
                cells.push(td_stop(row_chk(&r.id, &r.title, r.is_sel, actions, &vis)));
            }
            cells.push(td_v(
                "col-title",
                el2(
                    "table-title-cell",
                    actions.sheet.frame_box(&it, "table-thumb"),
                    el3(
                        "table-title-copy",
                        el2(
                            "flex wrap g-4 ai-c",
                            library_title("library-table-title sensitive-text", r.title),
                            verification::item_badge(verification::flag(&it), false)
                                .unwrap_or_else(empty),
                        ),
                        if sub_meta.is_empty() {
                            empty()
                        } else {
                            span_t("field-hint sensitive-text", sub_meta)
                        },
                        actions.item_tags_and_bucket(&it),
                    ),
                ),
            ));
            if show_kind {
                cells.push(td_v("", span_t(r.k_cls, r.k_lbl.to_string())));
            }
            if is_tv {
                cells.push(td_v(
                    "col-status",
                    if r.status_k.is_empty() {
                        span_s("field-hint", "—")
                    } else {
                        span_t("badge", series_status_label(r.status_k).to_string())
                    },
                ));
            }
            cells.push(td_v(
                "col-ep",
                el2(
                    "table-ep-cell",
                    prog_bar(r.pct),
                    actions.fault_view(&r.id, r.avail_txt, "table-ep-txt"),
                ),
            ));
            cells.push(td_v("col-qual", quality::badges(&it, true)));
            cells.push(td_t(
                "col-size mono",
                if r.bytes > 0 {
                    fmt_bytes(r.bytes)
                } else {
                    "—".into()
                },
            ));
            cells.push(td_v(
                "col-prof",
                if r.qp.is_empty() {
                    span_s("field-hint", "—")
                } else {
                    span_t_title("prof-trunc", r.qp.clone(), r.qp)
                },
            ));
            cells.push(td_v("col-mon", actions.monitor_btn(&it, true)));
            cells.push(td_stop(el2(
                "flex g-4 ai-c jc-end col-act",
                actions.search_btn(&it, true),
                play_button(actions.app, &it),
            )));
            tr_clickable_cls(
                if r.is_sel {
                    "clickable selected"
                } else {
                    "clickable"
                },
                cells,
                row_click(actions, Rc::clone(&vis), r.id),
            )
        })
        .collect();
    table_custom(head_cells, "series-table-wrap", rows)
}

#[inline(never)]
pub(super) fn details_grid(
    list: Vec<Value>,
    actions: CatalogActions,
    vis: Rc<Vec<String>>,
    show_kind_badge: bool,
) -> AnyView {
    let cards = list
        .into_iter()
        .map(|it| {
            let r = row_info(&it, actions, true);
            let mut right_corner = Vec::new();
            if show_kind_badge {
                right_corner.push(span_t(r.k_cls, r.k_lbl.to_string()));
            }
            if r.mass {
                right_corner.push(row_chk(&r.id, &r.title, r.is_sel, actions, &vis));
            } else {
                right_corner.push(play_button(actions.app, &it));
            }
            let left_corner = if !r.status_k.is_empty() {
                span_t("badge", series_status_label(r.status_k).to_string())
            } else {
                empty()
            };
            let corner = vec![left_corner, el("flex g-4 ai-c", right_corner)];
            let sub_txt = if r.yr > 0 {
                crate::api::sbuf!(r.yr, " · ", r.avail_txt)
            } else {
                r.avail_txt
            };
            let stat = match (r.bytes > 0, r.qp.is_empty()) {
                (true, false) => crate::api::sbuf!(fmt_bytes(r.bytes), " · ", r.qp),
                (true, true) => fmt_bytes(r.bytes),
                (false, false) => r.qp,
                (false, true) => String::new(),
            };
            let mut meta = vec![
                library_title("poster-title sensitive-text", r.title),
                prog_bar(r.pct),
                actions.fault_view(&r.id, sub_txt, "poster-sub"),
            ];
            if !stat.is_empty() {
                meta.push(div_t_title(
                    "poster-sub mono poster-stat-trunc",
                    stat.clone(),
                    stat,
                ));
            }
            meta.push(quality::badges(&it, true));
            meta.push(actions.item_tags_and_bucket(&it));
            meta.extend(verification::item_badge(verification::flag(&it), false));
            if !r.mass {
                meta.push(el2(
                    "poster-quick-actions",
                    actions.monitor_btn(&it, false),
                    actions.search_btn(&it, true),
                ));
            }
            el_click(
                if r.is_sel {
                    "poster-card selected"
                } else {
                    "poster-card"
                },
                row_click(actions, Rc::clone(&vis), r.id),
                vec![
                    el2(
                        "poster-art",
                        actions.sheet.frame_box(&it, "poster-frame"),
                        el("poster-corner", corner),
                    ),
                    el("poster-meta", meta),
                ],
            )
        })
        .collect();
    el("poster-grid", cards)
}

#[inline(never)]
pub(super) fn mass_select_bar(actions: CatalogActions, vis: Rc<Vec<String>>) -> AnyView {
    let vis_count = vis.len();
    let vis_all = Rc::clone(&vis);
    let summary = selected_summary(actions, Some(vis_count));
    el(
        "mass-select-bar",
        vec![
            strong_t(summary),
            btn_s(
                "btn xs",
                format!("Select all {vis_count} matches"),
                move || {
                    actions
                        .selected
                        .update(|s| s.extend(vis_all.iter().cloned()))
                },
            ),
            btn("btn xs", "Invert matches", move || {
                actions.selected.update(|sel| {
                    for id in vis.iter() {
                        if !sel.remove(id) {
                            sel.insert(id.clone());
                        }
                    }
                });
            }),
            btn("btn xs ghost", "Clear selection", move || {
                actions.selected.update(BTreeSet::clear);
                actions.last_selected.set(None);
            }),
            span_s("field-hint", "All pages · Shift-click to select a range"),
        ],
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BulkScope {
    pub epoch: u64,
    pub revision: String,
    pub sort: String,
    pub filters: Vec<String>,
}

pub(super) struct BulkReview {
    action: BulkAction,
    ids: BTreeSet<String>,
    selected: BTreeSet<String>,
    scope: BulkScope,
}

impl BulkReview {
    fn matches(
        &self,
        scope: &BulkScope,
        ids: &BTreeSet<String>,
        selected: &BTreeSet<String>,
    ) -> bool {
        !ids.is_empty() && &self.scope == scope && &self.ids == ids && &self.selected == selected
    }

    fn current(&self, actions: CatalogActions) -> bool {
        actions.scope.with(|scope| {
            actions
                .targets
                .with(|ids| actions.selected.with(|sel| self.matches(scope, ids, sel)))
        })
    }
}

enum BulkAction {
    Monitoring(bool),
    Patch { body: Value, label: &'static str },
    Tags { tag: String, add: bool },
}

impl BulkAction {
    fn summary(&self, app: AppState) -> String {
        let masked = app.incognito.get();
        match self {
            Self::Tags { tag, add } => {
                let verb = if *add { "Add tag" } else { "Remove tag" };
                if masked {
                    verb.to_string()
                } else {
                    format!("{verb} “{tag}”")
                }
            }
            Self::Monitoring(true) => {
                "Start automatic checks where enabled. Episode choices stay as they are.".into()
            }
            Self::Monitoring(false) => {
                "Stop monitoring titles. Keep existing files and episode choices.".into()
            }
            Self::Patch { body, label } => {
                if let Some(yes) = body["season_folder"].as_bool() {
                    return if yes {
                        "Use season folders"
                    } else {
                        "Stop using season folders"
                    }
                    .into();
                }
                if let Some(key) = body["monitor_type"].as_str() {
                    let strategy = MONITOR_STRATEGIES
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, name)| *name)
                        .unwrap_or(key);
                    return format!("Change which episodes are monitored to “{strategy}”");
                }
                if let Some(id) = body["bucket_id"].as_str() {
                    if id.is_empty() {
                        return "Remove from bucket".into();
                    }
                    if masked {
                        return "Change bucket".into();
                    }
                    let name = bucket_options(app)
                        .into_iter()
                        .find(|(k, _)| k == id)
                        .map(|(_, name)| name)
                        .unwrap_or_else(|| id.to_string());
                    return format!("Move to bucket “{name}”");
                }
                if masked && body["quality_profile"].as_str().is_some() {
                    return "Set quality profile".into();
                }
                format!(
                    "Set {label} to {}",
                    s_field(body, &["quality_profile", "series_type"])
                )
            }
        }
    }
}

fn bulk_btn(
    actions: CatalogActions,
    cls: &'static str,
    label: &'static str,
    cb: Box<dyn Fn()>,
) -> AnyView {
    btn_dis_fn(
        cls,
        label,
        Box::new(move || actions.batch_busy.get()),
        "",
        cb,
    )
}

fn bulk_btn_dis(
    cls: &'static str,
    label: &'static str,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    cb: Box<dyn Fn()>,
) -> AnyView {
    btn_dis_fn(cls, label, disabled, "", cb)
}

fn bulk_patch(actions: CatalogActions, body: Value, label: &'static str) {
    run_bulk_action(actions, BulkAction::Patch { body, label });
}

fn monitoring_ack(reply: &Value, total: usize, monitored: bool) -> Option<usize> {
    if reply["requested"].as_u64()? != total as u64 || reply["monitored"].as_bool()? != monitored {
        return None;
    }
    let changed = reply["updated"].as_u64()?;
    (changed <= total as u64).then_some(changed as usize)
}

#[inline(never)]
fn save_monitoring(actions: CatalogActions, ids: BTreeSet<String>, monitored: bool, bulk: bool) {
    let revision = actions.scope.with_untracked(|s| s.revision.clone());
    if ids.is_empty() || actions.batch_busy.get_untracked() {
        return;
    }
    if revision.is_empty() {
        actions
            .app
            .toast("warn", "Refresh the library before editing monitoring.");
        return;
    }
    if bulk {
        actions.batch_busy.set(true);
        actions
            .batch_message
            .set("Saving monitoring changes…".into());
    } else {
        actions.saving_mon.update(|s| s.extend(ids.iter().cloned()));
    }
    let item_ids: Vec<_> = ids.iter().cloned().collect();
    let body = json!({"item_ids":item_ids, "revision":revision, "monitored":monitored});
    spawn_req_res(
        "POST",
        "/api/v1/library/bulk/monitor".into(),
        Some(body),
        Box::new(move |result| {
            let changed = result
                .as_ref()
                .ok()
                .and_then(|v| monitoring_ack(v, ids.len(), monitored));
            // A dropped reply can follow a successful commit. Read the current
            // state before another attempt and never replay the write.
            actions.app.trigger_refresh();
            if actions.batch_busy.try_get_untracked().is_none() {
                return;
            }
            if bulk {
                actions.batch_busy.set(false);
                actions.batch_message.set(String::new());
            } else {
                actions
                    .saving_mon
                    .update(|s| s.retain(|id| !ids.contains(id)));
            }
            if let Some(changed) = changed {
                if bulk {
                    actions
                        .selected
                        .update(|s| s.retain(|id| !ids.contains(id)));
                }
                let state = if monitored { "on" } else { "off" };
                let summary = if ids.len() == 1 {
                    format!("Monitoring is {state}.")
                } else if changed == ids.len() {
                    format!("Monitoring turned {state} for {changed} titles.")
                } else {
                    format!(
                        "Monitoring is {state} for all {} selected titles. {changed} changed.",
                        ids.len()
                    )
                };
                actions.app.toast("ok", summary);
                return;
            }
            let message = match result {
                Err(e) if e.status == 409 => {
                    "Library changed. Nothing was applied. Review your selection again."
                }
                Err(e) if e.status == 413 => {
                    "Too many titles at once. Filter the list and try again."
                }
                Err(e) if matches!(e.status, 401 | 403) => {
                    "Monitoring changes are locked. Check your access and library settings."
                }
                _ => "Couldn’t confirm the change. Check monitoring after the library refreshes.",
            };
            actions.app.toast("warn", message);
        }),
    );
}

#[inline(never)]
fn run_bulk_action(actions: CatalogActions, action: BulkAction) {
    let ids = actions.targets.get_untracked();
    if ids.is_empty() || actions.batch_busy.get_untracked() {
        return;
    }
    let selected = actions.selected.get_untracked();
    let confirm = ids.len() > 1 || ids.len() != selected.len();
    let review = BulkReview {
        ids,
        selected,
        scope: actions.scope.get_untracked(),
        action,
    };
    if confirm {
        actions.review.set(Some(review));
        return;
    }
    check_bulk_revision(actions, review);
}

fn confirm_bulk_action(actions: CatalogActions) {
    if actions.batch_busy.get_untracked() {
        return;
    }
    let Some(review) = actions.review.try_update(Option::take).flatten() else {
        return;
    };
    if !untrack(|| review.current(actions)) {
        actions
            .app
            .toast("warn", "The list changed. Review the selection again.");
        return;
    }
    check_bulk_revision(actions, review);
}

fn check_bulk_revision(actions: CatalogActions, review: BulkReview) {
    if let BulkAction::Monitoring(value) = review.action {
        // The server checks the revision in the same transaction as the write.
        save_monitoring(actions, review.ids, value, true);
        return;
    }
    if review.scope.revision.is_empty() {
        apply_bulk_action(actions, review.ids, review.action);
        return;
    }
    actions.batch_busy.set(true);
    actions
        .batch_message
        .set("Checking the selected titles…".into());
    let path = format!(
        "/api/v1/library?check_revision={}",
        url_encode(&review.scope.revision)
    );
    spawn_req_res(
        "GET",
        path,
        None,
        Box::new(move |result| {
            if actions.batch_busy.try_get_untracked() != Some(true) {
                return;
            }
            actions.batch_busy.set(false);
            actions.batch_message.set(String::new());
            if !matches!(result, Ok(ref v) if s_field(v, &["revision"]) == review.scope.revision) {
                let message = if matches!(result, Err(ref e) if e.status != 409) {
                    "Couldn’t check the library. Nothing changed. Try again."
                } else {
                    actions.app.trigger_refresh();
                    "Library changed. Nothing was applied. Review your selection again."
                };
                actions.app.toast("warn", message);
                return;
            }
            if !untrack(|| review.current(actions)) {
                actions
                    .app
                    .toast("warn", "Selection changed. Nothing was applied.");
                return;
            }
            apply_bulk_action(actions, review.ids, review.action);
        }),
    );
}

#[inline(never)]
fn apply_bulk_action(actions: CatalogActions, ids: BTreeSet<String>, action: BulkAction) {
    let is_tags = matches!(action, BulkAction::Tags { .. });
    let (mut tv_ids, mut movie_ids, mut other_ids) = (Vec::new(), Vec::new(), Vec::new());
    let mut errors = BTreeMap::<String, String>::new();
    let mut expected = json!({});
    let mut seen = BTreeSet::<String>::new();
    actions.items.with_untracked(|rows| {
        for r in rows {
            let id = s_field(r, &["id"]);
            if !ids.contains(id) {
                continue;
            }
            seen.insert(id.to_string());
            if is_tags {
                let Some(movie) = show_tags::is_movie(r) else {
                    errors.insert(
                        id.to_string(),
                        "Select TV shows or movies to edit tags".into(),
                    );
                    continue;
                };
                let snap = actions.tag_index.index(movie).with_untracked(|v| {
                    show_tags::labels(
                        v.get("modified")
                            .and_then(|m| m.get(id))
                            .or_else(|| r.get(show_tags::field(movie))),
                    )
                });
                let Some(tags) = snap else {
                    errors.insert(id.to_string(), "Tags unavailable".into());
                    continue;
                };
                expected[id] = json!(tags);
                if movie {
                    movie_ids.push(id.to_string());
                } else {
                    tv_ids.push(id.to_string());
                }
            } else if canonical_item_kind(r) == "tv" {
                tv_ids.push(id.to_string());
            } else {
                other_ids.push(id.to_string());
            }
        }
    });
    for id in &ids {
        if !seen.contains(id) {
            errors.insert(id.clone(), "No longer in the library".into());
        }
    }
    let mut reqs: Vec<(&'static str, Vec<String>, Value)> = Vec::new();
    let (done_label, check_tag): (&'static str, Option<(String, bool)>) = match action {
        BulkAction::Monitoring(_) => return,
        BulkAction::Patch {
            body: patch_body,
            label,
        } => {
            for chunk in tv_ids.chunks(show_tags::BULK_LIMIT) {
                let mut body = patch_body.clone();
                body["item_ids"] = json!(chunk.to_vec());
                reqs.push((show_tags::TV_EDIT, chunk.to_vec(), body));
            }
            for id in other_ids {
                errors.insert(id, "Applies to TV series only".into());
            }
            (label, None)
        }
        BulkAction::Tags { tag, add } => {
            for (ep, list) in [
                (show_tags::TV_EDIT, &tv_ids),
                (show_tags::MOVIE_EDIT, &movie_ids),
            ] {
                for chunk in list.chunks(show_tags::BULK_LIMIT) {
                    let mut snap = json!({});
                    for id in chunk {
                        snap[id.as_str()] = expected[id.as_str()].clone();
                    }
                    reqs.push((
                        ep,
                        chunk.to_vec(),
                        show_tags::tag_delta(chunk.to_vec(), &tag, add, snap),
                    ));
                }
            }
            (
                if add { "Tag added" } else { "Tag removed" },
                Some((tag, add)),
            )
        }
    };
    actions.batch_busy.set(true);
    actions.batch_message.set("Updating selection…".into());
    spawn_local(async move {
        for (ep, chunk, body) in reqs {
            match api_post(ep, body)
                .await
                .map_err(|e| e.to_string())
                .and_then(|v| Ok((show_tags::results(&v, &chunk)?, v)))
            {
                Ok((failed, v)) => {
                    for id in chunk {
                        if let Some(msg) = failed.get(&id) {
                            errors.insert(id, msg.clone());
                        } else if let Some((ref tag, add)) = check_tag {
                            let ok = v
                                .get("tag_sets")
                                .and_then(|m| m.get(id.as_str()))
                                .map(|s| show_tags::labels(Some(s)))
                                .is_none_or(|opt| {
                                    opt.is_some_and(|tags| {
                                        tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) == add
                                    })
                                });
                            if !ok {
                                errors.insert(id, "Update not confirmed".into());
                            }
                        }
                    }
                }
                Err(e) => {
                    for id in chunk {
                        errors.insert(id, e.clone());
                    }
                }
            }
        }
        actions.app.refresh_buckets();
        actions.app.trigger_refresh();
        if actions.batch_busy.try_get_untracked().is_none() {
            return;
        }
        let ok_n = ids.len().saturating_sub(errors.len());
        let summary = crate::api::sbuf!(done_label, ": ", ok_n, " updated");
        if errors.is_empty() {
            actions.app.toast("ok", summary);
            actions.batch_message.set(String::new());
        } else {
            let details: Vec<String> = actions.items.with_untracked(|rows| {
                errors
                    .iter()
                    .take(4)
                    .map(|(id, msg)| {
                        let name = rows
                            .iter()
                            .find(|r| s_field(r, &["id"]) == id.as_str())
                            .map(|r| s_field(r, &["title"]))
                            .filter(|s| !s.is_empty())
                            .unwrap_or(id.as_str());
                        crate::api::sbuf!(name, " — ", msg)
                    })
                    .collect()
            });
            actions.batch_message.set(crate::api::sbuf!(
                summary,
                ", ",
                errors.len(),
                " failed. ",
                details.join(" · ")
            ));
            actions
                .app
                .toast("warn", "Some items failed and remain selected.");
        }
        // A filter or selection can change while the batch is in flight.
        actions.selected.update(|sel| {
            sel.retain(|id| !ids.contains(id) || errors.contains_key(id));
        });
        actions.batch_busy.set(false);
    });
}

#[inline(never)]
pub(super) fn mass_tray(actions: CatalogActions, kind: &'static str) -> AnyView {
    let profile_pick = sig_str("");
    let strategy_pick = sig_str("future");
    let bucket_pick = sig_str("");
    let series_type_pick = sig_str("standard");
    let tag_pick = sig_str("");
    Effect::new(move |_| {
        if actions
            .review
            .with(|r| r.as_ref().is_some_and(|r| !r.current(actions)))
        {
            actions.review.set(None);
            actions
                .app
                .toast("warn", "Selection changed. The pending edit was canceled.");
        }
    });
    show_if(
        move || actions.mass_edit.get() && !actions.selected.with(BTreeSet::is_empty),
        move || {
            let count = actions.targets.with(BTreeSet::len);
            let mut heading = vec![strong_t(selected_summary(actions, None))];
            if actions.selected.with(BTreeSet::len) > count {
                heading.push(bulk_btn(
                    actions,
                    "btn sm ghost",
                    "Deselect hidden",
                    Box::new(move || {
                        actions.selected.set(actions.targets.get_untracked());
                        actions.last_selected.set(None);
                    }),
                ));
            }
            if count == 0 {
                return el("tray mass-bar", heading);
            }
            if let Some(summary) = actions
                .review
                .with(|r| r.as_ref().map(|r| r.action.summary(actions.app)))
            {
                return el_role(
                    "tray mass-bar",
                    "group",
                    "Review changes".into(),
                    false,
                    vec![
                        strong_t(summary),
                        span_t("", selected_summary(actions, None)),
                        btn("btn sm ghost", "Cancel", move || actions.review.set(None)),
                        btn_s(
                            "btn sm primary",
                            if count == 1 {
                                "Apply to 1 title".into()
                            } else {
                                format!("Apply to {count} titles")
                            },
                            move || confirm_bulk_action(actions),
                        ),
                    ],
                );
            }
            let is_tv = kind == "tv";
            let mut tv_options = Vec::new();
            let mut controls = vec![
                bulk_btn(
                    actions,
                    "btn sm",
                    "Start monitoring",
                    Box::new(move || run_bulk_action(actions, BulkAction::Monitoring(true))),
                ),
                bulk_btn(
                    actions,
                    "btn sm",
                    "Stop monitoring",
                    Box::new(move || run_bulk_action(actions, BulkAction::Monitoring(false))),
                ),
            ];
            if is_tv {
                tv_options.push(el2(
                    "flex g-4 ai-c",
                    select_ex(
                        "",
                        "input-sm",
                        "Quality profile to assign",
                        Box::new(move || profile_pick.get()),
                        Box::new(move |v| profile_pick.set(v)),
                        Box::new(move || {
                            profile_options(
                                actions.profiles,
                                actions.items,
                                kind,
                                "Quality profile…",
                            )
                        }),
                    ),
                    bulk_btn_dis(
                        "btn sm",
                        "Set quality profile",
                        Box::new(move || {
                            actions.batch_busy.get() || profile_pick.get().trim().is_empty()
                        }),
                        Box::new(move || {
                            bulk_patch(
                                actions,
                                json!({ "quality_profile": profile_pick.get_untracked() }),
                                "Profile",
                            );
                        }),
                    ),
                ));
                tv_options.push(el2(
                    "flex g-4 ai-c",
                    select_static(
                        "input-sm",
                        "Episodes to monitor",
                        strategy_pick,
                        MONITOR_STRATEGIES,
                    ),
                    bulk_btn(
                        actions,
                        "btn sm",
                        "Set episode monitoring",
                        Box::new(move || {
                            bulk_patch(
                                actions,
                                json!({ "monitor_type": strategy_pick.get_untracked() }),
                                "Season Pass",
                            );
                        }),
                    ),
                ));
                tv_options.push(el2(
                    "flex g-4 ai-c",
                    select_ex(
                        "",
                        "input-sm",
                        "Bucket to assign",
                        Box::new(move || bucket_pick.get()),
                        Box::new(move |v| bucket_pick.set(v)),
                        Box::new(move || bucket_options(actions.app)),
                    ),
                    bulk_btn(
                        actions,
                        "btn sm",
                        "Assign to bucket",
                        Box::new(move || {
                            bulk_patch(
                                actions,
                                json!({ "bucket_id": bucket_pick.get_untracked() }),
                                "Bucket",
                            );
                        }),
                    ),
                ));
            }
            let tag_btn = |lbl: &'static str, add: bool| {
                bulk_btn_dis(
                    "btn sm",
                    lbl,
                    Box::new(move || actions.batch_busy.get() || tag_pick.get().trim().is_empty()),
                    Box::new(move || {
                        let tag = tag_pick.get_untracked().trim().to_string();
                        if !tag.is_empty() {
                            run_bulk_action(actions, BulkAction::Tags { tag, add });
                        }
                    }),
                )
            };
            let tag_row = vec![
                input_aria("text", "input-sm", "Tag name", "Tag name", tag_pick, None),
                tag_btn("Add tag", true),
                tag_btn("Remove tag", false),
            ];
            let video_only = actions.targets.with(|ids| {
                actions.items.with(|rows| {
                    rows.iter()
                        .filter(|it| {
                            ids.contains(s_field(it, &["id"])) && show_tags::is_movie(it).is_some()
                        })
                        .count()
                        == ids.len()
                })
            });
            if video_only {
                controls.push(details_box(
                    "mass-more",
                    "btn sm ghost",
                    text("Edit tags"),
                    vec![el("bulk-tags mass-more-row", tag_row)],
                ));
            }
            controls.push(el_role(
                "bulk-errors sensitive-text",
                "status",
                String::new(),
                false,
                vec![span_dyn("", Box::new(move || actions.batch_message.get()))],
            ));
            controls.push(bulk_btn(
                actions,
                "btn sm ghost",
                "Review removal",
                Box::new(move || {
                    let ids: Vec<String> = actions.targets.get_untracked().into_iter().collect();
                    if ids.is_empty() || actions.batch_busy.get_untracked() {
                        return;
                    }
                    let cnt = ids.len();
                    actions.app.delete_target.set(Some(DeleteTarget {
                        ids,
                        label: if cnt == 1 {
                            "1 selected title".into()
                        } else {
                            crate::api::fmt_suf(&cnt, " selected titles")
                        },
                    }));
                }),
            ));
            if is_tv {
                tv_options.push(el(
                    "flex wrap g-8 ai-c",
                    vec![
                        select_static(
                            "input-sm",
                            "Series type",
                            series_type_pick,
                            &[
                                ("standard", "Standard"),
                                ("daily", "Daily"),
                                ("anime", "Anime"),
                            ],
                        ),
                        bulk_btn(
                            actions,
                            "btn sm",
                            "Set series type",
                            Box::new(move || {
                                bulk_patch(
                                    actions,
                                    json!({ "series_type": series_type_pick.get_untracked() }),
                                    "Series type",
                                );
                            }),
                        ),
                        bulk_btn(
                            actions,
                            "btn sm",
                            "Use season folders",
                            Box::new(move || {
                                bulk_patch(
                                    actions,
                                    json!({ "season_folder": true }),
                                    "Season folders",
                                );
                            }),
                        ),
                        bulk_btn(
                            actions,
                            "btn sm",
                            "Stop using season folders",
                            Box::new(move || {
                                bulk_patch(
                                    actions,
                                    json!({ "season_folder": false }),
                                    "Season folders",
                                );
                            }),
                        ),
                    ],
                ));
                controls.insert(
                    2,
                    details_box(
                        "mass-more",
                        "btn sm ghost",
                        text("TV settings"),
                        vec![el("mass-more-row mass-tv-options", tv_options)],
                    ),
                );
            }
            el2(
                "tray mass-bar",
                el("flex wrap g-4 ai-c", heading),
                el("flex wrap g-8 ai-c mass-actions", controls),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitoring_ack_requires_matching_count_and_intent() {
        let reply = json!({"requested":10, "updated":4, "monitored":false});
        assert_eq!(monitoring_ack(&reply, 10, false), Some(4));
        assert_eq!(monitoring_ack(&reply, 10, true), None);
        assert_eq!(monitoring_ack(&reply, 4, false), None);
        assert_eq!(
            monitoring_ack(
                &json!({"requested":1,"updated":2,"monitored":true}),
                1,
                true
            ),
            None
        );
        assert_eq!(
            monitoring_ack(&json!({"requested":1,"monitored":false}), 1, false),
            None
        );
    }

    #[test]
    fn mass_edit_review_tracks_all_pages_and_invalidates_on_scope_change() {
        let rows: Vec<_> = (0..103).map(|i| json!({"id":i.to_string()})).collect();
        let across_pages = BTreeSet::from(["4".to_owned(), "102".to_owned()]);
        let ids = visible_selection(&rows, &(0..rows.len()).collect::<Vec<_>>(), &across_pages);
        let scope = BulkScope {
            epoch: 3,
            revision: "rev-1".into(),
            sort: "title".into(),
            filters: vec!["monitored".into()],
        };
        let review = BulkReview {
            action: BulkAction::Patch {
                body: json!({"monitor_type":"future"}),
                label: "Season Pass",
            },
            scope: scope.clone(),
            ids: ids.clone(),
            selected: across_pages.clone(),
        };
        assert_eq!(ids, across_pages);
        assert!(review.matches(&scope, &ids, &across_pages));
        for changed in [
            BulkScope {
                revision: "rev-2".into(),
                ..scope.clone()
            },
            BulkScope {
                epoch: 4,
                ..scope.clone()
            },
            BulkScope {
                sort: "year".into(),
                ..scope.clone()
            },
            BulkScope {
                filters: vec!["all".into()],
                ..scope.clone()
            },
        ] {
            assert!(!review.matches(&changed, &ids, &across_pages));
        }
        let mut hidden = across_pages.clone();
        hidden.insert("80".into());
        assert!(!review.matches(&scope, &ids, &hidden));
        assert!(!review.matches(
            &scope,
            &visible_selection(&rows, &[4], &across_pages),
            &across_pages
        ));
    }

    #[test]
    fn mass_edit_only_targets_selected_titles_in_current_results() {
        let rows: Vec<_> = (0..13).map(|i| json!({"id": i.to_string()})).collect();
        let selected: BTreeSet<_> = (0..12).map(|i| i.to_string()).collect();
        let all: Vec<_> = (0..rows.len()).collect();
        assert_eq!(visible_selection(&rows, &all, &selected), selected);
        assert_eq!(
            visible_selection(&rows, &[12, 7], &selected),
            BTreeSet::from(["7".to_string()])
        );
        assert!(visible_selection(&rows, &[12], &selected).is_empty());
        assert!(visible_selection(&rows, &[], &selected).is_empty());
    }

    #[test]
    fn series_metadata_and_range_selection_behave_accurately() {
        let show = json!({
            "kind": "tv",
            "metadata_json": {
                "series_status": "Continuing",
                "series_type": "Anime",
                "network": "NHK",
                "season_count": 4,
                "episode_count": 100,
                "episode_file_count": 73
            }
        });
        assert_eq!(series_status_key(&show), "continuing");
        assert_eq!(series_status_label("continuing"), "Continuing");
        assert_eq!(series_type_key(&show), "anime");
        assert_eq!(series_network(&show), "NHK");
        assert_eq!(season_count(&show), 4);
        assert_eq!(episode_counts(&show), Some((73, 100)));
        assert_eq!(missing_episodes(&show), 27);
        assert_eq!(
            series_status_key(&json!({"status":"ended","metadata_json":{}})),
            "ended"
        );
        let ids: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(select_range(&ids, Some("b"), "d"), vec!["b", "c", "d"]);
        assert_eq!(select_range(&ids, Some("d"), "b"), vec!["b", "c", "d"]);
        assert_eq!(select_range(&ids, None, "c"), vec!["c"]);
        assert!(show_tags::results(
            &json!({"requested":2,"updated_count":1,"failed_count":1,"errors":{"b":"Bad"}}),
            &["a".into(), "b".into()]
        )
        .is_ok());
        assert!(show_tags::results(
            &json!({"requested":1,"updated_count":1,"failed_count":0,"errors":{}}),
            &["a".into(), "b".into()]
        )
        .is_err());
    }
}
