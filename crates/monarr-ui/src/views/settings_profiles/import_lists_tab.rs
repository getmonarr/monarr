use super::*;

struct ImportProviderMeta {
    id: &'static str,
    name: &'static str,
    badge: &'static str,
    desc: &'static str,
    ext_url: Option<&'static str>,
    ext_label: &'static str,
}

const IMPORT_GALLERY: &[ImportProviderMeta] = &[
    ImportProviderMeta {
        id: "plex_watchlist",
        name: "Plex Watchlist",
        badge: "Plex required",
        desc: "Bring in titles from your Plex watchlist.",
        ext_url: None,
        ext_label: "",
    },
    ImportProviderMeta {
        id: "tmdb",
        name: "TMDB Charts & Lists",
        badge: "Uses TMDB key",
        desc: "Pull Popular, Trending, Top Rated, or custom TMDB lists automatically.",
        ext_url: None,
        ext_label: "",
    },
    ImportProviderMeta {
        id: "trakt",
        name: "Trakt",
        badge: "Client ID",
        desc: "Follow public Trakt charts or a user’s public list.",
        ext_url: Some("https://trakt.tv/oauth/applications"),
        ext_label: "Create Trakt App",
    },
    ImportProviderMeta {
        id: "mdblist",
        name: "MDBList",
        badge: "Public lists",
        desc: "Import custom MDBList URLs or username/slug collections.",
        ext_url: Some("https://mdblist.com"),
        ext_label: "Open MDBList",
    },
    ImportProviderMeta {
        id: "imdb",
        name: "IMDb Lists",
        badge: "No key needed",
        desc: "Use a public list URL or a list ID starting with ls.",
        ext_url: None,
        ext_label: "",
    },
    ImportProviderMeta {
        id: "stevenlu",
        name: "StevenLu Popular Movies",
        badge: "Movies",
        desc: "Curated popular movies feed — no account or API key required.",
        ext_url: None,
        ext_label: "",
    },
    ImportProviderMeta {
        id: "rss",
        name: "Custom RSS / JSON Feed",
        badge: "URL only",
        desc: "Connect any compatible RSS/Atom XML or JSON feed URL.",
        ext_url: None,
        ext_label: "",
    },
];

const STEVENLU_URL: &str = "https://s3.amazonaws.com/popular-movies/movies.json";

/// Extract an `ls\d+` list ID from either a bare ID or a full IMDb list URL.
pub(super) fn extract_imdb_list_id(raw: &str) -> Option<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if (bytes[i] == b'l' || bytes[i] == b'L')
            && (bytes[i + 1] == b's' || bytes[i + 1] == b'S')
            && bytes[i + 2].is_ascii_digit()
        {
            let mut end = i + 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end - (i + 2) >= 4 {
                return Some(crate::api::fmt_pre("ls", &s[i + 2..end]));
            }
        }
        i += 1;
    }
    None
}

/// Parse an MDBList URL (`https://mdblist.com/lists/{user}/{slug}`) into `(user, slug)`.
pub(super) fn parse_mdblist_input(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim().trim_end_matches('/');
    let after = if let Some(idx) = trimmed.find("/lists/") {
        &trimmed[idx + "/lists/".len()..]
    } else if !trimmed.contains("://") && trimmed.contains('/') {
        trimmed
    } else {
        return None;
    };
    let clean = after.split(['?', '#']).next().unwrap_or("");
    let mut parts = clean.split('/').filter(|p| !p.is_empty());
    let user = parts.next()?.trim();
    let slug = parts.next()?.trim();
    if user.is_empty() || slug.is_empty() || slug.eq_ignore_ascii_case("json") {
        return None;
    }
    Some((user.to_string(), slug.to_string()))
}

pub(super) fn trakt_preset_endpoint(preset: &str, kind: &str, user: &str, slug: &str) -> String {
    let is_movie = kind == "movie";
    let base = if is_movie { "movies" } else { "shows" };
    match preset {
        "popular" => crate::api::fmt_suf(base, "/popular"),
        "anticipated" => crate::api::fmt_suf(base, "/anticipated"),
        "watched_weekly" => crate::api::fmt_suf(base, "/watched/weekly"),
        "watchlist" => crate::api::fmt_pre("users/me/watchlist/", base),
        "custom_user" => {
            let u = user.trim();
            let s = slug.trim();
            if !u.is_empty() && !s.is_empty() {
                crate::api::sbuf!("users/", u, "/lists/", s, "/items")
            } else {
                String::new()
            }
        }
        _ => crate::api::fmt_suf(base, "/trending"),
    }
}

pub(super) fn tmdb_preset_endpoint(preset: &str, kind: &str, list_id: &str) -> String {
    let is_movie = kind == "movie";
    match preset {
        "trending_week" => {
            if is_movie {
                "trending/movie/week".to_string()
            } else {
                "trending/tv/week".to_string()
            }
        }
        "top_rated" => {
            if is_movie {
                "movie/top_rated".to_string()
            } else {
                "tv/top_rated".to_string()
            }
        }
        "now_or_air" => {
            if is_movie {
                "movie/now_playing".to_string()
            } else {
                "tv/on_the_air".to_string()
            }
        }
        "custom_list" => {
            let id = list_id.trim();
            if !id.is_empty() {
                crate::api::fmt_pre("list/", id)
            } else {
                String::new()
            }
        }
        _ => {
            if is_movie {
                "movie/popular".to_string()
            } else {
                "tv/popular".to_string()
            }
        }
    }
}

