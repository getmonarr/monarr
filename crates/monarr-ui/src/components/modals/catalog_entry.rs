use crate::api::{s_field, spawn_req_res, url_encode};
use crate::components::dom;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DetailTarget};
use leptos::prelude::*;

const CHILD_KINDS: &[(&str, &[(&str, &str)])] = &[
    ("tv", &[("episode", "Episode"), ("season", "Season")]),
    (
        "music",
        &[
            ("edition", "Edition"),
            ("track", "Track"),
            ("album", "Album"),
        ],
    ),
    ("book", &[("edition", "Edition"), ("work", "Work")]),
    (
        "audiobook",
        &[("chapter", "Chapter"), ("edition", "Edition")],
    ),
    ("comic", &[("issue", "Issue"), ("collection", "Collection")]),
    (
        "manga",
        &[("chapter", "Chapter"), ("collection", "Collection")],
    ),
];

const PARENT_KINDS: &[(&str, &str, &[&str])] = &[
    ("tv", "episode", &["season"]),
    ("music", "track", &["edition"]),
    ("music", "edition", &["album"]),
    ("book", "edition", &["work"]),
    ("audiobook", "chapter", &["edition"]),
    ("comic", "issue", &["collection"]),
    ("manga", "chapter", &["collection"]),
];

const INDEX_LABELS: &[(&str, &str, &str, Option<&str>)] = &[
    ("tv", "episode", "Season #", Some("Episode #")),
    ("tv", "season", "Season #", None),
    ("music", "track", "Track #", Some("Disc #")),
    ("music", "edition", "Edition #", None),
    ("music", "album", "Album #", None),
    ("book", "edition", "Edition #", Some("Volume #")),
    ("book", "work", "Work #", None),
    ("audiobook", "chapter", "Chapter #", Some("Part #")),
    ("audiobook", "edition", "Edition #", None),
    ("comic", "issue", "Issue #", Some("Volume #")),
    ("comic", "collection", "Collection #", None),
    ("manga", "collection", "Collection #", None),
    ("manga", "chapter", "Chapter #", Some("Volume #")),
];

pub(super) fn native_kinds_for_modules(
    has_tv: bool,
    has_movies: bool,
    has_music: bool,
    has_books: bool,
    has_illustrated: bool,
) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    if has_tv {
        out.push(("tv", "TV"));
    }
    if has_movies {
        out.push(("movie", "Movie"));
    }
    if has_music {
        out.push(("music", "Music"));
    }
    if has_books {
        out.push(("book", "Book"));
        out.push(("audiobook", "Audiobook"));
    }
    if has_illustrated {
        out.push(("comic", "Comic"));
        out.push(("manga", "Manga"));
    }
    out
}

pub(super) fn active_native_kinds(app: AppState) -> Vec<(&'static str, &'static str)> {
    native_kinds_for_modules(
        app.module_active("media-tv"),
        app.module_active("media-movies"),
        app.module_active("media-music"),
        app.module_active("media-books"),
        app.module_active("media-illustrated"),
    )
}

// Catalog matching uses format names for audio and reading material.
// Keep choices aligned with assess_format in monarr-scoring/src/catalog.rs.
pub(crate) fn catalog_formats(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "music" => &[
            ("lossless-flac", "FLAC"),
            ("lossless-flac-24bit", "24-bit FLAC only"),
            ("music-mp3", "MP3"),
        ],
        "audiobook" => &[
            ("default", "M4B or MP3"),
            ("audiobook-m4b", "M4B only"),
            ("audiobook-mp3", "MP3 only"),
        ],
        "book" => &[("default", "EPUB")],
        "comic" | "manga" => &[("default", "CBZ")],
        _ => &[],
    }
}

pub(super) fn format_control(kind: &str, profile: RwSignal<String>) -> Option<AnyView> {
    let choices = catalog_formats(kind);
    let (_, first) = choices.first()?;
    let current = profile.get_untracked();
    let saved = !current.is_empty() && !choices.iter().any(|(val, _)| *val == current);
    if choices.len() == 1 && !saved {
        return Some(dom::div_t(
            "field-hint",
            crate::api::fmt_pre("Automatic searches look for ", first),
        ));
    }
    let mut options: Vec<_> = choices
        .iter()
        .map(|(value, label)| (value.to_string(), label.to_string()))
        .collect();
    if saved {
        let label = crate::api::fmt_pre("Current profile · ", &current);
        options.insert(0, (current, label));
    }
    Some(dom::labelled_control(
        "Format for automatic searches",
        dom::select_sig("", options, profile),
    ))
}

pub(super) fn default_catalog_profile(kind: &str) -> &'static str {
    if kind.trim().eq_ignore_ascii_case("music") {
        "lossless-flac"
    } else {
        "default"
    }
}

