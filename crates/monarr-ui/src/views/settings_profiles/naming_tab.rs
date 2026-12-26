use super::*;

#[derive(Clone, Copy)]
struct GenericNamingState {
    rename_enabled: RwSignal<bool>,
    replace_illegal: RwSignal<bool>,
    colon_mode: RwSignal<String>,
    custom_colon: RwSignal<String>,
    f1: RwSignal<String>,
    f2: RwSignal<String>,
    f3: RwSignal<String>,
    f4: RwSignal<String>,
    active_slot: RwSignal<&'static str>,
    synced_raw: RwSignal<String>,
}

impl GenericNamingState {
    fn new() -> Self {
        Self {
            rename_enabled: sig_bool(true),
            replace_illegal: sig_bool(true),
            colon_mode: sig_str("smart"),
            custom_colon: sig_str(""),
            f1: sig_str(""),
            f2: sig_str(""),
            f3: sig_str(""),
            f4: sig_str(""),
            active_slot: RwSignal::new("f1"),
            synced_raw: sig_str(""),
        }
    }
}

struct NamingFieldSpec {
    slot: &'static str,
    json_key: &'static str,
    label: &'static str,
    placeholder: &'static str,
}

struct KindNamingSchema {
    heading: &'static str,
    subtitle: &'static str,
    rename_key: &'static str,
    rename_label: &'static str,
    fields: &'static [NamingFieldSpec],
    tokens: &'static [&'static str],
    preview_keys: &'static [(&'static str, &'static str)],
}

const MUSIC_FIELDS: &[NamingFieldSpec] = &[
    NamingFieldSpec {
        slot: "f1",
        json_key: "artist_folder_format",
        label: "Artist Folder Format",
        placeholder: "{Artist Name}",
    },
    NamingFieldSpec {
        slot: "f2",
        json_key: "album_folder_format",
        label: "Album Folder Format",
        placeholder: "{Album Title} ({Release Year})",
    },
    NamingFieldSpec {
        slot: "f3",
        json_key: "track_format",
        label: "Track File Format",
        placeholder: "{track:00} - {Track Title}",
    },
    NamingFieldSpec {
        slot: "f4",
        json_key: "multi_disc_track_format",
        label: "Multi-Disc Track Format",
        placeholder: "{medium:00}-{track:00} - {Track Title}",
    },
];

const BOOK_FIELDS: &[NamingFieldSpec] = &[
    NamingFieldSpec {
        slot: "f1",
        json_key: "author_folder_format",
        label: "Author Folder Format",
        placeholder: "{Author Name}",
    },
    NamingFieldSpec {
        slot: "f2",
        json_key: "book_folder_format",
        label: "Book / Series Folder Format",
        placeholder: "{Book Series} - {Book Title} ({Release Year})",
    },
    NamingFieldSpec {
        slot: "f3",
        json_key: "file_format",
        label: "Book File Format",
        placeholder: "{Book Title} - {Author Name}",
    },
];

const AUDIOBOOK_FIELDS: &[NamingFieldSpec] = &[
    NamingFieldSpec {
        slot: "f1",
        json_key: "author_folder_format",
        label: "Author Folder Format",
        placeholder: "{Author Name}",
    },
    NamingFieldSpec {
        slot: "f2",
        json_key: "book_folder_format",
        label: "Book / Series Folder Format",
        placeholder: "{Book Title} ({Release Year}) {Narrator}",
    },
    NamingFieldSpec {
        slot: "f3",
        json_key: "file_format",
        label: "Audiobook File Format",
        placeholder: "{Book Title} ({Release Year}) - {Narrator} - Part {part:00}",
    },
];

const COMIC_FIELDS: &[NamingFieldSpec] = &[
    NamingFieldSpec {
        slot: "f1",
        json_key: "series_folder_format",
        label: "Series Folder Format",
        placeholder: "{Series Title} ({Series Year})",
    },
    NamingFieldSpec {
        slot: "f2",
        json_key: "volume_folder_format",
        label: "Volume Folder Format",
        placeholder: "Volume {volume:00}",
    },
    NamingFieldSpec {
        slot: "f3",
        json_key: "issue_format",
        label: "Issue File Format",
        placeholder: "{Series Title} #{issue:000} ({Release Year})",
    },
];