pub(super) fn infer_preset_from_endpoint(provider: &str, endpoint: &str) -> &'static str {
    let ep = endpoint.trim().trim_start_matches('/').to_ascii_lowercase();
    match provider {
        "trakt" => {
            if ep.ends_with("/popular") {
                "popular"
            } else if ep.ends_with("/anticipated") {
                "anticipated"
            } else if ep.ends_with("/watched/weekly") {
                "watched_weekly"
            } else if ep.starts_with("users/me/watchlist/") {
                "watchlist"
            } else if ep.starts_with("users/") && ep.contains("/lists/") {
                "custom_user"
            } else {
                "trending"
            }
        }
        "tmdb" => {
            if ep.starts_with("trending/") {
                "trending_week"
            } else if ep.ends_with("/top_rated") {
                "top_rated"
            } else if ep.ends_with("/now_playing") || ep.ends_with("/on_the_air") {
                "now_or_air"
            } else if ep.starts_with("list/") {
                "custom_list"
            } else {
                "popular"
            }
        }
        _ => "trending",
    }
}

fn provider_meta(id: &str) -> &'static ImportProviderMeta {
    IMPORT_GALLERY
        .iter()
        .find(|p| p.id == id)
        .unwrap_or(&IMPORT_GALLERY[2])
}

#[derive(Clone, Copy)]
struct ImportWizardState {
    step: RwSignal<u8>,
    preset: RwSignal<String>,
    raw_paste: RwSignal<String>,
    preview_key: RwSignal<String>,
    preview_busy: RwSignal<bool>,
    preview_version: RwSignal<u64>,
    preview_res: RwSignal<Value>,
    preview_err: RwSignal<String>,
    root_options: RwSignal<Vec<String>>,
    manual_root: RwSignal<bool>,
    plex_linked: RwSignal<Option<bool>>,
    tmdb_configured: RwSignal<Option<bool>>,
    loaded_meta: RwSignal<bool>,
}

impl ImportWizardState {
    fn new() -> Self {
        Self {
            step: RwSignal::new(0),
            preset: sig_str("trending"),
            raw_paste: sig_str(""),
            preview_key: sig_str(""),
            preview_busy: sig_bool(false),
            preview_version: RwSignal::new(0),
            preview_res: sig_null(),
            preview_err: sig_str(""),
            root_options: RwSignal::new(Vec::new()),
            manual_root: sig_bool(false),
            plex_linked: RwSignal::new(None),
            tmdb_configured: RwSignal::new(None),
            loaded_meta: sig_bool(false),
        }
    }

    fn reset_preview(self) {
        self.preview_version.update(|n| *n = n.wrapping_add(1));
        self.preview_busy.set(false);
        self.preview_res.set(Value::Null);
        self.preview_err.set(String::new());
    }

    fn select_provider(self, f: ImportListForm, prov_id: &str, kind: &str, default_qp: &str) {
        f.open_blank(kind, default_qp);
        f.provider.set(prov_id.to_string());
        self.raw_paste.set(String::new());
        self.preview_key.set(String::new());
        self.reset_preview();
        self.manual_root.set(false);
        let default_kind = if prov_id == "stevenlu" { "movie" } else { kind };
        f.kind.set(default_kind.to_string());
        let (name, preset, ep) = match prov_id {
            "trakt" => (
                "Trakt Trending",
                "trending",
                trakt_preset_endpoint("trending", default_kind, "", ""),
            ),
            "tmdb" => (
                "TMDB Popular",
                "popular",
                tmdb_preset_endpoint("popular", default_kind, ""),
            ),
            "imdb" => ("IMDb List", "trending", String::new()),
            "mdblist" => ("MDBList", "trending", String::new()),
            "plex_watchlist" => ("Plex Watchlist", "trending", String::new()),
            "stevenlu" => {
                f.cfg_url.set(STEVENLU_URL.to_string());
                ("StevenLu Popular Movies", "trending", String::new())
            }
            _ => ("Custom Feed", "trending", String::new()),
        };
        self.preset.set(preset.to_string());
        f.name.set(name.to_string());
        f.cfg_endpoint.set(ep);
        self.step.set(1);
    }