pub(super) fn build_native_item_payload(
    kind: &str,
    title: &str,
    year_raw: &str,
    root_raw: &str,
    bucket_id: &str,
    monitored: bool,
    allowed_kinds: &[(&str, &str)],
) -> Result<Value, String> {
    let kind_norm = allowed_kinds
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(kind.trim()))
        .map(|(k, _)| *k)
        .ok_or_else(|| "Selected media type is not available.".to_string())?;
    let title_trimmed = title.trim();
    if title_trimmed.is_empty() {
        return Err("Title is required.".to_string());
    }
    let year_opt = {
        let y = year_raw.trim();
        if y.is_empty() {
            None
        } else {
            let parsed = y
                .parse::<u16>()
                .ok()
                .filter(|&n| (1000..=9999).contains(&n))
                .ok_or_else(|| "Year must be a 4-digit year (e.g. 2024).".to_string())?;
            Some(parsed)
        }
    };
    let mut payload = json!({
        "kind": kind_norm,
        "title": title_trimmed,
        "quality_profile": default_catalog_profile(kind_norm),
        "monitored": monitored,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(y) = year_opt {
            obj.insert("year".into(), json!(y));
        }
        let root = root_raw.trim();
        if !root.is_empty() {
            obj.insert("root_path".into(), json!(root));
        }
        let b = bucket_id.trim();
        if !b.is_empty() {
            obj.insert("bucket_id".into(), json!(b));
        }
    }
    Ok(payload)
}

pub(super) fn child_node_kinds_for_item(
    item_kind: &str,
) -> &'static [(&'static str, &'static str)] {
    let ik = item_kind.trim();
    CHILD_KINDS
        .iter()
        .find(|(k, _)| ik.eq_ignore_ascii_case(k))
        .map_or(&[][..], |(_, v)| *v)
}

pub(super) fn valid_parent_node_kinds(
    item_kind: &str,
    child_kind: &str,
) -> &'static [&'static str] {
    let (ik, ck) = (item_kind.trim(), child_kind.trim());
    PARENT_KINDS
        .iter()
        .find(|(i, c, _)| ik.eq_ignore_ascii_case(i) && ck.eq_ignore_ascii_case(c))
        .map_or(&[][..], |(_, _, p)| *p)
}

pub(super) fn is_parent_required(item_kind: &str, child_kind: &str) -> bool {
    item_kind.trim().eq_ignore_ascii_case("music")
        && child_kind.trim().eq_ignore_ascii_case("track")
}

pub(super) fn index_and_secondary_labels(
    item_kind: &str,
    child_kind: &str,
) -> (&'static str, Option<&'static str>) {
    let (ik, ck) = (item_kind.trim(), child_kind.trim());
    INDEX_LABELS
        .iter()
        .find(|(i, c, _, _)| ik.eq_ignore_ascii_case(i) && ck.eq_ignore_ascii_case(c))
        .map_or(("Index #", None), |(_, _, idx, sec)| (*idx, *sec))
}

pub(super) fn valid_parent_options(
    item_kind: &str,
    child_kind: &str,
    nodes: &[Value],
) -> Vec<(String, String)> {
    let required = is_parent_required(item_kind, child_kind);
    let mut opts = vec![(String::new(), String::new())];
    let allowed = valid_parent_node_kinds(item_kind, child_kind);
    if !allowed.is_empty() {
        for n in nodes {
            let nid = s_field(n, &["id"]).trim();
            let nk = s_field(n, &["node_kind"]).trim();
            if nid.is_empty() || !allowed.iter().any(|k| nk.eq_ignore_ascii_case(k)) {
                continue;
            }
            let code = super::format_node_label(item_kind, n);
            let title = s_field(n, &["title"]).trim();
            let label = if title.is_empty() {
                code
            } else {
                crate::api::sbuf!(code, " · ", title)
            };
            opts.push((nid.to_string(), label));
        }
    }
    opts[0].1 = if required && opts.len() == 1 {
        "Create an Edition first"
    } else if required {
        "Select parent..."
    } else {
        "No Parent"
    }
    .to_string();
    opts
}

pub(super) fn default_child_node_kind(item_kind: &str, nodes: &[Value]) -> String {
    if item_kind.trim().eq_ignore_ascii_case("music") {
        let has_edition = nodes.iter().any(|n| {
            !s_field(n, &["id"]).trim().is_empty()
                && s_field(n, &["node_kind"])
                    .trim()
                    .eq_ignore_ascii_case("edition")
        });
        return if has_edition { "track" } else { "edition" }.to_string();
    }
    child_node_kinds_for_item(item_kind)
        .first()
        .map(|(k, _)| (*k).to_string())
        .unwrap_or_default()
}

pub(super) fn default_parent_id(
    item_kind: &str,
    child_kind: &str,
    valid_parents: &[(String, String)],
) -> String {
    if !is_parent_required(item_kind, child_kind) {
        return String::new();
    }
    let mut sole: Option<&str> = None;
    for (id, _) in valid_parents {
        if id.is_empty() {
            continue;
        }
        if sole.is_some() {
            return String::new();
        }
        sole = Some(id.as_str());
    }
    sole.unwrap_or_default().to_string()
}

