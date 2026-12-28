//! The whole library as posters, from any distance. Color shows how much of a
//! title is here, so gaps stand out without a badge on every card.
use super::*;
use std::collections::HashMap;
use std::sync::Arc;

const STORAGE: &str = "monarr_library_distance";
/// Tiles on the shared sheet are this wide. Closer than this needs real posters.
const TILE: f64 = 64.0;
const NEAREST: f64 = 260.0;
const USUAL: f64 = 156.0;
const PRESETS: &[(f64, &str)] = &[(84.0, "Small"), (156.0, "Medium"), (224.0, "Large")];

/// What of a title is here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Here {
    All,
    /// Percent of the released episodes or files.
    Part(i64),
    Nothing,
}

pub(super) fn here(item: &Value) -> Here {
    let percent = item_completion_pct(item);
    let status = s_field(item, &["status"]);
    if percent >= 100.0 || (percent <= 0.0 && status == "available") {
        Here::All
    } else if percent > 0.0 {
        // Something is here, and something is not.
        Here::Part((percent as i64).clamp(1, 99))
    } else if matches!(status, "partial" | "partially_available") {
        Here::Part(50)
    } else {
        Here::Nothing
    }
}

/// In words, with episode counts when they are known.
pub(super) fn words(item: &Value) -> String {
    let meta = &item["metadata_json"];
    let episodes = i_field(meta, &["episode_count"]);
    let files = meta.get("episode_file_count").and_then(Value::as_i64);
    match here(item) {
        Here::All => "Complete".into(),
        Here::Part(percent) => match files {
            Some(files) if episodes > 0 => crate::api::sbuf!(files, " of ", episodes, " episodes"),
            _ if s_field(item, &["status"]).starts_with("partial")
                && item_completion_pct(item) <= 0.0 =>
            {
                "Partially available".into()
            }
            _ => crate::api::fmt_suf(&percent, "% complete"),
        },
        Here::Nothing => match s_field(item, &["status"]) {
            "downloading" => "Downloading",
            "tba" | "upcoming" | "in_cinemas" | "announced" => "Not released yet",
            _ if !b_field(item, &["monitored"]) => "No files · Unmonitored",
            "wanted" | "missing" => "Waiting for download",
            _ => "No files yet",
        }
        .into(),
    }
}

pub(super) fn matches(item: &Value, filter: &str) -> bool {
    match filter {
        "all_here" => here(item) == Here::All,
        "filling" => matches!(here(item), Here::Part(_)),
        "nothing" => here(item) == Here::Nothing,
        _ => true,
    }
}

/// The sentence at the top, from every title in this part of the library.
pub(super) fn summary<'a>(items: impl Iterator<Item = &'a Value>) -> String {
    let (mut all, mut part, mut none) = (0u64, 0u64, 0u64);
    for item in items {
        match here(item) {
            Here::All => all += 1,
            Here::Part(_) => part += 1,
            Here::Nothing => none += 1,
        }
    }
    let count = crate::views::overview::count;
    if part == 0 && none == 0 {
        return "All complete.".into();
    }
    if all == 0 && part == 0 {
        return "No files yet.".into();
    }
    let mut parts = Vec::new();
    if all > 0 {
        parts.push(crate::api::fmt_suf(&count(all), " complete"));
    }
    if part > 0 {
        parts.push(crate::api::fmt_suf(&count(part), " partial"));
    }
    if none > 0 {
        parts.push(crate::api::fmt_suf(&count(none), " without files"));
    }
    crate::api::fmt_suf(&parts.join(", "), ".")
}

/// The sheet of small posters, where each title sits on it, and which titles
/// have a transfer that stopped.
#[derive(Default, PartialEq)]
struct Art {
    sheet: Option<(String, usize)>,
    place: HashMap<String, usize>,
    /// True when files are missing, false when the transfer stopped.
    wrong: HashMap<String, bool>,
}

