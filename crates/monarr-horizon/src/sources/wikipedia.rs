use crate::http::{FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

pub async fn collect(http: &PoliteHttpClient, db: &Database) -> Result<SourceBatchResult> {
    let year = Utc::now().year();
    let page = format!("List_of_American_films_of_{year}");
    let sections_url = format!(
        "https://en.wikipedia.org/w/api.php?action=parse&page={page}&prop=sections&format=json"
    );

    let sections_body = match http
        .get_text("wikipedia", &sections_url, Some(db), false)
        .await?
    {
        FetchOutcome::Fetched { body, .. } => body,
        FetchOutcome::NotModified => {
            return Ok(SourceBatchResult {
                source: "wikipedia".to_string(),
                not_modified: true,
                ..Default::default()
            });
        }
    };

    let sections_json: Value = serde_json::from_str(&sections_body).map_err(|e| {
        monarr_core::MonarrError::Parse(format!("wikipedia sections JSON error: {e}"))
    })?;
    let mut section_indices = Vec::new();
    if let Some(secs) = sections_json
        .pointer("/parse/sections")
        .and_then(Value::as_array)
    {
        for s in secs {
            let line = s.get("line").and_then(Value::as_str).unwrap_or("");
            if let Some(start_m) = quarter_start_month(line) {
                if let Some(idx) = s.get("index").and_then(Value::as_str) {
                    section_indices.push((start_m, idx.to_string()));
                }
            }
        }
    }

    let target_sections = select_wikipedia_quarter_sections(&section_indices, Utc::now().month());
    let mut sightings = Vec::new();
    for idx in target_sections {
        let wt_url = format!(
            "https://en.wikipedia.org/w/api.php?action=parse&page={page}&section={idx}&prop=wikitext&format=json"
        );
        if let FetchOutcome::Fetched { body, .. } =
            http.get_text("wikipedia", &wt_url, Some(db), false).await?
        {
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if let Some(wt) = v.pointer("/parse/wikitext/*").and_then(Value::as_str) {
                    sightings.extend(parse_wikipedia_films_wikitext(wt, year));
                }
            }
        }
    }

    Ok(SourceBatchResult {
        source: "wikipedia".to_string(),
        sightings,
        http_fetched: true,
        ..Default::default()
    })
}

fn quarter_start_month(line: &str) -> Option<u32> {
    if line.contains("January") {
        Some(1)
    } else if line.contains("April") {
        Some(4)
    } else if line.contains("July") {
        Some(7)
    } else if line.contains("October") {
        Some(10)
    } else {
        None
    }
}

/// Selects the quarter section indices overlapping `[month, min(12, month + 5)]`
/// (current quarter plus next quarter, staying within the target year).
pub(crate) fn select_wikipedia_quarter_sections(
    sections: &[(u32, String)],
    month: u32,
) -> Vec<String> {
    let win_start = month.clamp(1, 12);
    let win_end = (win_start + 5).min(12);
    let selected: Vec<String> = sections
        .iter()
        .filter(|(start_m, _)| {
            let q_end = start_m.saturating_add(2);
            *start_m <= win_end && q_end >= win_start
        })
        .map(|(_, idx)| idx.clone())
        .collect();
    if !selected.is_empty() {
        return selected;
    }
    let start_idx = sections.len().saturating_sub(2);
    sections[start_idx..]
        .iter()
        .map(|(_, idx)| idx.clone())
        .collect()
}