pub(super) fn build_child_node_payload(
    item_kind: &str,
    node_kind: &str,
    title: &str,
    parent_id: &str,
    index_raw: &str,
    secondary_raw: &str,
    valid_parents: &[(String, String)],
) -> Result<Value, String> {
    let nk = child_node_kinds_for_item(item_kind)
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(node_kind.trim()))
        .map(|(k, _)| *k)
        .ok_or_else(|| "Unsupported entry type for this title.".to_string())?;
    let title_trimmed = title.trim();
    if title_trimmed.is_empty() {
        return Err("Title is required.".to_string());
    }
    let parent_req = is_parent_required(item_kind, nk);
    let parent_trimmed = parent_id.trim();
    if parent_trimmed.is_empty() {
        if parent_req {
            return Err("Parent Edition is required for a track.".to_string());
        }
    } else if !valid_parents
        .iter()
        .any(|(id, _)| !id.is_empty() && id == parent_trimmed)
    {
        return Err("Selected parent is no longer valid.".to_string());
    }
    let is_tv = item_kind.trim().eq_ignore_ascii_case("tv");
    let (idx_lbl, sec_lbl) = index_and_secondary_labels(item_kind, nk);
    let idx_opt = parse_pos_i32(index_raw, idx_lbl.trim_end_matches(" #"))?;
    if (parent_req || is_tv) && idx_opt.is_none() {
        return Err(crate::api::sbuf!(
            idx_lbl.trim_end_matches(" #"),
            " must be a positive whole number."
        ));
    }
    let sec_opt = if let Some(lbl) = sec_lbl {
        let parsed = parse_pos_i32(secondary_raw, lbl.trim_end_matches(" #"))?;
        if is_tv && nk == "episode" && parsed.is_none() {
            return Err(crate::api::sbuf!(
                lbl.trim_end_matches(" #"),
                " must be a positive whole number."
            ));
        }
        if parent_req {
            Some(parsed.unwrap_or(1))
        } else {
            parsed
        }
    } else {
        None
    };

    let mut payload = json!({
        "node_kind": nk,
        "title": title_trimmed,
        "monitored": true,
    });
    if let Some(obj) = payload.as_object_mut() {
        if !parent_trimmed.is_empty() {
            obj.insert("parent_node_id".into(), json!(parent_trimmed));
        }
        if let Some(idx) = idx_opt {
            obj.insert("index_number".into(), json!(idx));
        }
        if let Some(sec) = sec_opt {
            obj.insert("secondary_index".into(), json!(sec));
        }
    }
    Ok(payload)
}

fn parse_pos_i32(raw: &str, label: &str) -> Result<Option<i32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed
        .parse::<i32>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| crate::api::sbuf!(label, " must be a positive whole number."))?;
    Ok(Some(parsed))
}

#[inline(never)]
fn err_banner(err_msg: RwSignal<Option<String>>) -> AnyView {
    dom::dyn_v_boxed(Box::new(move || match err_msg.get() {
        Some(err) => dom::div_t("banner danger", err),
        None => dom::empty(),
    }))
}

#[inline(never)]
fn title_field(ph: &'static str, sig: RwSignal<String>, on_enter: Box<dyn Fn()>) -> AnyView {
    dom::label_field(
        "",
        "Title *",
        dom::input_aria("text", "f-180", ph, "", sig, Some(on_enter)),
    )
}

#[inline(never)]
fn select_field(
    label: &'static str,
    aria: &'static str,
    sig: RwSignal<String>,
    err_msg: RwSignal<Option<String>>,
    opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
) -> AnyView {
    dom::label_field(
        "",
        label,
        dom::select_ex(
            "",
            "input-sm",
            aria,
            Box::new(move || sig.get()),
            Box::new(move |v| {
                sig.set(v);
                err_msg.set(None);
            }),
            opts,
        ),
    )
}

#[inline(never)]
fn submit_row(
    btn_cls: &'static str,
    idle_lbl: &'static str,
    busy: RwSignal<bool>,
    on_submit: Box<dyn Fn()>,
) -> AnyView {
    dom::el(
        "flex jc-end",
        vec![dom::btn_busy_lbl(
            btn_cls,
            idle_lbl,
            "Adding...",
            Box::new(move || busy.get()),
            on_submit,
        )],
    )
}

#[derive(Clone, Copy)]
struct NativeItemForm {
    open_tick: RwSignal<u64>,
    kind: RwSignal<String>,
    title: RwSignal<String>,
    year: RwSignal<String>,
    root_path: RwSignal<String>,
    sel_bucket: RwSignal<String>,
    monitored: RwSignal<bool>,
    profile: RwSignal<String>,
    busy: RwSignal<bool>,
    err_msg: RwSignal<Option<String>>,
}

