//! File-derived quality is independent of the requested quality profile.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct CatalogQuality {
    pub summaries: RwSignal<BTreeMap<String, Value>>,
    pub resolution: RwSignal<String>,
    pub copies: RwSignal<String>,
    pub sort: RwSignal<String>,
    target: RwSignal<u64>,
    failed: RwSignal<bool>,
}

impl CatalogQuality {
    pub fn new() -> Self {
        Self {
            summaries: RwSignal::new(BTreeMap::new()),
            resolution: sig_str(""),
            copies: sig_str(""),
            sort: sig_str(""),
            target: RwSignal::new(0),
            failed: sig_bool(false),
        }
    }

    pub fn load(self, epoch: RwSignal<u64>, id: u64) {
        self.failed.set(false);
        self.target.set(0);
        self.summaries.update(BTreeMap::clear);
        crate::api::spawn_req_res(
            "GET",
            "/api/v1/library/quality".into(),
            None,
            Box::new(move |result| {
                if epoch.try_get_untracked() != Some(id) {
                    return;
                }
                match result {
                    Ok(mut v) if v["items"].is_array() => {
                        self.target
                            .set(v["target_resolution"].as_u64().unwrap_or_default());
                        let supported = v["duplicate_review"].as_bool() != Some(false);
                        if let Value::Array(rows) = v["items"].take() {
                            let mut map = BTreeMap::new();
                            for mut r in rows {
                                if !supported {
                                    r["review_disabled"] = json!(true);
                                }
                                map.insert(s_field(&r, &["item_id"]).to_string(), r);
                            }
                            self.summaries.set(map);
                        }
                    }
                    _ => self.failed.set(true),
                }
            }),
        );
    }

    pub fn active(self) -> bool {
        !self.resolution.get().is_empty() || !self.copies.get().is_empty()
    }

    pub fn clear(self) {
        self.resolution.set(String::new());
        self.copies.set(String::new());
    }

    pub fn notice(self, app: AppState) -> AnyView {
        dyn_v(move || {
            if self.failed.get() {
                crate::components::dom::div_s(
                    "banner warn",
                    "Resolution and duplicate details are unavailable. Refresh to retry.",
                )
            } else if self.copies.get() == "duplicates" {
                matched(app, "Review duplicates on a title to compare copies of the same episode or movie. File counts include the copy you keep.")
            } else if self.copies.get() == "savings" {
                matched(
                    app,
                    "Showing titles where a larger file has a copy at your target resolution.",
                )
            } else if self.copies.get() == "recovery" {
                crate::components::dom::div_s("field-hint", "Open a title’s recovery list to restore a file or permanently delete reviewed copies to free space.")
            } else if self.resolution.get() == "off_target" && self.target.get() > 0 {
                div_t(
                    "field-hint",
                    crate::api::fmt_wrap(
                        "Showing titles with files outside the ",
                        &self.target.get(),
                        "p target. Manage replacements in Storage & seeding.",
                    ),
                )
            } else {
                empty()
            }
        })
    }

    pub fn sort_control(self) -> AnyView {
        select_static(
            "input-sm",
            "Sort library",
            self.sort,
            &[
                ("", "Title A–Z"),
                ("title_desc", "Title Z–A"),
                ("missing", "Most missing episodes"),
                ("completion_asc", "Least complete"),
                ("size_desc", "Largest on disk"),
                ("duplicate_count", "Most duplicates"),
                ("resolution", "Highest resolution"),
                ("added", "Newest first"),
                ("year_desc", "Year (newest)"),
            ],
        )
    }

    pub fn controls(self) -> AnyView {
        vec![
            select_static(
                "input-sm",
                "Filter by resolution",
                self.resolution,
                &[
                    ("", "All resolutions"),
                    ("off_target", "Outside target"),
                    ("720p", "Includes 720p"),
                    ("1080p", "Includes 1080p"),
                    ("2160p", "Includes 2160p"),
                    ("mixed", "Mixed"),
                    ("unknown", "Unknown"),
                ],
            ),
            select_static(
                "input-sm",
                "Filter by duplicate or matched files",
                self.copies,
                &[
                    ("", "All copies"),
                    ("duplicates", "Duplicates"),
                    ("recovery", "In recovery"),
                    ("savings", "Originals with matches"),
                ],
            ),
        ]
        .into_any()
    }
}

