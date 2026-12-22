//! Posters that show the state of a download without words. Grey is not here
//! yet, color is, and solid orange is the part that is wrong.
use super::*;
use crate::views::pipeline::inspection::{valid_hash, Inspector};

/// How much of a transfer is here. The server sends it once Home asks for posters.
fn percent(row: &Value) -> Option<i64> {
    let progress = row.get("progress")?.as_f64()?;
    // An unfinished download must not read as complete.
    Some(((progress * 100.0) as i64).clamp(0, 99))
}

/// The library's name for a transfer, or a readable release name without one.
fn title(row: &Value) -> String {
    let title = s_field(row, &["title"]);
    if title.is_empty() {
        return transfer_title(s_field(row, &["name"]));
    }
    match s_field(row, &["part"]) {
        "" => title.into(),
        part => format!("{title} {part}"),
    }
}

/// The caption beside each poster says the same thing, so the picture itself
/// stays out of the accessibility tree.
#[inline(never)]
fn poster(cls: &'static str, url: String, percent: Box<dyn Fn() -> i64 + Send + Sync>) -> AnyView {
    let layer = |cls| {
        let picture = if url.is_empty() {
            empty()
        } else {
            // Without its picture a frame still shows the state in plain tones.
            let failed = sig_bool(false);
            view! {
                <img src=url.clone() alt="" decoding="sync" hidden=move || failed.get()
                    on:error=move |_| failed.set(true) />
            }
            .into_any()
        };
        span_kids(cls, vec![picture])
    };
    view! {
        <span class=cls aria-hidden="true" style:--p=move || format!("{}%", percent())>
            {layer("gone")} {layer("here")}
        </span>
    }
    .into_any()
}

/// The poster, title and state of a transfer that needs attention.
pub(super) struct Fault {
    pub poster: AnyView,
    pub title: String,
    pub state: String,
}

pub(super) fn fault(row: &Value) -> Option<Fault> {
    let percent = percent(row)?;
    let missing = b_field(row, &["missing_files"]);
    let state = s_field(row, &["state"]);
    Some(Fault {
        poster: poster(
            if missing {
                "frame torn"
            } else {
                "frame snapped"
            },
            s_field(row, &["poster_url"]).into(),
            Box::new(move || percent),
        ),
        title: title(row),
        state: if missing {
            state.into()
        } else {
            format!("{state} at {percent}%")
        },
    })
}

pub(super) fn arriving(
    app: AppState,
    dashboard: widgets::Dashboard,
    queue: RwSignal<Value>,
) -> AnyView {
    let rows = Memo::new(move |_| {
        if !dashboard.posters() {
            return Vec::new();
        }
        queue.with(|v| arr_field(v, &["arriving"]).to_vec())
    });
    let total = Memo::new(move |_| queue.with(|v| i_field(v, &["arriving_total"])));
    let inspector = expect_context::<Inspector>();
    show_if(
        move || rows.with(|r| !r.is_empty()),
        move || {
            let more = dyn_v(move || {
                let total = total.get();
                if total <= rows.with(Vec::len) as i64 {
                    return empty();
                }
                btn_aria(
                    "btn sm",
                    format!("View all {total}"),
                    format!("View all {total} arriving transfers"),
                    String::new(),
                    false,
                    move || open_workspace(app, Route::Pipeline(PipelineTab::Transfers)),
                )
            });
            // Key by transfer so progress moves on the same poster and
            // keyboard focus survives each update.
            let posters = view! {
                <For each=move || rows.get()
                    key=|row| s_field(row, &["info_hash"]).to_string()
                    children=move |row| arrival(app, inspector, rows, row) />
            };
            el(
                "arriving",
                vec![
                    el(
                        "flex wrap alert-heading",
                        vec![h3_t("card-title", "Arriving".into()), more],
                    ),
                    el("arrivals", vec![posters.into_any()]),
                ],
            )
        },
    )
}

fn arrival(app: AppState, inspector: Inspector, rows: Memo<Vec<Value>>, row: Value) -> AnyView {
    let hash = s_field(&row, &["info_hash"]).to_string();
    let usenet = s_field(&row, &["backend"]) == "usenet";
    let key = hash.clone();
    let live = Memo::new(move |_| {
        rows.with(|rows| {
            let row = rows.iter().find(|r| s_field(r, &["info_hash"]) == key)?;
            Some((percent(row)?, i_field(row, &["eta_secs"])))
        })
        .unwrap_or_default()
    });
    btn_kids(
        "arrival",
        String::new(),
        String::new(),
        Box::new(move || {
            if !usenet && valid_hash(&hash) {
                return inspector.open(hash.clone(), "general");
            }
            app.transfer_focus.set(Some(TransferFocus::Inspect {
                hash: hash.clone(),
                tab: "general",
            }));
            open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
        }),
        vec![
            poster(
                "frame",
                s_field(&row, &["poster_url"]).into(),
                Box::new(move || live.get().0),
            ),
            strong_cls("sensitive-text", title(&row)),
            span_dyn(
                "field-hint",
                Box::new(move || match live.get() {
                    (percent, 0) => format!("{percent}%"),
                    (percent, secs) => {
                        let left = crate::api::fmt_duration(secs).replace(' ', "\u{a0}");
                        format!("{percent}%\u{2002}{left}\u{a0}left")
                    }
                }),
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posters_need_progress_and_never_round_an_unfinished_download_up() {
        assert_eq!(percent(&json!({ "name": "Release" })), None);
        assert_eq!(percent(&json!({ "progress": 0.999 })), Some(99));
        assert_eq!(percent(&json!({ "progress": 0.0 })), Some(0));
        assert!(fault(&json!({ "state": "Stalled" })).is_none());
    }

    #[test]
    fn poster_titles_prefer_the_library_name_and_keep_the_episode() {
        let name = "Glass.Harbor.S01E04.720p.WEB";
        assert_eq!(
            title(&json!({ "name": name, "title": "Glass Harbor", "part": "S01E04" })),
            "Glass Harbor S01E04"
        );
        assert_eq!(
            title(&json!({ "name": name })),
            "Glass Harbor S01E04 · 720p"
        );
    }
}