#[inline(never)]
fn submit_native_item(app: AppState, f: NativeItemForm) {
    if f.busy.get_untracked() {
        return;
    }
    let session = f.open_tick.get_untracked();
    let allowed = untrack(|| active_native_kinds(app));
    let t_raw = f.title.get_untracked();
    let selected = f.kind.get_untracked();
    let y = f.year.get_untracked();
    let root = f.root_path.get_untracked();
    let bucket = f.sel_bucket.get_untracked();
    let monitor = f.monitored.get_untracked();
    let profile = f.profile.get_untracked();
    let mut payload =
        match build_native_item_payload(&selected, &t_raw, &y, &root, &bucket, monitor, &allowed) {
            Ok(p) => p,
            Err(msg) => {
                f.err_msg.set(Some(msg));
                return;
            }
        };
    if catalog_formats(&selected)
        .iter()
        .any(|(value, _)| *value == profile)
    {
        payload["quality_profile"] = json!(profile.clone());
    }
    f.err_msg.set(None);
    f.busy.set(true);
    let t_toast = t_raw.trim().to_string();
    spawn_req_res(
        "POST",
        "/api/v1/library".to_string(),
        Some(payload),
        Box::new(move |res| {
            // A previous save may finish after the user closed the panel,
            // switched modes or started another draft in the same panel.
            let current = f.open_tick.try_get_untracked() == Some(session)
                && f.busy.try_get_untracked() == Some(true);
            if current {
                f.busy.set(false);
            }
            let same_draft = current
                && f.kind.get_untracked() == selected
                && f.title.get_untracked() == t_raw
                && f.year.get_untracked() == y
                && f.root_path.get_untracked() == root
                && f.sel_bucket.get_untracked() == bucket
                && f.monitored.get_untracked() == monitor
                && f.profile.get_untracked() == profile;
            match res {
                Ok(v) => {
                    let created_id = s_field(&v, &["id"]).trim().to_string();
                    app.toast("ok", crate::api::fmt_pre("Added ", &t_toast));
                    app.refresh_buckets();
                    app.trigger_refresh();
                    if !same_draft {
                        return;
                    }
                    let _ = app.find_add_open.try_set(None);
                    if !created_id.is_empty() {
                        let _ = app.detail_target.try_set(Some(DetailTarget {
                            item_id: created_id,
                            initial_tab: "overview".to_string(),
                        }));
                    }
                }
                Err(e) if same_draft => f.err_msg.set(Some(e.to_string())),
                Err(e) => app.toast("danger", e.to_string()),
            }
        }),
    );
}

#[inline(never)]
pub(super) fn native_manual_add_panel(
    app: AppState,
    sel_bucket: RwSignal<String>,
    monitored: RwSignal<bool>,
    open_tick: RwSignal<u64>,
    source: String,
    options: AnyView,
) -> AnyView {
    let kinds = untrack(|| active_native_kinds(app));
    if kinds.is_empty() {
        return dom::div_t(
            "banner warn",
            "No manual media types are enabled.".to_string(),
        );
    }

    let default_kind = kinds
        .iter()
        .find(|(id, _)| *id == source)
        .unwrap_or(&kinds[0])
        .0;
    let kind = dom::sig_str(default_kind);
    let profile = dom::sig_str(default_catalog_profile(default_kind));
    let title = dom::sig_str("");
    let year = dom::sig_str("");
    let root_path = dom::sig_str("");
    let busy = dom::sig_bool(false);
    let err_msg = dom::sig_opt_str();

    Effect::new(move |_| {
        let _ = open_tick.get();
        title.set(String::new());
        year.set(String::new());
        root_path.set(String::new());
        busy.set(false);
        err_msg.set(None);
        kind.set(default_kind.to_string());
    });

    let form = NativeItemForm {
        profile,
        open_tick,
        kind,
        title,
        year,
        root_path,
        sel_bucket,
        monitored,
        busy,
        err_msg,
    };
    let submit = move || {
        submit_native_item(app, form);
    };

    Effect::new(move |_| {
        let allowed = active_native_kinds(app);
        if !allowed.iter().any(|(id, _)| *id == kind.get_untracked()) {
            // Do not silently reclassify an in-progress entry.
            kind.set(String::new());
            err_msg.set(Some(
                "Media type unavailable. Select an enabled type.".to_string(),
            ));
        }
    });
    let kind_sel = select_field(
        "Media Type",
        "Media type",
        kind,
        err_msg,
        Box::new(move || {
            let mut opts: Vec<_> = active_native_kinds(app)
                .into_iter()
                .map(|(k, lbl)| (k.to_string(), lbl.to_string()))
                .collect();
            if kind.get().is_empty() {
                opts.insert(0, (String::new(), "Select media type".to_string()));
            }
            opts
        }),
    );

    dom::el(
        "subbox stack g-8",
        vec![
            dom::el(
                "flex wrap g-8",
                vec![
                    kind_sel,
                    title_field("Enter title...", title, Box::new(submit)),
                ],
            ),
            dom::el(
                "flex wrap g-8",
                vec![
                    dom::num_field("Year (optional)", "1000", "1", "2024", year),
                    dom::field_input(
                        "Root Folder (optional)",
                        "Default folder if blank",
                        root_path,
                    ),
                ],
            ),
            dom::dyn_v(move || {
                let media = kind.get();
                let _ = open_tick.get();
                profile.set(default_catalog_profile(&media).into());
                format_control(&media, profile).unwrap_or_else(dom::empty)
            }),
            options,
            err_banner(err_msg),
            dom::el1(
                "flex jc-end",
                dom::btn_dyn(
                    || "btn primary",
                    move || busy.get(),
                    move || {
                        if busy.get() {
                            "Adding…"
                        } else if monitored.get() {
                            "Add and monitor"
                        } else {
                            "Add to library"
                        }
                        .to_string()
                    },
                    submit,
                ),
            ),
        ],
    )
}

