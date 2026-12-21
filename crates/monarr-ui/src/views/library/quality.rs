//! File-derived quality is independent of the requested quality profile.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct CatalogQuality {
    pub summaries: RwSignal<BTreeMap<String, Value>>,
    pub resolution: RwSignal<String>,
    pub copies: RwSignal<String>,
    pub sort: RwSignal<String>,
    failed: RwSignal<bool>,
}

impl CatalogQuality {
    pub fn new() -> Self {
        Self {
            summaries: RwSignal::new(BTreeMap::new()),
            resolution: sig_str(""),
            copies: sig_str(""),
            sort: sig_str(""),
            failed: sig_bool(false),
        }
    }

    pub fn load(self, epoch: RwSignal<u64>, id: u64) {
        self.failed.set(false);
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
                        if let Value::Array(rows) = v["items"].take() {
                            self.summaries.set(
                                rows.into_iter()
                                    .map(|r| (s_field(&r, &["item_id"]).to_string(), r))
                                    .collect(),
                            );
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

    pub fn notice(self) -> AnyView {
        show_if(
            move || self.failed.get(),
            || {
                div_t(
                    "banner warn",
                    "Resolution and duplicate details are unavailable. Refresh to retry.".into(),
                )
            },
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
                    ("720p", "Includes 720p"),
                    ("1080p", "Includes 1080p"),
                    ("2160p", "Includes 2160p"),
                    ("mixed", "Mixed"),
                    ("unknown", "Unknown"),
                ],
            ),
            select_static(
                "input-sm",
                "Filter by duplicates or savings",
                self.copies,
                &[
                    ("", "All copies"),
                    ("duplicates", "Duplicates"),
                    ("savings", "Potential savings"),
                ],
            ),
            select_static(
                "input-sm",
                "Sort library",
                self.sort,
                &[
                    ("", "Title A–Z"),
                    ("resolution", "Highest resolution"),
                    ("duplicate_count", "Most duplicates"),
                    ("potential_bytes", "Largest savings"),
                ],
            ),
        ]
        .into_any()
    }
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
        || s_field(q, &["resolution"]) == resolution
        || arr_field(q, &["resolutions"])
            .iter()
            .any(|v| v.as_str() == Some(resolution)))
        && match copies {
            "duplicates" => i_field(q, &["duplicate_count"]) > 0,
            "savings" => i_field(q, &["potential_bytes"]) > 0,
            _ => true,
        }
}

pub(super) fn rank(item: &Value, sort: &str) -> i64 {
    let q = &item["video_quality"];
    match sort {
        "" => 0,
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
        metric => i_field(q, &[metric]).saturating_neg(),
    }
}

pub(super) fn badges(item: &Value) -> AnyView {
    let q = &item["video_quality"];
    if q.is_null() && !is_video(item) {
        return empty();
    }
    let (class, resolution) = match s_field(q, &["resolution"]) {
        "720p" => ("badge ok", "720p"),
        "1080p" => ("badge info", "1080p"),
        "2160p" => ("badge violet", "2160p"),
        "mixed" => ("badge warn", "Mixed"),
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
    if copies > 0 {
        labels.push(span_t("badge warn", format!("Duplicates · {copies} files")));
    }
    let potential = i_field(q, &["potential_bytes"]);
    if potential > 0 {
        labels.push(span_t(
            "field-hint",
            format!("{} potential savings", fmt_bytes(potential as u64)),
        ));
    }
    el("flex wrap g-4 library-quality", labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_resolutions_do_not_imply_duplicates_or_savings() {
        let summary =
            json!({"resolution": "mixed", "resolutions": ["720p", "1080p"], "duplicate_count": 0});
        let show = json!({"kind":"tv"});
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
    }
}