impl Art {
    fn parse(v: &Value, origin: &str) -> Self {
        let ids: Vec<&str> = arr_field(v, &["titles"])
            .iter()
            .map(|t| s_field(t, &["id"]))
            .collect();
        let sheet = v.get("sheet").and_then(|s| {
            let url = s_field(s, &["url"]);
            let columns = s.get("columns")?.as_u64()? as usize;
            (!url.is_empty() && columns > 0).then(|| (crate::api::sbuf!(origin, url), columns))
        });
        let mut wrong = HashMap::new();
        for row in arr_field(v, &["transfers"]) {
            let missing = b_field(row, &["missing_files"]);
            if !missing && !b_field(row, &["stalled"]) && s_field(row, &["state"]) != "error" {
                continue;
            }
            let id = row
                .get("title")
                .and_then(Value::as_u64)
                .and_then(|n| ids.get(n as usize));
            if let Some(id) = id {
                *wrong.entry((*id).to_string()).or_default() |= missing;
            }
        }
        Self {
            sheet,
            place: ids
                .iter()
                .enumerate()
                .map(|(at, id)| ((*id).to_string(), at))
                .collect(),
            wrong,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Frames {
    app: AppState,
    distance: RwSignal<f64>,
    art: RwSignal<Arc<Art>>,
}

fn nearest_allowed() -> (f64, f64) {
    let touch = crate::api::window()
        .match_media("(pointer: coarse)")
        .ok()
        .flatten()
        .is_some_and(|m| m.matches());
    // A finger needs a frame it can hit.
    (if touch { 48.0 } else { 30.0 }, NEAREST)
}

impl Frames {
    pub(super) fn new(app: AppState) -> Self {
        let (far, near) = nearest_allowed();
        let distance = crate::api::get_stored(STORAGE)
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(USUAL)
            .clamp(far, near);
        let frames = Self {
            app,
            distance: RwSignal::new(distance),
            art: RwSignal::new(Arc::default()),
        };
        let transfers = Memo::new(move |_| app.has_transfer_client());
        Effect::new(move |_| {
            if !transfers.get() {
                frames.art.set(Arc::default());
                return;
            }
            let _ = app.refresh_tick.get();
            crate::api::spawn_req_res(
                "GET",
                "/api/v1/transfers/wall".into(),
                None,
                Box::new(move |res| {
                    // The library is complete without this. Keep what is shown.
                    let Ok(v) = res else { return };
                    if transfers.try_get_untracked() != Some(true) {
                        return;
                    }
                    let origin = crate::api::window().location().origin().unwrap_or_default();
                    let next = Art::parse(&v, &origin);
                    if frames.art.try_with_untracked(|now| **now != next) == Some(true) {
                        frames.art.set(Arc::new(next));
                    }
                }),
            );
        });
        frames
    }

    pub(super) fn fault_of(self, id: &str) -> Option<bool> {
        self.art.with(|a| a.wrong.get(id).copied())
    }

    pub(super) fn fault_count<'a>(self, ids: impl Iterator<Item = &'a str>) -> usize {
        self.art
            .with(|a| ids.filter(|id| a.wrong.contains_key(*id)).count())
    }

    /// Reusable Contact Sheet status frame for Overview, Details, and Table rows.
    #[inline(never)]
    pub(super) fn frame_box(self, item: &Value, extra_cls: &'static str) -> AnyView {
        let id = s_field(item, &["id"]).to_string();
        let url = item_poster_url(item);
        let state = here(item);
        let percent = match state {
            Here::All => 100,
            Here::Part(p) => p,
            Here::Nothing => 0,
        };
        let has_poster = !url.is_empty();
        el1(
            extra_cls,
            dyn_v(move || {
                let base = match (self.fault_of(&id), state, has_poster) {
                    (Some(true), _, false) => "frame torn bare",
                    (Some(true), _, true) => "frame torn",
                    (Some(false), _, false) => "frame snapped bare",
                    (Some(false), _, true) => "frame snapped",
                    (None, Here::All, false) => "frame whole bare",
                    (None, Here::All, true) => "frame whole",
                    (None, Here::Nothing, false) => "frame absent bare",
                    (None, Here::Nothing, true) => "frame absent",
                    (None, Here::Part(_), false) => "frame bare",
                    (None, Here::Part(_), true) => "frame",
                };
                crate::views::overview::poster(base, url.clone(), Box::new(move || percent))
            }),
        )
    }

    /// Slide away to see everything, slide closer to read each poster.
    pub(super) fn slider(self) -> AnyView {
        let (far, near) = nearest_allowed();
        // Even steps to the eye are even ratios, not even pixels.
        let to_step = move |w: f64| ((w / far).ln() / (near / far).ln() * 100.0).round();
        let to_width = move |step: f64| far * (near / far).powf(step / 100.0);
        let presets: Vec<AnyView> = PRESETS
            .iter()
            .map(|&(w, lbl)| {
                btn_pressed_dyn(
                    "btn xs",
                    "btn xs active",
                    Box::new(move || (self.distance.get() - w).abs() < 18.0),
                    lbl.to_string(),
                    Box::new(move || {
                        let clamped = w.clamp(far, near);
                        self.distance.set(clamped);
                        crate::api::set_stored(STORAGE, &crate::api::fmt_fixed1(clamped), true);
                    }),
                )
            })
            .collect();
        let range = view! {
            <label class="distance-slider">
                <span>"Poster size"</span>
                <input type="range" min="0" max="100" step="1"
                    aria-label="Poster size, from small to large"
                    prop:value=move || to_step(self.distance.get()).to_string()
                    on:input=move |ev| {
                        if let Ok(step) = event_target_value(&ev).parse::<f64>() {
                            let width = to_width(step.clamp(0.0, 100.0));
                            self.distance.set(width);
                            crate::api::set_stored(STORAGE, &crate::api::fmt_fixed1(width), true);
                        }
                    } />
            </label>
        }
        .into_any();
        el2(
            "distance",
            range,
            el_role(
                "distance-presets",
                "group",
                "Poster size presets".into(),
                false,
                presets,
            ),
        )
    }

    pub(super) fn grid(self, list: Vec<Value>) -> AnyView {
        let near = Memo::new(move |_| self.distance.get() > TILE);
        let sheet = move || self.art.with(|a| a.sheet.clone());
        let frames = list
            .into_iter()
            .map(|item| self.frame(&item, near))
            .collect::<Vec<_>>();
        view! {
            <div class="title-wall" class:near=move || near.get()
                style:--far=move || crate::api::fmt_suf(&crate::api::fmt_fixed1(self.distance.get()), "px")
                style:--sheet=move || sheet().map(|(url, _)| crate::api::fmt_wrap("url(\"", &url, "\")"))
                style:--columns=move || sheet().map(|(_, n)| n.to_string())>
                {frames}
            </div>
        }
        .into_any()
    }

    fn frame(self, item: &Value, near: Memo<bool>) -> AnyView {
        let id = s_field(item, &["id"]).to_string();
        let title = s_field(item, &["title"]).to_string();
        let year = i_field(item, &["year"]);
        let url = item_poster_url(item);
        let state = here(item);
        let said = words(item);
        let initial = catalog_initial(&title).to_string();
        let key = id.clone();
        let wrong = Memo::new(move |_| self.art.with(|a| a.wrong.get(&key).copied()));
        let key = id.clone();
        let place = Memo::new(move |_| {
            self.art.with(|a| {
                let (_, columns) = a.sheet.as_ref()?;
                let at = *a.place.get(&key)?;
                Some((at % columns, at / columns))
            })
        });
        let percent = match state {
            Here::All => 100,
            Here::Part(percent) => percent,
            Here::Nothing => 0,
        };
        let class = move || match (wrong.get(), state) {
            (Some(true), _) => "frame torn",
            (Some(false), _) => "frame snapped",
            (None, Here::All) => "frame whole",
            (None, Here::Nothing) => "frame absent",
            (None, Here::Part(_)) => "frame",
        };
        let has_poster = !url.is_empty();
        let layer = move |class: &'static str| {
            let url = url.clone();
            let picture = d_picture(near, place, url);
            view! { <span class=class>{picture}</span> }.into_any()
        };
        // A whole or absent title needs one picture, not two.
        let layers = match state {
            Here::All => vec![layer("gone"), layer("here")],
            Here::Nothing => vec![layer("gone")],
            Here::Part(_) => vec![layer("gone"), layer("here")],
        };
        let cover = title.clone();
        let caption = move || match wrong.get() {
            Some(true) => "Files are missing".to_string(),
            Some(false) => "A transfer stopped".to_string(),
            None => said.clone(),
        };
        let dup_hint = {
            let q = &item["video_quality"];
            let groups = i_field(q, &["duplicate_groups"]);
            let copies = i_field(q, &["duplicate_count"]);
            if copies > 0 {
                if groups > 0 && canonical_item_kind(item) == "tv" {
                    crate::api::sbuf!(
                        groups,
                        " duplicate episode",
                        if groups == 1 { "" } else { "s" }
                    )
                } else {
                    crate::api::sbuf!(
                        copies,
                        " duplicate file",
                        if copies == 1 { "" } else { "s" }
                    )
                }
            } else {
                String::new()
            }
        };
        let has_dup_hint = !dup_hint.is_empty();
        let by_year = if year > 0 {
            crate::api::fmt_suf(&year, " · ")
        } else {
            String::new()
        };
        let app = self.app;
        let accessible_title = crate::api::sbuf!(&title, " ", &by_year);
        let describe = caption.clone();
        view! {
            <button type="button" class="title-frame" data-title-initial=initial
                aria-label=move || if app.incognito.get() {
                    "Open title".to_string()
                } else {
                    crate::api::sbuf!(&accessible_title, &describe())
                }
                on:click=move |_| app.detail_target.set(Some(DetailTarget {
                    item_id: id.clone(),
                    initial_tab: "overview".to_string(),
                }))>
                <span class=class class:bare=!has_poster aria-hidden="true"
                    style:--p=crate::api::fmt_suf(&percent, "%")
                    style:--column=move || place.get().map(|p| p.0.to_string())
                    style:--row=move || place.get().map(|p| p.1.to_string())>
                    {layers}
                    <span class="cover-fallback sensitive-text" data-title=cover></span>
                </span>
                <span class="title-caption">
                    <strong class="sensitive-text">{title}</strong>
                    <span class:wrong-text=move || wrong.get().is_some()>
                        {by_year}{caption}
                    </span>
                    {has_dup_hint.then(|| view! {
                        <span class="dup-hint" hidden=move || wrong.get().is_some()>{dup_hint.clone()}</span>
                    })}
                </span>
            </button>
        }
        .into_any()
    }
}

/// The real poster close up, and its tile from the sheet further away.
#[inline(never)]
fn d_picture(near: Memo<bool>, place: Memo<Option<(usize, usize)>>, url: String) -> AnyView {
    dyn_v(move || {
        if !near.get() && place.get().is_some() {
            return view! { <i class="tile"></i> }.into_any();
        }
        if url.is_empty() {
            return empty();
        }
        let failed = sig_bool(false);
        view! {
            <img src=url.clone() alt="" loading="lazy" decoding="async" hidden=move || failed.get()
                on:error=move |_| failed.set(true) />
        }
        .into_any()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(files: i64, episodes: i64, status: &str) -> Value {
        json!({ "kind": "tv", "title": "Glass Harbor", "status": status, "monitored": true,
            "metadata_json": { "episode_file_count": files, "episode_count": episodes } })
    }

    #[test]
    fn a_frame_says_how_much_is_here_in_words() {
        let cases = [
            (show(10, 10, "available"), Here::All, "Complete"),
            (show(8, 10, "partial"), Here::Part(80), "8 of 10 episodes"),
            // Nearly there must not look finished, and barely begun not empty.
            (
                show(999, 1000, "available"),
                Here::Part(99),
                "999 of 1000 episodes",
            ),
            (
                show(1, 1000, "partial"),
                Here::Part(1),
                "1 of 1000 episodes",
            ),
            (show(0, 10, "wanted"), Here::Nothing, "Waiting for download"),
        ];
        for (item, state, said) in cases {
            assert_eq!((here(&item), words(&item).as_str()), (state, said));
        }
        let film = |status: &str, monitored: bool| json!({ "kind": "movie", "title": "Night Ferry", "status": status, "monitored": monitored });
        assert_eq!(here(&film("available", true)), Here::All);
        assert_eq!(words(&film("in_cinemas", true)), "Not released yet");
        assert_eq!(words(&film("unmonitored", false)), "No files · Unmonitored");
        assert_eq!(words(&film("partial", true)), "Partially available");
        assert_eq!(words(&film("downloading", true)), "Downloading");
    }

    #[test]
    fn the_summary_counts_every_title_once() {
        let items = [
            show(10, 10, "available"),
            show(8, 10, "partial"),
            show(0, 10, "wanted"),
        ];
        assert_eq!(
            summary(items.iter()),
            "1 complete, 1 partial, 1 without files."
        );
        assert_eq!(summary(items[..1].iter()), "All complete.");
        assert_eq!(summary(items[2..].iter()), "No files yet.");
        assert_eq!(summary(items[1..].iter()), "1 partial, 1 without files.");
        let kept = |filter| items.iter().filter(|i| matches(i, filter)).count();
        assert_eq!(
            ["", "all_here", "filling", "nothing"].map(kept),
            [3, 1, 1, 1]
        );
    }

    #[test]
    fn stopped_transfers_mark_their_title_and_missing_files_win() {
        let art = Art::parse(
            &json!({
                "titles": [{ "id": "a" }, { "id": "b" }],
                "sheet": { "url": "/sheet.jpg", "columns": 40 },
                "transfers": [
                    { "title": 0, "state": "downloading", "stalled": true },
                    { "title": 0, "state": "error", "missing_files": true },
                    { "title": 1, "state": "seeding" },
                    { "name": "Loose.Release", "state": "error" },
                ],
            }),
            "http://x",
        );
        assert_eq!(art.sheet, Some(("http://x/sheet.jpg".into(), 40)));
        assert_eq!(art.place["b"], 1);
        assert_eq!(art.wrong, HashMap::from([("a".to_string(), true)]));
        assert!(Art::parse(&json!({}), "").sheet.is_none());
    }
}