    fn sync_cfg_meta(self) {
        if self.loaded_meta.get_untracked() {
            return;
        }
        self.loaded_meta.set(true);
        spawn_req_res(
            "GET",
            "/api/v1/config".into(),
            None,
            Box::new(move |res| {
                if let Ok(cfg) = res {
                    let roots: Vec<String> = cfg
                        .pointer("/storage/media_roots")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let _ = self.root_options.try_set(roots);
                }
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/secrets".into(),
            None,
            Box::new(move |res| {
                if let Ok(sec) = res {
                    let rows = arr_field(&sec, &["secrets"]);
                    let has_key = |targets: &[&str]| {
                        rows.iter().any(|r| {
                            b_field(r, &["configured"]) && targets.contains(&s_field(r, &["key"]))
                        })
                    };
                    let _ = self
                        .plex_linked
                        .try_set(Some(has_key(&["plex.token", "media.plex_token"])));
                    let _ = self
                        .tmdb_configured
                        .try_set(Some(has_key(&["media.tmdb_api_key"])));
                }
            }),
        );
    }
}

const TRAKT_PRESETS: &[(&str, &str)] = &[
    ("trending", "Trending"),
    ("popular", "Popular"),
    ("anticipated", "Anticipated"),
    ("watched_weekly", "Most Watched (Week)"),
    ("custom_user", "Custom user list"),
];

const TMDB_PRESETS: &[(&str, &str)] = &[
    ("popular", "Popular"),
    ("trending_week", "Trending (Week)"),
    ("top_rated", "Top Rated"),
    ("now_or_air", "Now Playing / On Air"),
    ("custom_list", "Custom TMDB List ID"),
];

#[inline(never)]
fn validate_source(f: ImportListForm, wz: ImportWizardState) -> Result<(), &'static str> {
    let prov = f.provider.get_untracked();
    let preset = wz.preset.get_untracked();
    let url = f.cfg_url.get_untracked();
    if !url.trim().is_empty() {
        if crate::views::ops::parse_req_http_url(url.trim(), "Source URL").is_err() {
            return Err("Enter a full source URL starting with https:// or http://.");
        }
        return Ok(());
    }
    let id = f.cfg_list_id.get_untracked();
    let user = f.cfg_user.get_untracked();
    let slug = f.cfg_slug.get_untracked();
    match prov.as_str() {
        "trakt" => {
            if f.cfg_client_id.get_untracked().trim().is_empty() {
                return Err("Enter the client ID from your Trakt app.");
            }
            if preset == "custom_user" {
                let ep =
                    trakt_preset_endpoint("custom_user", &f.kind.get_untracked(), &user, &slug);
                if ep.is_empty() {
                    return Err("Enter the Trakt username and list slug.");
                }
                f.cfg_endpoint.set(ep);
            }
        }
        "tmdb" if preset == "custom_list" => {
            if !id.trim().parse::<u64>().is_ok_and(|id| id > 0) {
                return Err("Enter the numeric ID of your TMDB list.");
            }
            f.cfg_endpoint.set(tmdb_preset_endpoint(
                "custom_list",
                &f.kind.get_untracked(),
                &id,
            ));
        }
        "imdb" if extract_imdb_list_id(&id).is_none() => {
            return Err("Enter an IMDb list URL or list ID starting with ls.")
        }
        "mdblist" if id.trim().is_empty() && (user.trim().is_empty() || slug.trim().is_empty()) => {
            return Err("Paste an MDBList link or fill in both username and list slug.");
        }
        "rss" => return Err("Enter the full RSS, Atom or JSON feed URL."),
        _ => {}
    }
    Ok(())
}

#[inline(never)]
fn preview_key_field(label: &'static str, hint: &'static str, wz: ImportWizardState) -> AnyView {
    ctrl_field(
        label,
        hint,
        sk::input_ex(sk::InputCfg {
            id: "",
            cls: "",
            min: "",
            step: "",
            ty: Box::new(|| "password"),
            placeholder: Box::new(|| "Optional preview key".into()),
            value: Box::new(move || wz.preview_key.get()),
            on_input: Box::new(move |v| wz.preview_key.set(v)),
            on_enter: None,
        }),
    )
}

#[inline(never)]
fn render_provider_gallery(kind: &str, on_pick: Box<dyn Fn(&'static str)>) -> AnyView {
    let on_pick = std::rc::Rc::new(on_pick);
    let cards: Vec<AnyView> = IMPORT_GALLERY
        .iter()
        .filter(|p| p.id != "stevenlu" || kind == "movie")
        .map(|p| {
            let pid = p.id;
            let cb = on_pick.clone();
            sk::btn_kids(
                "provider-card",
                String::new(),
                crate::api::fmt_pre("Set up ", p.name),
                Box::new(move || cb(pid)),
                vec![
                    sk::el2(
                        "row",
                        sk::strong_s(p.name),
                        sk::span_s("badge info", p.badge),
                    ),
                    sk::el2(
                        "import-provider-action",
                        sk::span_s("field-hint", p.desc),
                        sk::span_s("field-label", "Set up →"),
                    ),
                ],
            )
        })
        .collect();
    sk::el("provider-grid import-providers", cards)
}

#[inline(never)]
fn render_wizard_modal(ctx: ProfilesCtx, wz: ImportWizardState) -> AnyView {
    let f = ctx.list_form;
    modal_wrap(
        f.open,
        true,
        move || {
            let editing = !f.id.get().trim().is_empty();
            if editing {
                crate::api::fmt_pre("Edit Import List — ", &f.name.get_untracked())
            } else if wz.step.get() == 0 {
                "Choose a list provider".to_string()
            } else {
                crate::api::fmt_pre("Add Import List — ", provider_meta(&f.provider.get()).name)
            }
        },
        move || {
            if !f.id.get().trim().is_empty() || wz.step.get() == 1 {
                "Save paused to check your list before allowing automatic updates.".to_string()
            } else {
                "Choose a watchlist, chart or feed.".to_string()
            }
        },
        move || {
            wz.sync_cfg_meta();
            sk::dyn_v(move || {
                let editing = !f.id.get().trim().is_empty();
                if !editing && wz.step.get() == 0 {
                    let first_qp = ctx
                        .qp
                        .get_untracked()
                        .first()
                        .map(|p| s_field(p, &["name"]).to_string())
                        .unwrap_or_default();
                    return render_provider_gallery(
                        &ctx.kind.get_untracked(),
                        Box::new(move |pid| {
                            wz.select_provider(f, pid, &ctx.kind.get_untracked(), &first_qp);
                        }),
                    );
                }
                let prov = f.provider.get();
                let meta = provider_meta(&prov);
                let request_list = f
                    .saved_config
                    .with_untracked(|v| v.get("request_user_id").is_some());
                let imports = !request_list && f.enable_auto_add.get_untracked();

                let banner_acts = if !editing {
                    sk::btn("btn xs ghost", "← Change provider", move || {
                        wz.reset_preview();
                        wz.step.set(0);
                    })
                } else {
                    sk::empty()
                };
                let mut banner_kids = vec![sk::el2(
                    "row",
                    sk::el2(
                        "flex wrap g-6",
                        sk::strong_s(meta.name),
                        sk::span_s("badge info", meta.badge),
                    ),
                    banner_acts,
                )];
                banner_kids.push(sk::div_s("field-hint", meta.desc));
                if let Some(u) = meta.ext_url {
                    banner_kids.push(sk::ext_link("btn xs", u.to_string(), meta.ext_label));
                }
                let banner = sk::el("subbox stack g-4", banner_kids);

                let source_fields = match prov.as_str() {
                    "trakt" => {
                        let preset_sel = sk::select_ex(
                            "",
                            "",
                            "Trakt list preset",
                            Box::new(move || wz.preset.get()),
                            Box::new(move |val| {
                                wz.preset.set(val.clone());
                                let ep = trakt_preset_endpoint(
                                    &val,
                                    &f.kind.get_untracked(),
                                    &f.cfg_user.get_untracked(),
                                    &f.cfg_slug.get_untracked(),
                                );
                                if !ep.is_empty() {
                                    f.cfg_endpoint.set(ep);
                                }
                            }),
                            Box::new(|| pair_opts(TRAKT_PRESETS)),
                        );
                        sk::el3(
                            "stack",
                            sk::el2(
                                "two-col",
                                ctrl_field("Trakt List", "", preset_sel),
                                ctrl_field(
                                    "Trakt Client ID",
                                    "From the settings of your Trakt app",
                                    sig_input("text", "Client ID", f.cfg_client_id),
                                ),
                            ),
                            sk::show_if(
                                move || wz.preset.get() == "custom_user",
                                move || {
                                    sk::el2(
                                        "two-col",
                                        ctrl_field(
                                            "Username",
                                            "",
                                            sig_input("text", "trakt-user", f.cfg_user),
                                        ),
                                        ctrl_field(
                                            "List Slug",
                                            "",
                                            sig_input("text", "favorites", f.cfg_slug),
                                        ),
                                    )
                                },
                            ),
                            details_box(
                                "debug-raw",
                                "Advanced · custom endpoint",
                                ctrl_field(
                                    "Endpoint Path",
                                    "e.g. shows/trending",
                                    sig_input("text", "shows/trending", f.cfg_endpoint),
                                ),
                            ),
                        )
                    }
                    "tmdb" => {
                        let preset_sel = sk::select_ex(
                            "",
                            "",
                            "TMDB list preset",
                            Box::new(move || wz.preset.get()),
                            Box::new(move |val| {
                                wz.preset.set(val.clone());
                                let ep = tmdb_preset_endpoint(
                                    &val,
                                    &f.kind.get_untracked(),
                                    &f.cfg_list_id.get_untracked(),
                                );
                                if !ep.is_empty() {
                                    f.cfg_endpoint.set(ep);
                                }
                            }),
                            Box::new(|| pair_opts(TMDB_PRESETS)),
                        );
                        let status_badge = sk::dyn_v(move || match wz.tmdb_configured.get() {
                            Some(true) => sk::span_s("badge ok", "TMDB key saved for syncing"),
                            Some(false) => sk::el2(
                                "flex wrap g-6",
                                sk::span_s(
                                    "field-hint",
                                    "Save a TMDB key before scheduling syncs.",
                                ),
                                sk::btn("btn xs", "Open TMDB setup", move || {
                                    f.open.set(false);
                                    crate::views::settings::open_vault(
                                        ctx.app,
                                        "media.tmdb_api_key",
                                    );
                                }),
                            ),
                            None => sk::empty(),
                        });
                        sk::el3(
                            "stack",
                            status_badge,
                            sk::el2(
                                "two-col",
                                ctrl_field("TMDB Chart", "", preset_sel),
                                sk::show_if(
                                    move || wz.preset.get() == "custom_list",
                                    move || {
                                        ctrl_field(
                                            "TMDB List ID",
                                            "Numeric list ID",
                                            sig_input("text", "8201234", f.cfg_list_id),
                                        )
                                    },
                                ),
                            ),
                            preview_key_field(
                                "TMDB key for preview",
                                "Optional. Paste a key to preview now, or save paused and check the list with your stored key.",
                                wz,
                            ),
                        )
                    }
                    "imdb" => {
                        let paste_input = sk::input_ex(sk::InputCfg {
                            id: "",
                            cls: "",
                            min: "",
                            step: "",
                            ty: Box::new(|| "text"),
                            placeholder: Box::new(|| {
                                "https://www.imdb.com/list/ls012345678/ or ls012345678".into()
                            }),
                            value: Box::new(move || {
                                let cur = wz.raw_paste.get();
                                if cur.is_empty() {
                                    f.cfg_list_id.get()
                                } else {
                                    cur
                                }
                            }),
                            on_input: Box::new(move |val| {
                                wz.raw_paste.set(val.clone());
                                f.cfg_list_id.set(
                                    extract_imdb_list_id(&val)
                                        .unwrap_or_else(|| val.trim().to_string()),
                                );
                            }),
                            on_enter: None,
                        });
                        sk::el2(
                            "stack",
                            ctrl_field(
                                "IMDb List URL or ID",
                                "A public list link or an ID starting with ls",
                                paste_input,
                            ),
                            sk::dyn_v(move || {
                                let id = f.cfg_list_id.get();
                                if id.starts_with("ls") {
                                    sk::span_t(
                                        "badge ok mono",
                                        crate::api::fmt_pre("Detected ", &id),
                                    )
                                } else {
                                    sk::empty()
                                }
                            }),
                        )
                    }
                    "mdblist" => {
                        let paste_input = sk::input_ex(sk::InputCfg {
                            id: "",
                            cls: "",
                            min: "",
                            step: "",
                            ty: Box::new(|| "text"),
                            placeholder: Box::new(|| {
                                "https://mdblist.com/lists/alice/top-movies".into()
                            }),
                            value: Box::new(move || wz.raw_paste.get()),
                            on_input: Box::new(move |val| {
                                wz.raw_paste.set(val.clone());
                                if let Some((u, s)) = parse_mdblist_input(&val) {
                                    f.cfg_user.set(u);
                                    f.cfg_slug.set(s);
                                }
                            }),
                            on_enter: None,
                        });
                        sk::el3(
                            "stack",
                            ctrl_field(
                                "Paste MDBList URL (optional)",
                                "Auto-fills username and slug below",
                                paste_input,
                            ),
                            sk::el2(
                                "two-col",
                                ctrl_field("Username", "", sig_input("text", "alice", f.cfg_user)),
                                ctrl_field(
                                    "List Slug",
                                    "",
                                    sig_input("text", "top-movies", f.cfg_slug),
                                ),
                            ),
                            preview_key_field(
                                "Optional API Key for Preview",
                                "For this preview only. Scheduled syncs use the public list.",
                                wz,
                            ),
                        )
                    }
                    "plex_watchlist" => sk::dyn_v(move || {
                        match wz.plex_linked.get() {
                        Some(true) => sk::el1(
                            "banner ok",
                            sk::span_s("", "Plex token saved. Save paused, then choose Check list to fetch your watchlist without adding titles."),
                        ),
                        Some(false) => sk::el2(
                            "banner warn",
                            sk::span_s("", "Connect your Plex account before syncing a watchlist."),
                            sk::btn("btn xs", "Open Plex setup", move || {
                                f.open.set(false);
                                ctx.app.navigate(crate::state::Route::Ops(crate::state::OpsTab::Plex));
                            }),
                        ),
                        None => sk::div_s("field-hint", "Uses your linked Plex account. Save paused to check the list first."),
                    }
                    }),
                    _ => ctrl_field(
                        if prov == "stevenlu" {
                            "Feed URL (pre-filled)"
                        } else {
                            "Feed / JSON URL"
                        },
                        "Public HTTPS RSS, Atom, or JSON list URL",
                        sig_input("url", "https://...", f.cfg_url),
                    ),
                };

                let qp_select = sk::dyn_v(move || {
                    let mut opts: Vec<(String, String)> = ctx
                        .qp
                        .get()
                        .iter()
                        .filter_map(|p| {
                            let n = s_field(p, &["name"]);
                            (!n.is_empty()).then(|| (n.to_string(), n.to_string()))
                        })
                        .collect();
                    let cur_qp = f.quality_profile.get_untracked();
                    if !cur_qp.trim().is_empty() && !opts.iter().any(|(v, _)| v == &cur_qp) {
                        opts.push((cur_qp.clone(), cur_qp));
                    }
                    if opts.is_empty() {
                        opts.push(("HD-1080p".to_string(), "HD-1080p".to_string()));
                    }
                    sig_select(opts, f.quality_profile)
                });

                let root_picker = sk::dyn_v(move || {
                    let roots = wz.root_options.get();
                    let use_manual = wz.manual_root.get() || roots.is_empty();
                    if use_manual {
                        let back = if !roots.is_empty() {
                            sk::btn("btn xs ghost", "Pick configured folder", move || {
                                wz.manual_root.set(false)
                            })
                        } else {
                            sk::empty()
                        };
                        sk::el2(
                            "stack g-4",
                            sig_input("text", "Default media folder", f.root_path),
                            back,
                        )
                    } else {
                        let mut opts: Vec<(String, String)> =
                            roots.into_iter().map(|r| (r.clone(), r)).collect();
                        opts.insert(0, (String::new(), "Default media folder".to_string()));
                        let cur = f.root_path.get_untracked();
                        if !cur.is_empty() && !opts.iter().any(|(v, _)| v == &cur) {
                            opts.push((cur.clone(), cur));
                        }
                        opts.push(("__custom__".to_string(), "Custom path…".to_string()));
                        sk::select_ex(
                            "",
                            "",
                            "Root folder",
                            Box::new(move || f.root_path.get()),
                            Box::new(move |v| {
                                if v == "__custom__" {
                                    wz.manual_root.set(true);
                                } else {
                                    f.root_path.set(v);
                                }
                            }),
                            Box::new(move || opts.clone()),
                        )
                    }
                });

                let sync_behavior = if imports {
                    let mode = sk::select_ex(
                        "",
                        "",
                        "When new titles appear",
                        Box::new(move || {
                            if f.monitor_mode.get() == "none" && !f.search_on_add.get() {
                                "none".into()
                            } else if f.search_on_add.get() {
                                "search".into()
                            } else {
                                "monitor".into()
                            }
                        }),
                        Box::new(move |value| {
                            f.monitor_mode
                                .set(if value == "none" { "none" } else { "all" }.into());
                            f.search_on_add.set(value == "search");
                        }),
                        Box::new(|| {
                            pair_opts(&[
                                ("none", "Add without automatic downloads"),
                                ("monitor", "Add and watch for future releases"),
                                ("search", "Monitor and search now (up to 5 per sync)"),
                            ])
                        }),
                    );
                    ctrl_field("When new titles appear", "", mode)
                } else if request_list {
                    sk::div_s("banner info", "New titles go to Requests for the linked user. This list cannot directly add titles to the library.")
                } else {
                    sk::div_s(
                        "banner info",
                        "This list only fetches titles. It does not add them to your library.",
                    )
                };
                let preview_box = sk::dyn_v(move || {
                    let err = wz.preview_err.get();
                    if !err.is_empty() {
                        return sk::el1("banner warn", sk::span_t("sensitive-text", err));
                    }
                    let res = wz.preview_res.get();
                    if res.is_null() {
                        return sk::empty();
                    }
                    let total = i_field(&res, &["total_fetched"]);
                    let items = arr_field(&res, &["items"]);
                    let mut rows = vec![sk::div_t(
                        "field-label",
                        crate::api::fmt_wrap("Preview (", &total, " found — showing up to 10)"),
                    )];
                    if items.is_empty() {
                        rows.push(sk::div_s("field-hint", "Feed responded with 0 items."));
                    } else {
                        for it in items {
                            let title = s_field(it, &["title"]).to_string();
                            let yr = i_field(it, &["year"]);
                            let in_lib = b_field(it, &["already_in_library"]);
                            let label = if yr > 0 {
                                crate::api::sbuf!(title, " (", yr, ")")
                            } else {
                                title
                            };
                            rows.push(sk::el2(
                                "row",
                                sk::span_t("trunc sensitive-text", label),
                                sk::span_s(
                                    if in_lib { "badge info" } else { "badge ok" },
                                    if in_lib { "In library" } else { "New" },
                                ),
                            ));
                        }
                    }
                    sk::el("subbox stack g-4", rows)
                });

                let mut extra = vec![sk::el2(
                    "two-col",
                    ctrl_field(
                        "Minutes between syncs (at least 5)",
                        "",
                        sig_input("number", "360", f.sync_interval_mins),
                    ),
                    ctrl_field(
                        "Tags (separate with commas)",
                        "",
                        sig_input("text", "import, curated", f.tags),
                    ),
                )];
                if !matches!(prov.as_str(), "rss" | "stevenlu") {
                    extra.push(ctrl_field(
                        "Use a different source URL",
                        "Overrides the provider address. Leave blank to use the source above.",
                        sig_input("url", "https://...", f.cfg_url),
                    ));
                }
                let advanced = sk::details_box_open(
                    "debug-raw",
                    "",
                    !matches!(prov.as_str(), "rss" | "stevenlu")
                        && !f.cfg_url.get_untracked().is_empty(),
                    sk::text("Sync interval, tags and advanced settings"),
                    vec![sk::el("stack mt-8", extra)],
                );
                let picker_kind = ctx.kind.get_untracked();
                let one_kind = matches!(prov.as_str(), "tmdb" | "trakt" | "stevenlu");
                let current = f.kind.get_untracked();
                let kind_control = if one_kind && current != "any" {
                    sk::div_s(
                        "field-hint",
                        if current == "tv" {
                            "TV series"
                        } else {
                            "Movies"
                        },
                    )
                } else {
                    let mut options = vec![("any".to_string(), "TV series and movies".to_string())];
                    options.insert(
                        0,
                        (
                            picker_kind.clone(),
                            if picker_kind == "tv" {
                                "TV series"
                            } else {
                                "Movies"
                            }
                            .to_string(),
                        ),
                    );
                    ctrl_field("Import", "", sig_select(options, f.kind))
                };
                let source = sk::el(
                    "stack",
                    vec![
                        banner,
                        sk::el2(
                            "two-col",
                            ctrl_field(
                                "List name",
                                "",
                                sig_input("text", "My Import List", f.name),
                            ),
                            kind_control,
                        ),
                        source_fields,
                        preview_box,
                    ],
                );
                let source = view! {
                    <div on:input=move |_| wz.reset_preview() on:change=move |_| wz.reset_preview()>
                        {source}
                    </div>
                }
                .into_any();
                let mut fields = vec![source, sync_behavior];
                if imports {
                    fields.push(sk::el2(
                        "two-col",
                        ctrl_field("Quality profile", "", qp_select),
                        ctrl_field(
                            "Folder for new titles",
                            "Leave blank to use your configured media folder.",
                            root_picker,
                        ),
                    ));
                }
                fields.push(advanced);
                fields.push(sig_check("Enable scheduled syncs", f.enabled));
                fields.push(sk::dyn_v(move || {
                    if !f.enabled.get() {
                        sk::div_s("field-hint", "Paused. Saving won’t add any titles. Choose Check list after saving to test the connection.")
                    } else {
                        let interval = f.sync_interval_mins.get();
                        sk::div_t("field-hint", crate::api::fmt_wrap("Monarr will check this list every ", &interval, " minutes."))
                    }
                }));
                sk::fieldset_dis(
                    "import-list-fields stack",
                    Box::new(move || ctx.modal_saving.get()),
                    fields,
                )
            })
        },
        move || {
            let editing = !f.id.get().trim().is_empty();
            if !editing && wz.step.get() == 0 {
                return Some(sk::btn("btn", "Cancel", move || f.open.set(false)));
            }
            let provider = f.provider.get();
            let show_preview = provider != "plex_watchlist";
            let needs_preview_key = provider == "tmdb";
            let preview = if show_preview {
                sk::btn_busy_dis(
                    "btn",
                    "Preview list",
                    "Previewing…",
                    Box::new(move || wz.preview_busy.get()),
                    Box::new(move || {
                        wz.preview_busy.get()
                            || ctx.modal_saving.get()
                            || (needs_preview_key
                                && wz.preview_key.with(|key| key.trim().is_empty()))
                    }),
                    Box::new(move || {
                        if wz.preview_busy.get_untracked() {
                            return;
                        }
                        if let Err(reason) = validate_source(f, wz) {
                            wz.reset_preview();
                            wz.preview_err.set(reason.into());
                            return;
                        }
                        let prov = f.provider.get_untracked();
                        let mut cfg_m = Map::new();
                        for (k, sig) in [
                            ("url", f.cfg_url),
                            ("user", f.cfg_user),
                            ("slug", f.cfg_slug),
                            ("list_id", f.cfg_list_id),
                            ("endpoint", f.cfg_endpoint),
                            ("client_id", f.cfg_client_id),
                        ] {
                            let v = sig.get_untracked();
                            let t = v.trim();
                            if !t.is_empty() {
                                cfg_m.insert(k.to_string(), j_s(t.to_string()));
                            }
                        }
                        let mut body_pairs = vec![
                            ("provider", j_s(prov)),
                            ("kind", j_s(f.kind.get_untracked())),
                            ("config_json", Value::Object(cfg_m)),
                        ];
                        let pkey = wz.preview_key.get_untracked().trim().to_string();
                        if !pkey.is_empty() {
                            body_pairs.push(("preview_api_key", j_s(pkey)));
                        }
                        wz.reset_preview();
                        let version = wz.preview_version.get_untracked();
                        wz.preview_busy.set(true);
                        spawn_req_res(
                            "POST",
                            "/api/v1/import-lists/preview".into(),
                            Some(j_obj(&body_pairs)),
                            Box::new(move |res| {
                                if wz.preview_version.try_get_untracked() != Some(version)
                                    || f.open.try_get_untracked() != Some(true)
                                {
                                    return;
                                }
                                let _ = wz.preview_busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let _ = wz.preview_res.try_set(v);
                                    }
                                    Err(e) => {
                                        let _ = wz.preview_err.try_set(e.to_string());
                                    }
                                }
                            }),
                        );
                    }),
                )
            } else {
                sk::empty()
            };
            Some(sk::el3(
                "flex wrap",
                sk::btn("btn", "Cancel", move || f.open.set(false)),
                preview,
                sk::btn_busy_dis(
                    "btn primary",
                    if f.enabled.get() {
                        if editing {
                            "Save active list"
                        } else {
                            "Save and enable"
                        }
                    } else {
                        "Save paused"
                    },
                    "Saving…",
                    Box::new(move || ctx.modal_saving.get()),
                    Box::new(move || ctx.modal_saving.get() || wz.preview_busy.get()),
                    Box::new(move || {
                        if let Err(reason) = validate_source(f, wz) {
                            wz.reset_preview();
                            wz.preview_err.set(reason.into());
                            return;
                        }
                        if !editing
                            && f.enabled.get_untracked()
                            && f.cfg_url.get_untracked().trim().is_empty()
                            && ((f.provider.get_untracked() == "plex_watchlist"
                                && wz.plex_linked.get_untracked() == Some(false))
                                || (f.provider.get_untracked() == "tmdb"
                                    && wz.tmdb_configured.get_untracked() == Some(false)))
                        {
                            wz.preview_err.set("Connect the provider first or turn off scheduled syncs to save paused.".into());
                            return;
                        }
                        let existing_id = f.id.get_untracked().trim().to_string();
                        match f.to_payload() {
                            Ok(body) => save_by_id(
                                ctx,
                                f.open,
                                "/api/v1/import-lists",
                                &existing_id,
                                body,
                                "Import list saved",
                            ),
                            Err(msg) => ctx.app.toast("warn", msg),
                        }
                    }),
                ),
            ))
        },
    )
}