const MANGA_FIELDS: &[NamingFieldSpec] = &[
    NamingFieldSpec {
        slot: "f1",
        json_key: "series_folder_format",
        label: "Series Folder Format",
        placeholder: "{Series Title}",
    },
    NamingFieldSpec {
        slot: "f2",
        json_key: "volume_folder_format",
        label: "Volume Folder Format",
        placeholder: "Volume {volume:00}",
    },
    NamingFieldSpec {
        slot: "f3",
        json_key: "issue_format",
        label: "Chapter File Format",
        placeholder: "{Series Title} v{volume:00} c{chapter:000}",
    },
];

const FEED_FIELDS: &[NamingFieldSpec] = &[
    NamingFieldSpec {
        slot: "f1",
        json_key: "channel_folder_format",
        label: "Channel / Feed Folder Format",
        placeholder: "{Channel Name}",
    },
    NamingFieldSpec {
        slot: "f2",
        json_key: "entry_format",
        label: "Video / Episode File Format",
        placeholder: "{Upload Date} - {Entry Title} [{Entry Id}]",
    },
];

const MUSIC_TOKENS: &[&str] = &[
    "{Artist Name}",
    "{Artist CleanName}",
    "{Album Title}",
    "{Release Year}",
    "{medium:00}",
    "{track:00}",
    "{Track Title}",
    "{Quality Title}",
];
const BOOK_TOKENS: &[&str] = &[
    "{Author Name}",
    "{Book Series}",
    "{Book Title}",
    "{Release Year}",
    "{ISBN}",
    "{Format}",
];
const AUDIOBOOK_TOKENS: &[&str] = &[
    "{Author Name}",
    "{Book Series}",
    "{Book Title}",
    "{Release Year}",
    "{Narrator}",
    "{part:00}",
    "{Format}",
];
const COMIC_TOKENS: &[&str] = &[
    "{Series Title}",
    "{Series Year}",
    "{volume:00}",
    "{issue:000}",
    "{Issue Title}",
    "{Release Year}",
];
const MANGA_TOKENS: &[&str] = &[
    "{Series Title}",
    "{Series Year}",
    "{volume:00}",
    "{chapter:000}",
    "{Chapter Title}",
    "{Release Year}",
];
const FEED_TOKENS: &[&str] = &[
    "{Channel Name}",
    "{Upload Date}",
    "{Entry Title}",
    "{Entry Id}",
    "{Quality Title}",
];

pub(super) fn naming_heading_for_kind(kind: &str) -> &'static str {
    match kind {
        "movie" => "Movie File Naming",
        "music" => "Music File Naming",
        "book" => "Book File Naming",
        "audiobook" => "Audiobook File Naming",
        "comic" => "Comic File Naming",
        "manga" => "Manga File Naming",
        "channel_feed" => "Channel & Feed Naming",
        _ => "TV Series File Naming",
    }
}

