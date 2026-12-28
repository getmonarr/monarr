use crate::api::{
    api_get, api_post, api_put, arr_field, b_field, copy_to_clipboard, fmt_bytes, fmt_duration,
    fmt_fixed2, format_local_time_parts, i_field, item_completion_pct, item_poster_url, s_field,
    spawn_req_cb, url_encode, window,
};
use crate::components::dom::*;
use crate::components::media_kind::*;
use crate::components::verification;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, DeleteTarget, DetailTarget, LibraryTab, Route};
use leptos::prelude::*;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

mod duplicates;
mod folder_import;
mod frames;
mod paging;
mod quality;
mod series_views;

const VIEW_STORAGE: &str = "monarr_library_view";
const MAX_UPLOAD_BYTES: f64 = 2.0 * 1024.0 * 1024.0;

fn read_text_file_bounded(
    app: AppState,
    file: web_sys::File,
    target_text: RwSignal<String>,
    target_label: RwSignal<String>,
) {
    let name = file.name();
    let size = file.size();
    if size > MAX_UPLOAD_BYTES {
        let mib = size / (1024.0 * 1024.0);
        app.toast(
            "danger",
            crate::api::sbuf!(
                "File '",
                name,
                "' (",
                fmt_fixed2(mib),
                " MiB) exceeds the 2 MiB upload limit."
            ),
        );
        return;
    }
    let blob: &web_sys::Blob = file.as_ref();
    let promise = blob.text();
    spawn_local(async move {
        match JsFuture::from(promise).await {
            Ok(val) => {
                let text = val.as_string().unwrap_or_default();
                if text.trim().is_empty() {
                    app.toast(
                        "warn",
                        crate::api::fmt_wrap("Selected file '", &(name), "' is empty."),
                    );
                } else {
                    let _ = target_text.try_set(text);
                    let _ = target_label.try_set(crate::api::sbuf!(
                        name,
                        " (",
                        fmt_bytes(size.max(0.0) as u64),
                        ")"
                    ));
                    app.toast("info", crate::api::fmt_wrap("Loaded '", &(name), "'"));
                }
            }
            Err(e) => app.toast(
                "danger",
                crate::api::sbuf!("Failed reading '", name, "': ", crate::api::js_err_msg(&e)),
            ),
        }
    });
}

fn file_upload_row(
    app: AppState,
    accept: &'static str,
    hint: &'static str,
    target_text: RwSignal<String>,
    loaded_label: RwSignal<String>,
) -> AnyView {
    crate::components::dom::el1(
        "file-drop-row subbox",
        crate::components::dom::el2(
            "row g-8",
            file_input(
                hint,
                accept,
                Box::new(|| false),
                Box::new(move |input, file| {
                    read_text_file_bounded(app, file, target_text, loaded_label);
                    input.set_value("");
                }),
            ),
            span_dyn(
                "field-hint",
                Box::new(move || {
                    let lbl = loaded_label.get();
                    if lbl.is_empty() {
                        hint.to_string()
                    } else {
                        crate::api::fmt_pre("Loaded: ", &(lbl))
                    }
                }),
            ),
        ),
    )
}

async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = JsFuture::from(promise).await;
}

fn parse_js_json(val: &wasm_bindgen::JsValue) -> Option<Value> {
    if let Some(s) = val.as_string() {
        return crate::json_lite::from_str(&s).ok();
    }
    let s = js_sys::JSON::stringify(val).ok()?.as_string()?;
    crate::json_lite::from_str(&s).ok()
}

#[inline(never)]
pub(crate) fn mono_textarea(
    rows: &'static str,
    aria: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    view! {
        <textarea
            rows=rows
            class="mono sensitive-text"
            aria-label=aria
            placeholder=ph
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        ></textarea>
    }
    .into_any()
}

fn time_cell_view(raw: &str) -> AnyView {
    let (rel, disp, tip) = format_local_time_parts(raw);
    if rel == "—" && disp.is_empty() {
        return crate::components::dom::span_s("field-hint", "—");
    }
    let primary = if rel.is_empty() { disp.clone() } else { rel };
    let hint = if disp.is_empty() {
        empty()
    } else {
        span_t("field-hint", disp)
    };
    el1("time-cell", el2("", div_t_title("", tip, primary), hint))
}

fn redact_preview_json(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        for key in [
            "jpeg_base64",
            "image_base64",
            "bytes_base64",
            "clean_image_base64",
        ] {
            if obj.get(key).is_some_and(Value::is_string) {
                obj.insert(key.to_string(), json!("[base64 image omitted]"));
            }
        }
    }
    v
}

fn subnav_tab_btn(
    app: AppState,
    tab: Signal<LibraryTab>,
    target: LibraryTab,
    lbl: &'static str,
    ico: IconKind,
) -> AnyView {
    view! {
        <button
            class=move || if tab.get() == target { "subnav-tab active" } else { "subnav-tab" }
            type="button"
            aria-current=move || (tab.get() == target).then_some("page")
            on:click=move |_| app.navigate(Route::Library(target))
        >
            {icon(ico, 15)}
            <span>{lbl}</span>
        </button>
    }
    .into_any()
}

fn filter_kind_label(kind: &str) -> String {
    match kind {
        "all" => "All".to_string(),
        "tv" => "TV".to_string(),
        "movie" => "Movies".to_string(),
        "music" => "Music".to_string(),
        "book" => "Books".to_string(),
        "audiobook" => "Audiobooks".to_string(),
        "comic" => "Comics".to_string(),
        "manga" => "Manga".to_string(),
        "youtube" => "YouTube".to_string(),
        "podcast" => "Podcasts".to_string(),
        "channel_feed" => "Feeds".to_string(),
        "live_channel" => "Live TV".to_string(),
        "subtitle" => "Subtitles".to_string(),
        other => other.to_string(),
    }
}

fn resolve_available_kinds(is_compiled: impl Fn(&str) -> bool, items: &[Value]) -> Vec<String> {
    let mut kinds = vec!["all".to_string()];
    if is_compiled("media-tv") {
        kinds.push("tv".to_string());
    }
    if is_compiled("media-movies") {
        kinds.push("movie".to_string());
    }
    if is_compiled("media-music") {
        kinds.push("music".to_string());
    }
    if is_compiled("media-books") {
        kinds.push("book".to_string());
        kinds.push("audiobook".to_string());
    }
    if is_compiled("media-illustrated") {
        kinds.push("comic".to_string());
        kinds.push("manga".to_string());
    }
    if is_compiled("media-feeds") {
        kinds.push("youtube".to_string());
        kinds.push("podcast".to_string());
    }
    if kinds.len() == 1 {
        for k in [
            "tv",
            "movie",
            "music",
            "book",
            "audiobook",
            "comic",
            "manga",
            "youtube",
            "podcast",
        ] {
            kinds.push(k.to_string());
        }
    }
    let mut extra = BTreeSet::new();
    for it in items {
        let k = canonical_item_kind(it);
        if !k.is_empty() && !kinds.iter().any(|existing| existing == &k) {
            extra.insert(k);
        }
    }
    kinds.extend(extra);
    kinds
}

fn item_matches_kind_filter(it: &Value, tab_kind: &str, kind_filter: &str) -> bool {
    let raw_kind = s_field(it, &["kind", "media_kind"]);
    if tab_kind == "tv" && !raw_kind.is_empty() && canonical_media_kind(raw_kind) != "tv" {
        return false;
    }
    if tab_kind == "movie" && !raw_kind.is_empty() && canonical_media_kind(raw_kind) != "movie" {
        return false;
    }
    if tab_kind == "all" && kind_filter != "all" {
        return canonical_item_kind(it) == kind_filter;
    }
    true
}

fn bucket_dot_cls(color: &str) -> &'static str {
    match color {
        "emerald" => "bucket-dot b-emerald",
        "amber" => "bucket-dot b-amber",
        "violet" => "bucket-dot b-violet",
        "rose" => "bucket-dot b-rose",
        "slate" => "bucket-dot b-slate",
        _ => "bucket-dot b-sky",
    }
}

fn bucket_badge_view(app: AppState, bucket_id: &str) -> Option<AnyView> {
    let bid = bucket_id.trim();
    if bid.is_empty() {
        return None;
    }
    let found = app
        .buckets
        .get()
        .into_iter()
        .find(|b| s_field(b, &["id"]) == bid)?;
    let name = s_field(&found, &["name"]).to_string();
    let color = s_field(&found, &["color"]).to_string();
    Some(span_kids(
        "badge bucket-tag",
        vec![
            crate::components::dom::el0(bucket_dot_cls(&color)),
            text_s(name),
        ],
    ))
}

#[inline(never)]
fn bucket_select_inline(app: AppState, current_bucket: String, patch_ep: String) -> AnyView {
    let cur = RwSignal::new(current_bucket);
    let saving = sig_bool(false);
    let selector = select_ex(
        "",
        "input-sm bucket-inline-sel",
        "Assign group",
        Box::new(move || cur.get()),
        Box::new(move |next| {
            if saving.get_untracked() {
                return;
            }
            let previous = cur.get_untracked();
            saving.set(true);
            cur.set(next.clone());
            let b_val = if next.trim().is_empty() {
                Value::Null
            } else {
                json!(next)
            };
            crate::api::spawn_req_res(
                "PATCH",
                patch_ep.clone(),
                Some(json!({ "bucket_id": b_val })),
                Box::new(move |result| {
                    let _ = saving.try_set(false);
                    if let Err(e) = result {
                        let _ = cur.try_set(previous);
                        app.toast(
                            "danger",
                            crate::api::fmt_pre("Could not update the group. ", &e),
                        );
                        return;
                    }
                    app.toast("ok", "Group updated");
                    app.refresh_buckets();
                    app.trigger_refresh();
                }),
            );
        }),
        Box::new(move || series_views::bucket_options(app)),
    );
    view! {
        <fieldset class="inline-bucket-field" disabled=move || saving.get()>{selector}</fieldset>
    }
    .into_any()
}

#[inline(never)]
fn bucket_bar(app: AppState) -> AnyView {
    let create_open = crate::components::dom::sig_bool(false);
    let new_name = crate::components::dom::sig_str("");
    let new_color = RwSignal::new("sky".to_string());
    let busy = crate::components::dom::sig_bool(false);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        app.refresh_buckets();
    });

    let do_create = move || {
        let name = new_name.get_untracked().trim().to_string();
        if name.is_empty() {
            app.toast("warn", "Enter a group name");
            return;
        }
        let color = new_color.get_untracked();
        spawn_req_cb(
            app,
            "POST",
            "/api/v1/buckets".to_string(),
            Some(json!({ "name": name, "color": color })),
            Some(busy),
            "Could not create the group",
            Box::new(move |v| {
                let nid = s_field(&v, &["id"]).to_string();
                let _ = new_name.try_set(String::new());
                let _ = create_open.try_set(false);
                if !nid.is_empty() {
                    app.active_bucket.set(nid);
                }
                app.refresh_buckets();
                app.toast("ok", "Group created");
            }),
        );
    };

    crate::components::dom::el2(
        "bucket-bar-wrap",
        dyn_v(move || {
            let cur = app.active_bucket.get();
            let list = app.buckets.get();
            let mut pills: Vec<AnyView> = vec![btn_dyn(
                move || {
                    if app.active_bucket.get().is_empty() {
                        "chip bucket-pill active"
                    } else {
                        "chip bucket-pill"
                    }
                },
                || false,
                || "All groups".to_string(),
                move || app.active_bucket.set(String::new()),
            )];

            for b in list {
                let bid = s_field(&b, &["id"]).to_string();
                let name = s_field(&b, &["name"]).to_string();
                let color = s_field(&b, &["color"]).to_string();
                let cnt = i_field(&b, &["item_count"]);
                let is_act = cur == bid;
                let bid_sel = bid.clone();
                let bid_del = bid.clone();
                let name_del = name.clone();
                let pill_cls = if is_act {
                    "chip bucket-pill active"
                } else {
                    "chip bucket-pill"
                };
                pills.push(btn_kids(
                    pill_cls,
                    crate::api::sbuf!("Filter by group: ", &name),
                    name.clone(),
                    Box::new(move || {
                        if app.active_bucket.get_untracked() == bid_sel {
                            app.active_bucket.set(String::new());
                        } else {
                            app.active_bucket.set(bid_sel.clone());
                        }
                    }),
                    vec![
                        crate::components::dom::el0(bucket_dot_cls(&color)),
                        span_t("", name),
                        span_t("bucket-cnt", cnt.to_string()),
                    ],
                ));
                if is_act {
                    pills.push(btn_s(
                            "btn xs ghost bucket-del-btn",
                            "Delete group".to_string(),
                            move || {
                                app.confirm_delete(
                                    "Delete this library group?",
                                    name_del.clone(),
                                    "All titles and files will stay in your library. This only removes the group.".to_string(),
                                    "Delete group",
                                    crate::api::fmt_pre("/api/v1/buckets/", &(url_encode(&bid_del))),
                                    "Group deleted. Titles kept.",
                                );
                            },
                        ));
                }
            }

            pills.push(btn_dyn(
                || "chip bucket-add-chip",
                || false,
                move || {
                    if create_open.get() {
                        "Cancel".to_string()
                    } else {
                        "New group".to_string()
                    }
                },
                move || create_open.update(|o| *o = !*o),
            ));

            el("bucket-bar", pills)
        }),
        show_if(
            move || create_open.get(),
            move || {
                crate::components::dom::el3(
                    "bucket-create-row flex wrap ai-c g-8",
                    enter_input(
                        Box::new(|| "text"),
                        "input-sm f-160",
                        "Group name, e.g. Cooking",
                        new_name,
                        Box::new(do_create),
                    ),
                    select_static(
                        "input-sm",
                        "Group color",
                        new_color,
                        &[
                            ("sky", "Sky"),
                            ("emerald", "Emerald"),
                            ("amber", "Amber"),
                            ("violet", "Violet"),
                            ("rose", "Rose"),
                            ("slate", "Slate"),
                        ],
                    ),
                    btn_dyn(
                        || "btn xs primary",
                        move || busy.get(),
                        || "Create".to_string(),
                        do_create,
                    ),
                )
            },
        ),
    )
}

fn downloaded_media_file_id(item: &Value) -> Option<&str> {
    if s_field(item, &["status"]) != "downloaded" {
        return None;
    }
    let file = s_field(item, &["media_file_id"]).trim();
    (!file.is_empty()).then_some(file)
}

fn rss_downloaded_episodes<'a>(items: &'a [Value], feed_id: &str) -> Vec<&'a Value> {
    if feed_id.is_empty() {
        return Vec::new();
    }
    items
        .iter()
        .filter(|it| s_field(it, &["feed_id"]) == feed_id && downloaded_media_file_id(it).is_some())
        .collect()
}

fn catalog_initial(title: &str) -> char {
    match title
        .trim_start()
        .chars()
        .next()
        .and_then(|ch| ch.to_uppercase().next())
    {
        Some(letter @ 'A'..='Z') => letter,
        Some('À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Æ') => 'A',
        Some('Ç' | 'Č' | 'Ć') => 'C',
        Some('É' | 'È' | 'Ê' | 'Ë' | 'Ė' | 'Ę') => 'E',
        Some('Í' | 'Ì' | 'Î' | 'Ï') => 'I',
        Some('Ñ' | 'Ń') => 'N',
        Some('Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Œ') => 'O',
        Some('Š' | 'Ś') => 'S',
        Some('Ú' | 'Ù' | 'Ü' | 'Û') => 'U',
        Some('Ý' | 'Ÿ') => 'Y',
        Some('Ž' | 'Ź' | 'Ż') => 'Z',
        _ => '#',
    }
}

fn library_title(cls: &'static str, title: String) -> AnyView {
    let initial = catalog_initial(&title).to_string();
    view! {<button type="button" class=cls data-title-initial=initial>{title}</button>}.into_any()
}

#[inline(never)]
fn is_safe_overlay_src(url: &str) -> bool {
    let u = url.trim();
    u.starts_with("https://")
        || u.starts_with("http://")
        || (u.starts_with('/') && !u.starts_with("//"))
        || u.starts_with("data:image/jpeg;base64,")
        || u.starts_with("data:image/png;base64,")
        || u.starts_with("data:image/webp;base64,")
        || u.starts_with("data:image/gif;base64,")
}

fn safe_img_mime(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        _ => "image/jpeg",
    }
}

fn overlay_thumb(label: &'static str, url: String, alt: &'static str) -> AnyView {
    if !is_safe_overlay_src(&url) {
        return empty();
    }
    view! {
        <div>
            <div class="field-label">{label}</div>
            <img class="overlay-thumb" src=url alt=alt referrerpolicy="no-referrer" />
        </div>
    }
    .into_any()
}

// All Media uses the most actionable state across its catalog modules. A
// running catalog takes precedence over any optional features that are off.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LibraryAccess {
    Checking,
    Unreported,
    NotIncluded,
    Failed,
    Stopping,
    Blocked,
    Off,
    Starting,
    Active,
}

pub(super) const ALL_MEDIA_FILTER: &str = "All media";

// Setup should offer only the modules that can make All Media available.
pub(super) fn is_catalog_module(id: &str) -> bool {
    [
        "media-tv",
        "media-movies",
        "media-music",
        "media-books",
        "media-illustrated",
        "media-feeds",
    ]
    .iter()
    .any(|key| id.eq_ignore_ascii_case(key))
}

fn library_access(app: AppState, target: &'static str) -> Memo<LibraryAccess> {
    use crate::state::{canonical_mod_id, parse_module_status, ModuleStatus};
    Memo::new(move |_| {
        app.modules.with(|modules| {
            if modules.is_empty() {
                return LibraryAccess::Checking;
            }
            modules
                .iter()
                .filter(|m| {
                    let id = canonical_mod_id(s_field(m, &["id", "name"]));
                    if target == ALL_MEDIA_FILTER {
                        is_catalog_module(id)
                    } else {
                        id.eq_ignore_ascii_case(target)
                    }
                })
                .map(|m| match parse_module_status(m) {
                    ModuleStatus::NotCompiled => LibraryAccess::NotIncluded,
                    ModuleStatus::Starting => LibraryAccess::Starting,
                    ModuleStatus::Stopping => LibraryAccess::Stopping,
                    _ if m.get("dependency_satisfied").and_then(Value::as_bool) == Some(false) => {
                        LibraryAccess::Blocked
                    }
                    ModuleStatus::Disabled => LibraryAccess::Off,
                    ModuleStatus::Failed => LibraryAccess::Failed,
                    ModuleStatus::Running | ModuleStatus::Degraded => LibraryAccess::Active,
                })
                .max()
                .unwrap_or(LibraryAccess::Unreported)
        })
    })
}

