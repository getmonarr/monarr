use super::*;

const OPTIONS: [(&str, &str, &str); 3] = [
    ("HD", "720p", "bluray720p"),
    ("Full HD", "1080p", "bluray1080p"),
    ("4K", "2160p", "bluray2160p"),
];

#[derive(Clone, Copy)]
pub(super) struct QualityState {
    pub(super) request: RwSignal<u64>,
    kind: RwSignal<String>,
    loaded: [RwSignal<Option<String>>; 2],
    pub(super) creating: RwSignal<bool>,
    saving: RwSignal<bool>,
    target: RwSignal<usize>,
    fallback: RwSignal<bool>,
    name: RwSignal<String>,
}

impl QualityState {
    pub(super) fn new() -> Self {
        Self {
            request: RwSignal::new(0),
            kind: sig_str(""),
            loaded: [RwSignal::new(None), RwSignal::new(None)],
            creating: sig_bool(false),
            saving: sig_bool(false),
            target: RwSignal::new(1),
            fallback: sig_bool(true),
            name: sig_str(""),
        }
    }

    fn reset(self) {
        self.creating.set(false);
        self.target.set(1);
        self.fallback.set(true);
        self.name.set(self.name_for(1));
    }

    pub(super) fn begin(self, kind: &str) -> u64 {
        let request = self.request.get_untracked().wrapping_add(1);
        self.request.set(request);
        if self.kind.get_untracked() != kind {
            self.kind.set(kind.into());
            self.reset();
        }
        for status in self.loaded {
            status.set(None);
        }
        request
    }

    pub(super) fn skip_formats(self) {
        self.loaded[1].set(Some(String::new()));
    }

    pub(super) fn receive(
        self,
        idx: usize,
        res: Result<Value, crate::api::ApiError>,
        keys: &[&str],
        dst: RwSignal<Vec<Value>>,
    ) {
        let state = match res {
            Ok(data) => {
                let rows = data
                    .as_array()
                    .or_else(|| keys.iter().find_map(|key| data.get(*key)?.as_array()));
                if let Some(rows) = rows {
                    dst.set(rows.clone());
                    String::new()
                } else {
                    "The server returned an unexpected response.".into()
                }
            }
            Err(e) if e.status == 503 => {
                "This service is unavailable. Check that the media module is running.".into()
            }
            Err(e) => e.to_string(),
        };
        self.loaded[idx].set(Some(state));
    }

    fn name_for(self, target: usize) -> String {
        let kind = if self.kind.get_untracked() == "movie" {
            "Movies"
        } else {
            "TV"
        };
        crate::api::sbuf!(kind, " ", OPTIONS[target].0)
    }

    fn prepare(self, form: QpForm, cfs: &[Value]) {
        let kind = self.kind.get_untracked();
        let target = self.target.get_untracked();
        let lowest = if self.fallback.get_untracked() {
            target.saturating_sub(1)
        } else {
            target
        };
        form.prepare(&kind, cfs);
        form.name.set(self.name.get_untracked());
        form.language.set("any".into());
        form.cutoff_id.set(quality_id_for(&kind, OPTIONS[target].2));
        form.cutoff_format_score.set("0".into());
        form.cf_scores.with_untracked(|scores| {
            for score in scores.values() {
                score.set("0".into());
            }
        });
        form.items.with_untracked(|items| {
            for item in items {
                item.allowed.set((lowest..=target).any(|idx| {
                    item.id == 1000 + idx as u32 || item.quality.as_deref() == Some(OPTIONS[idx].2)
                }));
            }
        });
    }
}

pub(super) fn pending(ctx: ProfilesCtx) -> Option<AnyView> {
    let mut loading = false;
    for state in ctx.quality.loaded {
        match state.get() {
            Some(error) if error.is_empty() => (),
            Some(error) => {
                return Some(crate::components::dom::el3(
                    "card stack",
                    crate::components::dom::h3_s("card-title", "Couldn’t load profile settings"),
                    sk::p_t("workspace-description", error),
                    crate::components::dom::el2(
                        "flex wrap",
                        sk::btn("btn primary", "Retry", move || bump_local_tick(ctx)),
                        sk::btn("btn", "Check modules", move || ctx.app.open_modules("")),
                    ),
                ))
            }
            None => loading = true,
        }
    }
    loading
        .then(|| crate::components::dom::p_s("workspace-description", "Loading quality profiles…"))
}