fn non_video_schema(kind: &str) -> Option<KindNamingSchema> {
    match kind {
        "music" => Some(KindNamingSchema {
            heading: "Music File Naming",
            subtitle: "Organize artists, albums, and single or multi-disc tracks",
            rename_key: "rename_tracks",
            rename_label: "Rename Tracks",
            fields: MUSIC_FIELDS,
            tokens: MUSIC_TOKENS,
            preview_keys: &[
                ("Standard Track", "track"),
                ("Multi-Disc Track", "multi_disc_track"),
            ],
        }),
        "book" => Some(KindNamingSchema {
            heading: "Book File Naming",
            subtitle: "Organize authors, series folders, and e-book filenames",
            rename_key: "rename_books",
            rename_label: "Rename Books",
            fields: BOOK_FIELDS,
            tokens: BOOK_TOKENS,
            preview_keys: &[("Book Path", "book")],
        }),
        "audiobook" => Some(KindNamingSchema {
            heading: "Audiobook File Naming",
            subtitle: "Organize authors, narrator tags, and audiobook parts",
            rename_key: "rename_audiobooks",
            rename_label: "Rename Audiobooks",
            fields: AUDIOBOOK_FIELDS,
            tokens: AUDIOBOOK_TOKENS,
            preview_keys: &[("Audiobook Path", "audiobook")],
        }),
        "comic" => Some(KindNamingSchema {
            heading: "Comic File Naming",
            subtitle: "Organize comic series, volumes, and issue archives",
            rename_key: "rename_issues",
            rename_label: "Rename Issues",
            fields: COMIC_FIELDS,
            tokens: COMIC_TOKENS,
            preview_keys: &[("Issue Path", "issue")],
        }),
        "manga" => Some(KindNamingSchema {
            heading: "Manga File Naming",
            subtitle: "Organize manga series, volumes, and chapter archives",
            rename_key: "rename_issues",
            rename_label: "Rename Chapters",
            fields: MANGA_FIELDS,
            tokens: MANGA_TOKENS,
            preview_keys: &[("Chapter Path", "chapter")],
        }),
        "channel_feed" => Some(KindNamingSchema {
            heading: "Channel & Feed Naming",
            subtitle: "Organize YouTube channels, podcasts, and feed items",
            rename_key: "rename_entries",
            rename_label: "Rename Entries",
            fields: FEED_FIELDS,
            tokens: FEED_TOKENS,
            preview_keys: &[("Entry Path", "entry")],
        }),
        _ => None,
    }
}

/// Optional graceful notice when a non-video media kind visits video-only tabs
/// (such as Custom Formats, TRaSH Guides, or Release Rules).
#[allow(dead_code)]
pub(super) fn video_only_tab_notice(kind: &str, tab_label: &str) -> Option<AnyView> {
    if matches!(kind, "tv" | "movie") {
        return None;
    }
    let heading = naming_heading_for_kind(kind);
    Some(sk::el2(
        "card stack",
        sk::h3_t(
            "card-title",
            crate::api::fmt_pre(tab_label, " apply to TV & Movies"),
        ),
        sk::p_t(
            "workspace-description",
            crate::api::sbuf!(
                heading,
                " and Quality Profiles are configured directly for this media type. Switch back to TV series or Movies to manage ",
                tab_label,
                "."
            ),
        ),
    ))
}

fn slot_signal(st: GenericNamingState, slot: &str) -> RwSignal<String> {
    match slot {
        "f2" => st.f2,
        "f3" => st.f3,
        "f4" => st.f4,
        _ => st.f1,
    }
}

fn apply_generic_json(st: GenericNamingState, schema: &KindNamingSchema, v: &Value) {
    st.rename_enabled.set(
        v.get(schema.rename_key)
            .and_then(Value::as_bool)
            .unwrap_or(true),
    );
    st.replace_illegal.set(
        v.get("replace_illegal_characters")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    );
    let cm = s_field(v, &["colon_replacement_format"]);
    st.colon_mode.set(if cm.is_empty() {
        "smart".to_string()
    } else {
        cm.to_ascii_lowercase()
    });
    st.custom_colon
        .set(s_field(v, &["custom_colon_replacement_format"]).to_string());
    for spec in schema.fields {
        let raw = s_field(v, &[spec.json_key]);
        let val = if raw.trim().is_empty() {
            spec.placeholder
        } else {
            raw
        };
        slot_signal(st, spec.slot).set(val.to_string());
    }
    st.active_slot.set("f1");
}

fn generic_to_json(st: GenericNamingState, schema: &KindNamingSchema) -> Value {
    let mut m = Map::new();
    m.insert(
        schema.rename_key.to_string(),
        j_b(st.rename_enabled.get_untracked()),
    );
    m.insert(
        "replace_illegal_characters".to_string(),
        j_b(st.replace_illegal.get_untracked()),
    );
    m.insert(
        "colon_replacement_format".to_string(),
        j_s(st.colon_mode.get_untracked()),
    );
    m.insert(
        "custom_colon_replacement_format".to_string(),
        j_s(st.custom_colon.get_untracked()),
    );
    for spec in schema.fields {
        m.insert(
            spec.json_key.to_string(),
            j_s(slot_signal(st, spec.slot).get_untracked()),
        );
    }
    Value::Object(m)
}