#[derive(Clone, Copy)]
struct ChildNodeForm {
    node_kind: RwSignal<String>,
    parent_id: RwSignal<String>,
    title: RwSignal<String>,
    index_num: RwSignal<String>,
    sec_num: RwSignal<String>,
    busy: RwSignal<bool>,
    err_msg: RwSignal<Option<String>>,
}

#[inline(never)]
fn submit_child_node(
    app: AppState,
    ctx_sv: StoredValue<(String, String, Vec<Value>)>,
    f: ChildNodeForm,
) {
    if f.busy.get_untracked() {
        return;
    }
    let nk = f.node_kind.get_untracked();
    let t_raw = f.title.get_untracked();
    let p_raw = f.parent_id.get_untracked();
    let idx_raw = f.index_num.get_untracked();
    let sec_raw = f.sec_num.get_untracked();
    let (expected_id, url, payload) = match ctx_sv.with_value(|(iid, ik, ns)| {
        let valid_parents = valid_parent_options(ik, &nk, ns);
        build_child_node_payload(ik, &nk, &t_raw, &p_raw, &idx_raw, &sec_raw, &valid_parents).map(
            |payload| {
                (
                    iid.clone(),
                    crate::api::fmt_wrap("/api/v1/library/", &url_encode(iid), "/nodes"),
                    payload,
                )
            },
        )
    }) {
        Ok(v) => v,
        Err(msg) => {
            f.err_msg.set(Some(msg));
            return;
        }
    };
    f.err_msg.set(None);
    f.busy.set(true);
    let t_toast = t_raw.trim().to_string();
    spawn_req_res(
        "POST",
        url,
        Some(payload),
        Box::new(move |res| {
            let still_here = app
                .detail_target
                .get_untracked()
                .is_some_and(|t| t.item_id == expected_id);
            if !still_here {
                return;
            }
            let _ = f.busy.try_set(false);
            match res {
                Ok(_) => {
                    let _ = f.title.try_set(String::new());
                    let _ = f.index_num.try_set(String::new());
                    let _ = f.sec_num.try_set(String::new());
                    let _ = f.err_msg.try_set(None);
                    app.toast("ok", crate::api::fmt_pre("Added ", &t_toast));
                    app.trigger_refresh();
                }
                Err(e) => {
                    let _ = f.err_msg.try_set(Some(e.to_string()));
                }
            }
        }),
    );
}