const MEDIA_KIND_ITEMS: &[(&str, &str, &str)] = &[
    ("tv", "media-tv", "TV series"),
    ("movie", "media-movies", "Movies"),
    ("music", "media-music", "Music"),
    ("book", "media-books", "Books"),
    ("audiobook", "media-books", "Audiobooks"),
    ("comic", "media-illustrated", "Comics"),
    ("manga", "media-illustrated", "Manga"),
    ("channel_feed", "media-feeds", "Channels & Feeds"),
];

pub(super) fn module_for(kind: &str) -> &'static str {
    MEDIA_KIND_ITEMS
        .iter()
        .find(|(k, _, _)| *k == kind)
        .map_or("media-tv", |(_, module, _)| *module)
}

pub(super) fn first_kind(app: AppState) -> &'static str {
    MEDIA_KIND_ITEMS
        .iter()
        .find(|(_, m, _)| app.module_active(m))
        .or_else(|| {
            MEDIA_KIND_ITEMS
                .iter()
                .find(|(_, m, _)| app.is_module_compiled(m))
        })
        .map_or("tv", |(kind, _, _)| *kind)
}

pub(super) fn format_summary(ctx: ProfilesCtx, kind: &str, profiles: Vec<Value>) -> AnyView {
    use crate::state::{LibraryTab, Route};
    let (_, _, label) = MEDIA_KIND_ITEMS
        .iter()
        .find(|(key, _, _)| *key == kind)
        .copied()
        .unwrap_or(MEDIA_KIND_ITEMS[0]);
    let feed = kind == "channel_feed";
    let hint=match kind {
        "music"=>"Choose FLAC, 24-bit FLAC or MP3 for each artist. New manual entries start with FLAC.",
        "audiobook"=>"Choose M4B, MP3 or either format for each audiobook.",
        "book"=>"Automatic searches look for EPUB editions. Other files already in your library stay unchanged.",
        "comic"|"manga"=>"Automatic searches look for CBZ archives. Other files already in your library stay unchanged.",
        _=>"Set download preferences on your channels and feeds.",
    };
    let mut items = vec![
        sk::h3_t(
            "card-title",
            crate::api::fmt_suf(
                label,
                if feed {
                    " downloads"
                } else {
                    " · search formats"
                },
            ),
        ),
        sk::div_s("field-hint", hint),
    ];
    if matches!(kind, "music" | "audiobook") {
        items.push(sk::div_s(
            "field-hint",
            "Open a title in your library and choose Edit to change its format.",
        ));
    }
    let media = kind.to_owned();
    items.push(sk::el2(
        "flex wrap g-8",
        sk::btn(
            "btn primary",
            if feed {
                "Open channels and feeds"
            } else {
                "Open in library"
            },
            move || {
                if !feed {
                    ctx.app.library_kind_target.set(Some(media.clone()));
                }
                ctx.app.navigate(Route::Library(if feed {
                    LibraryTab::Youtube
                } else {
                    LibraryTab::All
                }));
            },
        ),
        sk::btn("btn", "File naming settings", move || {
            ctx.sub_tab.set("naming".into())
        }),
    ));
    if !profiles.is_empty() {
        let mut stored=vec![sk::div_s("field-hint","These saved profiles can be managed here. Format matching uses the profile name assigned to each title.")];
        for row in profiles {
            let name = s_field(&row, &["name", "id"]).to_string();
            let id = s_field(&row, &["id"]).to_string();
            stored.push(sk::el2(
                "row",
                sk::strong_t(name.clone()),
                sk::btn("btn xs danger", "Delete profile", move || {
                    open_qp_delete(ctx, id.clone(), name.clone())
                }),
            ));
        }
        items.push(sk::details_box(
            "subbox",
            "field-label",
            sk::text("Saved profiles"),
            stored,
        ));
    }
    sk::el("card stack", items)
}