fn library_notice(app: AppState, target: &'static str, access: LibraryAccess) -> AnyView {
    let (feature, purpose) = match target {
        "media-tv" => ("TV series", "add series and monitor episodes"),
        "media-movies" => ("Movies", "add movies and monitor releases"),
        "media-feeds" => ("YouTube & Feeds", "follow channels, podcasts and RSS feeds"),
        "collections" => (
            "Collections & Overlays",
            "organize Plex shelves and add poster badges",
        ),
        _ => ("Media management", "add and monitor titles"),
    };
    let (status, detail) = match access {
        LibraryAccess::Checking => return div_s("card", "Checking available features…"),
        LibraryAccess::Active => return empty(),
        LibraryAccess::NotIncluded => (
            "Not included",
            format!("To {purpose}, you need a version of Monarr that includes this feature."),
        ),
        LibraryAccess::Unreported => (
            "Status unavailable",
            "The server did not report this feature. Check which modules are installed.".into(),
        ),
        LibraryAccess::Off => ("Off", format!("Check the module settings to {purpose}.")),
        LibraryAccess::Blocked => (
            "Blocked",
            "Another required module is unavailable. Check the requirements in Setup.".into(),
        ),
        LibraryAccess::Failed => (
            "Failed to start",
            "Check the module settings for errors before trying again.".into(),
        ),
        LibraryAccess::Starting => (
            "Starting",
            "Wait for startup to finish, then refresh.".into(),
        ),
        LibraryAccess::Stopping => (
            "Stopping",
            "Wait for shutdown to finish before changing settings.".into(),
        ),
    };
    let label = if matches!(target, "media-feeds" | "collections") {
        "Open module settings"
    } else {
        "Setup & modules"
    };
    let mut actions = vec![btn("btn primary", label, move || app.open_modules(target))];
    if target != ALL_MEDIA_FILTER {
        actions.push(btn("btn", "Open All Media", move || {
            app.navigate(Route::Library(LibraryTab::All))
        }));
    }
    el3(
        "card library-notice",
        h3_t("", format!("{feature} · {status}")),
        p_t("workspace-description", detail),
        el("flex wrap g-8", actions),
    )
}

fn optional_workspace(
    app: AppState,
    target: &'static str,
    render: fn(AppState) -> AnyView,
) -> AnyView {
    let access = library_access(app, target);
    dyn_v(move || match access.get() {
        LibraryAccess::Active => render(app),
        status => el1("page-wrap", library_notice(app, target, status)),
    })
}

pub fn library_view(tab: Signal<LibraryTab>) -> AnyView {
    let app = expect_context::<AppState>();
    let entries = [
        (LibraryTab::All, "All Media", IconKind::Library),
        (LibraryTab::Tv, "Series", IconKind::Tv),
        (LibraryTab::Movies, "Movies", IconKind::Movie),
        (LibraryTab::Duplicates, "Duplicates", IconKind::Layers),
        (LibraryTab::Storage, "Storage & seeding", IconKind::Shield),
        (LibraryTab::Youtube, "YouTube & Feeds", IconKind::Youtube),
        (
            LibraryTab::Collections,
            "Collections & Overlays",
            IconKind::Sliders,
        ),
    ];
    let nav = show_if(
        move || tab.get() != LibraryTab::Schedule,
        move || {
            let choices = entries
                .iter()
                .map(|(t, l, _)| (Route::Library(*t), *l))
                .collect::<Vec<_>>();
            let tabs = entries
                .iter()
                .map(|(t, l, i)| subnav_tab_btn(app, tab, *t, l, *i))
                .collect();
            el2(
                "subnav-bar",
                crate::shell::nav::section_picker(app, "Library", &choices),
                el_role(
                    "subnav-tabs",
                    "navigation",
                    "Library sections".into(),
                    false,
                    tabs,
                ),
            )
        },
    );
    el2(
        "",
        nav,
        dyn_v(move || match tab.get() {
            t @ (LibraryTab::Tv | LibraryTab::Movies | LibraryTab::All) => {
                let kind = match t {
                    LibraryTab::Tv => "tv",
                    LibraryTab::Movies => "movie",
                    _ => "all",
                };
                catalog_workspace(kind, app)
            }
            LibraryTab::Duplicates => super::ops::cleanup::workspace(app),
            LibraryTab::Storage => super::ops::storage::workspace(app),
            LibraryTab::Youtube => optional_workspace(app, "media-feeds", active_youtube_workspace),
            LibraryTab::Collections => {
                optional_workspace(app, "collections", collections_workspace)
            }
            LibraryTab::Schedule => crate::views::schedule::schedule_view(),
        }),
    )
}

#[inline(never)]
fn catalog_workspace(kind: &'static str, app: AppState) -> AnyView {
    let items = sig_vals();
    let loading = sig_bool(true);
    let error = sig_str("");
    let search = sig_str("");
    let mon_filter = sig_str("all");
    let kind_filter = sig_str("all");
    if kind == "all" {
        if let Some(target) = app.library_kind_target.get_untracked() {
            kind_filter.set(target);
            app.library_kind_target.set(None);
        }
    }
    let quality = quality::CatalogQuality::new();
    let pages = paging::Pages::new();
    let sheet = frames::Frames::new(app);
    let progress = sig_str("");
    let status_filter = sig_str("");
    let profile_filter = sig_str("");
    let fault_only = sig_bool(false);
    let saving_mon = sig_set_str();
    let last_selected = sig_opt_str();
    let profiles = RwSignal::new(Vec::<String>::new());
    let view_mode = sig_str(
        &crate::api::get_stored(VIEW_STORAGE)
            .filter(|v| matches!(v.as_str(), "overview" | "posters" | "table"))
            .unwrap_or_else(|| "wall".into()),
    );
    let mass_edit = sig_bool(false);
    // Phones show the posters first. Wider screens have room for both.
    let filters_open = sig_bool(false);
    let review = duplicates::Review::new(app, mass_edit);
    provide_context(review);
    let batch_busy = sig_bool(false);
    let batch_message = sig_str("");
    let tag_index = crate::components::show_tags::TagIndexes::new();
    let tag_filter = sig_str("");
    let folders = folder_import::FolderImport::new(app);
    let selected = crate::components::dom::sig_set_str();
    let epoch = crate::components::dom::sig_u64(0);
    let total = crate::components::dom::sig_usize(0);
    let title = match kind {
        "tv" => "Series",
        "movie" => "Movies",
        _ => "All media",
    };
    let target = match kind {
        "tv" => "media-tv",
        "movie" => "media-movies",
        _ => ALL_MEDIA_FILTER,
    };
    let access = library_access(app, target);
    let disabled = move || access.get() != LibraryAccess::Active;
    let tv_active = Memo::new(move |_| app.module_active("media-tv"));
    let can_scan = move || app.module_active("media-tv") || app.module_active("media-movies");

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let id = epoch.get_untracked().wrapping_add(1);
        epoch.set(id);
        loading.set(true);
        error.set(String::new());
        quality.reset();
        if matches!(kind, "tv" | "all") && tv_active.get() && profiles.with_untracked(Vec::is_empty)
        {
            crate::api::spawn_req_res(
                "GET",
                "/api/v1/profiles/quality?kind=tv".into(),
                None,
                Box::new(move |pv_res| {
                    if let Ok(pv) = pv_res {
                        series_views::apply_profiles_payload(profiles, &pv);
                    }
                }),
            );
        }
        crate::api::spawn_req_res(
            "GET",
            "/api/v1/library?index=true".into(),
            None,
            Box::new(move |res| {
                if epoch.try_get_untracked() != Some(id) {
                    return;
                }
                match res {
                    Ok(v) => {
                        pages.begin(&v);
                        series_views::apply_library_payload(
                            kind, tag_index, selected, total, items, v,
                        )
                    }
                    Err(e) => error.set(e.to_string()),
                }
                loading.set(false);
            }),
        );
    });

    Effect::new(move |_| {
        if !loading.get()
            && error.with(String::is_empty)
            && (pages.cursor.with(String::is_empty) || quality.required())
        {
            quality.load_once(epoch, pages.revision.get());
        }
    });

    let filters_active = move || {
        !search.get().trim().is_empty()
            || !tag_filter.get().is_empty()
            || mon_filter.get() != "all"
            || kind_filter.get() != "all"
            || quality.active()
            || !progress.get().is_empty()
            || !status_filter.get().is_empty()
            || !profile_filter.get().is_empty()
            || fault_only.get()
            || !app.active_bucket.get().is_empty()
    };
    let clear_filters = move || {
        search.set(String::new());
        tag_filter.set(String::new());
        mon_filter.set("all".into());
        kind_filter.set("all".into());
        quality.clear();
        progress.set(String::new());
        status_filter.set(String::new());
        profile_filter.set(String::new());
        fault_only.set(false);
        app.active_bucket.set(String::new());
    };

    // The catalog and Mass Edit must use exactly the same set of matching rows.
    let matching_rows = Memo::new(move |_| -> Vec<usize> {
        let q = search.get().trim().to_ascii_lowercase();
        let tag = tag_filter.get();
        let mf = mon_filter.get();
        let kf = kind_filter.get();
        let bf = app.active_bucket.get();
        let sf = status_filter.get();
        let pf = profile_filter.get();
        let fo = fault_only.get();
        let resolution = quality.resolution.get();
        let copies = quality.copies.get();
        let here = progress.get();
        let summaries = quality.summaries.read();
        let sort = quality.sort.get();
        items.with(|list| {
            let mut positions: Vec<usize> = list
                .iter()
                .enumerate()
                .filter(|(_, it)| {
                    let title = s_field(it, &["title"]);
                    let id = s_field(it, &["id"]);
                    if !bf.is_empty() && s_field(it, &["bucket_id"]) != bf {
                        return false;
                    }
                    if !item_matches_kind_filter(it, kind, &kf) {
                        return false;
                    }
                    if !tag_index.matches(it, &tag) || !frames::matches(it, &here) {
                        return false;
                    }
                    if !sf.is_empty() && series_views::series_status_key(it) != sf {
                        return false;
                    }
                    if !pf.is_empty() && s_field(it, &["quality_profile"]) != pf {
                        return false;
                    }
                    if fo && sheet.fault_of(id).is_none() {
                        return false;
                    }
                    if !q.is_empty()
                        && !title.to_ascii_lowercase().contains(&q)
                        && !series_views::series_network(it)
                            .to_ascii_lowercase()
                            .contains(&q)
                        && !s_field(it, &["quality_profile"])
                            .to_ascii_lowercase()
                            .contains(&q)
                    {
                        return false;
                    }
                    let mon = b_field(it, &["monitored"]);
                    if mf == "monitored" && !mon {
                        return false;
                    }
                    if mf == "unmonitored" && mon {
                        return false;
                    }
                    quality::matches(it, summaries.get(id), &resolution, &copies)
                })
                .map(|(index, _)| index)
                .collect();
            quality::sort_positions(&mut positions, list, &summaries, &sort);
            positions
        })
    });
    let targets = Memo::new(move |_| {
        if !mass_edit.get() || loading.get() || quality.blocked() || !error.with(String::is_empty) {
            return BTreeSet::new();
        }
        selected.with(|sel| {
            matching_rows.with(|visible| {
                items.with(|rows| series_views::visible_selection(rows, visible, sel))
            })
        })
    });

    let available_kinds = move || -> Vec<String> {
        items.with(|list| resolve_available_kinds(|id| app.is_module_compiled(id), list))
    };

    let rss_busy = sig_bool(false);
    let meta_busy = sig_bool(false);
    let fanout_media_post = move |is_rss: bool| {
        let busy = if is_rss { rss_busy } else { meta_busy };
        if busy.get_untracked() {
            return;
        }
        let suf = if is_rss {
            "/rss-sync"
        } else {
            "/refresh-metadata"
        };
        let mut eps = Vec::new();
        if kind == "movie" || (kind != "tv" && app.module_active("media-movies")) {
            eps.push(crate::api::fmt_pre("/api/v1/movies", suf));
        }
        if kind == "tv" || (kind != "movie" && app.module_active("media-tv")) {
            eps.push(crate::api::fmt_pre("/api/v1/tv", suf));
        }
        if eps.is_empty() {
            app.toast("warn", "No active movie or TV media module.");
            return;
        }
        busy.set(true);
        let label = if is_rss {
            "RSS sync"
        } else {
            "Artwork & metadata refresh"
        };
        spawn_local(async move {
            let mut ok_n = 0usize;
            let mut errs = Vec::new();
            for ep in eps {
                match api_post(&ep, json!({})).await {
                    Ok(_) => ok_n += 1,
                    Err(e) => errs.push(crate::api::sbuf!(ep, ": ", e)),
                }
            }
            let _ = busy.try_set(false);
            if errs.is_empty() {
                app.toast(
                    "ok",
                    crate::api::sbuf!(label, " completed (", ok_n, " module(s))"),
                );
            } else if ok_n > 0 {
                app.toast(
                    "warn",
                    crate::api::sbuf!(
                        label,
                        ": ",
                        ok_n,
                        " ok, ",
                        errs.len(),
                        " failed (",
                        errs.join("; "),
                        ")"
                    ),
                );
            } else {
                app.toast(
                    "danger",
                    crate::api::sbuf!(label, " failed: ", errs.join("; ")),
                );
            }
            if !is_rss && ok_n > 0 {
                app.trigger_refresh();
            }
        });
    };

    let find_add = move || {
        btn_icon("btn primary", IconKind::Plus, 16, "Find & Add", move || {
            let source = if kind == "all" {
                match kind_filter.get_untracked().as_str() {
                    "music" => "music",
                    "book" => "book",
                    "audiobook" => "audiobook",
                    "comic" => "comic",
                    "manga" => "manga",
                    "tv" => "tv",
                    "movie" => "movie",
                    "youtube" => "youtube",
                    "podcast" => "podcast",
                    _ => "all",
                }
            } else {
                kind
            };
            app.find_add_open.set(Some(crate::state::FindAddTarget {
                query: String::new(),
                source,
            }));
        })
    };
    let actions = move || {
        el2(
            "toolbar library-actions",
            find_add(),
            show_if(can_scan, move || folders.trigger(false)),
        )
    };
    let heading = crate::components::dom::el2(
        "workspace-heading",
        h2_cls(
            "workspace-title headline",
            vec![dyn_v(move || {
                let count = total.get();
                if loading.get() || !error.get().is_empty() || count == 0 {
                    return text(title);
                }
                let noun = match (kind, count) {
                    ("tv", _) => "series",
                    ("movie", 1) => "movie",
                    ("movie", _) => "movies",
                    (_, 1) => "title",
                    _ => "titles",
                };
                let rest = items.with(|list| {
                    frames::summary(
                        list.iter()
                            .filter(|it| item_matches_kind_filter(it, kind, "all")),
                    )
                });
                vec![
                    text_s(crate::api::sbuf!(
                        crate::views::overview::count(count as u64),
                        " ",
                        noun,
                        "."
                    )),
                    span_t("quiet", crate::api::fmt_pre(" ", &rest)),
                ]
                .into_any()
            })],
        ),
        show_if(move || total.get() != 0 && !disabled(), actions),
    );

    let tools = details_box(
        "library-tools",
        "",
        text("Library tools"),
        vec![
            show_if(
                move || !disabled() && can_scan(),
                move || {
                    crate::components::dom::el4(
                        "toolbar-group",
                        btn_busy_lbl(
                            "btn sm",
                            "Check release feeds",
                            "Syncing…",
                            Box::new(move || rss_busy.get()),
                            Box::new(move || fanout_media_post(true)),
                        ),
                        btn_busy_lbl(
                            "btn sm",
                            "Refresh Artwork",
                            "Refreshing…",
                            Box::new(move || meta_busy.get()),
                            Box::new(move || fanout_media_post(false)),
                        ),
                        folders.trigger(true),
                        crate::components::dom::span_s(
                            "field-hint",
                            "Also checks enabled Lidarr and Readarr settings. For Sonarr and Radarr, use Migration.",
                        ),
                    )
                },
            ),
            crate::components::dom::el2(
                "toolbar-group",
                crate::shell::tools::button("media", "Library file tools"),
                show_if(
                    move || app.module_active("media-music"),
                    move || crate::shell::tools::button("music", "Albums and tags"),
                ),
            ),
            bucket_bar(app),
        ],
    );
    let actions_ctx = series_views::CatalogActions {
        app,
        items,
        saving_mon,
        selected,
        targets,
        review: RwSignal::new(None),
        scope: Memo::new(move |_| series_views::BulkScope {
            epoch: epoch.get(),
            revision: pages.revision.get(),
            sort: quality.sort.get(),
            filters: vec![
                search.get(),
                mon_filter.get(),
                kind_filter.get(),
                app.active_bucket.get(),
                status_filter.get(),
                profile_filter.get(),
                fault_only.get().to_string(),
                tag_filter.get(),
                progress.get(),
                quality.resolution.get(),
                quality.copies.get(),
            ],
        }),
        last_selected,
        batch_busy,
        batch_message,
        tag_index,
        mass_edit,
        sheet,
        profiles,
    };
    let current_page = pages.connect(actions_ctx, matching_rows, quality, loading, error);
    let mut more_filter_items = vec![select_static(
        "input-sm",
        "Monitoring",
        mon_filter,
        &[
            ("all", "All monitoring"),
            ("monitored", "Monitored"),
            ("unmonitored", "Unmonitored"),
        ],
    )];
    if kind == "tv" {
        more_filter_items.push(select_static(
            "input-sm",
            "Filter by series status",
            status_filter,
            &[
                ("", "All statuses"),
                ("continuing", "Continuing"),
                ("ended", "Ended"),
                ("upcoming", "Upcoming"),
            ],
        ));
    }
    if matches!(kind, "tv" | "movie") {
        more_filter_items.push(select_ex(
            "",
            "input-sm",
            "Filter by quality profile",
            Box::new(move || profile_filter.get()),
            Box::new(move |p| profile_filter.set(p)),
            Box::new(move || series_views::profile_options(profiles, items, kind, "All profiles")),
        ));
    }
    more_filter_items.push(quality.copies_control());
    more_filter_items.push(select_ex(
        "",
        "input-sm",
        "Filter by tag",
        Box::new(move || tag_filter.get()),
        Box::new(move |name| tag_filter.set(name)),
        Box::new(move || tag_index.options(kind, &tag_filter.get())),
    ));
    let more_filters = details_box(
        "library-more-filters",
        "",
        span_dyn(
            "",
            Box::new(move || {
                let n = usize::from(mon_filter.get() != "all")
                    + usize::from(!status_filter.get().is_empty())
                    + usize::from(!profile_filter.get().is_empty())
                    + usize::from(!quality.copies.get().is_empty())
                    + usize::from(!tag_filter.get().is_empty());
                if n > 0 {
                    crate::api::fmt_wrap("More filters (", &n, ")")
                } else {
                    "More filters".into()
                }
            }),
        ),
        vec![el("more-filters-row", more_filter_items)],
    );
    let subfilter_items = vec![
        select_static(
            "input-sm",
            "File availability",
            progress,
            &[
                ("", "All availability"),
                ("all_here", "Complete"),
                ("filling", "Partial"),
                ("nothing", "No files"),
            ],
        ),
        quality.resolution_control(),
        show_if(
            move || !mass_edit.get() && view_mode.with(|v| v == "wall"),
            move || sheet.slider(),
        ),
        more_filters,
        tools,
    ];

    let mut filters = vec![
        el(
            "library-filters library-cmd-bar",
            vec![
                input_aria(
                    "search",
                    "",
                    "Filter by title, network, or profile",
                    "Filter by title, network, or profile",
                    search,
                    None,
                ),
                btn_expanded_kids(
                    "btn phone-filters",
                    Box::new(move || filters_open.get()),
                    Box::new(move || filters_open.update(|open| *open = !*open)),
                    vec![text("Filters")],
                ),
                quality.sort_control(),
                segmented_cb(
                    vec![
                        ("wall", "Posters"),
                        ("overview", "Overview"),
                        ("posters", "Details"),
                        ("table", "Table"),
                    ],
                    view_mode,
                    move |view| {
                        crate::api::set_stored(VIEW_STORAGE, view, true);
                        view_mode.set(view.to_string());
                    },
                ),
                btn_dyn(
                    move || {
                        if mass_edit.get() {
                            "btn primary"
                        } else {
                            "btn"
                        }
                    },
                    move || batch_busy.get(),
                    move || {
                        if mass_edit.get() {
                            "Done editing"
                        } else {
                            "Mass Edit"
                        }
                        .to_string()
                    },
                    move || {
                        batch_message.set(String::new());
                        mass_edit.update(|m| *m = !*m);
                        if !mass_edit.get_untracked() {
                            selected.set(BTreeSet::new());
                            last_selected.set(None);
                        }
                    },
                ),
            ],
        ),
        el("library-filters library-subfilters", subfilter_items),
    ];
    if kind == "all" {
        filters.push(crate::components::dom::el1(
            "chip-bar",
            dyn_v(move || {
                let chips: Vec<AnyView> = available_kinds()
                    .into_iter()
                    .map(|k| {
                        let ks = k.clone();
                        let kcmp = k.clone();
                        let klbl = filter_kind_label(&k);
                        btn_dyn(
                            move || {
                                if kind_filter.get() == kcmp {
                                    "chip active"
                                } else {
                                    "chip"
                                }
                            },
                            || false,
                            move || klbl.clone(),
                            move || kind_filter.set(ks.clone()),
                        )
                    })
                    .collect();
                chips.into_any()
            }),
        ));
    }

    let filters = el_cls_dyn(
        move || if total.get() == 0 { "hidden" } else { "stack" },
        filters,
    );
    let notice = dyn_v(move || library_notice(app, target, access.get()));
    let mut page_kids = vec![
        heading,
        notice,
        folders.panel(),
        series_views::triage_strip(
            app,
            kind,
            items,
            quality,
            sheet,
            series_views::TriageSignals {
                progress,
                mon_filter,
                status_filter,
                fault_only,
                copies: quality.copies,
            },
        ),
        filters,
        quality.notice(app),
        review.dialog(),
    ];
    let main_section = dyn_v(move || {
        let catalog_body = dyn_v(move || {
            if loading.get() {
                return el_role(
                    "card",
                    "status",
                    String::new(),
                    false,
                    vec![text("Loading library…")],
                );
            }
            let err = error.get();
            if !err.is_empty() {
                return el_role(
                    "card library-notice",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::strong_s("Couldn’t load the library"),
                        p_t("workspace-description", err),
                        btn("btn", "Retry", move || app.trigger_refresh()),
                    ],
                );
            }
            if quality.blocked() {
                if quality.failed.get() {
                    return el_role(
                        "card library-notice",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            strong_s("File details are unavailable for this filter or sort."),
                            btn("btn", "Refresh library", move || app.trigger_refresh()),
                            btn("btn ghost", "Show titles without file filters", move || {
                                quality.clear();
                                quality.sort.set(String::new());
                            }),
                        ],
                    );
                }
                return el_role(
                    "card",
                    "status",
                    String::new(),
                    false,
                    vec![text("Comparing file details across the library…")],
                );
            }
            let count = matching_rows.with(Vec::len);
            let sort = quality.sort.get();
            let clear = move || btn("btn", "Clear filters", clear_filters);
            if count == 0 {
                if filters_active() {
                    if total.get() == 0
                        && !disabled()
                        && !folders.visible()
                        && kind_filter.get() != "all"
                    {
                        return el4(
                            "card library-notice library-welcome",
                            h3_t(
                                "",
                                crate::api::fmt_pre(
                                    "Nothing here yet · ",
                                    &filter_kind_label(&kind_filter.get()),
                                ),
                            ),
                            p_t(
                                "workspace-description",
                                "Add a title to this section or view your entire library.".into(),
                            ),
                            find_add(),
                            btn("btn ghost", "Show all media", clear_filters),
                        );
                    }
                    return el_role(
                        "card library-notice",
                        "status",
                        String::new(),
                        false,
                        vec![
                            crate::components::dom::strong_s("No titles match these filters"),
                            clear(),
                        ],
                    );
                }
                if disabled() || folders.visible() {
                    return empty();
                }
                return crate::components::dom::el4(
                    "card library-notice library-welcome",
                    icon(
                        match kind {
                            "tv" => IconKind::Tv,
                            "movie" => IconKind::Movie,
                            _ => IconKind::Library,
                        },
                        28,
                    ),
                    h3_t(
                        "",
                        match kind {
                            "tv" => "Add your first series",
                            "movie" => "Add your first movie",
                            _ => "Add your first title",
                        }
                        .into(),
                    ),
                    p_t(
                        "workspace-description",
                        if can_scan() {
                            "Search by title or preview all your media folders before importing."
                        } else {
                            "Find & Add lets you search by name or enter the details yourself."
                        }
                        .into(),
                    ),
                    actions(),
                );
            }
            let page = current_page.get();
            let Some((list, quality_missing)) = pages.rows(&page, items, quality) else {
                return el_role(
                    "card",
                    "status",
                    String::new(),
                    false,
                    vec![text("Loading titles…")],
                );
            };
            pages.restore_focus();
            let selecting = mass_edit.get();
            let (letters, vis) = matching_rows.with(|positions| {
                items.with(|rows| {
                    let mut letters = Vec::new();
                    let mut ids = Vec::new();
                    for (offset, &index) in positions.iter().enumerate() {
                        let it = &rows[index];
                        if sort.is_empty() || sort == "title_desc" {
                            let initial = catalog_initial(s_field(it, &["title"]));
                            if letters.last().is_none_or(|&(prev, _)| prev != initial) {
                                letters.push((initial, offset));
                            }
                        }
                        if selecting {
                            ids.push(s_field(it, &["id"]).to_string());
                        }
                    }
                    (letters, Rc::new(ids))
                })
            });
            let select_strip = if mass_edit.get() {
                series_views::mass_select_bar(actions_ctx, Rc::clone(&vis))
            } else {
                empty()
            };
            // Overview and Table keep Mass Edit in place; Posters uses selectable Details cards.
            let mode = view_mode.get();
            let main_view = if mode == "table" {
                series_views::power_table(list, actions_ctx, vis, kind, quality.sort)
            } else if mode == "overview" {
                series_views::overview_list(list, actions_ctx, vis, kind == "all")
            } else if !mass_edit.get() && mode == "wall" {
                sheet.grid(list)
            } else {
                series_views::details_grid(list, actions_ctx, vis, kind == "all")
            };

            let mut alpha_btns=vec![view!{
                <button type="button" class="alpha-btn active" data-jump="" aria-current="location" aria-label="All titles, return to start"
                    on:click=move |_| pages.go(0,None)>"All"</button>
            }.into_any()];
            for (ch, offset) in letters {
                let label = ch.to_string();
                alpha_btns.push(
                    view! {<button type="button" class="alpha-btn" data-jump=label.clone()
                    aria-label=crate::api::fmt_pre("Jump to ", &label) on:click=move |_| pages.go(offset,Some(ch))>{label.clone()}</button>}
                    .into_any(),
                );
            }
            let index = alpha_btns.len() > 2;
            let mut body = vec![el2("", select_strip, main_view)];
            if index {
                body.push(el_role(
                    "alpha-rail",
                    "group",
                    "A to Z index".into(),
                    false,
                    alpha_btns,
                ));
            }
            let mut content = vec![pages.nav(page.start, count, true)];
            if quality_missing {
                content.push(div_s(
                    "field-hint",
                    "File quality is unavailable for this page.",
                ));
            }
            content.push(el(if index { "alpha-wall" } else { "" }, body));
            content.push(pages.nav(page.start, count, false));
            let wall = el("stack", content);
            if filters_active() {
                crate::components::dom::el2(
                    "stack",
                    crate::components::dom::el2(
                        "toolbar-group",
                        span_t(
                            "workspace-description",
                            crate::api::sbuf!(count, " of ", total.get(), " titles"),
                        ),
                        clear(),
                    ),
                    wall,
                )
            } else {
                wall
            }
        });

        let mass_bar = show_if(
            move || !loading.get() && error.with(String::is_empty),
            move || series_views::mass_tray(actions_ctx, kind),
        );

        vec![catalog_body, mass_bar].into_any()
    });
    page_kids.push(main_section);

    el_cls_dyn(
        move || {
            if filters_open.get() {
                "page-wrap library-catalog"
            } else {
                "page-wrap library-catalog tidy"
            }
        },
        page_kids,
    )
}