// One title at a time is slow for a whole library, so point at the list.
fn matched(app: AppState, hint: &'static str) -> AnyView {
    crate::components::dom::el2(
        "flex wrap",
        span_t("field-hint", hint.into()),
        btn("btn sm", "Open Duplicates & cleanup", move || {
            app.navigate(Route::Library(LibraryTab::Duplicates))
        }),
    )
}

fn is_video(item: &Value) -> bool {
    matches!(canonical_item_kind(item).as_str(), "movie" | "tv")
}

pub(super) fn matches(
    item: &Value,
    summary: Option<&Value>,
    resolution: &str,
    copies: &str,
) -> bool {
    let Some(q) = summary else {
        return copies.is_empty()
            && (resolution.is_empty() || resolution == "unknown" && is_video(item));
    };
    (resolution.is_empty()
        || resolution == "off_target" && i_field(q, &["off_target_count"]) > 0
        || s_field(q, &["resolution"]) == resolution
        || arr_field(q, &["resolutions"])
            .iter()
            .any(|v| v.as_str() == Some(resolution)))
        && match copies {
            "duplicates" => i_field(q, &["duplicate_count"]) > 0,
            "recovery" => i_field(q, &["recycled_count"]) > 0,
            "savings" => i_field(q, &["potential_bytes"]) > 0,
            _ => true,
        }
}

pub(super) fn item_bytes(item: &Value) -> u64 {
    item["video_quality"]["total_bytes"]
        .as_u64()
        .filter(|&b| b > 0)
        .or_else(|| {
            item["metadata_json"]["size_on_disk"]
                .as_u64()
                .filter(|&b| b > 0)
        })
        .unwrap_or(0)
}

fn missing_ep_count(item: &Value) -> i64 {
    let meta = &item["metadata_json"];
    let total = i_field(meta, &["episode_count"]);
    let Some(have) = meta.get("episode_file_count").and_then(Value::as_i64) else {
        return 0;
    };
    if total > 0 {
        (total - have).max(0)
    } else {
        0
    }
}

pub(super) fn sort_items(list: &mut [Value], sort: &str) {
    crate::api::sort_slice_by_key(list, |it| {
        let title = s_field(it, &["title"]).trim();
        (rank(it, sort), catalog_initial(title), title.to_lowercase())
    });
    if sort == "title_desc" {
        list.reverse();
    }
}

pub(super) fn rank(item: &Value, sort: &str) -> i64 {
    let q = &item["video_quality"];
    match sort {
        "" | "title_desc" => 0,
        "missing" => missing_ep_count(item).saturating_neg(),
        "completion_asc" => (item_completion_pct(item) * 100.0).round() as i64,
        "size_desc" => (item_bytes(item).min(i64::MAX as u64) as i64).saturating_neg(),
        "year_desc" => i_field(item, &["year"]).saturating_neg(),
        "resolution" => -arr_field(q, &["resolutions"])
            .iter()
            .chain([&q["resolution"]])
            .filter_map(|r| {
                r.as_str()?
                    .strip_suffix('p')?
                    .parse::<u16>()
                    .ok()
                    .map(i64::from)
            })
            .max()
            .unwrap_or(0),
        // The digits of a timestamp sort like the time itself.
        "added" => s_field(item, &["created_at"])
            .bytes()
            .filter(u8::is_ascii_digit)
            .take(14)
            .fold(0i64, |n, c| n * 10 + i64::from(c - b'0'))
            .saturating_neg(),
        metric => i_field(q, &[metric]).saturating_neg(),
    }
}

