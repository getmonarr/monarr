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
    pub failed: RwSignal<bool>,
    pub ready: RwSignal<bool>,
    requested: RwSignal<bool>,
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
            ready: sig_bool(false),
            requested: sig_bool(false),
        }
    }

    pub fn reset(self) {
        self.requested.set(false);
        self.ready.set(false);
        self.failed.set(false);
        self.target.set(0);
        self.summaries.update(BTreeMap::clear);
    }

    pub fn required(self) -> bool {
        self.active()
            || matches!(
                self.sort.get().as_str(),
                "size_desc" | "duplicate_count" | "resolution"
            )
    }

    pub fn blocked(self) -> bool {
        self.required() && !self.ready.get()
    }

    pub fn load_once(self, epoch: RwSignal<u64>, revision: String) {
        if self.requested.get_untracked() {
            return;
        }
        let id = epoch.get_untracked();
        self.requested.set(true);
        let mut path = "/api/v1/library/quality".to_owned();
        if !revision.is_empty() {
            path.push_str("?revision=");
            path.push_str(&url_encode(&revision));
        }
        crate::api::spawn_req_res(
            "GET",
            path,
            None,
            Box::new(move |result| {
                if epoch.try_get_untracked() != Some(id) {
                    return;
                }
                let Ok(mut report) = result else {
                    self.failed.set(true);
                    return;
                };
                if let Some(map) = unpack(&mut report) {
                    self.target
                        .set(report["target_resolution"].as_u64().unwrap_or_default());
                    self.summaries.set(map);
                    self.ready.set(true);
                } else {
                    self.failed.set(true);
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
            if self.failed.get() && !self.blocked() {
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
                ("missing", "Most episodes without files"),
                ("completion_asc", "Least complete"),
                ("size_desc", "Largest on disk"),
                ("duplicate_count", "Most duplicates"),
                ("resolution", "Highest resolution"),
                ("added", "Newest first"),
                ("year_desc", "Year (newest)"),
            ],
        )
    }

    pub fn resolution_control(self) -> AnyView {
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
        )
    }

    pub fn copies_control(self) -> AnyView {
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
        )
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

pub(super) fn unpack(report: &mut Value) -> Option<BTreeMap<String, Value>> {
    let supported = report["duplicate_review"].as_bool() != Some(false);
    if !report["items"].is_array() {
        return None;
    }
    let Value::Array(rows) = report["items"].take() else {
        return None;
    };
    let mut map = BTreeMap::new();
    for mut row in rows {
        if !supported {
            row["review_disabled"] = json!(true);
        }
        map.insert(s_field(&row, &["item_id"]).to_string(), row);
    }
    Some(map)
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
    bytes_from(item, &item["video_quality"])
}

fn bytes_from(item: &Value, summary: &Value) -> u64 {
    summary["total_bytes"]
        .as_u64()
        .filter(|&b| b > 0)
        .or_else(|| {
            item["metadata_json"]["size_on_disk"]
                .as_u64()
                .filter(|&b| b > 0)
        })
        .unwrap_or(0)
}

pub(super) fn sort_positions(
    positions: &mut [usize],
    items: &[Value],
    summaries: &BTreeMap<String, Value>,
    sort: &str,
) {
    crate::api::sort_slice_by_key(positions, |&index| {
        let it = &items[index];
        let title = s_field(it, &["title"]).trim();
        let id = s_field(it, &["id"]);
        let summary = summaries.get(id).unwrap_or(&it["video_quality"]);
        (
            rank(it, summary, sort),
            catalog_initial(title),
            title.to_lowercase(),
            id,
        )
    });
    if sort == "title_desc" {
        positions.reverse();
    }
}

fn rank(item: &Value, q: &Value, sort: &str) -> i64 {
    match sort {
        "" | "title_desc" => 0,
        // The catalog includes future episodes. Rank only known file counts.
        "missing" => {
            series_views::episode_counts(item).map_or(i64::MAX, |(have, total)| have - total)
        }
        "completion_asc" => match frames::here(item) {
            frames::Here::Nothing => 0,
            frames::Here::All => 10_000,
            frames::Here::Part(percent) => {
                // Keep precision for long series without letting rounding
                // classify a partial series as complete or completely absent.
                let pct = series_views::episode_counts(item).map_or_else(
                    || item_completion_pct(item),
                    |(have, total)| 100.0 * have as f64 / total as f64,
                );
                if pct > 0.0 {
                    ((pct * 100.0).round() as i64).clamp(1, 9_999)
                } else {
                    percent * 100
                }
            }
        },
        "size_desc" => (bytes_from(item, q).min(i64::MAX as u64) as i64).saturating_neg(),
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

pub(super) fn badges(item: &Value, compact: bool) -> AnyView {
    let q = &item["video_quality"];
    if q.is_null() && !is_video(item) {
        return empty();
    }
    let res_raw = s_field(q, &["resolution"]);
    let (class, resolution) = match res_raw {
        px @ ("720p" | "1080p" | "2160p") if q["off_target_count"].as_u64() == Some(0) => {
            ("badge ok", px)
        }
        px @ ("720p" | "1080p") => ("badge info", px),
        "2160p" => ("badge violet", "2160p"),
        "mixed" => ("badge", "Mixed"),
        "unknown" | "" => ("field-hint", "—"),
        other => ("badge", other),
    };
    let mut labels = Vec::new();
    if resolution == "Mixed" {
        let mix = crate::api::str_list(q, "resolutions").join(" / ");
        labels.push(span_t_title(class, mix.clone(), resolution.to_string()));
        if !compact && !mix.is_empty() {
            labels.push(span_t("field-hint qual-sub", mix));
        }
    } else {
        labels.push(span_t(class, resolution.to_string()));
    }
    let copies = i_field(q, &["duplicate_count"]);
    let recycled = i_field(q, &["recycled_count"]);
    let groups = i_field(q, &["duplicate_groups"]);
    let potential = i_field(q, &["potential_bytes"]);
    if copies > 0 || recycled > 0 {
        let is_tv = canonical_item_kind(item) == "tv";
        let (label, mut tip) = if copies > 0 {
            let lbl = if groups > 0 && is_tv {
                if compact {
                    crate::api::fmt_suf(&groups, " dups")
                } else {
                    crate::api::sbuf!(groups, " dup eps · ", copies, " files")
                }
            } else {
                crate::api::fmt_suf(&copies, " dups")
            };
            let t = if groups > 0 && is_tv {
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
            (lbl, t)
        } else {
            (
                crate::api::fmt_suf(&recycled, " recovery"),
                crate::api::fmt_suf(&recycled, " in recovery"),
            )
        };
        if potential > 0 {
            tip = crate::api::sbuf!(
                tip,
                " · ",
                fmt_bytes(potential as u64),
                " in matched originals"
            );
        }
        let action_hint = if copies > 0 {
            " — Review duplicates"
        } else {
            " — View recovery"
        };
        let full_tip = crate::api::fmt_suf(&tip, action_hint);
        if !b_field(q, &["review_disabled"]) {
            labels.push(expect_context::<duplicates::Review>().compact_button(
                item,
                copies > 0,
                label,
                full_tip,
            ));
        } else {
            labels.push(span_t_title(
                if copies > 0 { "badge" } else { "badge info" },
                tip,
                label,
            ));
        }
    }
    el(
        if compact {
            "qual-cell compact"
        } else {
            "qual-cell"
        },
        labels,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coverage_sort_matches_the_series_counts_and_availability_labels() {
        let show = |have: i64| {
            json!({
                "status":"available",
                "metadata_json":{"episode_count":1000,"episode_file_count":have,"percent_of_episodes":0}
            })
        };
        let by_coverage = |it: &Value| rank(it, &Value::Null, "completion_asc");
        assert_eq!(by_coverage(&show(0)), 0);
        assert!(by_coverage(&show(1)) < by_coverage(&show(2)));
        assert!(by_coverage(&show(999)) < by_coverage(&show(1000)));
        assert_eq!(
            by_coverage(&show(1000)),
            by_coverage(&json!({"status":"available"}))
        );
        assert_eq!(rank(&show(1), &Value::Null, "missing"), -999);
        assert!(
            rank(&show(1000), &Value::Null, "missing") < rank(&show(1001), &Value::Null, "missing")
        );
    }

    #[test]
    fn mixed_resolutions_do_not_imply_duplicates_or_savings() {
        let rank = |it: &Value, sort: &str| super::rank(it, &it["video_quality"], sort);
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
        let items = vec![s_a, s_b, json!({"title":"Alpha", "id":"zzz"})];
        let mut positions = [2, 0, 1];
        sort_positions(&mut positions, &items, &BTreeMap::new(), "title_desc");
        assert_eq!(positions, [1, 2, 0]);
        assert_eq!(item_bytes(&items[1]), 2000);
        assert_eq!(item_bytes(&items[0]), 500);
        let summaries = BTreeMap::from([("zzz".into(), json!({"total_bytes":3000}))]);
        sort_positions(&mut positions, &items, &summaries, "size_desc");
        assert_eq!(positions, [2, 1, 0]);
    }
}