struct OAuthPopupHandles {
    channel: Option<web_sys::BroadcastChannel>,
    _on_bc: Option<Closure<dyn FnMut(web_sys::MessageEvent)>>,
    on_win_msg: Closure<dyn FnMut(web_sys::MessageEvent)>,
}

fn teardown_oauth_listeners(handles: StoredValue<Option<OAuthPopupHandles>, LocalStorage>) {
    let _ = handles.try_update_value(|slot| {
        if let Some(h) = slot.take() {
            if let Some(ch) = h.channel {
                ch.set_onmessage(None);
                ch.close();
            }
            let _ = window().remove_event_listener_with_callback(
                "message",
                h.on_win_msg.as_ref().unchecked_ref(),
            );
        }
    });
}

fn sync_youtube_oauth_subs(
    app: AppState,
    busy: RwSignal<bool>,
    banner: RwSignal<Option<(String, String)>>,
) {
    if busy.get_untracked() {
        return;
    }
    busy.set(true);
    spawn_local(async move {
        let res = api_post("/api/v1/youtube/subscriptions/sync", json!({})).await;
        let _ = busy.try_set(false);
        match res {
            Ok(v) => {
                let sum = v.get("summary").unwrap_or(&v);
                let fetched = i_field(sum, &["total_fetched"]);
                let added = i_field(sum, &["added"]);
                let updated = i_field(sum, &["updated"]);
                let msg = crate::api::sbuf!(
                    "Synced ",
                    fetched,
                    " YouTube subscription(s): ",
                    added,
                    " added, ",
                    updated,
                    " updated"
                );
                app.toast("ok", msg.clone());
                let _ = banner.try_set(Some(("ok".to_string(), msg)));
                app.trigger_refresh();
            }
            Err(e) => {
                let msg = crate::api::fmt_pre("Subscription sync failed: ", &(e));
                app.toast("danger", msg.clone());
                let _ = banner.try_set(Some(("danger".to_string(), msg)));
            }
        }
    });
}

fn youtube_video_status_tone(st: &str) -> &'static str {
    match st {
        "downloaded" => "ok",
        "downloading" => "accent",
        "failed" => "danger",
        "skipped" => "warn",
        _ => "info",
    }
}

struct YoutubeOAuthOrigin {
    redirect_uri: String,
    browser_oauth_supported: bool,
}

fn is_raw_ip_host(host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() {
        return false;
    }
    if h.starts_with('[') || h.contains(':') {
        return true;
    }
    let mut octets = 0usize;
    for part in h.split('.') {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        octets += 1;
    }
    octets == 4
}

fn classify_youtube_oauth_origin() -> YoutubeOAuthOrigin {
    let loc = window().location();
    let origin = loc.origin().unwrap_or_default();
    let protocol = loc.protocol().unwrap_or_default();
    let hostname = loc.hostname().unwrap_or_default();
    let is_loopback = hostname.eq_ignore_ascii_case("localhost")
        || hostname == "127.0.0.1"
        || hostname == "::1"
        || hostname == "[::1]"
        || hostname.starts_with("127.");
    let is_https = protocol.eq_ignore_ascii_case("https:");
    let browser_oauth_supported = is_loopback || (is_https && !is_raw_ip_host(&hostname));
    let redirect_uri = if origin.is_empty() {
        "/api/v1/youtube/oauth/callback".to_string()
    } else {
        crate::api::fmt_suf(&origin, "/api/v1/youtube/oauth/callback")
    };
    YoutubeOAuthOrigin {
        redirect_uri,
        browser_oauth_supported,
    }
}

const YT_LINK_ENABLE_API: &str =
    "https://console.cloud.google.com/apis/library/youtube.googleapis.com";
const YT_LINK_CREATE_CLIENT: &str = "https://console.cloud.google.com/apis/credentials/oauthclient";
const YT_LINK_TEST_USERS: &str = "https://console.cloud.google.com/auth/audience";
const YT_LINK_TAKEOUT: &str = "https://takeout.google.com/settings/takeout/custom/youtube";

fn is_safe_google_approval_url(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.eq_ignore_ascii_case("www.google.com")
        || host.eq_ignore_ascii_case("accounts.google.com")
        || host.eq_ignore_ascii_case("google.com")
}

fn resolve_device_approval_url(d: &Value) -> Option<String> {
    let complete = s_field(d, &["verification_url_complete"]);
    if is_safe_google_approval_url(complete) {
        return Some(complete.to_string());
    }
    let base = s_field(d, &["verification_url"]);
    if !is_safe_google_approval_url(base) {
        return None;
    }
    let code = s_field(d, &["user_code"]);
    if code.is_empty() {
        return Some(base.to_string());
    }
    let sep = if base.contains('?') { "&" } else { "?" };
    Some(crate::api::sbuf!(base, sep, "user_code=", url_encode(code)))
}