#[inline(never)]
pub(super) fn native_node_add_disclosure(
    app: AppState,
    item_id: String,
    item_kind: String,
    nodes: Vec<Value>,
) -> AnyView {
    let add_label = match item_kind.as_str() {
        "tv" => "Add an episode or season",
        "music" => "Add a track, album or edition",
        "book" => "Add an edition or work",
        "audiobook" => "Add a chapter or edition",
        "comic" => "Add an issue or collection",
        "manga" => "Add a chapter or collection",
        _ => "Add to this title",
    };
    let default_nk = default_child_node_kind(&item_kind, &nodes);
    let initial_parents = valid_parent_options(&item_kind, &default_nk, &nodes);
    let default_p = default_parent_id(&item_kind, &default_nk, &initial_parents);
    let node_kind = dom::sig_str(&default_nk);
    let parent_id = dom::sig_str(&default_p);
    let title = dom::sig_str("");
    let index_num = dom::sig_str("");
    let sec_num = dom::sig_str("");
    let busy = dom::sig_bool(false);
    let err_msg = dom::sig_opt_str();

    let ctx_sv = StoredValue::new((item_id, item_kind, nodes));

    let child_form = ChildNodeForm {
        node_kind,
        parent_id,
        title,
        index_num,
        sec_num,
        busy,
        err_msg,
    };
    let submit = move || {
        submit_child_node(app, ctx_sv, child_form);
    };

    let kind_sel = dom::label_field(
        "",
        "Entry Type",
        dom::select_ex(
            "",
            "input-sm",
            "Entry type",
            Box::new(move || node_kind.get()),
            Box::new(move |next_nk| {
                ctx_sv.with_value(|(_, ik_cur, ns)| {
                    let next_parents = valid_parent_options(ik_cur, &next_nk, ns);
                    let cur_p = parent_id.get_untracked();
                    if cur_p.is_empty()
                        || !next_parents
                            .iter()
                            .any(|(id, _)| !id.is_empty() && id == &cur_p)
                    {
                        parent_id.set(default_parent_id(ik_cur, &next_nk, &next_parents));
                    }
                });
                node_kind.set(next_nk);
                err_msg.set(None);
            }),
            Box::new(move || {
                ctx_sv.with_value(|(_, ik, _)| {
                    child_node_kinds_for_item(ik)
                        .iter()
                        .map(|(k, l)| ((*k).to_string(), (*l).to_string()))
                        .collect()
                })
            }),
        ),
    );

    let dynamic_fields = dom::dyn_v_boxed(Box::new(move || {
        let nk = node_kind.get();
        ctx_sv.with_value(|(_, ik, ns)| {
            let valid_parents = valid_parent_options(ik, &nk, ns);
            let show_parent = !valid_parent_node_kinds(ik, &nk).is_empty();
            let parent_req = is_parent_required(ik, &nk);
            let (idx_lbl, sec_lbl) = index_and_secondary_labels(ik, &nk);

            let mut fields = Vec::with_capacity(3);
            if show_parent {
                fields.push(select_field(
                    if parent_req {
                        "Parent *"
                    } else {
                        "Parent (optional)"
                    },
                    "Parent",
                    parent_id,
                    err_msg,
                    Box::new(move || valid_parents.clone()),
                ));
            }
            fields.push(dom::num_field(idx_lbl, "1", "1", "1", index_num));
            if let Some(sl) = sec_lbl {
                fields.push(dom::num_field(sl, "1", "1", "1", sec_num));
            }
            dom::el("flex wrap g-8", fields)
        })
    }));

    let body = vec![dom::el(
        "stack g-8 mt-8",
        vec![
            dom::el(
                "flex wrap g-8",
                vec![
                    kind_sel,
                    title_field("Entry title...", title, Box::new(submit)),
                ],
            ),
            dynamic_fields,
            err_banner(err_msg),
            submit_row("btn xs primary", "Add entry", busy, Box::new(submit)),
        ],
    )];

    dom::details_box(
        "subbox",
        "field-label",
        dom::span_t("field-label", add_label.to_string()),
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_kinds_respect_compiled_modules_without_tv_fallback() {
        assert!(native_kinds_for_modules(false, false, false, false, false).is_empty());
        assert_eq!(
            native_kinds_for_modules(false, false, true, false, false),
            vec![("music", "Music")]
        );
        assert_eq!(
            native_kinds_for_modules(false, false, false, true, true),
            vec![
                ("book", "Book"),
                ("audiobook", "Audiobook"),
                ("comic", "Comic"),
                ("manga", "Manga"),
            ]
        );
        let err = build_native_item_payload(
            "tv",
            "Fallback Show",
            "",
            "",
            "",
            true,
            &native_kinds_for_modules(false, false, true, false, false),
        )
        .unwrap_err();
        assert!(err.contains("not available"));
    }

    #[test]
    fn build_native_item_payload_applies_defaults_and_validates_inputs() {
        let kinds = native_kinds_for_modules(false, false, true, true, false);
        assert!(build_native_item_payload("music", "   ", "", "", "", true, &kinds).is_err());
        assert!(build_native_item_payload("music", "Kid A", "abc", "", "", true, &kinds).is_err());

        let music = build_native_item_payload(
            "music", " Kid A ", "2000", " /music ", "bucket-1", true, &kinds,
        )
        .unwrap();
        assert_eq!(music["kind"].as_str(), Some("music"));
        assert_eq!(music["title"].as_str(), Some("Kid A"));
        assert_eq!(music["year"].as_u64(), Some(2000));
        assert_eq!(music["root_path"].as_str(), Some("/music"));
        assert_eq!(music["bucket_id"].as_str(), Some("bucket-1"));
        assert_eq!(music["quality_profile"].as_str(), Some("lossless-flac"));
        assert_eq!(music["monitored"].as_bool(), Some(true));

        let book = build_native_item_payload("book", "Dune", "", "", "", false, &kinds).unwrap();
        assert_eq!(book["quality_profile"].as_str(), Some("default"));
        assert_eq!(book["monitored"].as_bool(), Some(false));
        assert!(book.get("year").is_none());
        assert!(book.get("root_path").is_none());
    }

    #[test]
    fn child_node_payload_filters_valid_parents_and_maps_disc_and_index() {
        let nodes = vec![
            json!({ "id": "ed-1", "node_kind": "edition", "index_number": 1, "title": "Kid A" }),
            json!({ "id": "", "node_kind": "edition", "index_number": 2, "title": "No ID" }),
            json!({ "id": "trk-1", "node_kind": "track", "index_number": 1, "title": "Intro" }),
            json!({ "id": "alb-1", "node_kind": "album", "index_number": 1, "title": "Kid A" }),
        ];
        let parents = valid_parent_options("music", "track", &nodes);
        assert_eq!(parents.len(), 2);
        assert_eq!(parents[0].0, "");
        assert_eq!(parents[1].0, "ed-1");

        // Stale or non-existent parent ID is rejected.
        assert!(build_child_node_payload(
            "music", "track", "In Limbo", "trk-1", "3", "2", &parents
        )
        .is_err());
        // Valid parent, track index, and disc (secondary_index) succeed.
        let track =
            build_child_node_payload("music", "track", "In Limbo", "ed-1", "3", "2", &parents)
                .unwrap();
        assert_eq!(track["node_kind"].as_str(), Some("track"));
        assert_eq!(track["parent_node_id"].as_str(), Some("ed-1"));
        assert_eq!(track["index_number"].as_i64(), Some(3));
        assert_eq!(track["secondary_index"].as_i64(), Some(2));
        assert_eq!(track["monitored"].as_bool(), Some(true));

        // Album ignores disc/secondary_index and supports no parent.
        let alb_parents = valid_parent_options("music", "album", &nodes);
        assert_eq!(alb_parents.len(), 1);
        let album =
            build_child_node_payload("music", "album", "Amnesiac", "", "2", "9", &alb_parents)
                .unwrap();
        assert_eq!(album["node_kind"].as_str(), Some("album"));
        assert!(album.get("parent_node_id").is_none());
        assert!(album.get("secondary_index").is_none());
        assert_eq!(album["index_number"].as_i64(), Some(2));
    }

    #[test]
    fn music_onboarding_defaults_to_edition_holds_orphan_tracks_and_defaults_disc() {
        // Fresh artist with no editions defaults to Edition.
        assert_eq!(default_child_node_kind("music", &[]), "edition");
        let empty_parents = valid_parent_options("music", "track", &[]);
        assert_eq!(empty_parents.len(), 1);
        assert_eq!(default_parent_id("music", "track", &empty_parents), "");

        // Orphan track is held with a plain error.
        let orphan_err =
            build_child_node_payload("music", "track", "Everything", "", "1", "", &empty_parents)
                .unwrap_err();
        assert!(orphan_err.contains("Edition"));
        assert!(!orphan_err.to_ascii_lowercase().contains("node"));
        assert!(!orphan_err.contains("/api"));

        // Creating an edition succeeds without parent.
        let ed_parents = valid_parent_options("music", "edition", &[]);
        let edition =
            build_child_node_payload("music", "edition", "Standard", "", "1", "", &ed_parents)
                .unwrap();
        assert_eq!(edition["node_kind"].as_str(), Some("edition"));
        assert!(edition.get("parent_node_id").is_none());

        // Once one edition exists, default switches to Track and auto-selects sole parent.
        let one_ed = vec![
            json!({ "id": "ed-1", "node_kind": "edition", "index_number": 1, "title": "Standard" }),
        ];
        assert_eq!(default_child_node_kind("music", &one_ed), "track");
        let parents_one = valid_parent_options("music", "track", &one_ed);
        assert_eq!(default_parent_id("music", "track", &parents_one), "ed-1");

        // Track requires positive explicit track # and defaults empty Disc # to 1.
        assert!(build_child_node_payload(
            "music",
            "track",
            "Everything",
            "ed-1",
            "",
            "",
            &parents_one
        )
        .is_err());
        assert!(build_child_node_payload(
            "music",
            "track",
            "Everything",
            "ed-1",
            "0",
            "",
            &parents_one
        )
        .is_err());
        let valid_track = build_child_node_payload(
            "music",
            "track",
            "Everything",
            "ed-1",
            "1",
            "",
            &parents_one,
        )
        .unwrap();
        assert_eq!(valid_track["parent_node_id"].as_str(), Some("ed-1"));
        assert_eq!(valid_track["index_number"].as_i64(), Some(1));
        assert_eq!(valid_track["secondary_index"].as_i64(), Some(1));

        // Multiple editions ask the user to select rather than auto-selecting.
        let two_eds = vec![
            json!({ "id": "ed-1", "node_kind": "edition", "index_number": 1, "title": "Standard" }),
            json!({ "id": "ed-2", "node_kind": "edition", "index_number": 2, "title": "Deluxe" }),
        ];
        let parents_two = valid_parent_options("music", "track", &two_eds);
        assert_eq!(default_parent_id("music", "track", &parents_two), "");
    }

    #[test]
    fn child_node_payload_supports_book_and_comic_entries_with_plain_errors() {
        let comic_nodes = vec![
            json!({ "id": "col-1", "node_kind": "collection", "index_number": 1, "title": "Omnibus" }),
        ];
        let comic_parents = valid_parent_options("comic", "issue", &comic_nodes);
        assert_eq!(comic_parents.len(), 2);
        assert_eq!(
            index_and_secondary_labels("comic", "issue"),
            ("Issue #", Some("Volume #"))
        );
        let issue = build_child_node_payload(
            "comic",
            "issue",
            "Issue 12",
            "col-1",
            "12",
            "3",
            &comic_parents,
        )
        .unwrap();
        assert_eq!(issue["node_kind"].as_str(), Some("issue"));
        assert_eq!(issue["parent_node_id"].as_str(), Some("col-1"));
        assert_eq!(issue["index_number"].as_i64(), Some(12));
        assert_eq!(issue["secondary_index"].as_i64(), Some(3));

        let book_nodes =
            vec![json!({ "id": "wrk-1", "node_kind": "work", "index_number": 1, "title": "Dune" })];
        let book_parents = valid_parent_options("book", "edition", &book_nodes);
        assert_eq!(
            index_and_secondary_labels("book", "edition"),
            ("Edition #", Some("Volume #"))
        );
        let edition = build_child_node_payload(
            "book",
            "edition",
            "Deluxe",
            "wrk-1",
            "2",
            "1",
            &book_parents,
        )
        .unwrap();
        assert_eq!(edition["node_kind"].as_str(), Some("edition"));
        assert_eq!(edition["parent_node_id"].as_str(), Some("wrk-1"));

        let empty_err =
            build_child_node_payload("book", "edition", "  ", "", "", "", &book_parents)
                .unwrap_err();
        assert!(!empty_err.to_ascii_lowercase().contains("node"));
        assert!(!empty_err.contains("/api"));
    }

    #[test]
    fn case_insensitive_and_trimmed_kinds_preserve_payload_and_label_semantics() {
        let all_kinds = native_kinds_for_modules(true, true, true, true, true);
        assert_eq!(
            build_native_item_payload(" Music ", "Kid A", "", "", "", true, &all_kinds).unwrap()
                ["kind"]
                .as_str(),
            Some("music")
        );
        assert_eq!(
            build_native_item_payload("tv", "Show", "", "", "", true, &all_kinds).unwrap()["kind"]
                .as_str(),
            Some("tv")
        );
        assert_eq!(
            build_native_item_payload(" MOVIE ", "Film", "", "", "", true, &all_kinds).unwrap()
                ["kind"]
                .as_str(),
            Some("movie")
        );
        assert!(build_native_item_payload("adult", "X", "", "", "", true, &all_kinds).is_err());
        assert_eq!(
            index_and_secondary_labels(" MUSIC ", " TRACK "),
            ("Track #", Some("Disc #"))
        );
        let nodes = vec![
            json!({ "id": "ed-1", "node_kind": " Edition ", "index_number": 1, "title": "Deluxe" }),
        ];
        assert_eq!(default_child_node_kind(" Music ", &nodes), "track");
        let parents = valid_parent_options(" Music ", " Track ", &nodes);
        assert_eq!(parents.len(), 2);
        let track =
            build_child_node_payload(" Music ", " TRACK ", " Air ", " ed-1 ", " 4 ", "", &parents)
                .unwrap();
        assert_eq!(track["node_kind"].as_str(), Some("track"));
        assert_eq!(track["parent_node_id"].as_str(), Some("ed-1"));
        assert_eq!(track["index_number"].as_i64(), Some(4));
        assert_eq!(track["secondary_index"].as_i64(), Some(1));
    }

    #[test]
    fn tv_and_movie_manual_entry_respect_gates_and_default_profiles() {
        let tv_only = native_kinds_for_modules(true, false, false, false, false);
        assert_eq!(tv_only, vec![("tv", "TV")]);
        assert!(
            build_native_item_payload("movie", "Blocked Movie", "", "", "", true, &tv_only)
                .is_err()
        );

        let both = native_kinds_for_modules(true, true, false, false, false);
        assert_eq!(both, vec![("tv", "TV"), ("movie", "Movie")]);

        let show =
            build_native_item_payload("tv", " Pilot Show ", "2026", " /tv ", "b-1", true, &both)
                .unwrap();
        assert_eq!(show["kind"].as_str(), Some("tv"));
        assert_eq!(show["title"].as_str(), Some("Pilot Show"));
        assert_eq!(show["year"].as_u64(), Some(2026));
        assert_eq!(show["root_path"].as_str(), Some("/tv"));
        assert_eq!(show["bucket_id"].as_str(), Some("b-1"));
        assert_eq!(show["quality_profile"].as_str(), Some("default"));
        assert_eq!(show["monitored"].as_bool(), Some(true));
        assert!(show.get("poster_url").is_none());
        assert!(show.get("fanart_url").is_none());
        assert!(show.get("images").is_none());

        let movie =
            build_native_item_payload("movie", "Pilot Film", "", "", "", false, &both).unwrap();
        assert_eq!(movie["kind"].as_str(), Some("movie"));
        assert_eq!(movie["quality_profile"].as_str(), Some("default"));
        assert_eq!(movie["monitored"].as_bool(), Some(false));
    }

    #[test]
    fn tv_child_node_payload_requires_explicit_season_and_episode() {
        assert!(child_node_kinds_for_item("movie").is_empty());
        assert_eq!(default_child_node_kind("tv", &[]), "episode");
        assert_eq!(
            index_and_secondary_labels("tv", "episode"),
            ("Season #", Some("Episode #"))
        );

        let seasons = vec![
            json!({ "id": "s-1", "node_kind": "season", "index_number": 1, "title": "Season 1" }),
        ];
        let ep_parents = valid_parent_options("tv", "episode", &seasons);
        assert_eq!(ep_parents.len(), 2);
        assert_eq!(default_parent_id("tv", "episode", &ep_parents), "");

        // Missing or zero season/episode must be rejected.
        for (s, e) in [("", "1"), ("0", "1"), ("1", ""), ("1", "0")] {
            assert!(
                build_child_node_payload("tv", "episode", "Pilot", "", s, e, &ep_parents).is_err()
            );
        }
        assert!(build_child_node_payload("tv", "season", "Season 1", "", "", "", &[]).is_err());

        // Explicit season and episode succeed without requiring a parent season node.
        let ep =
            build_child_node_payload("tv", "episode", "Pilot", "", "1", "1", &ep_parents).unwrap();
        assert_eq!(ep["node_kind"].as_str(), Some("episode"));
        assert_eq!(ep["index_number"].as_i64(), Some(1));
        assert_eq!(ep["secondary_index"].as_i64(), Some(1));
        assert_eq!(ep["monitored"].as_bool(), Some(true));
        assert!(ep.get("parent_node_id").is_none());

        // Optional valid season parent is preserved; invalid parent is rejected.
        let ep_with_parent =
            build_child_node_payload("tv", "episode", "Pilot", "s-1", "1", "2", &ep_parents)
                .unwrap();
        assert_eq!(ep_with_parent["parent_node_id"].as_str(), Some("s-1"));
        assert!(
            build_child_node_payload("tv", "episode", "Pilot", "bad", "1", "2", &ep_parents)
                .is_err()
        );
    }
}