pub(super) fn badges(item: &Value) -> AnyView {
    let q = &item["video_quality"];
    if q.is_null() && !is_video(item) {
        return empty();
    }
    let (class, resolution) = match s_field(q, &["resolution"]) {
        px @ ("720p" | "1080p" | "2160p") if q["off_target_count"].as_u64() == Some(0) => {
            ("badge ok", px)
        }
        px @ ("720p" | "1080p") => ("badge info", px),
        "2160p" => ("badge violet", "2160p"),
        "mixed" => ("badge", "Mixed"),
        "unknown" | "" => ("badge", "Unknown"),
        other => ("badge", other),
    };
    let mut labels = vec![span_t(class, resolution.to_string())];
    if resolution == "Mixed" {
        labels.push(span_t(
            "field-hint",
            crate::api::str_list(q, "resolutions").join(" / "),
        ));
    }
    let copies = i_field(q, &["duplicate_count"]);
    let recycled = i_field(q, &["recycled_count"]);
    if copies > 0 {
        let groups = i_field(q, &["duplicate_groups"]);
        let label = if groups > 0 && canonical_item_kind(item) == "tv" {
            crate::api::sbuf!(
                groups,
                " episode",
                if groups == 1 { "" } else { "s" },
                " · ",
                copies,
                " files"
            )
        } else {
            crate::api::fmt_wrap("Duplicates · ", &copies, " files")
        };
        labels.push(span_t("badge", label));
    }
    let potential = i_field(q, &["potential_bytes"]);
    if potential > 0 {
        labels.push(span_t(
            "field-hint",
            crate::api::fmt_suf(&fmt_bytes(potential as u64), " in matched originals"),
        ));
    }
    if recycled > 0 {
        labels.push(span_t(
            "badge info",
            crate::api::fmt_suf(&recycled, " in recovery"),
        ));
    }
    if (copies > 0 || recycled > 0) && !b_field(q, &["review_disabled"]) {
        labels.push(expect_context::<duplicates::Review>().button(item, copies > 0));
    }
    el("flex wrap g-4 library-quality", labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_resolutions_do_not_imply_duplicates_or_savings() {
        let summary = json!({"resolution": "mixed", "resolutions": ["720p", "1080p"], "off_target_count": 1, "duplicate_count": 0});
        let show = json!({"kind":"tv"});
        assert!(matches(&show, Some(&summary), "off_target", ""));
        assert!(!matches(&show, None, "off_target", ""));
        assert!(!matches(
            &show,
            Some(&json!({"resolution":"unknown", "off_target_count":0})),
            "off_target",
            ""
        ));
        assert!(matches(&show, Some(&summary), "720p", ""));
        assert!(matches(&show, Some(&summary), "mixed", ""));
        assert!(!matches(&show, Some(&summary), "720p", "duplicates"));
        assert!(!matches(&show, Some(&summary), "", "savings"));
        assert!(matches(&show, None, "unknown", ""));
        assert!(!matches(&json!({"kind":"music"}), None, "unknown", ""));
        let mixed = json!({"video_quality": summary});
        let hd = json!({"video_quality": {"resolution": "720p", "duplicate_count": 2}});
        assert!(rank(&mixed, "resolution") < rank(&hd, "resolution"));
        assert!(rank(&hd, "duplicate_count") < rank(&mixed, "duplicate_count"));
        let at = |time: &str| json!({ "created_at": time });
        assert!(
            rank(&at("2026-12-05T11:19:23.767Z"), "added")
                < rank(&at("2026-09-30T23:59:59Z"), "added")
        );
        let s_a = json!({"title":"Alpha","year":2020,"metadata_json":{"episode_count":10,"episode_file_count":2,"size_on_disk":500}});
        let s_b = json!({"title":"Beta","year":2025,"metadata_json":{"episode_count":10,"episode_file_count":10},"video_quality":{"total_bytes":2000}});
        assert!(rank(&s_a, "missing") < rank(&s_b, "missing"));
        assert!(rank(&s_a, "completion_asc") < rank(&s_b, "completion_asc"));
        assert!(rank(&s_b, "size_desc") < rank(&s_a, "size_desc"));
        assert!(rank(&s_b, "year_desc") < rank(&s_a, "year_desc"));
        let mut items = vec![s_a, s_b];
        sort_items(&mut items, "title_desc");
        assert_eq!(s_field(&items[0], &["title"]), "Beta");
        assert_eq!(item_bytes(&items[0]), 2000);
        assert_eq!(item_bytes(&items[1]), 500);
    }
}
