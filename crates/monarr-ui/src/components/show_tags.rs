use super::dom::*;
use crate::api::{
    api_get, api_patch, api_post, arr_field, b_field, s_field, spawn_req_res, str_list, url_encode,
};
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen_futures::spawn_local;

const BULK_LIMIT: usize = 200;
const TV_EDIT: &str = "/api/v1/tv/bulk-edit";
const MOVIE_EDIT: &str = "/api/v1/movies/bulk-edit";

fn field(movie: bool) -> &'static str {
    if movie {
        "movie_tags"
    } else {
        "tv_tags"
    }
}

fn is_movie(row: &Value) -> Option<bool> {
    match s_field(row, &["kind", "media_kind"]) {
        "movie" => Some(true),
        "tv" => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub struct TagIndexes {
    tv: RwSignal<Value>,
    movies: RwSignal<Value>,
}

impl TagIndexes {
    pub fn new() -> Self {
        Self {
            tv: sig_null(),
            movies: sig_null(),
        }
    }

    pub fn load(self, payload: &Value) {
        for movie in [false, true] {
            self.index(movie)
                .set(payload.get(field(movie)).cloned().unwrap_or(Value::Null));
        }
    }

    fn index(self, movie: bool) -> RwSignal<Value> {
        if movie {
            self.movies
        } else {
            self.tv
        }
    }

    pub fn row_editor(self, app: AppState, row: &Value) -> AnyView {
        let Some(movie) = is_movie(row) else {
            return empty();
        };
        editor(
            app,
            s_field(row, &["id"]).to_owned(),
            movie,
            row.get(field(movie)),
            self.index(movie),
        )
    }

    pub fn options(self, kind: &str, selected: &str) -> Vec<(String, String)> {
        let mut names = BTreeSet::new();
        if kind != "movie" {
            names.extend(self.tv.with(|v| str_list(v, "labels")));
        }
        if kind != "tv" {
            names.extend(self.movies.with(|v| str_list(v, "labels")));
        }
        if !selected.trim().is_empty() {
            names.insert(selected.to_owned());
        }
        // Labels are trimmed on save. A single space cannot collide with a tag.
        let mut options = vec![
            (String::new(), "All tags".into()),
            (" ".into(), "Untagged".into()),
        ];
        options.extend(names.into_iter().map(|name| (name.clone(), name)));
        options
    }

    pub fn matches(self, row: &Value, filter: &str) -> bool {
        if filter.is_empty() {
            return true;
        }
        let Some(movie) = is_movie(row) else {
            return false;
        };
        self.index(movie).with(|data| {
            data.get("modified")
                .and_then(|v| v.get(s_field(row, &["id"])))
                .or_else(|| row.get(field(movie)))
                .and_then(Value::as_array)
                .is_some_and(|tags| {
                    if filter == " " {
                        tags.is_empty()
                    } else {
                        tags.iter().any(|tag| tag.as_str() == Some(filter))
                    }
                })
        })
    }
}

fn labels(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn tag_delta(ids: Vec<String>, tag: &str, adding: bool, expected: Value) -> Value {
    let mut data = json!({"item_ids":ids,"expected_tags":expected});
    data[if adding { "add_tags" } else { "remove_tags" }] = json!([tag]);
    data
}

fn results(report: &Value, ids: &[String]) -> Result<BTreeMap<String, String>, String> {
    let invalid =
        || "The response did not confirm the selection. Refresh and check the items.".to_string();
    let count = |name: &str| {
        report
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
    };
    let errors = report
        .get("errors")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if ids.is_empty()
        || count("requested") != Some(ids.len())
        || count("failed_count") != Some(errors.len())
        || count("updated_count") != ids.len().checked_sub(errors.len())
        || errors.keys().any(|k| !ids.contains(k))
    {
        return Err(invalid());
    }
    Ok(errors
        .iter()
        .map(|(id, e)| {
            (
                id.clone(),
                e.as_str().unwrap_or("The update failed.").to_string(),
            )
        })
        .collect())
}

#[derive(Clone, Copy)]
struct TagEditor {
    refresh: RwSignal<u64>,
    id: StoredValue<String>,
    movie: bool,
    index: RwSignal<Value>,
    current: RwSignal<Vec<String>>,
    open: RwSignal<bool>,
    search: RwSignal<String>,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
    undo: RwSignal<Option<(String, bool)>>,
}
impl TagEditor {
    fn apply(self, tag: String, add: bool, undo: bool) {
        let tag = tag.trim().to_owned();
        if tag.is_empty() || self.busy.get_untracked() {
            return;
        }
        let id = self.id.get_value();
        let mut expected = json!({});
        expected[id.as_str()] = json!(self.current.get_untracked());
        let payload = tag_delta(vec![id.clone()], &tag, add, expected);
        self.error.set(String::new());
        self.busy.set(true);
        spawn_req_res(
            "POST",
            (if self.movie { MOVIE_EDIT } else { TV_EDIT }).into(),
            Some(payload),
            Box::new(move |res| {
                if self.busy.try_get_untracked().is_none() {
                    // View toggled while saving. Fetch the canonical item tags
                    // instead of applying the reply to a new widget.
                    let _ = self.refresh.try_update(|n| *n = n.wrapping_add(1));
                    return;
                }
                self.busy.set(false);
                let outcome = res.map_err(|e| e.to_string()).and_then(|v| {
                    let errors = results(&v, std::slice::from_ref(&id))?;
                    if let Some(message) = errors.get(&id) {
                        return Err(message.clone());
                    }
                    labels(v.get("tag_sets").and_then(|m| m.get(id.as_str())))
                        .filter(|set| set.iter().any(|t| t.eq_ignore_ascii_case(&tag)) == add)
                        .ok_or_else(|| {
                            "Tags could not be confirmed. Refresh the library.".to_owned()
                        })
                });
                match outcome {
                    Ok(updated) => {
                        self.index.update(|data| {
                            data["modified"][id.as_str()] = json!(updated.clone());
                            let mut names = str_list(data, "labels");
                            for label in &updated {
                                if !names.contains(label) {
                                    names.push(label.clone());
                                }
                            }
                            crate::api::sort_slice(&mut names);
                            data["labels"] = json!(names);
                        });
                        self.current.set(updated);
                        self.open.set(false);
                        self.search.set(String::new());
                        self.undo.set((!undo).then_some((tag, !add)));
                    }
                    Err(e) => self.error.set(e),
                }
            }),
        );
    }

    fn used(self, label: &str) -> bool {
        self.index.with_untracked(|v| {
            arr_field(v, &["rules"])
                .iter()
                .any(|t| t.as_str().is_some_and(|s| s.eq_ignore_ascii_case(label)))
        })
    }
}

pub fn editor(
    app: AppState,
    id: String,
    movie: bool,
    assigned: Option<&Value>,
    index: RwSignal<Value>,
) -> AnyView {
    let current = index.with_untracked(|data| {
        labels(
            data.get("modified")
                .and_then(|v| v.get(id.as_str()))
                .or(assigned),
        )
    });
    let Some(current) = current else {
        return view!{<div class="show-tags" on:click=move|e|e.stop_propagation()>
            <button class="btn xs" type="button" on:click=move |_|app.trigger_refresh()>"Tags unavailable · Retry"</button>
        </div>}.into_any();
    };
    let edit = TagEditor {
        refresh: app.refresh_tick,
        id: StoredValue::new(id),
        movie,
        index,
        current: RwSignal::new(current),
        open: sig_bool(false),
        search: sig_str(""),
        busy: sig_bool(false),
        error: sig_str(""),
        undo: RwSignal::new(None),
    };
    let chips = dyn_v(move || {
        let mut chips = Vec::new();
        for name in edit.current.get() {
            let linked = edit.used(&name);
            let action_tag = name.clone();
            let description = if linked {
                "A download rule uses this tag. Removing it can change automated searches."
            } else if movie {
                "Remove this tag from this movie"
            } else {
                "Remove this tag from this show"
            };
            let kind = if movie { "movie" } else { "show" };
            chips.push(
                view! {
                    <button class="show-tag" type="button" disabled=move||edit.busy.get()
                        title=description aria-label=format!("Remove {name} from this {kind}")
                        on:click=move |_|edit.apply(action_tag.clone(),false,false)>
                        {if linked {"Rule · "}else{""}}{name.clone()} " ×"
                    </button>
                }
                .into_any(),
            );
        }
        chips.into_any()
    });
    let picker = show_if(
        move || edit.open.get(),
        move || {
            let options = dyn_v(move || {
                let query = edit.search.get().trim().to_owned();
                let needle = query.to_lowercase();
                let names = index.with(|v| str_list(v, "labels"));
                let current = edit.current.get();
                let mut choices = Vec::new();
                let mut exact = false;
                for name in names {
                    exact |= name.eq_ignore_ascii_case(&query);
                    if !name.to_lowercase().contains(&needle)
                        || current.iter().any(|s| s.eq_ignore_ascii_case(&name))
                    {
                        continue;
                    }
                    let label = if edit.used(&name) {
                        format!("{name} · Download rule")
                    } else {
                        name.clone()
                    };
                    choices.push(btn_s("btn xs", label, move || {
                        edit.apply(name.clone(), true, false)
                    }));
                }
                if !query.is_empty() && !exact {
                    choices.insert(
                        0,
                        btn_s(
                            "btn xs primary",
                            format!("Create and add “{query}”"),
                            move || edit.apply(query.clone(), true, false),
                        ),
                    );
                }
                if choices.is_empty() {
                    choices.push(span_t("field-hint", "Type a new tag name.".into()));
                }
                choices.into_any()
            });
            view!{
            <div class="tag-picker">
                <input class="input-sm" type="search" aria-label="Search or create tag" placeholder="Find or create…" maxlength="256"
                    prop:value=move||edit.search.get() on:input=move|e|edit.search.set(event_target_value(&e))
                    on:keydown=move|e|if e.key()=="Escape"{e.stop_propagation(); edit.open.set(false);}/>
                <div class="tag-choices">{options}</div>
            </div>
        }.into_any()
        },
    );
    let undo = dyn_v(move || match edit.undo.get() {
        Some((tag, add)) => btn_s(
            "btn xs",
            format!("Undo {} “{tag}”", if add { "removing" } else { "adding" }),
            move || edit.apply(tag.clone(), add, true),
        ),
        None => empty(),
    });
    view!{
        <div class="show-tags" on:click=move|e|e.stop_propagation() on:keydown=move|e|e.stop_propagation()>
            {chips}
            <button class="btn xs" type="button" disabled=move||edit.busy.get() aria-expanded=move||edit.open.get()
                on:click=move |_| edit.open.update(|open| *open = !*open)>
                {move|| if edit.busy.get() {"Saving…"} else if edit.open.get() {"Close tags"}else{"+ Add tag"}}
            </button>
            {undo}{picker}
            <span class="fg-danger" role="alert">{move||edit.error.get()}</span>
        </div>
    }.into_any()
}

#[derive(Clone, Copy)]
enum Change {
    Monitor,
    Tags(bool),
}

pub fn batch(
    app: AppState,
    selected: RwSignal<BTreeSet<String>>,
    items: RwSignal<Vec<Value>>,
    index: TagIndexes,
    busy: RwSignal<bool>,
    message: RwSignal<String>,
) -> AnyView {
    let tag = sig_str("");
    let apply = move |change: Change| {
        let tag = tag.get_untracked().trim().to_owned();
        let ids = selected.get_untracked();
        if ids.is_empty() || busy.get_untracked() {
            return;
        }
        let mut tv = Vec::new();
        let mut movies = Vec::new();
        let mut others = Vec::new();
        let mut errors = BTreeMap::<String, String>::new();
        let mut names = BTreeMap::new();
        let mut expected = json!({});
        items.with_untracked(|rows| {
            for row in rows {
                let id = s_field(row, &["id"]);
                if !ids.contains(id) {
                    continue;
                }
                names.insert(id.to_owned(), s_field(row, &["title"]).to_owned());
                if let Some(movie) = is_movie(row) {
                    if matches!(change, Change::Tags(_)) {
                        let labels = index.index(movie).with_untracked(|v| {
                            labels(
                                v.get("modified")
                                    .and_then(|v| v.get(id))
                                    .or_else(|| row.get(field(movie))),
                            )
                        });
                        let Some(tags) = labels else {
                            errors.insert(id.to_owned(), "Tags unavailable".into());
                            continue;
                        };
                        expected[id] = json!(tags);
                        if movie {
                            movies.push(id.to_owned());
                            continue;
                        }
                    } else if movie {
                        others.push(id.to_owned());
                        continue;
                    }
                    tv.push(id.to_owned());
                } else if matches!(change, Change::Monitor) {
                    others.push(id.to_owned());
                } else {
                    errors.insert(
                        id.to_owned(),
                        "Select TV shows or movies to edit tags".into(),
                    );
                }
            }
        });
        for id in &ids {
            if !names.contains_key(id) {
                errors.insert(id.clone(), "No longer in the library".into());
            }
        }
        busy.set(true);
        message.set("Updating selection…".into());
        spawn_local(async move {
            let edits = tv
                .chunks(BULK_LIMIT)
                .map(|ids| (TV_EDIT, ids))
                .chain(movies.chunks(BULK_LIMIT).map(|ids| (MOVIE_EDIT, ids)));
            for (path, chunk) in edits {
                let payload = match change {
                    Change::Monitor => json!({"item_ids":chunk.to_vec(),"monitored":true}),
                    Change::Tags(add) => {
                        let mut snapshot = json!({});
                        for id in chunk {
                            snapshot[id.as_str()] = expected[id.as_str()].clone();
                        }
                        tag_delta(chunk.to_vec(), &tag, add, snapshot)
                    }
                };
                match api_post(path, payload)
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|v| results(&v, chunk))
                {
                    Ok(failed) => errors.extend(failed),
                    Err(e) => {
                        for id in chunk {
                            errors.insert(id.clone(), e.clone());
                        }
                    }
                }
            }
            for id in others {
                if let Err(e) = api_patch(
                    &format!("/api/v1/library/{}", url_encode(&id)),
                    json!({"monitored":true}),
                )
                .await
                {
                    errors.insert(id, e.to_string());
                }
            }
            let refresh = api_get("/api/v1/library").await;
            if busy.try_get_untracked().is_none() {
                return;
            }
            let mut confirmed = BTreeSet::new();
            if let Ok(v) = refresh {
                let rows = arr_field(&v, &["items"]);
                for row in rows {
                    let id = s_field(row, &["id"]);
                    if !ids.contains(id) || errors.contains_key(id) {
                        continue;
                    }
                    let ok = match change {
                        Change::Monitor => b_field(row, &["monitored"]),
                        Change::Tags(add) => is_movie(row)
                            .and_then(|movie| labels(row.get(field(movie))))
                            .is_some_and(|tags| {
                                tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) == add
                            }),
                    };
                    if ok {
                        confirmed.insert(id.to_owned());
                    }
                }
                if !rows.is_empty() {
                    index.load(&v);
                    items.set(rows.to_vec());
                }
            }
            let pending: BTreeSet<_> = ids.difference(&confirmed).cloned().collect();
            let count = format!("Confirmed {} of {} updates", confirmed.len(), ids.len());
            if pending.is_empty() {
                app.toast("ok", count);
                message.set(String::new());
            } else {
                let reasons: Vec<_> = pending
                    .iter()
                    .map(|id| {
                        format!(
                            "{} — {}",
                            names.get(id).unwrap_or(id),
                            errors
                                .get(id)
                                .map(String::as_str)
                                .unwrap_or("Update not confirmed")
                        )
                    })
                    .collect();
                message.set(format!("{count}. {}", reasons.join(" · ")));
                app.toast(
                    "warn",
                    "Some changes need review. The unconfirmed items remain selected.",
                );
            }
            selected.set(pending);
            busy.set(false);
        });
    };
    let all_video = move || {
        selected.with(|ids| {
            items.with(|rows| {
                rows.iter()
                    .filter(|it| ids.contains(s_field(it, &["id"])) && is_movie(it).is_some())
                    .count()
                    == ids.len()
            })
        })
    };
    view!{
        <button class="btn sm" disabled=move||busy.get() on:click=move |_|apply(Change::Monitor)>"Monitor Selected"</button>
        <div class="bulk-tags" hidden=move||!all_video()>
            <input class="input-sm" placeholder="Tag name" aria-label="Tag name" prop:value=move||tag.get()
                on:input=move|e|tag.set(event_target_value(&e))/>
            <button type="button" class="btn sm" disabled=move||busy.get()||tag.get().trim().is_empty()
                on:click=move |_|apply(Change::Tags(true))>"Add tag"</button>
            <button type="button" class="btn sm" disabled=move||busy.get()||tag.get().trim().is_empty()
                on:click=move |_|apply(Change::Tags(false))>"Remove tag"</button>
        </div>
        <span class="bulk-errors sensitive-text" role="status">{move||message.get()}</span>
    }.into_any()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn movie_tag_filter_uses_confirmed_changes_without_crossing_domains() {
        Owner::new().with(|| {
            let tags = TagIndexes::new();
            tags.load(&json!({
                "tv_tags":{"labels":["TV rule"]},
                "movie_tags":{"labels":["Movie night"]}
            }));
            let movie = json!({"id":"f","kind":"movie","movie_tags":[]});
            let show = json!({"id":"s","kind":"tv","tv_tags":["TV rule"]});
            assert!(tags.matches(&movie, " "));
            assert!(!tags.matches(&json!({"kind":"movie"}), " "));
            assert!(!tags
                .options("movie", "")
                .iter()
                .any(|(v, _)| v == "TV rule"));
            tags.movies
                .update(|v| v["modified"]["f"] = json!(["Movie night"]));
            assert!(tags.matches(&movie, "Movie night"));
            assert!(!tags.matches(&movie, " "));
            assert!(tags.matches(&show, "TV rule"));
            assert!(!tags.matches(&show, "Movie night"));
        });
    }

    #[test]
    fn verify_counts_and_preserve_partial_failures() {
        let ids = vec!["a".to_owned(), "b".to_owned()];
        assert!(results(
            &json!({"requested":0,"failed_count":0,"updated_count":0,"errors":{}}),
            &ids
        )
        .is_err());
        let report =
            json!({"requested":2,"updated_count":1,"failed_count":1,"errors":{"b":"Stale"}});
        assert_eq!(results(&report, &ids).unwrap()["b"], "Stale");
        let payload = tag_delta(ids, "kids", true, json!({}));
        assert_eq!(arr_field(&payload, &["item_ids"]).len(), 2);
        assert!(payload.get("ids").is_none());
        assert!(labels(None).is_none());
    }
}