#[inline(never)]
pub(super) fn render_import_lists_tab(ctx: ProfilesCtx) -> AnyView {
    let wz = ImportWizardState::new();
    sk::el2(
        "stack",
        sk::dyn_v(move || {
            let lists = ctx.import_lists.get();
            let kind = ctx.kind.get();
            let first_qp = ctx
                .qp
                .get()
                .first()
                .map(|p| s_field(p, &["name"]).to_string())
                .unwrap_or_default();
            let sync_rep = ctx.list_sync_report.get();

            let head = sk::card_head(
                "Import Lists",
                "Check a watchlist, chart or feed for new titles. You choose when to start importing.",
                if lists.is_empty() { Vec::new() } else { vec![sk::btn("btn sm primary", "+ Add Import List", move || {
                    wz.sync_cfg_meta();
                    wz.reset_preview();
                    ctx.list_form.id.set(String::new());
                    wz.step.set(0);
                    ctx.list_form.open.set(true);
                })] },
            );

            let body = if lists.is_empty() {
                let k_pick = kind.clone();
                let qp_pick = first_qp;
                sk::el2(
                    "stack",
                    sk::div_s(
                        "field-hint",
                        "Choose a provider to start. New lists are paused until you turn on scheduled syncs.",
                    ),
                    render_provider_gallery(&kind, Box::new(move |pid| {
                        wz.sync_cfg_meta();
                        wz.select_provider(ctx.list_form, pid, &k_pick, &qp_pick);
                    })),
                )
            } else {
                let cards: Vec<AnyView> = lists
                    .into_iter()
                    .map(|l| {
                        let id = s_field(&l, &["id"]).to_string();
                        let name = s_field(&l, &["name"]).to_string();
                        let prov = s_field(&l, &["provider"]).to_string();
                        let lkind = s_field(&l, &["kind"]).to_string();
                        let enabled = b_field(&l, &["enabled"]);
                        let auto_add = b_field(&l, &["enable_auto_add"]);
                        let qp = s_field(&l, &["quality_profile"]).to_string();
                        let root = s_field(&l, &["root_path"]).to_string();
                        let err = s_field(&l, &["last_error"]).to_string();
                        let synced_raw = s_field(&l, &["last_synced_at"]);
                        let (rel_age, _, tip) = format_local_time_parts(synced_raw);
                        let synced_lbl = if synced_raw.is_empty() {
                            "Never synced".to_string()
                        } else {
                            crate::api::fmt_pre("Synced ", &rel_age)
                        };

                        let id_sync = id.clone();
                        let id_del = id;
                        let name_del = name.clone();
                        let l_edit = l;
                        let k_edit = kind.clone();

                        let mut children = vec![sk::el2(
                            "row",
                            sk::el2(
                                "mw-0 f-1",
                                sk::el3(
                                    "flex wrap",
                                    sk::strong_cls("trunc sensitive-text", name),
                                    sk::span_s("badge accent", provider_meta(&prov).name),
                                    sk::span_s(
                                        "badge",
                                        match lkind.as_str() {
                                            "tv" => "TV",
                                            "movie" => "Movies",
                                            _ => "TV and movies",
                                        },
                                    ),
                                ),
                                div_title(
                                    "field-hint trunc sensitive-text",
                                    tip,
                                    crate::api::sbuf!(
                                        qp,
                                        " · ",
                                        str_or_fallback(&root, "Default folder"),
                                        " · ",
                                        synced_lbl
                                    ),
                                ),
                            ),
                            sk::el2(
                                "flex wrap",
                                sk::status_badge(
                                    if enabled { "ok" } else { "info" },
                                    if enabled {
                                        "Active".to_string()
                                    } else {
                                        "Paused".to_string()
                                    },
                                ),
                                if auto_add && enabled {
                                    sk::span_s("badge", "Auto-Add")
                                } else {
                                    sk::empty()
                                },
                            ),
                        )];
                        if !err.is_empty() {
                            children
                                .push(sk::el1("banner danger", sk::span_t("sensitive-text", err)));
                        }
                        children.push(sk::el3(
                            "flex wrap",
                            sk::btn_busy_dis(
                                "btn xs primary",
                                if enabled { "Sync now" } else { "Check list" },
                                "Syncing…",
                                Box::new(move || ctx.modal_saving.get()),
                                Box::new(move || ctx.modal_saving.get()),
                                Box::new(move || {
                                    if ctx.modal_saving.get_untracked() {
                                        return;
                                    }
                                    ctx.modal_saving.set(true);
                                    spawn_req_res(
                                        "POST",
                                        crate::api::fmt_wrap(
                                            "/api/v1/import-lists/",
                                            &url_encode(&id_sync),
                                            "/sync",
                                        ),
                                        Some(j_obj(&[])),
                                        Box::new(move |res| {
                                            let _ = ctx.modal_saving.try_set(false);
                                            match res {
                                                Ok(v) => {
                                                    let _ = ctx.list_sync_report.try_set(v.clone());
                                                    let fetched = i_field(&v, &["fetched_count"]);
                                                    let added = i_field(&v, &["added_count"]);
                                                    ctx.app.toast(
                                                        "ok",
                                                        crate::api::sbuf!(
                                                            "List synced: ",
                                                            fetched,
                                                            " fetched, ",
                                                            added,
                                                            " added"
                                                        ),
                                                    );
                                                    bump_local_tick(ctx);
                                                }
                                                Err(e) => toast_api_err(ctx.app, e),
                                            }
                                        }),
                                    );
                                }),
                            ),
                            sk::btn("btn xs", "Edit", move || {
                                wz.sync_cfg_meta();
                                wz.reset_preview();
                                wz.raw_paste.set(String::new());
                                wz.preview_key.set(String::new());
                                wz.manual_root.set(false);
                                let cfg = l_edit.get("config_json").unwrap_or(&Value::Null);
                                let prov_id = s_field(&l_edit, &["provider"]);
                                let ep = s_field(cfg, &["endpoint"]);
                                wz.preset
                                    .set(infer_preset_from_endpoint(prov_id, ep).to_string());
                                wz.step.set(1);
                                ctx.list_form.open_from_value(&l_edit, &k_edit);
                            }),
                            sk::btn("btn xs danger", "Delete", move || {
                                open_simple_delete(
                                    ctx,
                                    DeleteKind::ImportList,
                                    id_del.clone(),
                                    name_del.clone(),
                                );
                            }),
                        ));
                        sk::el("subbox stack", children)
                    })
                    .collect();
                sk::el("auto-grid", cards)
            };

            let report_box = if sync_rep.is_null() {
                sk::empty()
            } else {
                let lname = s_field(&sync_rep, &["list_name"]).to_string();
                let fetched = i_field(&sync_rep, &["fetched_count"]);
                let added = i_field(&sync_rep, &["added_count"]);
                let excl = i_field(&sync_rep, &["excluded_count"]);
                let skip = i_field(&sync_rep, &["skipped_existing"]);
                sk::el2(
                    "banner info",
                    sk::span_t(
                        "sensitive-text",
                        crate::api::sbuf!(
                            "Last sync '",
                            lname,
                            "': ",
                            fetched,
                            " fetched · ",
                            added,
                            " added · ",
                            skip,
                            " existing · ",
                            excl,
                            " excluded"
                        ),
                    ),
                    sk::btn("btn xs", "Dismiss", move || {
                        ctx.list_sync_report.set(Value::Null)
                    }),
                )
            };

            sk::el3("card", head, report_box, body)
        }),
        render_wizard_modal(ctx, wz),
    )
}

