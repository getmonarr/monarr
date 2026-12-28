//! Library selection and sorting use a compact index. At most one page of
//! complete rows is retained, even when a search covers the whole library.
use super::*;

pub(super) const PAGE: usize = 60;

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Page {
    epoch: u64,
    cursor: String,
    pub start: usize,
    positions: Vec<usize>,
}

struct Details {
    page: Page,
    rows: Vec<Value>,
    missing_quality: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Pages {
    pub revision: RwSignal<String>,
    pub cursor: RwSignal<String>,
    offset: RwSignal<usize>,
    loaded: RwSignal<Option<Details>>,
    focus: RwSignal<Option<char>>,
    sequence: RwSignal<u64>,
}

fn slice(positions: &[usize], offset: usize) -> (usize, Vec<usize>) {
    let start = offset.min(positions.len().saturating_sub(1)) / PAGE * PAGE;
    (
        start,
        positions[start..].iter().copied().take(PAGE).collect(),
    )
}

fn matches_response(index: &[Value], positions: &[usize], rows: &[Value]) -> bool {
    rows.len() == positions.len()
        && rows.iter().zip(positions).all(|(row, &pos)| {
            let id = s_field(row, &["id"]);
            !id.is_empty() && index.get(pos).is_some_and(|it| s_field(it, &["id"]) == id)
        })
}

impl Pages {
    pub fn new() -> Self {
        Self {
            revision: sig_str(""),
            cursor: sig_str(""),
            offset: sig_usize(0),
            loaded: RwSignal::new(None),
            focus: RwSignal::new(None),
            sequence: sig_u64(0),
        }
    }

    pub fn begin(self, payload: &Value) {
        self.revision
            .set(s_field(payload, &["revision"]).to_owned());
        self.cursor.set(s_field(payload, &["cursor"]).to_owned());
        self.loaded.set(None);
        self.focus.set(None);
    }

    pub fn connect(
        self,
        actions: series_views::CatalogActions,
        matches: Memo<Vec<usize>>,
        quality: quality::CatalogQuality,
        loading: RwSignal<bool>,
        error: RwSignal<String>,
    ) -> Memo<Page> {
        Effect::new(move |previous: Option<series_views::BulkScope>| {
            let scope = actions.scope.get();
            if previous.is_some_and(|prev| prev.filters != scope.filters || prev.sort != scope.sort)
                && self.offset.get_untracked() > 0
            {
                self.offset.set(0);
            }
            scope
        });
        let page = Memo::new(move |_| {
            if loading.get() || !error.with(String::is_empty) || quality.blocked() {
                return Page::default();
            }
            let (start, positions) = matches.with(|m| slice(m, self.offset.get()));
            Page {
                epoch: actions.scope.with(|s| s.epoch),
                cursor: self.cursor.get(),
                start,
                positions,
            }
        });
        Effect::new(move |_| {
            let next = page.get();
            let seq = self.sequence.get_untracked().wrapping_add(1);
            self.sequence.set(seq);
            if next.cursor.is_empty()
                || next.positions.is_empty()
                || self
                    .loaded
                    .with_untracked(|d| d.as_ref().is_some_and(|d| d.page == next))
            {
                return;
            }
            let revision = self.revision.get_untracked();
            let busy_typing = actions
                .scope
                .with_untracked(|s| s.filters.first().is_some_and(|q| !q.is_empty()));
            spawn_local(async move {
                if busy_typing {
                    sleep_ms(110).await;
                    if self.sequence.try_get_untracked() != Some(seq) {
                        return;
                    }
                }
                let positions = next
                    .positions
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let path = format!(
                    "/api/v1/library?cursor={}&positions={positions}",
                    url_encode(&next.cursor)
                );
                let result = api_get(&path).await;
                if self.sequence.try_get_untracked() != Some(seq)
                    || page.try_get_untracked().as_ref() != Some(&next)
                {
                    return;
                }
                let changed = "The library changed. Refresh to see the latest titles.";
                let mut data = match result {
                    Ok(v) if s_field(&v, &["revision"]) == revision => v,
                    Err(e) if e.status != 409 => {
                        error
                            .set("Couldn’t load this page. Check the connection and retry.".into());
                        return;
                    }
                    _ => {
                        error.set(changed.into());
                        return;
                    }
                };
                let Value::Array(mut rows) = data["items"].take() else {
                    error.set(changed.into());
                    return;
                };
                if !actions
                    .items
                    .with_untracked(|index| matches_response(index, &next.positions, &rows))
                {
                    error.set(changed.into());
                    return;
                }
                let summaries = quality::unpack(&mut data["quality"]);
                if let Some(map) = &summaries {
                    for row in &mut rows {
                        if let Some(summary) = map.get(s_field(row, &["id"])) {
                            row["video_quality"] = summary.clone();
                        }
                    }
                }
                self.loaded.set(Some(Details {
                    page: next,
                    rows,
                    missing_quality: summaries.is_none(),
                }));
            });
        });
        page
    }