pub fn parse_wikipedia_films_wikitext(wikitext: &str, year: i32) -> Vec<RawSighting> {
    static MONTH_RE: OnceLock<Regex> = OnceLock::new();
    static DAY_RE: OnceLock<Regex> = OnceLock::new();
    static ROW_TITLE_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();

    let month_re = MONTH_RE
        .get_or_init(|| Regex::new(r#"data-sort-value="(\d{2})""#).expect("valid month regex"));
    let day_re = DAY_RE.get_or_init(|| {
        Regex::new(r#"\|\s*(?:rowspan="[^"]*"[^|]*\|)?\s*(?:'''(\d{1,2})'''|(\d{1,2}))\s*$"#)
            .expect("valid day regex")
    });
    let row_title_re = ROW_TITLE_RE.get_or_init(|| {
        Regex::new(r#"''\[\[([^\]|]+)(?:\|([^\]]+))?\]\]''\s*\|\|\s*(.+)"#)
            .expect("valid wiki title regex")
    });
    let link_re = LINK_RE
        .get_or_init(|| Regex::new(r"\[\[([^\]|]+)(?:\|([^\]]+))?\]\]").expect("valid link regex"));

    let mut out = Vec::new();
    let mut cur_month: Option<u32> = None;
    let mut cur_day: Option<u32> = None;

    for line in wikitext.lines() {
        let trimmed = line.trim();
        if let Some(mcap) = month_re.captures(trimmed) {
            let parsed_month = mcap[1].parse::<u32>().ok();
            if parsed_month != cur_month {
                cur_day = None;
            }
            cur_month = parsed_month;
        }
        if let Some(dcap) = day_re.captures(trimmed) {
            if let Some(d) = dcap.get(1).or_else(|| dcap.get(2)) {
                if let Ok(day_num) = d.as_str().parse::<u32>() {
                    if (1..=31).contains(&day_num) {
                        cur_day = Some(day_num);
                    }
                }
            }
        }

        if let Some(rcap) = row_title_re.captures(trimmed) {
            let (Some(m), Some(d)) = (cur_month, cur_day) else {
                continue;
            };
            let Some(nd) = NaiveDate::from_ymd_opt(year, m, d) else {
                continue;
            };

            let wiki_page = rcap[1].trim();
            let display_title = rcap
                .get(2)
                .map(|m| m.as_str().trim())
                .unwrap_or(wiki_page)
                .to_string();
            let rest = &rcap[3];
            let company_col = rest.split("||").next().unwrap_or("").trim();
            let distributor = link_re
                .replace_all(company_col, |c: &regex::Captures<'_>| {
                    c.get(2)
                        .or_else(|| c.get(1))
                        .map(|m| m.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .replace(['[', ']'], "")
                .trim()
                .to_string();

            let milestone = classify_wikipedia_distributor(&distributor);

            let observed_time_utc =
                Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).expect("valid midnight"));

            out.push(RawSighting {
                source: "wikipedia".to_string(),
                source_key: format!("wiki:{year}:{wiki_page}"),
                kind: "movie".to_string(),
                title: display_title,
                year: Some(year as u16),
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                tvmaze_id: None,
                milestone: milestone.to_string(),
                premiere_kind: Some(milestone.to_string()),
                season: None,
                episode: None,
                episode_title: None,
                observed_time_utc: Some(observed_time_utc),
                has_exact_time: false,
                network: (!distributor.is_empty()).then_some(distributor),
                genre: None,
                poster_url: None,
                backdrop_url: None,
                popularity_users: 0,
                air_schedule: None,
                is_new_series: false,
                source_added_at: None,
                source_url: format!(
                    "https://en.wikipedia.org/wiki/{}",
                    wiki_page.replace(' ', "_")
                ),
                excerpt: None,
                ..Default::default()
            });
        }
    }

    out
}

pub(crate) fn classify_wikipedia_distributor(distributor: &str) -> &'static str {
    let dist_lower = distributor.to_ascii_lowercase();
    let is_streaming = [
        "netflix",
        "apple tv",
        "amazon",
        "prime video",
        "disney+",
        "hulu",
        "peacock",
        "paramount+",
        "hbo max",
        "tubi",
    ]
    .iter()
    .any(|kw| dist_lower.contains(kw))
        || dist_lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|tok| tok == "max");
    if is_streaming {
        "streaming"
    } else {
        "theatrical"
    }
}