#[inline(never)]
fn render_raw_json_drawer(ctx: ProfilesCtx, on_apply: Box<dyn Fn(&Value)>) -> AnyView {
    let on_apply = std::rc::Rc::new(on_apply);
    let on_apply_save = on_apply.clone();
    details_box(
        "debug-raw",
        "Advanced Raw JSON",
        sk::el2(
            "stack mt-8",
            sk::textarea_sig("8", "mono", "{}", ctx.naming_raw),
            sk::el2(
                "flex wrap",
                sk::btn("btn xs", "Load Into Form", move || {
                    let raw = ctx.naming_raw.get_untracked();
                    match crate::json_lite::from_str(&raw) {
                        Ok(v) => {
                            on_apply(&v);
                            ctx.app.toast("ok", "Applied JSON to naming form");
                        }
                        Err(e) => toast_json_err(ctx.app, e),
                    }
                }),
                sk::btn_busy_dis(
                    "btn xs primary",
                    "Save Raw JSON",
                    "Saving…",
                    Box::new(move || ctx.modal_saving.get()),
                    Box::new(move || !ctx.naming_loaded.get() || ctx.modal_saving.get()),
                    Box::new(move || {
                        if !ctx.naming_loaded.get_untracked() || ctx.modal_saving.get_untracked() {
                            return;
                        }
                        let raw = ctx.naming_raw.get_untracked();
                        let k = ctx.kind.get_untracked();
                        let cb = on_apply_save.clone();
                        match crate::json_lite::from_str(&raw) {
                            Ok(body) => {
                                ctx.modal_saving.set(true);
                                spawn_req_res(
                                    "PUT",
                                    crate::api::fmt_pre("/api/v1/naming/", &k),
                                    Some(body),
                                    Box::new(move |res| {
                                        let _ = ctx.modal_saving.try_set(false);
                                        match res {
                                            Ok(v) => {
                                                if ctx.kind.try_get_untracked().as_ref() == Some(&k)
                                                {
                                                    cb(&v);
                                                }
                                                ctx.app.toast("ok", "Raw naming JSON saved");
                                            }
                                            Err(e) => toast_api_err(ctx.app, e),
                                        }
                                    }),
                                );
                            }
                            Err(e) => toast_json_err(ctx.app, e),
                        }
                    }),
                ),
            ),
        ),
    )
}