    pub fn rows(
        self,
        page: &Page,
        items: RwSignal<Vec<Value>>,
        quality: quality::CatalogQuality,
    ) -> Option<(Vec<Value>, bool)> {
        let (mut rows, unavailable) = if page.cursor.is_empty() {
            (
                items.with(|all| page.positions.iter().map(|&i| all[i].clone()).collect()),
                false,
            )
        } else {
            self.loaded.with(|v| {
                v.as_ref()
                    .filter(|d| d.page == *page)
                    .map(|d| (d.rows.clone(), d.missing_quality))
            })?
        };
        let summaries = quality.summaries.read();
        items.with(|all| {
            for (row, &idx) in rows.iter_mut().zip(&page.positions) {
                row["monitored"] = all[idx]["monitored"].clone();
                if let Some(summary) = summaries.get(s_field(row, &["id"])) {
                    row["video_quality"] = summary.clone();
                }
            }
        });
        Some((rows, unavailable && !quality.ready.get()))
    }

    pub fn go(self, offset: usize, letter: Option<char>) {
        let start = offset / PAGE * PAGE;
        if start == self.offset.get_untracked() {
            return;
        }
        self.focus.set(Some(letter.unwrap_or(' ')));
        self.offset.set(start);
    }

    // Leave focus alone during filtering. A keyboard page turn should land on
    // the new range or initial, not back at the top of the application.
    pub fn restore_focus(self) {
        let Some(ch) = self.focus.try_update(Option::take).flatten() else {
            return;
        };
        request_animation_frame(move || {
            let doc = crate::api::document();
            let anchor = if ch == ' ' {
                None
            } else {
                doc.query_selector(&format!(".library-catalog [data-title-initial=\"{ch}\"]"))
                    .ok()
                    .flatten()
            };
            if let Some(node) = anchor.or_else(|| doc.get_element_by_id("catalog-range")) {
                let _ = node.set_attribute("tabindex", "-1");
                if let Some(el) = node.dyn_ref::<web_sys::HtmlElement>() {
                    let _ = el.focus();
                }
                node.scroll_into_view();
            }
        });
    }

    pub fn nav(self, start: usize, count: usize, top: bool) -> AnyView {
        if count <= PAGE {
            return empty();
        }
        let end = (start + PAGE).min(count);
        let label = format!("{}–{end} of {count}", start + 1);
        let first = start == 0;
        let last = end == count;
        view! {
            <nav class="toolbar-group catalog-pages" aria-label=if top { "Library pages" } else { "Library pages below titles" }>
                <button type="button" class="btn sm" disabled=first
                    on:click=move |_| self.go(start.saturating_sub(PAGE), None)>"Previous page"</button>
                <span id=top.then_some("catalog-range") tabindex="-1" role="status">{label}</span>
                <button type="button" class="btn sm" disabled=last
                    on:click=move |_| self.go(end, None)>"Next page"</button>
            </nav>
        }.into_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_positions_are_bounded_and_returned_in_the_requested_order() {
        let ids: Vec<_> = (0..10_000).rev().collect();
        assert_eq!(slice(&ids, 0).1.len(), PAGE);
        let (start, next) = slice(&ids, PAGE);
        assert_eq!((start, next[0]), (60, 9939));
        assert_eq!(slice(&ids[..1], 120), (0, vec![9999]));
        assert_eq!(slice(&[], 120), (0, Vec::new()));
        let index = [json!({"id":"a"}), json!({"id":"b"})];
        assert!(matches_response(&index, &[0, 1], &index));
        assert!(!matches_response(&index, &[1, 0], &index));
        assert!(!matches_response(&index, &[0, 1], &index[..1]));
    }
}