fn resolve_setup_link(oa: &Value, key: &str, fallback: &'static str) -> String {
    oa.get("setup_links")
        .and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://"))
        .map(ToString::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

fn open_google_popup_sync() -> Option<web_sys::Window> {
    window()
        .open_with_url_and_target_and_features(
            "about:blank",
            "monarr_google_oauth",
            "popup=yes,width=540,height=720",
        )
        .ok()
        .flatten()
}

fn close_oauth_popup(slot: StoredValue<Option<web_sys::Window>, LocalStorage>) {
    let _ = slot.try_update_value(|win_opt| {
        if let Some(w) = win_opt.take() {
            let _ = w.close();
        }
    });
}

fn render_qr_svg(qr_val: &Value) -> Option<AnyView> {
    let size = qr_val.get("size").and_then(Value::as_u64)? as usize;
    let rows = qr_val.get("rows").and_then(Value::as_array)?;
    if size == 0 || size > 64 || rows.len() != size {
        return None;
    }
    let pad = 4usize;
    let total = size + pad * 2;
    let mut path = String::with_capacity(size * size * 4);
    for (y, row_val) in rows.iter().enumerate() {
        let row = row_val.as_str()?;
        for (x, b) in row.bytes().enumerate() {
            if b == b'1' {
                use std::fmt::Write as _;
                let _ = write!(&mut path, "M{},{}h1v1h-1z", x + pad, y + pad);
            }
        }
    }
    let vb = crate::api::sbuf!("0 0 ", total, " ", total);
    let total_s = total.to_string();
    Some(
        view! {
            <div class="yt-qr-box">
                <svg
                    xmlns="http://www.w3.org/2000/svg"
                    viewBox=vb
                    width="132"
                    height="132"
                    role="img"
                    aria-label="QR code for Google Device Sign-In"
                >
                    <rect x="0" y="0" width=total_s.clone() height=total_s fill="#ffffff" />
                    <path d=path fill="#000000" />
                </svg>
            </div>
        }
        .into_any(),
    )
}

fn channel_image(class: &'static str, url: &str) -> AnyView {
    if !url.starts_with("https://") {
        return empty();
    }
    view! {
        <img class=class src=url.to_string() alt="" loading="lazy" referrerpolicy="no-referrer"
            on:error=move |ev| { event_target::<web_sys::HtmlElement>(&ev).set_hidden(true) } />
    }
    .into_any()
}

fn active_youtube_workspace(app: AppState) -> AnyView {
    let yt_status = crate::components::dom::sig_null();
    let channels = crate::components::dom::sig_vals();
    let videos = crate::components::dom::sig_vals();
    let playlists = crate::components::dom::sig_vals();
    let presets = crate::components::dom::sig_vals();
    let rss_feeds = crate::components::dom::sig_vals();
    let rss_items = crate::components::dom::sig_vals();
    let yt_loading = crate::components::dom::sig_bool(true);
    let yt_err = crate::components::dom::sig_str("");
    let yt_seq = crate::components::dom::sig_u64(0);
    let rss_seq = crate::components::dom::sig_u64(0);
    let subtab = RwSignal::new("channels".to_string());
    let show_connect = crate::components::dom::sig_bool(false);
    let custom_oauth_open = crate::components::dom::sig_bool(false);

    let grab_url = crate::components::dom::sig_str("");
    let grab_quality = crate::components::dom::sig_str("");
    let grab_busy = crate::components::dom::sig_bool(false);
    let channel_input = sig_str("");
    let playlist_input = sig_str("");
    let add_ch_busy = crate::components::dom::sig_bool(false);
    let poll_busy = crate::components::dom::sig_bool(false);
    let queue_busy = crate::components::dom::sig_bool(false);
    let poll_ch_busy = crate::components::dom::sig_opt_str();
    let toggle_ch_busy = crate::components::dom::sig_opt_str();
    let yt_banner = RwSignal::new(Option::<(String, String)>::None);

    let takeout_text = crate::components::dom::sig_str("");
    let takeout_file_lbl = crate::components::dom::sig_str("");
    let takeout_busy = crate::components::dom::sig_bool(false);

    let cookies_text = crate::components::dom::sig_str("");
    let cookies_file_lbl = crate::components::dom::sig_str("");
    let cookies_busy = crate::components::dom::sig_bool(false);
    let prev_cookies_cfg = crate::components::dom::sig_bool(false);

    let ytdl_yaml_open = crate::components::dom::sig_bool(false);
    let ytdl_yaml_txt = crate::components::dom::sig_str("");
    let ytdl_cfg_txt = crate::components::dom::sig_str("");
    let ytdl_file_lbl = crate::components::dom::sig_str("");
    let ytdl_busy = crate::components::dom::sig_bool(false);
    let ytdl_preview = crate::components::dom::sig_null();
    let ytdl_err = crate::components::dom::sig_opt_str();

    let oauth_cid = crate::components::dom::sig_str("");
    let oauth_sec = crate::components::dom::sig_str("");
    let oauth_json_lbl = crate::components::dom::sig_str("");
    let oauth_cid_seeded = crate::components::dom::sig_bool(false);
    let oauth_save_busy = crate::components::dom::sig_bool(false);
    let oauth_sync_busy = crate::components::dom::sig_bool(false);

    let web_oauth_busy = crate::components::dom::sig_bool(false);
    let web_oauth_waiting = crate::components::dom::sig_bool(false);
    let web_oauth_url = crate::components::dom::sig_opt_str();
    let web_oauth_gen = crate::components::dom::sig_u64(0);
    let oauth_handles = StoredValue::new_local(None::<OAuthPopupHandles>);

    let device_box = crate::components::dom::sig_null();
    let device_start_busy = crate::components::dom::sig_bool(false);
    let device_remaining_secs = RwSignal::new(0i64);
    let device_poll_status = crate::components::dom::sig_str("");
    let device_poll_err = RwSignal::new(Option::<(String, String)>::None);
    let device_poll_gen = crate::components::dom::sig_u64(0);
    let device_popup = StoredValue::new_local(None::<web_sys::Window>);

    on_cleanup(move || {
        let _ = web_oauth_gen.try_update(|g| *g += 1);
        let _ = device_poll_gen.try_update(|g| *g += 1);
        close_oauth_popup(device_popup);
        device_popup.dispose();
        teardown_oauth_listeners(oauth_handles);
        oauth_handles.dispose();
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let my_seq = yt_seq.get_untracked().wrapping_add(1);
        yt_seq.set(my_seq);
        yt_loading.set(true);
        yt_err.set(String::new());
        spawn_local(async move {
            let mut errs: Vec<String> = Vec::new();
            match api_get("/api/v1/youtube/status").await {
                Ok(v) => {
                    if yt_seq.try_get_untracked() != Some(my_seq) {
                        return;
                    }
                    if let Some(oa) = v.get("oauth") {
                        let cid_val = s_field(oa, &["client_id"]);
                        if !cid_val.is_empty()
                            && oauth_cid_seeded.try_get_untracked() == Some(false)
                            && oauth_cid
                                .try_get_untracked()
                                .is_some_and(|s| s.trim().is_empty())
                        {
                            let _ = oauth_cid.try_set(cid_val.to_string());
                            let _ = oauth_cid_seeded.try_set(true);
                        }
                    }
                    let has_cookies = v
                        .get("config")
                        .is_some_and(|c| b_field(c, &["cookies_configured"]));
                    if prev_cookies_cfg.try_get_untracked() == Some(true) && !has_cookies {
                        let _ = cookies_text.try_set(String::new());
                        let _ = cookies_file_lbl.try_set(String::new());
                    }
                    let _ = prev_cookies_cfg.try_set(has_cookies);
                    let _ = yt_status.try_set(v);
                }
                Err(e) => errs.push(crate::api::fmt_pre("status: ", &e)),
            }
            let mut all = Vec::new();
            loop {
                match api_get(&crate::api::sbuf!(
                    "/api/v1/youtube/channels?limit=500&offset=",
                    all.len()
                ))
                .await
                {
                    Ok(v) => {
                        if yt_seq.try_get_untracked() != Some(my_seq) {
                            return;
                        }
                        let page = arr_field(&v, &["channels", "items"]);
                        all.extend_from_slice(page);
                        if page.is_empty() || all.len() as i64 >= i_field(&v, &["total"]) {
                            break;
                        }
                    }
                    Err(e) => {
                        errs.push(crate::api::fmt_pre("channels: ", &e));
                        break;
                    }
                }
            }
            if yt_seq.try_get_untracked() != Some(my_seq) {
                return;
            }
            if !all.is_empty() || errs.iter().all(|s| !s.starts_with("channels:")) {
                let _ = channels.try_set(all);
            }
            match api_get("/api/v1/youtube/videos").await {
                Ok(v) => {
                    if yt_seq.try_get_untracked() == Some(my_seq) {
                        let _ = videos.try_set(arr_field(&v, &["videos", "items"]).to_vec());
                    }
                }
                Err(e) => errs.push(crate::api::fmt_pre("videos: ", &e)),
            }
            match api_get("/api/v1/youtube/playlists").await {
                Ok(v) => {
                    if yt_seq.try_get_untracked() == Some(my_seq) {
                        let _ = playlists.try_set(arr_field(&v, &["playlists", "items"]).to_vec());
                    }
                }
                Err(e) => errs.push(crate::api::fmt_pre("playlists: ", &e)),
            }
            match api_get("/api/v1/youtube/presets").await {
                Ok(v) => {
                    if yt_seq.try_get_untracked() == Some(my_seq) {
                        let _ = presets.try_set(arr_field(&v, &["presets", "items"]).to_vec());
                    }
                }
                Err(e) => errs.push(crate::api::fmt_pre("presets: ", &e)),
            }
            match api_get("/api/v1/feeds/rss").await {
                Ok(v) => {
                    if yt_seq.try_get_untracked() == Some(my_seq) {
                        let _ = rss_feeds.try_set(arr_field(&v, &["feeds", "items"]).to_vec());
                    }
                }
                Err(e) => errs.push(crate::api::fmt_pre("rss: ", &e)),
            }
            if yt_seq.try_get_untracked() == Some(my_seq) {
                let _ = yt_err.try_set(errs.join(" · "));
                let _ = yt_loading.try_set(false);
            }
        });
    });

    Effect::new(move |_| {
        if subtab.get() != "rss" {
            return;
        }
        let _tick = app.refresh_tick.get();
        let my_seq = rss_seq.get_untracked().wrapping_add(1);
        rss_seq.set(my_seq);
        spawn_local(async move {
            match api_get("/api/v1/feeds/rss/items?status=downloaded").await {
                Ok(v) => {
                    if rss_seq.try_get_untracked() == Some(my_seq) {
                        let _ = rss_items.try_set(arr_field(&v, &["items"]).to_vec());
                    }
                }
                Err(e) => {
                    if rss_seq.try_get_untracked() == Some(my_seq) {
                        let _ = yt_err.try_set(crate::api::fmt_pre("rss items: ", &e));
                    }
                }
            }
        });
    });

    let channel_auto = sig_bool(false);
    let playlist_auto = sig_bool(false);
    let grab_video = show_if(
        move || subtab.get() == "videos",
        move || {
            el(
                "card stack g-8",
                vec![
                    strong_s("Download one video"),
                    el(
                        "feed-fields",
                        vec![
                            labelled_control(
                                "Video URL",
                                input_aria(
                                    "url",
                                    "sensitive-text",
                                    "Paste a video link",
                                    "Video URL",
                                    grab_url,
                                    None,
                                ),
                            ),
                            field_select(
                                "Quality",
                                grab_quality,
                                &[
                                    ("", "Default quality"),
                                    ("2160p", "2160p (4K)"),
                                    ("1080p", "1080p"),
                                    ("best", "Best available"),
                                    ("audio", "Audio only"),
                                ],
                            ),
                            btn_dyn(
                                || "btn sm primary",
                                move || grab_busy.get() || grab_url.with(|s| s.trim().is_empty()),
                                move || {
                                    if grab_busy.get() {
                                        "Adding…".to_string()
                                    } else {
                                        "Queue video".to_string()
                                    }
                                },
                                move || {
                                    if grab_busy.get_untracked() {
                                        return;
                                    }
                                    let u = grab_url.get_untracked().trim().to_string();
                                    let q = grab_quality.get_untracked();
                                    if u.is_empty() {
                                        app.toast("warn", "Enter a video URL.");
                                        return;
                                    }
                                    grab_busy.set(true);
                                    spawn_local(async move {
                                        let res = api_post(
                                            "/api/v1/youtube/grab",
                                            json!({ "url": u, "quality": q }),
                                        )
                                        .await;
                                        let _ = grab_busy.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = grab_url.try_set(String::new());
                                                app.toast(
                                                    "ok",
                                                    "Video added to the download queue",
                                                );
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                },
                            ),
                        ],
                    ),
                ],
            )
        },
    );
    let poll_channels = show_if(
        move || {
            matches!(subtab.get().as_str(), "channels" | "playlists")
                && (channels.with(|list| {
                    list.iter()
                        .any(|c| b_field(c, &["download_enabled", "enabled", "auto_download"]))
                }) || playlists.with(|list| {
                    list.iter()
                        .any(|c| b_field(c, &["download_enabled", "enabled", "auto_download"]))
                }))
        },
        move || {
            btn_dyn(
                || "btn sm",
                move || poll_busy.get(),
                move || {
                    if poll_busy.get() {
                        "Checking…".to_string()
                    } else {
                        "Check for new uploads".to_string()
                    }
                },
                move || {
                    if poll_busy.get_untracked() {
                        return;
                    }
                    poll_busy.set(true);
                    spawn_local(async move {
                        let res = api_post("/api/v1/youtube/poll", json!({})).await;
                        let _ = poll_busy.try_set(false);
                        match res {
                            Ok(v) => {
                                let polled = i_field(&v, &["channels_polled"]);
                                let queued = i_field(&v, &["videos_queued"]);
                                let errs = arr_field(&v, &["errors"]);
                                if polled == 0 && errs.is_empty() {
                                    let msg = "Turn on downloads for a channel first.".to_string();
                                    let _ = yt_banner.try_set(Some(("warn".to_string(), msg)));
                                } else if errs.is_empty() {
                                    let msg = crate::api::sbuf!(
                                        "Channels checked · ",
                                        polled,
                                        " · Videos queued · ",
                                        queued,
                                        ""
                                    );
                                    let _ = yt_banner.try_set(Some(("ok".to_string(), msg)));
                                } else {
                                    let msg = crate::api::sbuf!(
                                        "Channels checked · ",
                                        polled,
                                        " · Videos queued · ",
                                        queued,
                                        " · Errors · ",
                                        errs.len(),
                                        ""
                                    );
                                    let _ = yt_banner.try_set(Some(("warn".to_string(), msg)));
                                }
                                app.trigger_refresh();
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                let _ = yt_banner.try_set(Some(("danger".to_string(), msg)));
                            }
                        }
                    });
                },
            )
        },
    );
    let process_queue = show_if(
        move || {
            subtab.get() == "videos"
                && (videos.with(|list| list.iter().any(|v| s_field(v, &["status"]) == "queued"))
                    || yt_status.with(|v| i_field(&v["stats"], &["videos_queued"]) > 0))
        },
        move || {
            btn_dyn(
                || "btn sm",
                move || queue_busy.get(),
                move || {
                    if queue_busy.get() {
                        "Starting…".to_string()
                    } else {
                        "Start queued downloads".to_string()
                    }
                },
                move || {
                    if queue_busy.get_untracked() {
                        return;
                    }
                    queue_busy.set(true);
                    spawn_local(async move {
                        let res = api_post("/api/v1/youtube/queue/run", json!({})).await;
                        let _ = queue_busy.try_set(false);
                        match res {
                            Ok(v) => {
                                let processed = i_field(&v, &["processed"]);
                                let succeeded = i_field(&v, &["succeeded"]);
                                let skipped = i_field(&v, &["skipped"]);
                                let failed = i_field(&v, &["failed"]);
                                let (tone, msg) = if processed == 0 {
                                    ("info", "The queue is empty.".to_string())
                                } else if failed > 0 {
                                    (
                                        "warn",
                                        crate::api::sbuf!(
                                            "Queue run: ",
                                            processed,
                                            " processed (",
                                            succeeded,
                                            " downloaded, ",
                                            skipped,
                                            " skipped, ",
                                            failed,
                                            " failed)"
                                        ),
                                    )
                                } else {
                                    (
                                        "ok",
                                        crate::api::sbuf!(
                                            "Queue run complete: ",
                                            succeeded,
                                            " downloaded, ",
                                            skipped,
                                            " skipped"
                                        ),
                                    )
                                };
                                let _ = yt_banner.try_set(Some((tone.to_string(), msg)));
                                app.trigger_refresh();
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                let _ = yt_banner.try_set(Some(("danger".to_string(), msg)));
                            }
                        }
                    });
                },
            )
        },
    );
    let import_rules = show_if(
        move || matches!(subtab.get().as_str(), "presets" | "channels" | "playlists"),
        move || {
            details_box(
                "work-disclosure",
                "",
                text("Import ytdl-sub rules"),
                vec![
                    div_s(
                        "field-hint",
                        "Preview a subscription file before adding its rules.",
                    ),
                    btn("btn sm", "Import ytdl-sub YAML", move || {
                        ytdl_err.set(None);
                        ytdl_preview.set(Value::Null);
                        ytdl_yaml_open.set(true);
                    }),
                ],
            )
        },
    );
    let status_summary = dyn_v(move || {
        let st = yt_status.get();
        let error = s_field(&st, &["error"]);
        let engine_error = s_field(&st["engine"], &["error"]);
        if !error.is_empty() || !engine_error.is_empty() {
            return div_t(
                "banner warn sensitive-text",
                format!(
                    "Video downloads need attention. {}",
                    if error.is_empty() {
                        engine_error
                    } else {
                        error
                    }
                ),
            );
        }
        let queued = i_field(&st["stats"], &["videos_queued"])
            + i_field(&st["stats"], &["videos_downloading"]);
        let failed = i_field(&st["stats"], &["videos_failed"]).max(videos.with(|list| {
            list.iter()
                .filter(|v| s_field(v, &["status"]) == "failed")
                .count()
        }) as i64);
        if (queued == 0 && failed == 0) || subtab.get() == "rss" {
            return empty();
        }
        let note = match (queued, failed) {
            (0, n) => format!("Failed downloads · {n}"),
            (n, 0) => format!("Queued or downloading · {n}"),
            (n, f) => format!("Queued or downloading · {n} · Failed · {f}"),
        };
        el2(
            "flex wrap ai-c g-8",
            div_t("field-hint", note),
            if subtab.get() != "videos" {
                btn("btn sm", "View downloads", move || {
                    subtab.set("videos".into())
                })
            } else {
                empty()
            },
        )
    });
    let action_banner = dyn_v(move || {
        let Some((tone, msg)) = yt_banner.get() else {
            return empty();
        };
        let banner_cls = match tone.as_str() {
            "ok" => "banner ok",
            "warn" => "banner warn",
            "danger" => "banner danger",
            _ => "banner info",
        };
        el_role(
            banner_cls,
            "status",
            String::new(),
            false,
            vec![
                span_t("", msg),
                btn("btn xs ghost", "Dismiss", move || yt_banner.set(None)),
            ],
        )
    });

    let launch_device_flow = move |preopened_popup: Option<web_sys::Window>| {
        if device_start_busy.get_untracked() {
            if let Some(w) = preopened_popup {
                let _ = w.close();
            }
            return;
        }
        let my_gen = device_poll_gen.get_untracked().wrapping_add(1);
        device_poll_gen.set(my_gen);
        close_oauth_popup(device_popup);
        device_poll_err.set(None);
        device_start_busy.set(true);
        spawn_local(async move {
            let res = api_post("/api/v1/youtube/oauth/device/start", json!({})).await;
            let _ = device_start_busy.try_set(false);
            if device_poll_gen.try_get_untracked() != Some(my_gen) {
                if let Some(w) = preopened_popup {
                    let _ = w.close();
                }
                return;
            }
            let v = match res {
                Ok(v) => v,
                Err(e) => {
                    if let Some(w) = preopened_popup {
                        let _ = w.close();
                    }
                    let msg = e.to_string();
                    app.toast("danger", msg.clone());
                    let _ = yt_banner.try_set(Some(("danger".to_string(), msg.clone())));
                    if msg.to_ascii_lowercase().contains("invalid_client")
                        || msg.to_ascii_lowercase().contains("not configured")
                    {
                        let _ = show_connect.try_set(true);
                    }
                    return;
                }
            };
            let Some(approval_url) = resolve_device_approval_url(&v) else {
                if let Some(w) = preopened_popup {
                    let _ = w.close();
                }
                app.toast("danger", "Server returned an invalid Google approval URL.");
                return;
            };
            if let Some(win) = preopened_popup {
                let _ = win.location().set_href(&approval_url);
                let _ = win.focus();
                let _ = device_popup.try_update_value(|slot| *slot = Some(win));
            } else {
                app.toast(
                    "info",
                    "Click 'Open Google Approval' below or scan the QR code to approve.",
                );
            }

            let dc = s_field(&v, &["device_code"]).to_string();
            let expires_in = i_field(&v, &["expires_in"]).max(30);
            let mut interval_s = i_field(&v, &["interval"]).clamp(3, 30);
            let _ = device_box.try_set(v);
            let _ = device_remaining_secs.try_set(expires_in);
            let _ =
                device_poll_status.try_set("Waiting for your approval in Google...".to_string());
            if dc.is_empty() {
                return;
            }

            let deadline_ms = js_sys::Date::now() + (expires_in as f64) * 1000.0;
            let mut wait_left = interval_s;
            while device_poll_gen.try_get_untracked() == Some(my_gen) {
                let rem = ((deadline_ms - js_sys::Date::now()) / 1000.0).ceil() as i64;
                if rem <= 0 {
                    close_oauth_popup(device_popup);
                    let _ = device_remaining_secs.try_set(0);
                    let msg =
                        "Device code expired — click 'Start New Code' to try again.".to_string();
                    let _ = device_poll_status.try_set(msg.clone());
                    let _ = device_poll_err.try_set(Some(("expired".to_string(), msg)));
                    app.toast("warn", "Google device code expired");
                    break;
                }
                let _ = device_remaining_secs.try_set(rem);
                if wait_left > 0 {
                    sleep_ms(1000).await;
                    wait_left -= 1;
                    continue;
                }
                match api_post(
                    "/api/v1/youtube/oauth/device/poll",
                    json!({ "device_code": dc }),
                )
                .await
                {
                    Ok(pr) => {
                        if device_poll_gen.try_get_untracked() != Some(my_gen) {
                            break;
                        }
                        match s_field(&pr, &["status"]) {
                            "connected" => {
                                close_oauth_popup(device_popup);
                                let _ = device_box.try_set(Value::Null);
                                let _ = device_poll_status.try_set(String::new());
                                let _ = device_poll_err.try_set(None);
                                let _ = show_connect.try_set(false);
                                let lbl = pr
                                    .pointer("/account/account_label")
                                    .and_then(Value::as_str)
                                    .unwrap_or("YouTube Account");
                                app.toast(
                                    "ok",
                                    crate::api::fmt_wrap(
                                        "Connected ",
                                        &(lbl),
                                        " — syncing subscriptions...",
                                    ),
                                );
                                app.trigger_refresh();
                                sync_youtube_oauth_subs(app, oauth_sync_busy, yt_banner);
                                break;
                            }
                            "pending" => {
                                if b_field(&pr, &["slow_down"]) {
                                    interval_s = (interval_s + 5).min(60);
                                    let _ = device_poll_status.try_set(crate::api::fmt_wrap(
                                        "Waiting for approval (polling every ",
                                        &(interval_s),
                                        "s)...",
                                    ));
                                } else {
                                    let _ = device_poll_status.try_set(
                                        "Waiting for your approval in Google...".to_string(),
                                    );
                                }
                                wait_left = interval_s;
                            }
                            kind @ ("expired" | "denied") => {
                                close_oauth_popup(device_popup);
                                let err = s_field(&pr, &["error"]);
                                let msg = if err.is_empty() {
                                    if kind == "denied" {
                                        "Access was denied in Google. If your OAuth app is in Testing mode, add your Google email as a Test User and try again."
                                    } else {
                                        "Device code expired — start a new sign-in."
                                    }
                                } else {
                                    err
                                };
                                let _ = device_poll_status.try_set(msg.to_string());
                                let _ = device_poll_err
                                    .try_set(Some((kind.to_string(), msg.to_string())));
                                app.toast("warn", msg);
                                break;
                            }
                            _ => {
                                wait_left = interval_s;
                            }
                        }
                    }
                    Err(e) => {
                        close_oauth_popup(device_popup);
                        let msg = crate::api::fmt_pre("Device poll failed: ", &(e));
                        let _ = device_poll_status.try_set(msg.clone());
                        let _ = device_poll_err.try_set(Some(("error".to_string(), msg.clone())));
                        app.toast("danger", msg);
                        break;
                    }
                }
            }
        });
    };

    let launch_web_flow =
        move |preopened_popup: Option<web_sys::Window>,
              ruri: String,
              prev_acct_count: usize,
              prev_acct_stamps: std::collections::BTreeMap<String, String>| {
            if web_oauth_busy.get_untracked() {
                if let Some(w) = preopened_popup {
                    let _ = w.close();
                }
                return;
            }
            let expected_origin = window().location().origin().unwrap_or_default();
            let my_gen = web_oauth_gen.get_untracked().wrapping_add(1);
            web_oauth_gen.set(my_gen);
            teardown_oauth_listeners(oauth_handles);
            web_oauth_busy.set(true);

            spawn_local(async move {
                let res = api_post(
                    "/api/v1/youtube/oauth/start",
                    json!({ "redirect_uri": ruri }),
                )
                .await;
                let _ = web_oauth_busy.try_set(false);
                if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                    if let Some(w) = preopened_popup {
                        let _ = w.close();
                    }
                    return;
                }
                let Ok(v) = res else {
                    if let Some(w) = preopened_popup {
                        let _ = w.close();
                    }
                    if let Err(e) = res {
                        app.toast("danger", e.to_string());
                    }
                    return;
                };
                let auth_url = s_field(&v, &["auth_url"]).to_string();
                if !is_safe_google_approval_url(&auth_url) {
                    if let Some(w) = preopened_popup {
                        let _ = w.close();
                    }
                    app.toast("danger", "Server returned an invalid Google OAuth URL.");
                    return;
                }
                let _ = web_oauth_url.try_set(Some(auth_url.clone()));
                let _ = web_oauth_waiting.try_set(true);

                let done = Rc::new(Cell::new(false));
                let handle_payload = {
                    let done = done.clone();
                    move |payload: Value| {
                        if payload.get("type").and_then(Value::as_str)
                            != Some("monarr-youtube-oauth")
                        {
                            return;
                        }
                        if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                            return;
                        }
                        if done.replace(true) {
                            return;
                        }
                        spawn_local(async move {
                            if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                                return;
                            }
                            let _ = web_oauth_gen.try_update(|g| *g += 1);
                            let _ = web_oauth_waiting.try_set(false);
                            let _ = web_oauth_url.try_set(None);
                            let _ = show_connect.try_set(false);
                            teardown_oauth_listeners(oauth_handles);

                            if payload.get("ok").and_then(Value::as_bool) == Some(true) {
                                let lbl = s_field(&payload, &["label"]);
                                let msg = if lbl.is_empty() {
                                    "Google account connected — syncing subscriptions..."
                                        .to_string()
                                } else {
                                    crate::api::fmt_wrap(
                                        "Connected ",
                                        &(lbl),
                                        " — syncing subscriptions...",
                                    )
                                };
                                app.toast("ok", msg);
                                app.trigger_refresh();
                                sync_youtube_oauth_subs(app, oauth_sync_busy, yt_banner);
                            } else {
                                let err = s_field(&payload, &["error"]);
                                let msg = if err.is_empty() {
                                    "Google Sign-In failed or was cancelled.".to_string()
                                } else {
                                    crate::api::fmt_pre("Google Sign-In failed: ", &(err))
                                };
                                app.toast("danger", msg.clone());
                                let _ = yt_banner.try_set(Some(("danger".to_string(), msg)));
                            }
                        });
                    }
                };

                let bc_opt = web_sys::BroadcastChannel::new("monarr-youtube-oauth").ok();
                let on_bc_opt = bc_opt.as_ref().map(|bc| {
                    let hp = handle_payload.clone();
                    let cb = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
                        move |ev: web_sys::MessageEvent| {
                            if let Some(val) = parse_js_json(&ev.data()) {
                                hp(val);
                            }
                        },
                    );
                    bc.set_onmessage(Some(cb.as_ref().unchecked_ref()));
                    cb
                });

                let exp_origin = expected_origin.clone();
                let hp_win = handle_payload.clone();
                let on_win_msg = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
                    move |ev: web_sys::MessageEvent| {
                        if exp_origin.is_empty() || ev.origin() != exp_origin {
                            return;
                        }
                        if let Some(val) = parse_js_json(&ev.data()) {
                            hp_win(val);
                        }
                    },
                );
                let _ = window().add_event_listener_with_callback(
                    "message",
                    on_win_msg.as_ref().unchecked_ref(),
                );

                let _ = oauth_handles.try_update_value(|slot| {
                    *slot = Some(OAuthPopupHandles {
                        channel: bc_opt,
                        _on_bc: on_bc_opt,
                        on_win_msg,
                    });
                });

                if let Some(win) = preopened_popup {
                    let _ = win.location().set_href(&auth_url);
                    let _ = win.focus();
                } else {
                    app.toast(
                        "warn",
                        "Popup blocked by browser — click 'Open Google Sign-In' below.",
                    );
                }

                let hp_poll = handle_payload;
                spawn_local(async move {
                    let mut completed = false;
                    for _ in 0..120 {
                        sleep_ms(2500).await;
                        if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                            completed = true;
                            break;
                        }
                        if let Ok(st_v) = api_get("/api/v1/youtube/status").await {
                            let accts = st_v
                                .get("oauth")
                                .map(|o| arr_field(o, &["accounts"]))
                                .unwrap_or(&[]);
                            let reauthed = accts.iter().any(|a| {
                                let id = s_field(a, &["id"]);
                                let stamp = crate::api::sbuf!(
                                    s_field(a, &["updated_at"]),
                                    "|",
                                    s_field(a, &["token_expires_at"])
                                );
                                prev_acct_stamps
                                    .get(id)
                                    .is_some_and(|old| !stamp.is_empty() && old != &stamp)
                            });
                            if accts.len() > prev_acct_count || reauthed {
                                let lbl = accts
                                    .first()
                                    .map(|a| s_field(a, &["account_label"]))
                                    .unwrap_or("YouTube Account");
                                hp_poll(json!({
                                    "type": "monarr-youtube-oauth",
                                    "ok": true,
                                    "label": lbl,
                                }));
                                completed = true;
                                break;
                            }
                        }
                    }
                    if !completed && web_oauth_gen.try_get_untracked() == Some(my_gen) {
                        let _ = web_oauth_gen.try_update(|g| *g += 1);
                        let _ = web_oauth_waiting.try_set(false);
                        let _ = web_oauth_url.try_set(None);
                        teardown_oauth_listeners(oauth_handles);
                        let msg = "Google Sign-In timed out. Please try again.".to_string();
                        app.toast("warn", msg.clone());
                        let _ = yt_banner.try_set(Some(("warn".to_string(), msg)));
                    }
                });
            });
        };

    let trigger_one_click_signin = move || {
        let st = yt_status.get_untracked();
        let oa = st.get("oauth").cloned().unwrap_or(Value::Null);
        let origin_info = classify_youtube_oauth_origin();
        let client_type = s_field(&oa, &["client_type"]);
        let broker_cfg = b_field(&oa, &["broker_configured"]);
        let rec_flow = s_field(&oa, &["recommended_flow"]);
        let use_web = origin_info.browser_oauth_supported
            && !broker_cfg
            && client_type == "web"
            && rec_flow != "device";
        let popup = open_google_popup_sync();
        if use_web {
            let accts = arr_field(&oa, &["accounts"]);
            let prev_count = accts.len();
            let mut prev_stamps = std::collections::BTreeMap::new();
            for a in accts {
                prev_stamps.insert(
                    s_field(a, &["id"]).to_string(),
                    crate::api::sbuf!(
                        s_field(a, &["updated_at"]),
                        "|",
                        s_field(a, &["token_expires_at"])
                    ),
                );
            }
            launch_web_flow(popup, origin_info.redirect_uri, prev_count, prev_stamps);
        } else {
            launch_device_flow(popup);
        }
    };

    let connect_hero = dyn_v(move || {
        let st = yt_status.get();
        let oa = st.get("oauth").cloned().unwrap_or(Value::Null);
        let accounts = arr_field(&oa, &["accounts"]).to_vec();
        let flow_active = !device_box.get().is_null() || web_oauth_waiting.get();

        if !accounts.is_empty() {
            let cards: Vec<AnyView> = accounts
                .into_iter()
                .map(|acct| {
                    let aid = s_field(&acct, &["id"]).to_string();
                    let label = s_field(&acct, &["account_label", "id"]).to_string();
                    let handle = s_field(&acct, &["youtube_handle"]).to_string();
                    let status_str = s_field(&acct, &["status"]).to_string();
                    let last_sync = s_field(&acct, &["last_synced_at"]).to_string();
                    let last_err = s_field(&acct, &["last_error"]).to_string();
                    let tone = match status_str.as_str() {
                        "connected" => "ok",
                        "needs_reauth" | "error" => "warn",
                        _ => "info",
                    };
                    let label_del = label.clone();
                    let handle_del = handle.clone();
                    let mut meta_kids = vec![crate::components::dom::el4("flex wrap ai-c g-8", icon(IconKind::Youtube, 16), strong_cls("sensitive-text", label), status_badge(tone, status_str), if handle.is_empty() {
                                empty()
                            } else {
                                span_t("field-hint sensitive-text", handle)
                            })];
                    if !last_sync.is_empty() {
                        meta_kids.push(crate::components::dom::el2("flex g-6 ai-c", crate::components::dom::span_s("field-hint", "Last synced:"), time_cell_view(&last_sync)));
                    }
                    if !last_err.is_empty() {
                        meta_kids.push(div_t("banner warn sensitive-text", last_err));
                    }
                    crate::components::dom::el2("card yt-hero", el("yt-hero-copy stack", meta_kids), crate::components::dom::el3("flex wrap g-8", btn_dyn(
                                        || "btn sm primary",
                                        move || oauth_sync_busy.get(),
                                        move || {
                                            if oauth_sync_busy.get() {
                                                "Syncing...".to_string()
                                            } else {
                                                "Sync Subscriptions".to_string()
                                            }
                                        },
                                        move || {
                                            sync_youtube_oauth_subs(app, oauth_sync_busy, yt_banner)
                                        },
                                    ), btn("btn sm", "Import or sign-in options", move || {
                                        show_connect.update(|v| *v = !*v);
                                    }), btn("btn sm danger", "Disconnect", move || {
                                        let sub = if handle_del.is_empty() {
                                            label_del.clone()
                                        } else {
                                            crate::api::sbuf!(label_del, " (", handle_del, ")")
                                        };
                                        app.danger_confirm.set(Some(DangerConfirmReq {
                                            title: "Disconnect Google / YouTube Account?".into(),
                                            subtitle: sub,
                                            blast_summary: "Revokes stored OAuth tokens and stops scheduled subscription and playlist syncs until reconnected.".into(),
                                            confirm_label: "Disconnect".into(),
                                            ack_label: None,
                                            endpoint: "/api/v1/youtube/oauth/disconnect".into(),
                                            method: "POST".into(),
                                            payload: json!({ "account_id": aid.clone() }),
                                            on_done_msg: "Disconnected Google account".into(),
                                        }));
                                    })))
                })
                .collect();
            return el("stack", cards);
        }

        if flow_active {
            return empty();
        }

        let busy_now = move || device_start_busy.get() || web_oauth_busy.get();

        crate::components::dom::el2("card yt-hero", crate::components::dom::el2("yt-hero-copy", crate::components::dom::div_s("card-title", "Sync subscriptions from YouTube"), crate::components::dom::div_s("field-hint", "Optional. Approve access through Google to sync your subscriptions. Public channels work without signing in.")), crate::components::dom::el2("flex wrap ai-c g-8", btn_icon_dis(
                            "btn primary yt-hero-cta",
                            IconKind::Youtube,
                            16,
                            Box::new(move || {
                                if device_start_busy.get() || web_oauth_busy.get() {
                                    "Opening Google Sign-In...".to_string()
                                } else {
                                    "Sign in with Google".to_string()
                                }
                            }),
                            Box::new(busy_now),
                            Box::new(trigger_one_click_signin),
                        ), btn("btn sm ghost", "Import or sign-in options", move || {
                            show_connect.update(|v| *v = !*v);
                        })))
    });

    let active_approval_card = dyn_v(move || {
        let d = device_box.get();
        if !d.is_null() {
            let st = yt_status.get();
            let oa = st.get("oauth").cloned().unwrap_or(Value::Null);
            let test_users_url = resolve_setup_link(&oa, "test_users", YT_LINK_TEST_USERS);
            let code = s_field(&d, &["user_code"]).to_string();
            let code_copy = code.clone();
            let approval_url = resolve_device_approval_url(&d);
            let qr_view = d.get("qr_matrix").and_then(render_qr_svg);
            let rem = device_remaining_secs.get();
            let st_msg = device_poll_status.get();
            let err_opt = device_poll_err.get();

            let status_txt = if rem > 0 && err_opt.is_none() {
                crate::api::sbuf!(st_msg, " · Expires in ", fmt_duration(rem))
            } else {
                st_msg
            };
            let err_view = err_opt
                .map(|(kind, msg)| {
                    let show_test_users = kind == "denied";
                    let show_retry = kind == "expired" || kind == "denied" || kind == "error";
                    el_role(
                        "banner warn row",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            span_t("mw-0 f-1", msg),
                            crate::components::dom::el2(
                                "flex wrap g-8",
                                if show_test_users {
                                    ext_link("btn xs", test_users_url.clone(), "Add Test User ↗")
                                } else {
                                    empty()
                                },
                                if show_retry {
                                    btn("btn xs primary", "Start New Code", move || {
                                        let popup = open_google_popup_sync();
                                        launch_device_flow(popup);
                                    })
                                } else {
                                    empty()
                                },
                            ),
                        ],
                    )
                })
                .unwrap_or_else(empty);

            return crate::components::dom::el1("card stack", crate::components::dom::el2("row g-12", qr_view.unwrap_or_else(empty), el(
                            "mw-0 f-1 stack",
                            vec![
                                crate::components::dom::div_s("card-title", "Approve in Google"),
                                crate::components::dom::div_s("field-hint", "Click below (code is already pre-filled) or scan the QR code on your phone, then click Allow."),
                                crate::components::dom::el2("flex wrap ai-c g-8", span_t("yt-code-pill", code), btn("btn sm", "Copy Code", move || {
                                            copy_to_clipboard(
                                                app,
                                                code_copy.clone(),
                                                "Device code copied",
                                            );
                                        })),
                                el_role(
                                    "field-hint",
                                    "status",
                                    String::new(),
                                    false,
                                    vec![text_s(status_txt)],
                                ),
                                err_view,
                                crate::components::dom::el2("flex wrap g-8", approval_url
                                            .map(|u| {
                                                ext_link(
                                                    "btn primary yt-hero-cta",
                                                    u,
                                                    "Open Google Approval →",
                                                )
                                            })
                                            .unwrap_or_else(empty), btn("btn sm ghost", "Cancel", move || {
                                            device_poll_gen.update(|g| *g += 1);
                                            close_oauth_popup(device_popup);
                                            device_box.set(Value::Null);
                                            device_poll_status.set(String::new());
                                            device_poll_err.set(None);
                                        })),
                            ],
                        )));
        }

        if web_oauth_waiting.get() {
            let url_opt = web_oauth_url
                .get()
                .filter(|u| is_safe_google_approval_url(u));
            return el_role(
                "banner info row",
                "status",
                String::new(),
                false,
                vec![
                    crate::components::dom::span_s(
                        "",
                        "Waiting for Google Sign-In in popup window...",
                    ),
                    crate::components::dom::el2(
                        "flex wrap g-8",
                        url_opt
                            .map(|u| ext_link("btn sm primary", u, "Open Google Sign-In →"))
                            .unwrap_or_else(empty),
                        btn("btn sm ghost", "Cancel", move || {
                            web_oauth_gen.update(|g| *g += 1);
                            web_oauth_waiting.set(false);
                            web_oauth_url.set(None);
                            teardown_oauth_listeners(oauth_handles);
                        }),
                    ),
                ],
            );
        }

        empty()
    });

    let connect_panel = show_if(
        move || show_connect.get(),
        move || {
            let origin_info = classify_youtube_oauth_origin();
            let redirect_uri = origin_info.redirect_uri.clone();
            let browser_oauth_ok = origin_info.browser_oauth_supported;

            dyn_v(move || {
                let st = yt_status.get();
                let oa = st.get("oauth").cloned().unwrap_or(Value::Null);
                let broker_configured = b_field(&oa, &["broker_configured"]);
                let sec_configured = b_field(&oa, &["client_secret_configured"]);
                let sec_hint = s_field(&oa, &["client_secret_hint"]).to_string();
                let cred_src = s_field(&oa, &["credential_source"]).to_string();
                let client_type = s_field(&oa, &["client_type"]).to_string();
                let cookies_configured = st
                    .get("config")
                    .map(|c| b_field(c, &["cookies_configured"]))
                    .unwrap_or(false);

                let enable_api_url =
                    resolve_setup_link(&oa, "enable_youtube_api", YT_LINK_ENABLE_API);
                let create_client_url =
                    resolve_setup_link(&oa, "create_oauth_client", YT_LINK_CREATE_CLIENT);
                let test_users_url = resolve_setup_link(&oa, "test_users", YT_LINK_TEST_USERS);
                let takeout_url = resolve_setup_link(&oa, "takeout_youtube", YT_LINK_TAKEOUT);
                let redir_copy = redirect_uri.clone();
                let redir_disp = redirect_uri.clone();

                let mode_badge = match cred_src.as_str() {
                    "youtube_tv" | "none" | "" => "Built-in 1-Click OAuth",
                    "broker" => "Broker OAuth",
                    _ if broker_configured => "Broker OAuth",
                    _ => "Custom Google Cloud App",
                };
                let client_type_badge = match client_type.as_str() {
                    "web" => Some("Web App Client"),
                    "device" => Some("TV / Device Client"),
                    "installed" => Some("Desktop / Installed"),
                    _ => None,
                };

                let custom_oauth_summary_badges = span_kids(
                    "flex wrap g-6",
                    vec![
                        status_badge("ok", mode_badge.to_string()),
                        client_type_badge
                            .map(|t| status_badge("info", t.to_string()))
                            .unwrap_or_else(empty),
                        if sec_configured {
                            status_badge("info", crate::api::fmt_pre("Secret: ", &(sec_hint)))
                        } else {
                            empty()
                        },
                    ],
                );
                let custom_oauth_body = el(
                    "stack mt-10",
                    vec![
                        crate::components::dom::div_s("field-hint", "Not needed for normal use — Monarr's built-in 1-click sign-in works out of the box. Use this only if you want to supply your own Google Cloud OAuth credentials."),
                        crate::components::dom::el3("flex wrap g-6", ext_link("btn xs ghost", enable_api_url, "Enable YouTube API ↗"), ext_link("btn xs ghost", create_client_url, "Create OAuth Client ↗"), ext_link("btn xs ghost", test_users_url, "Test Users ↗")),
                        if browser_oauth_ok {
                            crate::components::dom::el2("subbox row", crate::components::dom::el2("mw-0 f-1", crate::components::dom::div_s("field-label", "Authorized Redirect URI (Web Application client only)"), div_t("mono trunc fs-12 sensitive-text", redir_disp)), btn("btn xs", "Copy URI", move || {
                                        copy_to_clipboard(
                                            app,
                                            redir_copy.clone(),
                                            "Redirect URI copied",
                                        );
                                    }))
                        } else {
                            empty()
                        },
                        crate::components::dom::el1("file-drop-row subbox", crate::components::dom::el2("row g-8", file_input(
                                        "Google client credentials JSON",
                                        ".json,application/json",
                                        Box::new(|| false),
                                        Box::new(move |input, file| {
                                            let fname = file.name();
                                            if file.size() > 262_144.0 {
                                                app.toast("warn", "OAuth JSON file is too large (max 256 KiB).");
                                            } else {
                                                oauth_save_busy.set(true);
                                                spawn_local(async move {
                                                    let text_res = JsFuture::from(file.text()).await;
                                                    let Ok(js_txt) = text_res else {
                                                        let _ = oauth_save_busy.try_set(false);
                                                        app.toast("danger", "Failed to read OAuth JSON file.");
                                                        return;
                                                    };
                                                    let raw = js_txt.as_string().unwrap_or_default();
                                                    let res = api_post(
                                                        "/api/v1/youtube/oauth/config",
                                                        json!({ "client_json": raw }),
                                                    )
                                                    .await;
                                                    let _ = oauth_save_busy.try_set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            let _ = oauth_json_lbl.try_set(fname);
                                                            let _ = oauth_sec.try_set(String::new());
                                                            app.toast("ok", "Saved custom OAuth app in Vault");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", e.to_string()),
                                                    }
                                                });
                                            }
                                            input.set_value("");
                                        }),
                                    ), span_dyn(
                                        "field-hint",
                                        Box::new(move || {
                                            let lbl = oauth_json_lbl.get();
                                            if lbl.is_empty() {
                                                "Upload Google Cloud client_secret_*.json".to_string()
                                            } else {
                                                crate::api::fmt_pre("Imported: ", &(lbl))
                                            }
                                        }),
                                    ))),
                        crate::components::dom::el2("two-col", input_aria(
                                    "text",
                                    "sensitive-text",
                                    "Google OAuth Client ID",
                                    "Google OAuth Client ID",
                                    oauth_cid,
                                    None,
                                ), input_aria(
                                    "password",
                                    "",
                                    if sec_configured {
                                        "Client Secret (leave blank to keep existing)"
                                    } else {
                                        "Google OAuth Client Secret"
                                    },
                                    "Google OAuth Client Secret",
                                    oauth_sec,
                                    None,
                                )),
                        crate::components::dom::el1("flex wrap g-8", btn_dyn(
                                || "btn sm primary",
                                move || oauth_save_busy.get(),
                                move || {
                                    if oauth_save_busy.get() {
                                        "Saving...".to_string()
                                    } else {
                                        "Save Custom Credentials".to_string()
                                    }
                                },
                                move || {
                                    if oauth_save_busy.get_untracked() {
                                        return;
                                    }
                                    let cid = oauth_cid.get_untracked().trim().to_string();
                                    let sec = oauth_sec.get_untracked().trim().to_string();
                                    if cid.is_empty() {
                                        app.toast("warn", "Enter your Google OAuth Client ID.");
                                        return;
                                    }
                                    oauth_save_busy.set(true);
                                    spawn_local(async move {
                                        let mut payload = json!({ "client_id": cid });
                                        if !sec.is_empty() {
                                            payload["client_secret"] = json!(sec);
                                        }
                                        let res = api_post(
                                            "/api/v1/youtube/oauth/config",
                                            payload,
                                        )
                                        .await;
                                        let _ = oauth_save_busy.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = oauth_sec.try_set(String::new());
                                                app.toast("ok", "Custom OAuth credentials sealed in Vault");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                },
                            )),
                    ],
                );
                let custom_oauth_details = view! {
                    <details
                        class="subbox stack"
                        prop:open=move || custom_oauth_open.get()
                    >
                        <summary
                            class="row ptr fw-600 fs-13"
                            on:click=move |ev| {
                                ev.prevent_default();
                                custom_oauth_open.update(|v| *v = !*v);
                            }
                        >
                            <span>"Custom Google Cloud OAuth App (Optional Override)"</span>
                            {custom_oauth_summary_badges}
                        </summary>
                        {custom_oauth_body}
                    </details>
                }
                .into_any();

                let takeout_box = crate::components::dom::el4("subbox stack", crate::components::dom::el2("row", crate::components::dom::el2("", crate::components::dom::strong_s("Import via Google Takeout"), crate::components::dom::div_s("field-hint", "Export your YouTube subscriptions CSV/OPML from Google Takeout and drop it here.")), ext_link("btn sm", takeout_url, "Open Google Takeout ↗")), file_upload_row(
                            app,
                            ".csv,.opml,.xml",
                            "Upload subscriptions.csv / .opml (<= 2 MiB) or paste below",
                            takeout_text,
                            takeout_file_lbl,
                        ), mono_textarea(
                            "3",
                            "Paste Google Takeout subscriptions CSV or OPML",
                            "Paste Google Takeout subscriptions.csv or OPML...",
                            takeout_text,
                        ), crate::components::dom::el1("flex wrap", btn_dyn(
                                || "btn primary sm",
                                move || takeout_busy.get(),
                                move || {
                                    if takeout_busy.get() {
                                        "Importing...".to_string()
                                    } else {
                                        "Import Subscriptions".to_string()
                                    }
                                },
                                move || {
                                    if takeout_busy.get_untracked() {
                                        return;
                                    }
                                    let csv = takeout_text.get_untracked();
                                    if csv.trim().is_empty() {
                                        app.toast("warn", "Paste or upload Takeout CSV/OPML content first.");
                                        return;
                                    }
                                    takeout_busy.set(true);
                                    spawn_local(async move {
                                        let res = api_post(
                                            "/api/v1/youtube/subscriptions/import-takeout",
                                            json!({ "content": csv }),
                                        )
                                        .await;
                                        let _ = takeout_busy.try_set(false);
                                        match res {
                                            Ok(v) => {
                                                let sum = v.get("summary").unwrap_or(&v);
                                                let fetched = i_field(sum, &["total_fetched"]);
                                                let added = i_field(sum, &["added"]);
                                                let updated = i_field(sum, &["updated"]);
                                                app.toast(
                                                    "ok",
                                                    crate::api::sbuf!("Takeout import: ", fetched, " parsed (", added, " added, ", updated, " updated)"),
                                                );
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                },
                            )));

                let cookies_box = el(
                    "subbox stack",
                    vec![
                        crate::components::dom::strong_s("Cookies.txt (age-restricted & members-only videos)"),
                        crate::components::dom::div_s("field-hint", "Optional. Standard public channels and RSS feeds work without cookies."),
                        file_upload_row(
                            app,
                            ".txt",
                            "Upload Netscape cookies.txt (<= 2 MiB) or paste below",
                            cookies_text,
                            cookies_file_lbl,
                        ),
                        mono_textarea(
                            "3",
                            "Paste Netscape cookies.txt",
                            "# Netscape HTTP Cookie File...",
                            cookies_text,
                        ),
                        crate::components::dom::el3("flex wrap g-8", btn_dyn(
                                    || "btn sm",
                                    move || cookies_busy.get(),
                                    move || {
                                        if cookies_busy.get() {
                                            "Saving...".to_string()
                                        } else {
                                            "Seal Cookies in Vault".to_string()
                                        }
                                    },
                                    move || {
                                        if cookies_busy.get_untracked() {
                                            return;
                                        }
                                        let c = cookies_text.get_untracked();
                                        if c.trim().is_empty() {
                                            app.toast("warn", "Paste or upload cookies.txt content first.");
                                            return;
                                        }
                                        cookies_busy.set(true);
                                        spawn_local(async move {
                                            let res = api_post(
                                                "/api/v1/youtube/cookies",
                                                json!({ "cookies_txt": c }),
                                            )
                                            .await;
                                            let _ = cookies_busy.try_set(false);
                                            match res {
                                                Ok(_) => {
                                                    app.toast("ok", "Sealed cookies.txt in AES-256-GCM Vault");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    },
                                ), btn_dyn(
                                    || "btn primary sm",
                                    move || cookies_busy.get(),
                                    move || {
                                        if cookies_busy.get() {
                                            "Syncing...".to_string()
                                        } else {
                                            "Sync Subscriptions from Cookies".to_string()
                                        }
                                    },
                                    move || {
                                        if cookies_busy.get_untracked() {
                                            return;
                                        }
                                        let c = cookies_text.get_untracked();
                                        cookies_busy.set(true);
                                        spawn_local(async move {
                                            let payload = if c.trim().is_empty() {
                                                json!({})
                                            } else {
                                                json!({ "cookies_txt": c })
                                            };
                                            let res = api_post(
                                                "/api/v1/youtube/subscriptions/sync-cookies",
                                                payload,
                                            )
                                            .await;
                                            let _ = cookies_busy.try_set(false);
                                            match res {
                                                Ok(v) => {
                                                    let sum = v.get("summary").unwrap_or(&v);
                                                    let fetched = i_field(sum, &["total_fetched"]);
                                                    let added = i_field(sum, &["added"]);
                                                    app.toast(
                                                        "ok",
                                                        crate::api::sbuf!("Cookies sync: ", fetched, " found (", added, " new)"),
                                                    );
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    },
                                ), if cookies_configured {
                                    btn_dyn(
                                        || "btn sm danger",
                                        move || cookies_busy.get(),
                                        || "Clear Vault Cookies".to_string(),
                                        move || {
                                            if cookies_busy.get_untracked() {
                                                return;
                                            }
                                            app.confirm_delete(
                                                "Clear Vault YouTube Cookies?",
                                                "cookies.txt".to_string(),
                                                "Removes the sealed YouTube cookies from the AES-256-GCM Vault. Members-only and age-restricted cookie sync will stop until uploaded again.".to_string(),
                                                "Clear Cookies",
                                                "/api/v1/youtube/cookies".to_string(),
                                                "Cleared sealed YouTube cookies",
                                            );
                                        },
                                    )
                                } else {
                                    empty()
                                }),
                    ],
                );

                crate::components::dom::el4("card stack", card_head(
                            "Import and sign-in options",
                            "Import a Google Takeout file, manage cookies for members-only videos or use your own sign-in credentials.",
                            vec![btn("btn sm", "Hide", move || show_connect.set(false))],
                        ), takeout_box, cookies_box, custom_oauth_details)
            })
        },
    );

    let subtab_bar = el1(
        "feed-tabs",
        segmented(
            vec![
                ("channels", "Channels"),
                ("playlists", "Playlists"),
                ("videos", "Video downloads"),
                ("rss", "Podcasts / RSS"),
                ("presets", "Presets"),
            ],
            subtab,
        ),
    );
    let find_feed = show_if(
        move || matches!(subtab.get().as_str(), "channels" | "rss"),
        move || {
            let rss = subtab.get() == "rss";
            btn_icon(
                "btn primary",
                IconKind::Plus,
                14,
                if rss {
                    "Find a podcast"
                } else {
                    "Find a channel"
                },
                move || {
                    app.find_add_open.set(Some(crate::state::FindAddTarget {
                        source: if rss { "podcast" } else { "youtube" },
                        query: String::new(),
                    }));
                },
            )
        },
    );
    let manual_feed = dyn_v(move || {
        let playlist = match subtab.get().as_str() {
            "playlists" => true,
            "channels" => false,
            _ => return empty(),
        };
        let (add_ch_in, auto_feed) = if playlist {
            (playlist_input, playlist_auto)
        } else {
            (channel_input, channel_auto)
        };
        let label = if playlist {
            "YouTube playlist URL"
        } else {
            "Channel handle, ID or URL"
        };
        let controls = fieldset_dis(
            "feed-manual stack g-8",
            Box::new(move || add_ch_busy.get()),
            vec![
                labelled_control(
                    label,
                    input_aria(
                        "text",
                        "sensitive-text",
                        if playlist {
                            "Paste a playlist link"
                        } else {
                            "@channel"
                        },
                        label,
                        add_ch_in,
                        None,
                    ),
                ),
                checkbox_row("check-row", "Download new uploads automatically", auto_feed),
                el1(
                    "flex",
                    btn_dyn(
                        || "btn sm primary",
                        move || add_ch_busy.get() || add_ch_in.with(|s| s.trim().is_empty()),
                        move || {
                            if add_ch_busy.get() {
                                "Adding...".to_string()
                            } else {
                                if subtab.get() == "playlists" {
                                    "Add playlist"
                                } else {
                                    "Add channel"
                                }
                                .into()
                            }
                        },
                        move || {
                            if add_ch_busy.get_untracked() {
                                return;
                            }
                            let c = add_ch_in.get_untracked().trim().to_string();
                            if c.is_empty() {
                                app.toast(
                                    "warn",
                                    "Enter a YouTube handle, channel ID or playlist URL.",
                                );
                                return;
                            }
                            add_ch_busy.set(true);
                            let cur_b = app.active_bucket.get_untracked();
                            let auto = auto_feed.get_untracked();
                            let mut payload = json!({ "input": c, "download_enabled": auto });
                            if !cur_b.trim().is_empty() {
                                payload["bucket_id"] = json!(cur_b);
                            }
                            spawn_local(async move {
                                let res = api_post("/api/v1/youtube/channels", payload).await;
                                let _ = add_ch_busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let _ = add_ch_in.try_set(String::new());
                                        let _ = auto_feed.try_set(false);
                                        let ch_title = v
                                            .pointer("/channel/title")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Channel");
                                        let queued = v
                                            .pointer("/poll/queued")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(0);
                                        let msg = if queued > 0 {
                                            crate::api::sbuf!(
                                                "Added ",
                                                ch_title,
                                                " · ",
                                                queued,
                                                " video(s) queued"
                                            )
                                        } else {
                                            crate::api::fmt_wrap(
                                                "Added ",
                                                &(ch_title),
                                                if auto {
                                                    " · New uploads will download"
                                                } else {
                                                    " · Automatic downloads off"
                                                },
                                            )
                                        };
                                        app.toast("ok", msg);
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    ),
                ),
            ],
        );
        if playlist {
            el1("card", controls)
        } else {
            details_box(
                "work-disclosure",
                "",
                text("Add a channel by handle, ID or link"),
                vec![controls],
            )
        }
    });
    let groups = show_if(
        move || matches!(subtab.get().as_str(), "rss" | "channels"),
        move || {
            details_box_open(
                "work-disclosure",
                "",
                app.active_bucket.with_untracked(|id| !id.is_empty()),
                dyn_v(move || {
                    text(if app.active_bucket.with(String::is_empty) {
                        "Filter or create groups"
                    } else {
                        "Group filter active"
                    })
                }),
                vec![bucket_bar(app)],
            )
        },
    );
    let tab_body = dyn_v(move || match subtab.get().as_str() {
        "videos" => {
            let list = videos.get();
            if list.is_empty() {
                return empty_state(
                    "Download queue is empty",
                    "Paste a video link above, or follow a channel to download new uploads.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|v| {
                    let id = s_field(&v, &["video_id", "id"]).to_string();
                    let title = s_field(&v, &["title"]).to_string();
                    let ch = s_field(&v, &["channel_title", "channel_id"]).to_string();
                    let st = s_field(&v, &["status"]).to_string();
                    let tone = youtube_video_status_tone(&st);
                    let busy_dis = st == "downloading" || st == "downloaded";
                    let act_lbl = if st == "failed" { "Retry" } else { "Download" };
                    let play_btn = if downloaded_media_file_id(&v).is_some() {
                        crate::components::dom::el2(
                            "flex wrap g-4",
                            verification::file_badge(&v),
                            play_button(app, &v),
                        )
                    } else {
                        empty()
                    };
                    tr_cells(vec![
                        td_v("", sensitive(title)),
                        td_v("", sensitive(ch)),
                        td_v("", status_badge(tone, st)),
                        td_v(
                            "",
                            crate::components::dom::el2(
                                "flex wrap g-6 ai-c",
                                play_btn,
                                btn_dis(
                                    "btn xs primary",
                                    act_lbl.to_string(),
                                    busy_dis,
                                    move || {
                                        fire_post_silent(
                                            app,
                                            crate::api::fmt_wrap(
                                                "/api/v1/youtube/videos/",
                                                &(url_encode(&id)),
                                                "/action",
                                            ),
                                            json!({ "action": "download" }),
                                            "Video queued for download",
                                            true,
                                        );
                                    },
                                ),
                            ),
                        ),
                    ])
                })
                .collect();
            table_view(&["Title", "Channel", "Status", "Action"], rows)
        }
        "playlists" => {
            let list = playlists.get();
            if list.is_empty() {
                return empty_state(
                    "No playlists tracked",
                    "Add a playlist above to follow it. You can opt in to automatic downloads.",
                );
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|p| {
                    crate::components::dom::el2(
                        "card",
                        strong_cls(
                            "sensitive-text",
                            s_field(&p, &["title", "name"]).to_string(),
                        ),
                        div_t(
                            "field-hint trunc sensitive-text",
                            s_field(
                                &p,
                                &["playlist_url", "channel_url", "url", "channel_id", "id"],
                            )
                            .to_string(),
                        ),
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        "presets" => {
            let list = presets.get();
            if list.is_empty() {
                return empty_state(
                    "No download presets",
                    "Presets save video quality and folder choices. Import existing ytdl-sub rules below.",
                );
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|p| {
                    let obj = p.get("preset").unwrap_or(&p);
                    let res = p.get("resolved").unwrap_or(&p);
                    let title = s_field(obj, &["name", "id"]).to_string();
                    let q = s_field(res, &["quality", "default_quality"]).to_string();
                    let cont = s_field(res, &["container", "container_format"]).to_string();
                    let vc = s_field(res, &["video_codec", "default_video_codec"]).to_string();
                    let out_root = s_field(res, &["output_root", "root_path"]).to_string();
                    crate::components::dom::el2(
                        "card",
                        crate::components::dom::el2(
                            "row",
                            strong_cls("sensitive-text", title),
                            status_badge(
                                "info",
                                crate::api::sbuf!(
                                    if q.is_empty() { "best" } else { &q },
                                    if cont.is_empty() { "" } else { " · " },
                                    cont
                                ),
                            ),
                        ),
                        div_t(
                            "field-hint trunc sensitive-text",
                            crate::api::sbuf!(
                                "Codec: ",
                                if vc.is_empty() { "auto" } else { &vc },
                                " · Root: ",
                                if out_root.is_empty() {
                                    "default"
                                } else {
                                    &out_root
                                }
                            ),
                        ),
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        "rss" => {
            let bf = app.active_bucket.get();
            let list: Vec<Value> = rss_feeds
                .get()
                .into_iter()
                .filter(|f| bf.is_empty() || s_field(f, &["bucket_id"]) == bf)
                .collect();
            if list.is_empty() {
                if !bf.is_empty() {
                    return empty_state_actions(
                        "No feeds in this group",
                        "Choose another group or show all podcasts and feeds.",
                        vec![btn("btn", "Show all groups", move || {
                            app.active_bucket.set(String::new())
                        })],
                    );
                }
                return empty_state(
                    "No podcasts or RSS feeds yet",
                    "Choose Find a podcast to search by name or paste an RSS feed URL.",
                );
            }
            let all_rss_items = rss_items.get();
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|f| {
                    let fid = s_field(&f, &["id"]).to_string();
                    let bid = s_field(&f, &["bucket_id"]).to_string();
                    let b_badge = bucket_badge_view(app, &bid);
                    let mut card_kids = vec![
                        crate::components::dom::el2(
                            "row",
                            strong_cls(
                                "sensitive-text",
                                s_field(&f, &["title", "name"]).to_string(),
                            ),
                            b_badge.unwrap_or_else(empty),
                        ),
                        div_t(
                            "field-hint trunc sensitive-text",
                            s_field(&f, &["feed_url", "url", "id"]).to_string(),
                        ),
                    ];
                    if !fid.is_empty() {
                        card_kids.push(bucket_select_inline(
                            app,
                            bid,
                            crate::api::fmt_pre("/api/v1/feeds/rss/", &(url_encode(&fid))),
                        ));
                    }
                    let eps = rss_downloaded_episodes(&all_rss_items, &fid);
                    if !eps.is_empty() {
                        let ep_rows: Vec<AnyView> = eps
                            .into_iter()
                            .map(|ep| {
                                let raw_t = s_field(ep, &["title"]);
                                let title = if raw_t.is_empty() { "Episode" } else { raw_t };
                                crate::components::dom::el3(
                                    "row g-6",
                                    span_t(
                                        "trunc sensitive-text fs-12 mw-0 f-1",
                                        title.to_string(),
                                    ),
                                    verification::file_badge(ep),
                                    play_button(app, ep),
                                )
                            })
                            .collect();
                        card_kids.push(el("subbox stack g-4", ep_rows));
                    }
                    el("card", card_kids)
                })
                .collect();
            el("auto-grid", cards)
        }
        _ => {
            let bf = app.active_bucket.get();
            let list: Vec<Value> = channels
                .get()
                .into_iter()
                .filter(|ch| bf.is_empty() || s_field(ch, &["bucket_id"]) == bf)
                .collect();
            if list.is_empty() {
                if !bf.is_empty() {
                    return empty_state_actions(
                        "No channels in this group",
                        "Choose another group or show every channel.",
                        vec![btn("btn", "Show all groups", move || {
                            app.active_bucket.set(String::new())
                        })],
                    );
                }
                return empty_state("Follow a YouTube channel","Search by name or add a link to follow new uploads. For individual videos, open Video downloads.");
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|ch| {
                    let id = s_field(&ch, &["channel_id", "id"]).to_string();
                    let title = s_field(&ch, &["title", "name"]).to_string();
                    let source = s_field(&ch, &["source"]).to_string();
                    let last_err = s_field(&ch, &["last_error"]).to_string();
                    let ch_bucket = s_field(&ch, &["bucket_id"]).to_string();
                    let dl_cnt = i_field(&ch, &["downloaded_count"]);
                    let q_cnt = i_field(&ch, &["queued_count"]);
                    let enabled = b_field(&ch, &["download_enabled", "enabled", "auto_download"]);
                    let id_t = id.clone();
                    let id_t_cmp = id.clone();
                    let id_p = id.clone();
                    let id_p_cmp = id.clone();
                    let b_badge = bucket_badge_view(app, &ch_bucket);
                    let grab_all = crate::components::modals::grab_channel_button(
                        app, &id, &title, "Grab All",
                    );

                    let ch_tip = if app.incognito.get() {
                        String::new()
                    } else {
                        s_field(&ch, &["handle", "channel_url", "url"]).to_string()
                    };
                    let mut card_kids = vec![
                        el_title(
                            "yt-channel-art",
                            ch_tip,
                            vec![
                                channel_image("yt-channel-banner", s_field(&ch, &["fanart_url"])),
                                crate::components::dom::el2(
                                    "flex ai-c g-10",
                                    crate::components::dom::el2(
                                        "yt-channel-icon",
                                        icon(IconKind::Youtube, 24),
                                        channel_image(
                                            "yt-channel-avatar",
                                            s_field(&ch, &["thumbnail_url"]),
                                        ),
                                    ),
                                    crate::components::dom::el2(
                                        "stack g-4 mw-0",
                                        div_t("sensitive-text fw-600", title),
                                        crate::components::dom::el3(
                                            "flex wrap g-4 ai-c",
                                            b_badge.unwrap_or_else(empty),
                                            status_badge(
                                                if enabled { "ok" } else { "info" },
                                                if enabled { "Active" } else { "Paused" }
                                                    .to_string(),
                                            ),
                                            grab_all,
                                        ),
                                    ),
                                ),
                            ],
                        ),
                        div_t(
                            "field-hint",
                            crate::api::sbuf!(
                                if source.is_empty() {
                                    String::new()
                                } else {
                                    crate::api::fmt_suf(&(source), " · ")
                                },
                                dl_cnt,
                                " downloaded · ",
                                q_cnt,
                                " queued"
                            ),
                        ),
                    ];
                    if !last_err.is_empty() {
                        card_kids.push(div_t("banner warn sensitive-text", last_err));
                    }
                    card_kids.push(crate::components::dom::el3(
                        "flex wrap ai-c g-6",
                        bucket_select_inline(
                            app,
                            ch_bucket,
                            crate::api::fmt_pre("/api/v1/youtube/channels/", &(url_encode(&id))),
                        ),
                        btn_dyn(
                            || "btn xs",
                            move || toggle_ch_busy.get().as_deref() == Some(id_t_cmp.as_str()),
                            move || if enabled { "Disable" } else { "Enable" }.to_string(),
                            move || {
                                if toggle_ch_busy.get_untracked().is_some() {
                                    return;
                                }
                                let cid = id_t.clone();
                                toggle_ch_busy.set(Some(cid.clone()));
                                spawn_local(async move {
                                    let res = api_post(
                                        "/api/v1/youtube/channels/bulk-select",
                                        json!({
                                            "channel_ids": [cid],
                                            "download_enabled": !enabled
                                        }),
                                    )
                                    .await;
                                    let _ = toggle_ch_busy.try_set(None);
                                    match res {
                                        Ok(_) => {
                                            app.toast(
                                                "ok",
                                                if enabled {
                                                    "Channel paused"
                                                } else {
                                                    "Channel enabled for auto-polling"
                                                },
                                            );
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            },
                        ),
                        btn_dyn(
                            || "btn xs primary",
                            move || poll_ch_busy.get().as_deref() == Some(id_p_cmp.as_str()),
                            move || {
                                if poll_ch_busy.get().as_deref() == Some(id_p.as_str()) {
                                    "Polling...".to_string()
                                } else {
                                    "Poll Now".to_string()
                                }
                            },
                            move || {
                                if poll_ch_busy.get_untracked().is_some() {
                                    return;
                                }
                                let cid = id.clone();
                                poll_ch_busy.set(Some(cid.clone()));
                                spawn_local(async move {
                                    let res = api_post(
                                        &crate::api::fmt_wrap(
                                            "/api/v1/youtube/channels/",
                                            &(url_encode(&cid)),
                                            "/poll",
                                        ),
                                        json!({}),
                                    )
                                    .await;
                                    let _ = poll_ch_busy.try_set(None);
                                    match res {
                                        Ok(v) => {
                                            let seen = i_field(&v, &["entries_seen"]);
                                            let disc = i_field(&v, &["discovered_new"]);
                                            let queued = i_field(&v, &["queued"]);
                                            let skipped = i_field(&v, &["skipped"]);
                                            let msg = crate::api::sbuf!(
                                                "Channel polled: ",
                                                seen,
                                                " entries, ",
                                                disc,
                                                " new, ",
                                                queued,
                                                " queued (",
                                                skipped,
                                                " skipped)"
                                            );
                                            app.toast(
                                                if queued > 0 { "ok" } else { "info" },
                                                msg.clone(),
                                            );
                                            let _ = yt_banner.try_set(Some((
                                                if queued > 0 { "ok" } else { "info" }.to_string(),
                                                msg,
                                            )));
                                            app.trigger_refresh();
                                        }
                                        Err(e) => {
                                            let msg = e.to_string();
                                            app.toast("danger", msg.clone());
                                            let _ = yt_banner
                                                .try_set(Some(("danger".to_string(), msg)));
                                        }
                                    }
                                });
                            },
                        ),
                    ));
                    el("card", card_kids)
                })
                .collect();
            el("auto-grid", cards)
        }
    });

    let run_ytdl_import = move |dry_run: bool| {
        if ytdl_busy.get_untracked() {
            return;
        }
        let sub_yaml = ytdl_yaml_txt.get_untracked();
        let cfg_yaml = ytdl_cfg_txt.get_untracked();
        if sub_yaml.trim().is_empty() {
            app.toast("warn", "Paste or upload ytdl-sub subscriptions.yaml first.");
            return;
        }
        ytdl_busy.set(true);
        ytdl_err.set(None);
        spawn_local(async move {
            let res = api_post(
                "/api/v1/youtube/import-ytdl-sub",
                json!({
                    "config_yaml": cfg_yaml,
                    "subscriptions_yaml": sub_yaml,
                    "dry_run": dry_run,
                }),
            )
            .await;
            let _ = ytdl_busy.try_set(false);
            match res {
                Ok(v) => {
                    let ch_cnt = arr_field(&v, &["channels_to_upsert"]).len();
                    let pr_cnt = arr_field(&v, &["presets_to_create"]).len();
                    let warns = arr_field(&v, &["warnings"]).len();
                    if dry_run {
                        let _ = ytdl_preview.try_set(v);
                        app.toast(
                            "info",
                            crate::api::sbuf!(
                                "Dry-run: ",
                                ch_cnt,
                                " channel(s), ",
                                pr_cnt,
                                " preset(s)"
                            ),
                        );
                    } else if ch_cnt == 0 && pr_cnt == 0 {
                        let msg = "Parsed 0 channels and 0 presets — check YAML format or click Load Example YAML.".to_string();
                        let _ = ytdl_err.try_set(Some(msg.clone()));
                        app.toast("warn", msg);
                    } else {
                        let _ = ytdl_yaml_open.try_set(false);
                        let msg = if warns > 0 {
                            crate::api::sbuf!(
                                "Imported ",
                                ch_cnt,
                                " channel(s) & ",
                                pr_cnt,
                                " preset(s) (",
                                warns,
                                " warning(s))"
                            )
                        } else {
                            crate::api::sbuf!(
                                "Imported ",
                                ch_cnt,
                                " channel(s) & ",
                                pr_cnt,
                                " preset(s)"
                            )
                        };
                        app.toast("ok", msg.clone());
                        let _ = yt_banner.try_set(Some(("ok".to_string(), msg)));
                        app.trigger_refresh();
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = ytdl_err.try_set(Some(msg.clone()));
                    app.toast("danger", msg);
                }
            }
        });
    };

    let yaml_modal = modal_narrow(ytdl_yaml_open, "Import ytdl-sub YAML", move || {
        let example_ytdl = "\
__preset__:
  ytdl_options:
    format: \"bestvideo[height<=1080]+bestaudio/best\"
    merge_output_format: \"mp4\"

Plex TV Show by Date:
  # Replace CHANNEL_NAME and CHANNEL_ID for each channel.
  # Use the 24-character ID starting with UC.
  \"CHANNEL_NAME\":
    url: \"https://www.youtube.com/channel/CHANNEL_ID\"";

        vec![
            crate::components::dom::div_s(
                "field-hint",
                "Migrate existing ytdl-sub channel subscriptions & presets into Monarr.",
            ),
            file_upload_row(
                app,
                ".yml,.yaml",
                "Upload subscriptions.yaml (<= 2 MiB) or paste below",
                ytdl_yaml_txt,
                ytdl_file_lbl,
            ),
            crate::components::dom::el2(
                "flex wrap",
                btn("btn xs", "Load Example YAML", move || {
                    ytdl_yaml_txt.set(example_ytdl.to_string());
                    ytdl_file_lbl.set("example-subscriptions.yaml".to_string());
                    ytdl_err.set(None);
                    ytdl_preview.set(Value::Null);
                }),
                btn("btn xs ghost", "Clear", move || {
                    ytdl_yaml_txt.set(String::new());
                    ytdl_cfg_txt.set(String::new());
                    ytdl_file_lbl.set(String::new());
                    ytdl_err.set(None);
                    ytdl_preview.set(Value::Null);
                }),
            ),
            mono_textarea(
                "8",
                "Paste ytdl-sub subscriptions YAML",
                "Paste ytdl-sub subscriptions.yaml...",
                ytdl_yaml_txt,
            ),
            details_box(
                "subbox",
                "ptr fs-125 fw-600",
                text("Optional: config.yaml (custom presets)"),
                vec![crate::components::dom::el1(
                    "mt-8",
                    mono_textarea(
                        "4",
                        "Optional ytdl-sub config YAML",
                        "Optional ytdl-sub config.yaml (presets: ...)",
                        ytdl_cfg_txt,
                    ),
                )],
            ),
            dyn_v(move || {
                let mut kids = Vec::new();
                if let Some(err) = ytdl_err.get() {
                    kids.push(div_t("banner danger", err));
                }
                let prev = ytdl_preview.get();
                if !prev.is_null() {
                    let chans = arr_field(&prev, &["channels_to_upsert"]);
                    let prs = arr_field(&prev, &["presets_to_create"]);
                    let warns = arr_field(&prev, &["warnings"]);
                    let names: Vec<String> = chans
                        .iter()
                        .take(8)
                        .map(|c| s_field(c, &["display_name", "channel_id"]).to_string())
                        .collect();
                    kids.push(div_t(
                        "banner info sensitive-text",
                        crate::api::sbuf!(
                            "Preview: ",
                            chans.len(),
                            " channel(s) (",
                            if names.is_empty() {
                                "none".to_string()
                            } else {
                                names.join(", ")
                            },
                            "), ",
                            prs.len(),
                            " preset(s), ",
                            warns.len(),
                            " warning(s)"
                        ),
                    ));
                }
                el("stack", kids)
            }),
            crate::components::dom::el2(
                "flex wrap",
                btn_dyn(
                    || "btn sm",
                    move || ytdl_busy.get(),
                    move || {
                        if ytdl_busy.get() {
                            "Working...".to_string()
                        } else {
                            "Preview (Dry-Run)".to_string()
                        }
                    },
                    move || run_ytdl_import(true),
                ),
                btn_dyn(
                    || "btn sm primary",
                    move || ytdl_busy.get(),
                    move || {
                        if ytdl_busy.get() {
                            "Importing...".to_string()
                        } else {
                            "Import Subscriptions".to_string()
                        }
                    },
                    move || run_ytdl_import(false),
                ),
            ),
        ]
        .into_any()
    });

    let yt_err_banner = dyn_v(move || {
        let e = yt_err.get();
        if e.is_empty() {
            if yt_loading.get() && channels.with(Vec::is_empty) && videos.with(Vec::is_empty) {
                crate::components::dom::div_s("field-hint", "Loading YouTube & RSS feeds…")
            } else {
                empty()
            }
        } else {
            crate::components::dom::el2(
                "banner warn",
                div_t(
                    "f-1 sensitive-text",
                    crate::api::fmt_pre("YouTube & Feeds load error: ", &e),
                ),
                btn("btn sm", "Retry", move || app.trigger_refresh()),
            )
        }
    });

    el("page-wrap feed-workspace",vec![
        h2_cls("workspace-title",vec![text("YouTube & feeds")]),
        subtab_bar, yt_err_banner, active_approval_card, action_banner,
        status_summary,
        el("flex wrap g-8 feed-actions",vec![find_feed,poll_channels,process_queue]),
        manual_feed, grab_video, groups, tab_body,
        view! {<div class="stack feed-account" hidden=move ||!matches!(subtab.get().as_str(),"channels"|"playlists")>
            {connect_hero}{connect_panel}
        </div>}.into_any(),
        import_rules, yaml_modal,
    ])
}

fn format_item_label(it: &Value) -> String {
    let title = s_field(it, &["title"]);
    let yr = i_field(it, &["year"]);
    if yr > 0 {
        crate::api::sbuf!(title, " (", yr, ")")
    } else {
        title.to_string()
    }
}

mod collections;

fn render_overlay_studio_body(prev: Value, diff: Value, lib_items: Vec<Value>) -> AnyView {
    if !prev.is_null() {
        let item_id = s_field(&prev, &["item_id"]).to_string();
        let rk = s_field(&prev, &["rating_key"]).to_string();
        let badges = arr_field(&prev, &["badges"]);
        let clean_b64 = s_field(&prev, &["clean_image_base64"]).to_string();
        let clean_ct = s_field(&prev, &["clean_content_type"]);
        let clean_url = if !clean_b64.is_empty() {
            let ct = safe_img_mime(clean_ct);
            crate::api::sbuf!("data:", ct, ";base64,", clean_b64)
        } else {
            String::new()
        };

        let ov_b64 = s_field(&prev, &["jpeg_base64"]).to_string();
        let ov_ct = s_field(&prev, &["content_type"]);
        let overlaid_url = if !ov_b64.is_empty() {
            let ct = safe_img_mime(ov_ct);
            crate::api::sbuf!("data:", ct, ";base64,", ov_b64)
        } else {
            let raw = s_field(&prev, &["overlaid_url", "preview_url", "rendered_url"]);
            if raw.starts_with("https://") || raw.starts_with("http://") || raw.starts_with('/') {
                raw.to_string()
            } else {
                String::new()
            }
        };

        let title_lbl = lib_items
            .iter()
            .find(|it| s_field(it, &["id"]) == item_id)
            .map(format_item_label)
            .unwrap_or_else(|| s_field(&prev, &["title", "item_id"]).into());

        let mut kids = vec![crate::components::dom::el2(
            "row",
            strong_cls("sensitive-text", title_lbl),
            if rk.is_empty() {
                empty()
            } else {
                span_t("badge mono", crate::api::fmt_pre("Plex #", &(rk)))
            },
        )];

        if badges.is_empty() {
            kids.push(crate::components::dom::div_s(
                "field-hint",
                "No overlay badges matched this item's metadata/MediaInfo.",
            ));
        } else {
            let chips: Vec<AnyView> = badges
                .iter()
                .filter_map(|b| b.as_str())
                .map(|s| span_t("badge accent", s.to_string()))
                .collect();
            kids.push(el("flex wrap", chips));
        }

        if !clean_url.is_empty() || !overlaid_url.is_empty() {
            let mut thumbs = Vec::new();
            if !clean_url.is_empty() {
                thumbs.push(overlay_thumb(
                    "Current Plex poster",
                    clean_url,
                    "Current Plex poster",
                ));
            }
            if !overlaid_url.is_empty() {
                thumbs.push(overlay_thumb(
                    "After applying badges",
                    overlaid_url,
                    "Rendered overlay poster",
                ));
            }
            kids.push(el("overlay-compare", thumbs));
        }
        kids.push(raw_json(redact_preview_json(prev), "Inspect raw JSON"));
        return el("stack", kids);
    }

    if !diff.is_null() {
        let local_only = diff.get("plex_configured").and_then(Value::as_bool) == Some(false);
        let note = s_field(&diff, &["note"]).to_string();
        let evaluated = i_field(&diff, &["collections_evaluated"]);
        let synced = i_field(&diff, &["collections_synced"]);
        let added = i_field(&diff, &["items_added"]);
        let removed = i_field(&diff, &["items_removed"]);
        let is_dry = b_field(&diff, &["dry_run"]);
        let diffs = arr_field(&diff, &["diffs"]);
        let missing = arr_field(&diff, &["missing_candidates"]);

        let mut kids = Vec::new();
        if local_only {
            let msg = if note.is_empty() {
                "Plex is not configured — showing local catalog rule preview.".to_string()
            } else {
                note
            };
            kids.push(div_t("banner info", msg));
        }
        kids.push(kv_grid(vec![
            (
                "Mode",
                if is_dry {
                    "Dry-Run Preview"
                } else {
                    "Live Sync"
                }
                .to_string(),
                "kv-val",
            ),
            ("Collections", evaluated.to_string(), "kv-val"),
            ("Synced", synced.to_string(), "kv-val"),
            (
                "To Add / Remove",
                crate::api::sbuf!("+", added, " / -", removed),
                "kv-val",
            ),
        ]));
        if diffs.is_empty() {
            kids.push(empty_state(
                "No collection diffs computed",
                "Add or enable collection rules above, then run Dry-Run Diff.",
            ));
        } else {
            let rows: Vec<AnyView> = diffs
                .iter()
                .map(|d| {
                    let cname = s_field(d, &["collection_name", "rule_id"]).to_string();
                    let sec = s_field(d, &["plex_section_key"]).to_string();
                    let n_add = arr_field(d, &["to_add"]).len();
                    let n_rem = arr_field(d, &["to_remove"]).len();
                    let n_keep = arr_field(d, &["unchanged"]).len();
                    let n_unm = arr_field(d, &["unmatched_in_plex"]).len();
                    let st_badge = if b_field(d, &["deleted"]) {
                        crate::components::dom::badge_s("warn", "Will delete")
                    } else if b_field(d, &["created"]) {
                        crate::components::dom::badge_s("info", "Will create")
                    } else if b_field(d, &["dry_run"]) {
                        crate::components::dom::badge_s("info", "Dry-Run")
                    } else {
                        crate::components::dom::badge_s("ok", "Synced")
                    };
                    tr_cells(vec![
                        td_v("", strong_cls("sensitive-text", cname)),
                        td_t(
                            "mono",
                            if sec.is_empty() {
                                "—".to_string()
                            } else {
                                sec
                            },
                        ),
                        td_t("mono", crate::api::fmt_pre("+", &(n_add))),
                        td_t("mono", crate::api::fmt_pre("-", &(n_rem))),
                        td_t("mono", n_keep.to_string()),
                        td_t("mono", n_unm.to_string()),
                        td_v("", st_badge),
                    ])
                })
                .collect();
            kids.push(table_view(
                &[
                    "Collection",
                    "Section",
                    "Add",
                    "Remove",
                    "Keep",
                    "Unmatched",
                    "State",
                ],
                rows,
            ));
        }
        if !missing.is_empty() {
            kids.push(div_t(
                "field-hint",
                crate::api::fmt_suf(
                    &(missing.len()),
                    " missing candidate title(s) not yet in library.",
                ),
            ));
        }
        let labels = diff.get("title_labels").unwrap_or(&Value::Null);
        for d in diffs {
            for (key, action) in [
                ("to_add", "Add"),
                ("to_remove", "Remove"),
                ("unchanged", "Keep"),
                ("unmatched_in_plex", "Unmatched"),
            ] {
                if local_only && key == "unmatched_in_plex" {
                    continue;
                }
                let titles = arr_field(d, &[key])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|id| {
                        let label = labels
                            .get(id)
                            .and_then(Value::as_str)
                            .unwrap_or("Title unavailable");
                        div_t("sensitive-text", crate::api::sbuf!(label, " · ", id))
                    })
                    .collect::<Vec<_>>();
                if !titles.is_empty() {
                    let label = if local_only { "Local matches" } else { action };
                    kids.push(details_box(
                        "work-disclosure",
                        "",
                        span_t(
                            "sensitive-text",
                            crate::api::sbuf!(
                                s_field(d, &["collection_name"]),
                                " · ",
                                label,
                                " (",
                                titles.len(),
                                ")"
                            ),
                        ),
                        titles,
                    ));
                }
            }
        }
        kids.push(raw_json(diff, "Inspect raw JSON"));
        return el("stack", kids);
    }

    empty()
}

fn collections_workspace(app: AppState) -> AnyView {
    let yaml_open = crate::components::dom::sig_bool(false);
    let yaml_txt = crate::components::dom::sig_str("");
    let yaml_file_lbl = crate::components::dom::sig_str("");
    let yaml_busy = crate::components::dom::sig_bool(false);
    let yaml_preview = crate::components::dom::sig_null();
    let yaml_err = crate::components::dom::sig_opt_str();

    let validated = sig_str("");
    let run_kometa_yaml = move |dry_run: bool| {
        if yaml_busy.get_untracked() {
            return;
        }
        let y = yaml_txt.get_untracked();
        if y.trim().is_empty() {
            app.toast("warn", "Paste or upload Kometa YAML first.");
            return;
        }
        if !dry_run && validated.get_untracked() != y {
            return app.toast("warn", "Validate the current text before importing.");
        }
        yaml_busy.set(true);
        yaml_err.set(None);
        spawn_local(async move {
            let res = api_post(
                "/api/v1/collections/import-yaml",
                json!({ "yaml": y, "dry_run": dry_run }),
            )
            .await;
            let _ = yaml_busy.try_set(false);
            match res {
                Ok(v) => {
                    let imported = i_field(&v, &["imported_rules"]);
                    let parsed_rules = v
                        .pointer("/parsed/rules")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let warns = v
                        .pointer("/parsed/warnings")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    if dry_run {
                        let _ = validated.try_set(y.clone());
                        let _ = yaml_preview.try_set(v);
                        app.toast(
                            "info",
                            crate::api::fmt_wrap(
                                "Validated YAML: ",
                                &(parsed_rules.len()),
                                " rule(s) parsed",
                            ),
                        );
                    } else if imported == 0 && parsed_rules.is_empty() {
                        let msg = "0 rules imported — check YAML sections (collections, dynamic_collections, overlays) or Load Example YAML.".to_string();
                        let _ = yaml_err.try_set(Some(msg.clone()));
                        app.toast("warn", msg);
                    } else {
                        let _ = yaml_open.try_set(false);
                        let msg = if warns > 0 {
                            crate::api::sbuf!(
                                "Imported ",
                                imported,
                                " rule(s) (",
                                warns,
                                " warning(s))"
                            )
                        } else {
                            crate::api::fmt_wrap("Imported ", &(imported), " rule(s)")
                        };
                        app.toast("ok", msg);
                        app.trigger_refresh();
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = yaml_err.try_set(Some(msg.clone()));
                    app.toast("danger", msg);
                }
            }
        });
    };

    let yaml_modal = modal_narrow(yaml_open, "Import Collections YAML", move || {
        let example_kometa = "\
collections:
  4K HDR Showcase:
    summary: \"4K & HDR releases in your library\"
    smart_filter:
      resolution: \"4k\"
    minimum_items: 1
    sync_mode: sync

dynamic_collections:
  Top Genres:
    type: genre
    media_kind: movie
    data:
      min_count: 2

overlays:
  4K & Audio Badges:
    media_kind: movie
    show_resolution: true
    show_audio: true
    smart_filter:
      resolution: \"4k\"";

        vec![
            crate::components::dom::div_s("field-hint", "Import Kometa-compatible YAML defining collections, dynamic_collections, or poster overlays. Validate before importing. All rules start disabled. Duplicate names are rejected."),
            file_upload_row(
                app,
                ".yml,.yaml",
                "Upload collections.yml (up to 256 KiB) or paste below",
                yaml_txt,
                yaml_file_lbl,
            ),
            crate::components::dom::el2("flex wrap", btn("btn xs", "Load Example YAML", move || {
                        yaml_txt.set(example_kometa.to_string());
                        yaml_file_lbl.set("example-collections.yml".to_string());
                        yaml_err.set(None);
                        yaml_preview.set(Value::Null);
                    }), btn("btn xs ghost", "Clear", move || {
                        yaml_txt.set(String::new());
                        yaml_file_lbl.set(String::new());
                        yaml_err.set(None);
                        yaml_preview.set(Value::Null);
                    })),
            mono_textarea(
                "8",
                "Paste collections YAML",
                "Paste collections YAML...",
                yaml_txt,
            ),
            dyn_v(move || {
                let mut kids = Vec::new();
                if let Some(err) = yaml_err.get() {
                    kids.push(div_t("banner danger", err));
                }
                let prev = yaml_preview.get();
                if !prev.is_null() {
                    let pr = prev
                        .pointer("/parsed/rules")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let warns = prev
                        .pointer("/parsed/warnings")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let chips: Vec<AnyView> = pr
                        .iter()
                        .map(|r| {
                            let n = s_field(r, &["name"]).to_string();
                            let rk = s_field(r, &["rule_kind"]).to_string();
                            let tone = if rk == "overlay" {
                                "badge violet sensitive-text"
                            } else {
                                "badge info sensitive-text"
                            };
                            span_t(tone, crate::api::sbuf!(n, " (", rk, ")"))
                        })
                        .collect();
                    kids.push(crate::components::dom::el2("subbox stack", strong_t(crate::api::sbuf!("Dry-Run Validation: ", pr.len(), " rule(s) parsed · ", warns.len(), " warning(s)")), if chips.is_empty() {
                                crate::components::dom::div_s("field-hint", "No rules found in YAML.")
                            } else {
                                el("flex wrap", chips)
                            }));
                }
                el("stack", kids)
            }),
            crate::components::dom::el2("flex wrap", btn_dyn(
                        || "btn sm",
                        move || yaml_busy.get(),
                        move || {
                            if yaml_busy.get() {
                                "Validating...".to_string()
                            } else {
                                "Validate (Dry-Run)".to_string()
                            }
                        },
                        move || run_kometa_yaml(true),
                    ), btn_dyn(
                        || "btn sm primary",
                        move || yaml_busy.get() || validated.get()!=yaml_txt.get() || validated.get().is_empty(),
                        move || {
                            if yaml_busy.get() {
                                "Importing...".to_string()
                            } else {
                                "Save disabled rules".to_string()
                            }
                        },
                        move || run_kometa_yaml(false),
                    )),
        ]
        .into_any()
    });

    collections::workspace(app, yaml_open, yaml_modal)
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_item_kind, canonical_media_kind, downloaded_media_file_id, filter_kind_label,
        item_matches_kind_filter, kind_badge_spec, resolve_available_kinds,
        rss_downloaded_episodes,
    };
    use crate::json_lite::json;

    #[test]
    fn catalog_letters_group_numbers_accents_and_whitespace() {
        assert_eq!(super::catalog_initial(" 1883"), '#');
        assert_eq!(super::catalog_initial(" École"), 'E');
        assert_eq!(super::catalog_initial("billions"), 'B');
        assert_eq!(super::catalog_initial(""), '#');
    }

    #[test]
    fn overlay_thumb_scheme_and_mime_reject_unsafe_inputs() {
        assert!(super::is_safe_overlay_src("https://example.com/a.png"));
        assert!(super::is_safe_overlay_src("http://localhost:8080/x.jpg"));
        assert!(super::is_safe_overlay_src("/api/v1/artwork/1"));
        assert!(!super::is_safe_overlay_src("javascript:alert(1)"));
        assert!(!super::is_safe_overlay_src("data:image/svg+xml,<svg/>"));
        assert!(!super::is_safe_overlay_src("//evil.example/x.png"));
        assert_eq!(super::safe_img_mime("image/png"), "image/png");
        assert_eq!(super::safe_img_mime("image/svg+xml"), "image/jpeg");
        assert_eq!(super::safe_img_mime("image/webp"), "image/webp");
    }

    #[test]
    fn available_kinds_exposes_native_modules_without_duplicates() {
        let items = vec![
            json!({ "kind": "series", "title": "Show" }),
            json!({ "kind": "books", "title": "Novel" }),
            json!({ "kind": "audiobooks", "title": "Audio Book" }),
            json!({ "kind": "comics", "title": "Issue 1" }),
            json!({ "kind": "album", "title": "LP" }),
            json!({ "kind": "channel_feed", "metadata_json": { "feed_type": "podcast" } }),
        ];
        let kinds = resolve_available_kinds(
            |id| {
                matches!(
                    id,
                    "media-tv"
                        | "media-movies"
                        | "media-music"
                        | "media-books"
                        | "media-illustrated"
                        | "media-feeds"
                )
            },
            &items,
        );
        assert_eq!(
            kinds,
            vec![
                "all",
                "tv",
                "movie",
                "music",
                "book",
                "audiobook",
                "comic",
                "manga",
                "youtube",
                "podcast",
            ]
        );
    }

    #[test]
    fn missing_manifest_fallback_includes_native_kinds_and_dedups_aliases() {
        let items = vec![
            json!({ "kind": "ebook", "title": "EPUB" }),
            json!({ "kind": "manga", "title": "Vol 1" }),
            json!({ "kind": "custom_doc", "title": "Zine" }),
        ];
        let kinds = resolve_available_kinds(|_| false, &items);
        assert_eq!(
            kinds,
            vec![
                "all",
                "tv",
                "movie",
                "music",
                "book",
                "audiobook",
                "comic",
                "manga",
                "youtube",
                "podcast",
                "custom_doc",
            ]
        );
    }

    #[test]
    fn badges_labels_and_filters_distinguish_native_domains_and_aliases() {
        assert_eq!(canonical_media_kind("books"), "book");
        assert_eq!(canonical_media_kind("audiobooks"), "audiobook");
        assert_eq!(canonical_media_kind("comics"), "comic");
        assert_eq!(canonical_media_kind("album"), "music");

        assert_eq!(filter_kind_label("music"), "Music");
        assert_eq!(filter_kind_label("book"), "Books");
        assert_eq!(filter_kind_label("audiobook"), "Audiobooks");
        assert_eq!(filter_kind_label("comic"), "Comics");
        assert_eq!(filter_kind_label("manga"), "Manga");

        let music = json!({ "kind": "album" });
        let book = json!({ "kind": "ebook" });
        let audiobook = json!({ "kind": "audiobook" });
        let comic = json!({ "kind": "comics" });
        let manga = json!({ "kind": "manga" });

        assert_eq!(kind_badge_spec(&music), ("badge", "Music"));
        assert_eq!(kind_badge_spec(&book), ("badge", "Book"));
        assert_eq!(kind_badge_spec(&audiobook), ("badge", "Audiobook"));
        assert_eq!(kind_badge_spec(&comic), ("badge", "Comic"));
        assert_eq!(kind_badge_spec(&manga), ("badge", "Manga"));

        assert_eq!(canonical_item_kind(&audiobook), "audiobook");
        assert!(item_matches_kind_filter(&book, "all", "book"));
        assert!(!item_matches_kind_filter(&audiobook, "all", "book"));
        assert!(item_matches_kind_filter(&audiobook, "all", "audiobook"));
        assert!(item_matches_kind_filter(&comic, "all", "comic"));
        assert!(item_matches_kind_filter(&manga, "all", "manga"));
        assert!(item_matches_kind_filter(&music, "all", "music"));
    }

    #[test]
    fn downloaded_feed_video_playback_requires_downloaded_status_and_media_file_id() {
        assert_eq!(
            downloaded_media_file_id(&json!({
                "video_id": "vid-1",
                "status": "downloaded",
                "media_file_id": "mf-42"
            })),
            Some("mf-42")
        );
        assert_eq!(
            downloaded_media_file_id(&json!({
                "video_id": "vid-2",
                "status": "downloaded",
                "media_file_id": ""
            })),
            None
        );
        assert_eq!(
            downloaded_media_file_id(&json!({
                "video_id": "vid-3",
                "status": "downloaded",
                "media_file_id": null
            })),
            None
        );
        assert_eq!(
            downloaded_media_file_id(&json!({
                "video_id": "vid-4",
                "status": "queued",
                "media_file_id": "mf-42"
            })),
            None
        );
        assert_eq!(
            downloaded_media_file_id(&json!({
                "video_id": "vid-5",
                "status": "downloading",
                "media_file_id": "mf-42"
            })),
            None
        );
    }

    #[test]
    fn rss_downloaded_episodes_links_by_feed_id_and_requires_downloaded_media_file() {
        let items = vec![
            json!({
                "id": "ep-1",
                "feed_id": "feed-a",
                "title": "Valid Episode",
                "status": "downloaded",
                "media_file_id": "mf-101"
            }),
            json!({
                "id": "ep-2",
                "feed_id": "feed-b",
                "title": "Other Feed",
                "status": "downloaded",
                "media_file_id": "mf-102"
            }),
            json!({
                "id": "ep-3",
                "feed_id": "feed-a",
                "title": "Missing File",
                "status": "downloaded",
                "media_file_id": "   "
            }),
            json!({
                "id": "ep-4",
                "feed_id": "feed-a",
                "title": "Still Queued",
                "status": "queued",
                "media_file_id": "mf-104"
            }),
        ];
        let matched = rss_downloaded_episodes(&items, "feed-a");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].get("id").and_then(|v| v.as_str()), Some("ep-1"));
        assert!(rss_downloaded_episodes(&items, "").is_empty());
    }
}