#[inline(never)]
fn render_generic_naming(ctx: ProfilesCtx, kind: String, st: GenericNamingState) -> AnyView {
    let Some(schema) = non_video_schema(&kind) else {
        return sk::empty();
    };
    let raw_now = ctx.naming_raw.get();
    let sync_key = crate::api::sbuf!(kind, "|", raw_now);
    if st.synced_raw.get_untracked() != sync_key {
        st.synced_raw.set(sync_key);
        let parsed = crate::json_lite::from_str(&raw_now).unwrap_or_else(|_| j_obj(&[]));
        apply_generic_json(st, &schema, &parsed);
    }

    let k_prev = kind.clone();
    let k_save = kind.clone();
    let head = sk::card_head(
        schema.heading,
        schema.subtitle,
        vec![
            sk::btn("btn sm", "Preview Naming", move || {
                let Some(sc) = non_video_schema(&k_prev) else {
                    return;
                };
                let req_ver = ctx.quality.request.get_untracked();
                let body = generic_to_json(st, &sc);
                spawn_req_res(
                    "POST",
                    crate::api::fmt_wrap("/api/v1/naming/", &k_prev, "/preview"),
                    Some(body),
                    Box::new(move |res| {
                        if ctx.quality.request.try_get_untracked() != Some(req_ver) {
                            return;
                        }
                        match res {
                            Ok(v) => {
                                let _ = ctx.naming_preview.try_set(v);
                            }
                            Err(e) => toast_api_err(ctx.app, e),
                        }
                    }),
                );
            }),
            sk::btn_busy_dis(
                "btn sm primary",
                "Save Naming",
                "Saving…",
                Box::new(move || ctx.modal_saving.get()),
                Box::new(move || !ctx.naming_loaded.get() || ctx.modal_saving.get()),
                Box::new(move || {
                    if !ctx.naming_loaded.get_untracked() || ctx.modal_saving.get_untracked() {
                        return;
                    }
                    let Some(sc) = non_video_schema(&k_save) else {
                        return;
                    };
                    let body = generic_to_json(st, &sc);
                    set_pretty(ctx.naming_raw, &body);
                    ctx.modal_saving.set(true);
                    spawn_req_res(
                        "PUT",
                        crate::api::fmt_pre("/api/v1/naming/", &k_save),
                        Some(body),
                        Box::new(move |res| {
                            let _ = ctx.modal_saving.try_set(false);
                            match res {
                                Ok(_) => ctx.app.toast("ok", "Media naming saved"),
                                Err(e) => toast_api_err(ctx.app, e),
                            }
                        }),
                    );
                }),
            ),
        ],
    );

    let toggles = sk::el2(
        "flex wrap",
        sig_check(schema.rename_label, st.rename_enabled),
        sig_check("Replace Illegal Characters", st.replace_illegal),
    );
    let colon_row = ctrl_field(
        "Colon Replacement",
        "",
        sig_select(pair_opts(COLON_MODES), st.colon_mode),
    );
    let custom_colon_box = sk::show_if(
        move || st.colon_mode.get() == "custom",
        move || {
            ctrl_field(
                "Custom Colon String",
                "",
                sig_input("text", " - ", st.custom_colon),
            )
        },
    );

    let inputs: Vec<AnyView> = schema
        .fields
        .iter()
        .map(|spec| {
            let slot_key = spec.slot;
            let sig = slot_signal(st, slot_key);
            sk::el2(
                "field",
                sk::el2(
                    "row g-6",
                    sk::label_for(spec.json_key, spec.label.to_string()),
                    sk::dyn_v(move || {
                        if st.active_slot.get() == slot_key {
                            sk::span_s("badge accent", "Active target for token pills")
                        } else {
                            sk::empty()
                        }
                    }),
                ),
                focus_mono_input(
                    spec.json_key,
                    spec.placeholder,
                    sig,
                    Box::new(move || st.active_slot.set(slot_key)),
                ),
            )
        })
        .collect();

    let token_chips: Vec<AnyView> = schema
        .tokens
        .iter()
        .copied()
        .map(|tok| {
            sk::btn("chip mono", tok, move || {
                let sig = slot_signal(st, st.active_slot.get_untracked());
                sig.update(|slot| {
                    if !slot.is_empty() && !slot.ends_with([' ', '-', '.', '/']) {
                        slot.push(' ');
                    }
                    slot.push_str(tok);
                });
            })
        })
        .collect();
    let token_bar = sk::el2(
        "subbox stack",
        sk::div_s(
            "field-label",
            "Click a token to append to the active format input above",
        ),
        sk::el("chip-bar", token_chips),
    );

    let preview_keys = schema.preview_keys;
    let preview_panel = sk::dyn_v(move || {
        let preview = ctx.naming_preview.get();
        if preview.is_null() {
            return sk::el1(
                "subbox",
                sk::div_s(
                    "field-hint",
                    "Click 'Preview Naming' to render sample target paths from your live format templates.",
                ),
            );
        }
        let rows: Vec<AnyView> = preview_keys
            .iter()
            .filter_map(|&(lbl, key)| {
                let val = s_field(&preview, &[key]);
                (!val.is_empty()).then(|| {
                    sk::el2(
                        "stack",
                        sk::div_t("field-label", lbl.to_string()),
                        sk::div_t("endpoint-url mono sensitive-text", val.to_string()),
                    )
                })
            })
            .collect();
        if rows.is_empty() {
            sk::el1(
                "subbox",
                sk::div_s("field-hint", "No preview paths returned."),
            )
        } else {
            sk::el("subbox stack", rows)
        }
    });

    let k_raw = kind;
    let raw_details = render_raw_json_drawer(
        ctx,
        Box::new(move |v| {
            if let Some(sc) = non_video_schema(&k_raw) {
                apply_generic_json(st, &sc, v);
            }
        }),
    );

    sk::el(
        "card",
        vec![
            head,
            toggles,
            colon_row,
            custom_colon_box,
            sk::el("stack", inputs),
            token_bar,
            preview_panel,
            raw_details,
        ],
    )
}