#[inline(never)]
pub(super) fn render_import_list_editor_modal(_ctx: ProfilesCtx) -> AnyView {
    // Wizard modal is hosted directly by `render_import_lists_tab` so its
    // local wizard state stays decoupled from `ProfilesCtx`.
    sk::empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imdb_id_auto_extraction_handles_bare_ids_and_urls() {
        assert_eq!(
            extract_imdb_list_id("ls012345678"),
            Some("ls012345678".to_string())
        );
        assert_eq!(
            extract_imdb_list_id("https://www.imdb.com/list/ls500912345/?ref_=wl_top"),
            Some("ls500912345".to_string())
        );
        assert_eq!(
            extract_imdb_list_id("LS987654"),
            Some("ls987654".to_string())
        );
        assert_eq!(
            extract_imdb_list_id("https://www.imdb.com/title/tt1234567/"),
            None
        );
        assert_eq!(extract_imdb_list_id("ls12"), None);
    }

    #[test]
    fn mdblist_url_parsing_extracts_user_and_slug() {
        assert_eq!(
            parse_mdblist_input("https://mdblist.com/lists/alice/top-sci-fi/"),
            Some(("alice".to_string(), "top-sci-fi".to_string()))
        );
        assert_eq!(
            parse_mdblist_input("https://mdblist.com/lists/bob/best-2025?sort=rank"),
            Some(("bob".to_string(), "best-2025".to_string()))
        );
        assert_eq!(
            parse_mdblist_input("carol/criterion"),
            Some(("carol".to_string(), "criterion".to_string()))
        );
        assert_eq!(
            parse_mdblist_input("https://mdblist.com/lists/12345/json"),
            None
        );
        assert_eq!(parse_mdblist_input("just-a-word"), None);
    }

    #[test]
    fn trakt_and_tmdb_preset_mapping_matches_media_kind() {
        assert_eq!(
            trakt_preset_endpoint("trending", "tv", "", ""),
            "shows/trending"
        );
        assert_eq!(
            trakt_preset_endpoint("popular", "movie", "", ""),
            "movies/popular"
        );
        assert_eq!(
            trakt_preset_endpoint("watchlist", "tv", "", ""),
            "users/me/watchlist/shows"
        );
        assert_eq!(
            trakt_preset_endpoint("custom_user", "movie", "alice", "fav-films"),
            "users/alice/lists/fav-films/items"
        );
        assert_eq!(
            tmdb_preset_endpoint("popular", "movie", ""),
            "movie/popular"
        );
        assert_eq!(
            tmdb_preset_endpoint("trending_week", "tv", ""),
            "trending/tv/week"
        );
        assert_eq!(
            tmdb_preset_endpoint("now_or_air", "movie", ""),
            "movie/now_playing"
        );
        assert_eq!(
            tmdb_preset_endpoint("now_or_air", "tv", ""),
            "tv/on_the_air"
        );
        assert_eq!(
            tmdb_preset_endpoint("custom_list", "movie", "8201234"),
            "list/8201234"
        );
        assert_eq!(
            infer_preset_from_endpoint("trakt", "shows/popular"),
            "popular"
        );
        assert_eq!(
            infer_preset_from_endpoint("trakt", "users/alice/lists/top/items"),
            "custom_user"
        );
        assert_eq!(
            infer_preset_from_endpoint("tmdb", "trending/movie/week"),
            "trending_week"
        );
        assert_eq!(
            infer_preset_from_endpoint("tmdb", "list/8201234"),
            "custom_list"
        );
    }
}