pub(super) fn header(ctx: ProfilesCtx) -> AnyView {
    let tabs = [
        ("quality", "Quality profiles"),
        ("subtitles", "Subtitles"),
        ("naming", "File naming"),
        ("rules", "Release rules"),
        ("cf", "Custom formats"),
        ("lists", "Import lists"),
    ];
    let buttons = sk::dyn_v(move || {
        let video = matches!(ctx.kind.get().as_str(), "tv" | "movie");
        tabs.into_iter().filter(|(id,_)| match *id {
            "quality" | "naming"=>true,
            "subtitles"=>ctx.app.is_module_compiled("media-subtitles"),
            _=>video,
        }).map(|(id,label)|view!{
            <button type="button" class="subnav-tab" class:active=move ||ctx.sub_tab.get()==id
                aria-pressed=move ||(ctx.sub_tab.get()==id).to_string()
                disabled=move ||ctx.quality.saving.get()
                on:click=move |_|ctx.sub_tab.set(id.into())>{label}</button>
        }).collect_view().into_any()
    });
    let imports = sk::show_if(
        move || ctx.sub_tab.get() == "quality" && matches!(ctx.kind.get().as_str(), "tv" | "movie"),
        move || {
            sk::details_box(
                "profile-import",
                "btn",
                sk::text("Import profiles"),
                vec![crate::components::dom::el2(
                    "card stack",
                    sk::btn("btn", "Sync TRaSH Guides", move || {
                        ctx.trash_result.set(Value::Null);
                        ctx.trash_open.set(true);
                        reload_trash_bundles(ctx);
                    }),
                    sk::btn("btn", "Import Recyclarr YAML", move || {
                        ctx.yaml_result.set(Value::Null);
                        ctx.yaml_open.set(true);
                    }),
                )],
            )
        },
    );
    let media = sk::show_if(
        move || ctx.sub_tab.get() != "subtitles",
        move || {
            let selector = sk::select_ex(
                "",
                "",
                "Media type",
                Box::new(move || ctx.kind.get()),
                Box::new(move |kind| {
                    if !matches!(kind.as_str(), "tv" | "movie")
                        && !matches!(ctx.sub_tab.get_untracked().as_str(), "naming" | "quality")
                    {
                        ctx.sub_tab.set("quality".into());
                    }
                    ctx.kind.set(kind);
                }),
                Box::new(move || {
                    MEDIA_KIND_ITEMS
                        .iter()
                        .filter(|(_, m, _)| ctx.app.is_module_compiled(m))
                        .map(|(kind, m, label)| {
                            (
                                (*kind).to_string(),
                                if ctx.app.module_active(m) {
                                    (*label).into()
                                } else {
                                    crate::api::fmt_suf(*label, " (off)")
                                },
                            )
                        })
                        .collect()
                }),
            );
            view! {<label class="profile-picker"><span class="field-label">"Media type"</span>
                <fieldset disabled=move ||ctx.quality.saving.get()>{selector}</fieldset>
            </label>}
            .into_any()
        },
    );
    view! {
        <div class="workspace-heading">
            <h2 class="workspace-title">"Media preferences"</h2>
            {imports}
        </div>
        <div class="profile-kind">{media}</div>
        <nav class="preference-tabs" aria-label="Media preferences">{buttons}</nav>
    }
    .into_any()
}

pub(super) fn starter(ctx: ProfilesCtx, existing: bool) -> AnyView {
    let q = ctx.quality;
    let title = if ctx.kind.get() == "movie" {
        "Create a movie profile"
    } else {
        "Create a TV profile"
    };
    let cards = OPTIONS.iter().enumerate().map(|(idx,&(label,res,_))| view! {
        <label class="quality-choice">
            <input type="radio" name="starter-target" prop:checked=move || q.target.get()==idx
                on:change=move |_| {
                    if q.name.get_untracked() == q.name_for(q.target.get_untracked()) {
                        q.name.set(q.name_for(idx));
                    }
                    q.target.set(idx);
                } />
            <strong>{label}</strong><span>{res}</span>
        </label>
    }).collect_view();
    let customize = sk::btn("btn", "Customize", move || {
        q.prepare(ctx.qp_form, &ctx.cfs.get_untracked());
        ctx.qp_form.open.set(true);
    });
    let cancel = if existing {
        sk::btn("btn ghost", "Cancel", move || q.reset())
    } else {
        sk::empty()
    };
    let fallback = sk::dyn_v(move || match q.target.get() {
        0 => sk::empty(),
        1 => sk::checkbox_row(
            "check-row",
            "Accept 720p while waiting for 1080p",
            q.fallback,
        ),
        _ => sk::checkbox_row(
            "check-row",
            "Accept 1080p while waiting for 2160p",
            q.fallback,
        ),
    });
    let name = sk::input_aria("text", "", "Enter a name", "Profile name", q.name, None);
    let preview = sk::dyn_v(move || {
        let idx = q.target.get();
        let res = OPTIONS[idx].1;
        let allowed = if idx > 0 && q.fallback.get() {
            crate::api::sbuf!("WEB and Blu-ray at ", OPTIONS[idx - 1].1, " or ", res, ".")
        } else {
            crate::api::sbuf!("WEB and Blu-ray at ", res, " only.")
        };
        sk::el(
            "quality-preview",
            vec![
                crate::components::dom::el1("quality-frame", sk::strong_t(res.into())),
                crate::components::dom::h3_s("", "What this allows"),
                sk::p_t("", allowed),
                sk::p_t(
                    "",
                    crate::api::sbuf!("Stop upgrading at Blu-ray ", res, "."),
                ),
                crate::components::dom::p_s(
                    "field-hint",
                    "Only titles you assign to this profile are affected.",
                ),
            ],
        )
    });
    let actions =
        crate::components::dom::el3("flex wrap", save_button(ctx, true), customize, cancel);
    view! {
        <div class="quality-builder card">
            <fieldset class="quality-form" disabled=move || q.saving.get()>
                <h3>{title}</h3>
                <p class="workspace-description">"Choose the best version Monarr should look for."</p>
                <fieldset class="quality-choices">
                    <legend>"Target quality"</legend>
                    {cards}
                </fieldset>
                {fallback}
                <label class="profile-name">"Profile name"{name}</label>
                {actions}
            </fieldset>
            <aside aria-live="polite">{preview}</aside>
        </div>
    }.into_any()
}