#[inline(never)]
pub(super) fn render_naming_tab(ctx: ProfilesCtx) -> AnyView {
    let nf = ctx.naming_form;
    let generic_state = GenericNamingState::new();
    sk::dyn_v(move || {
        let kind = ctx.kind.get();
        if !matches!(kind.as_str(), "tv" | "movie") {
            return render_generic_naming(ctx, kind, generic_state);
        }
        let is_movie = kind == "movie";
        let head = sk::card_head(
            naming_heading_for_kind(&kind),
            "Structured format templates with live organizer sample preview",
            vec![
                sk::btn("btn sm", "Preview Naming", move || {
                    let k = ctx.kind.get_untracked();
                    let req_ver = ctx.quality.request.get_untracked();
                    let body = nf.to_preview_json(&k);
                    spawn_req_res(
                        "POST",
                        crate::api::fmt_wrap("/api/v1/naming/", &k, "/preview"),
                        Some(body),
                        Box::new(move |res| {
                            if ctx.quality.request.try_get_untracked() != Some(req_ver) {
                                return;
                            }
                            match res {
                                Ok(v) => {
                                    let _ = ctx.naming_preview.try_set(v);
                                }
                                Err(e) => toast_api_err(ctx.app, e),
                            }
                        }),
                    );
                }),
                sk::btn_busy_dis(
                    "btn sm primary",
                    "Save Naming",
                    "Saving…",
                    Box::new(move || ctx.modal_saving.get()),
                    Box::new(move || !ctx.naming_loaded.get() || ctx.modal_saving.get()),
                    Box::new(move || {
                        if !ctx.naming_loaded.get_untracked() || ctx.modal_saving.get_untracked() {
                            return;
                        }
                        let k = ctx.kind.get_untracked();
                        let body = nf.to_canonical_json(&k);
                        set_pretty(ctx.naming_raw, &body);
                        ctx.modal_saving.set(true);
                        spawn_req_res(
                            "PUT",
                            crate::api::fmt_pre("/api/v1/naming/", &k),
                            Some(body),
                            Box::new(move |res| {
                                let _ = ctx.modal_saving.try_set(false);
                                match res {
                                    Ok(_) => ctx.app.toast("ok", "Media naming saved"),
                                    Err(e) => toast_api_err(ctx.app, e),
                                }
                            }),
                        );
                    }),
                ),
            ],
        );

        let toggles = sk::el2(
            "flex wrap",
            sig_check(
                if is_movie {
                    "Rename Movies"
                } else {
                    "Rename Episodes"
                },
                nf.rename_enabled,
            ),
            sig_check("Replace Illegal Characters", nf.replace_illegal),
        );

        let mut select_row = vec![ctrl_field(
            "Colon Replacement",
            "",
            sig_select(pair_opts(COLON_MODES), nf.colon_mode),
        )];
        if !is_movie {
            select_row.push(ctrl_field(
                "Multi-Episode Style",
                "",
                sig_select(pair_opts(MULTI_EP_STYLES), nf.multi_ep_style),
            ));
        }

        let custom_colon_box = sk::show_if(
            move || nf.colon_mode.get() == "custom",
            move || {
                ctrl_field(
                    "Custom Colon String",
                    "",
                    sig_input("text", " - ", nf.custom_colon),
                )
            },
        );

        let format_inputs = if is_movie {
            sk::el2(
                "stack",
                naming_field_box(
                    ctx,
                    "standard_movie",
                    "Standard Movie Format",
                    nf.standard_movie,
                    "{Movie Title} ({Release Year}) {[Quality Full]}",
                ),
                naming_field_box(
                    ctx,
                    "movie_folder",
                    "Movie Folder Format",
                    nf.movie_folder,
                    "{Movie Title} ({Release Year})",
                ),
            )
        } else {
            sk::el4(
                "stack",
                naming_field_box(
                    ctx,
                    "standard_episode",
                    "Standard Episode Format",
                    nf.standard_episode,
                    "{Series Title} - S{season:00}E{episode:00} - {Episode Title}",
                ),
                naming_field_box(
                    ctx,
                    "daily_episode",
                    "Daily Episode Format",
                    nf.daily_episode,
                    "{Series Title} - {Air-Date} - {Episode Title}",
                ),
                naming_field_box(
                    ctx,
                    "anime_episode",
                    "Anime Episode Format",
                    nf.anime_episode,
                    "{Series Title} - S{season:00}E{episode:00} - {Episode Title}",
                ),
                sk::el3(
                    "three-col",
                    naming_field_box(
                        ctx,
                        "series_folder",
                        "Series Folder Format",
                        nf.series_folder,
                        "{Series Title}",
                    ),
                    naming_field_box(
                        ctx,
                        "season_folder",
                        "Season Folder Format",
                        nf.season_folder,
                        "Season {season:00}",
                    ),
                    naming_field_box(
                        ctx,
                        "specials_folder",
                        "Specials Folder Format",
                        nf.specials_folder,
                        "Specials",
                    ),
                ),
            )
        };

        let tokens = if is_movie {
            RADARR_TOKENS
        } else {
            SONARR_TOKENS
        };
        let token_chips: Vec<AnyView> = tokens
            .iter()
            .copied()
            .map(|tok| sk::btn("chip mono", tok, move || append_naming_token(ctx, tok)))
            .collect();
        let token_bar = sk::el2(
            "subbox stack",
            sk::div_s(
                "field-label",
                "Click a token to append to the active format input above",
            ),
            sk::el("chip-bar", token_chips),
        );

        let preview_panel = sk::dyn_v(move || {
            let preview = ctx.naming_preview.get();
            if preview.is_null() {
                return sk::el1(
                    "subbox",
                    sk::div_s(
                        "field-hint",
                        "Click 'Preview Naming' to render sample target paths from your live format templates.",
                    ),
                );
            }
            let entries: Vec<(&str, &str)> = if is_movie {
                vec![("Movie Path", s_field(&preview, &["movie_path", "movie"]))]
            } else {
                vec![
                    (
                        "Standard Episode",
                        s_field(&preview, &["standard_episode", "standard"]),
                    ),
                    ("Multi-Episode", s_field(&preview, &["multi_episode"])),
                    (
                        "Daily Episode",
                        s_field(&preview, &["daily_episode", "daily"]),
                    ),
                    (
                        "Anime Episode",
                        s_field(&preview, &["anime_episode", "anime"]),
                    ),
                ]
            };
            let rows: Vec<AnyView> = entries
                .into_iter()
                .filter(|(_, val)| !val.is_empty())
                .map(|(lbl, val)| {
                    sk::el2(
                        "stack",
                        sk::div_t("field-label", lbl.to_string()),
                        sk::div_t("endpoint-url mono sensitive-text", val.to_string()),
                    )
                })
                .collect();
            sk::el("subbox stack", rows)
        });

        let raw_details = render_raw_json_drawer(
            ctx,
            Box::new(move |v| nf.apply_value(v, &ctx.kind.get_untracked())),
        );

        sk::el(
            "card",
            vec![
                head,
                toggles,
                sk::el("two-col", select_row),
                custom_colon_box,
                format_inputs,
                token_bar,
                preview_panel,
                raw_details,
            ],
        )
    })
}