pub(super) fn save_button(ctx: ProfilesCtx, starter: bool) -> AnyView {
    let q = ctx.quality;
    let f = ctx.qp_form;
    sk::btn_busy_dis(
        "btn primary",
        if starter {
            "Create profile"
        } else {
            "Save quality profile"
        },
        "Saving…",
        Box::new(move || q.saving.get()),
        Box::new(move || q.saving.get()),
        Box::new(move || {
            if q.saving.get_untracked() {
                return;
            }
            if starter {
                q.prepare(f, &ctx.cfs.get_untracked());
            }
            let body = match f.build_payload() {
                Ok(body) => body,
                Err(err) => {
                    ctx.app.toast("danger", err);
                    return;
                }
            };
            let name = f.name.get_untracked().trim().to_lowercase();
            let id = f.id.get_untracked();
            if ctx.qp.with_untracked(|rows| {
                rows.iter().any(|r| {
                    (id.is_empty() || s_field(r, &["id"]) != id)
                        && s_field(r, &["name"]).trim().to_lowercase() == name
                })
            }) {
                ctx.app.toast(
                    "danger",
                    "That profile name is already in use. Choose another name.",
                );
                return;
            }
            let kind = f.kind.get_untracked();
            crate::api::spawn_req_cb(
                ctx.app,
                "POST",
                "/api/v1/profiles/quality".into(),
                Some(body),
                Some(q.saving),
                "Couldn’t save profile",
                Box::new(move |_| {
                    if q.kind.try_get_untracked() == Some(kind) {
                        q.reset();
                        f.open.set(false);
                        ctx.local_tick.try_update(|n| *n += 1);
                    }
                    ctx.app.toast("ok", "Quality profile saved");
                }),
            );
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn starter_permits_only_selected_sources_and_reaches_cutoff() {
        Owner::new().with(|| {
            let q = QualityState::new();
            let f = QpForm::new();
            for kind in ["tv", "movie"] {
                q.begin(kind);
                for target in 0..3 {
                    for fallback in [true, false] {
                        q.target.set(target);
                        q.fallback.set(fallback);
                        q.prepare(f, &[]);
                        let body = f.build_payload().unwrap();
                        assert!(b_field(&body, &["create_only"]));
                        let allowed: Vec<u32> = f
                            .items
                            .get_untracked()
                            .into_iter()
                            .filter(|i| i.allowed.get_untracked())
                            .map(|i| i.id)
                            .collect();
                        let mut expected = Vec::new();
                        let start = target.saturating_sub(usize::from(fallback));
                        for (idx, option) in OPTIONS.iter().enumerate().take(target + 1).skip(start)
                        {
                            expected.extend([1000 + idx as u32, quality_id_for(kind, option.2)]);
                        }
                        assert_eq!(allowed, expected);
                        assert_eq!(f.cutoff_id.get_untracked(), *expected.last().unwrap());
                    }
                }
            }
        });
    }
}
